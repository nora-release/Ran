//! Full-screen log viewer: a sidebar lists one tab with everything, plus one tab per target.

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ran_core::{ControlCommand, LogEvent, Tone, set_log_sink};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::collections::VecDeque;
use std::io::{Stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthChar;

/// Lines kept per tab; older ones are dropped.
const MAX_LINES: usize = 5_000;
/// Lines of the "all" tab printed back to the terminal when ran exits after a failure.
const DUMP_LINES: usize = 200;

const PALETTE: [Color; 8] = [
    Color::Cyan,
    Color::Magenta,
    Color::Yellow,
    Color::Blue,
    Color::Green,
    Color::LightRed,
    Color::LightCyan,
    Color::LightMagenta,
];

struct Record {
    scope: Option<String>,
    tone: Tone,
    time: Option<String>,
    text: String,
}

struct Tab {
    /// `None` for the tab that shows every line.
    target: Option<String>,
    color: Color,
    lines: VecDeque<Arc<Record>>,
    /// Lines between the bottom of the view and the newest line; 0 follows new output.
    scroll: usize,
    unread: bool,
    error: bool,
}

impl Tab {
    fn new(target: Option<String>, color: Color) -> Self {
        Self {
            target,
            color,
            lines: VecDeque::new(),
            scroll: 0,
            unread: false,
            error: false,
        }
    }

    fn push(&mut self, record: Arc<Record>, active: bool) {
        if !active {
            self.unread = true;
            self.error |= record.tone == Tone::Red;
        }
        self.lines.push_back(record);
        if self.scroll > 0 {
            // Keep a scrolled-back view still while new lines arrive.
            self.scroll += 1;
        }
        if self.lines.len() > MAX_LINES {
            self.lines.pop_front();
        }
        self.scroll = self.scroll.min(self.lines.len().saturating_sub(1));
    }

    fn scroll_by(&mut self, delta: isize) {
        let max = self.lines.len().saturating_sub(1);
        self.scroll = self.scroll.saturating_add_signed(delta).min(max);
    }
}

struct State {
    tabs: Vec<Tab>,
    active: usize,
    tag_width: usize,
    /// Rows of the log area at the last draw, for page-sized scrolling.
    page: usize,
    /// Where the sidebar and the log area were at the last draw, for mouse hits.
    sidebar: Rect,
    body: Rect,
    shutting_down: bool,
}

impl State {
    fn new(targets: &[String]) -> Self {
        let mut tabs = vec![Tab::new(None, Color::Reset)];
        for (index, id) in targets.iter().enumerate() {
            tabs.push(Tab::new(Some(id.clone()), PALETTE[index % PALETTE.len()]));
        }
        let tag_width = targets
            .iter()
            .map(|id| id.chars().count())
            .chain([5])
            .max()
            .unwrap_or(5);
        Self {
            tabs,
            active: 0,
            tag_width,
            page: 10,
            sidebar: Rect::default(),
            body: Rect::default(),
            shutting_down: false,
        }
    }

    fn handle(&mut self, event: LogEvent) {
        match event {
            LogEvent::Line {
                scope,
                tone,
                time,
                text,
            } => {
                let record = Arc::new(Record {
                    scope,
                    tone,
                    time,
                    text,
                });
                let active = self.active;
                if let Some(scope) = &record.scope
                    && let Some(index) = self
                        .tabs
                        .iter()
                        .position(|tab| tab.target.as_deref() == Some(scope.as_str()))
                {
                    self.tabs[index].push(Arc::clone(&record), index == active);
                }
                self.tabs[0].push(record, active == 0);
            }
            LogEvent::Clear => {
                for tab in &mut self.tabs {
                    tab.lines.clear();
                    tab.scroll = 0;
                    tab.unread = false;
                    tab.error = false;
                }
            }
        }
    }

    fn select(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active = index;
            let tab = &mut self.tabs[index];
            tab.unread = false;
            tab.error = false;
        }
    }

    fn color_of(&self, scope: &str) -> Option<Color> {
        self.tabs
            .iter()
            .find(|tab| tab.target.as_deref() == Some(scope))
            .map(|tab| tab.color)
    }
}

struct Shared {
    state: Mutex<State>,
    dirty: AtomicBool,
    stop: AtomicBool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The running viewer. Console output goes to it until [`Tui::finish`].
pub struct Tui {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    active: bool,
}

impl Tui {
    pub fn start(
        targets: &[String],
        tx: mpsc::UnboundedSender<ControlCommand>,
    ) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::new(targets)),
            dirty: AtomicBool::new(true),
            stop: AtomicBool::new(false),
        });

        install_panic_hook();
        enable_raw_mode()?;
        let mut stdout = std::io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture) {
            let _ = disable_raw_mode();
            return Err(err);
        }
        let terminal = match Terminal::new(CrosstermBackend::new(stdout)) {
            Ok(terminal) => terminal,
            Err(err) => {
                restore_terminal();
                return Err(err);
            }
        };

        let sink_shared = Arc::clone(&shared);
        set_log_sink(Some(Arc::new(move |event| {
            sink_shared.lock().handle(event);
            sink_shared.dirty.store(true, Ordering::Release);
        })));

        let ui_shared = Arc::clone(&shared);
        let thread = std::thread::spawn(move || ui_loop(terminal, &ui_shared, &tx));

        Ok(Self {
            shared,
            thread: Some(thread),
            active: true,
        })
    }

    /// Leaves the viewer and gives the terminal back. With `dump`, the latest lines are
    /// printed so a failure stays readable after the screen closes.
    pub fn finish(mut self, dump: bool) {
        self.close();
        if dump {
            let state = self.shared.lock();
            let lines = &state.tabs[0].lines;
            let mut out = std::io::stdout().lock();
            for record in lines.iter().skip(lines.len().saturating_sub(DUMP_LINES)) {
                let _ = writeln!(out, "{}", plain_line(record, state.tag_width));
            }
            let _ = out.flush();
        }
    }

    fn close(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        set_log_sink(None);
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        restore_terminal();
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        self.close();
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        std::io::stdout(),
        DisableMouseCapture,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
}

fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            set_log_sink(None);
            restore_terminal();
            previous(info);
        }));
    });
}

fn plain_line(record: &Record, tag_width: usize) -> String {
    match (&record.scope, &record.time) {
        (Some(scope), Some(time)) => {
            format!("  {time}  {scope:<tag_width$} {}", record.text)
        }
        (Some(scope), None) => format!("  {:8}  {scope:<tag_width$} {}", "", record.text),
        (None, _) => record.text.clone(),
    }
}

fn ui_loop(
    mut terminal: Terminal<CrosstermBackend<Stdout>>,
    shared: &Shared,
    tx: &mpsc::UnboundedSender<ControlCommand>,
) {
    while !shared.stop.load(Ordering::Acquire) {
        if shared.dirty.swap(false, Ordering::AcqRel) {
            let mut state = shared.lock();
            let _ = terminal.draw(|frame| draw(frame, &mut state));
        }
        match event::poll(Duration::from_millis(50)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                    on_key(key, &mut shared.lock(), tx);
                    shared.dirty.store(true, Ordering::Release);
                }
                Ok(Event::Mouse(mouse)) => {
                    if on_mouse(mouse, &mut shared.lock()) {
                        shared.dirty.store(true, Ordering::Release);
                    }
                }
                Ok(Event::Resize(..)) => shared.dirty.store(true, Ordering::Release),
                _ => {}
            },
            Ok(false) => {}
            Err(_) => break,
        }
    }
}

fn on_key(key: KeyEvent, state: &mut State, tx: &mpsc::UnboundedSender<ControlCommand>) {
    let count = state.tabs.len();
    let page = state.page.max(2) as isize - 1;
    let active = state.active;
    match key.code {
        KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            shut_down(state, tx);
        }
        KeyCode::Tab | KeyCode::Right => state.select((state.active + 1) % count),
        KeyCode::BackTab | KeyCode::Left => state.select((state.active + count - 1) % count),
        KeyCode::Up => state.tabs[active].scroll_by(1),
        KeyCode::Down => state.tabs[active].scroll_by(-1),
        KeyCode::PageUp => state.tabs[active].scroll_by(page),
        KeyCode::PageDown => state.tabs[active].scroll_by(-page),
        KeyCode::Home => state.tabs[active].scroll_by(isize::MAX),
        KeyCode::End => state.tabs[active].scroll = 0,
        KeyCode::Char(ch) => match ch {
            'r' => reload_active(state, tx),
            'q' => shut_down(state, tx),
            'c' => {
                let _ = tx.send(ControlCommand::ClearScreen);
            }
            'o' => {
                let _ = tx.send(ControlCommand::RelaunchApps);
            }
            'f' => {
                let _ = tx.send(ControlCommand::TriggerAll {
                    reason: "manual full rebuild".to_string(),
                });
            }
            digit @ '0'..='9' => state.select(digit as usize - '0' as usize),
            _ => {}
        },
        _ => {}
    }
}

/// Rebuilds and restarts the target of the active tab, or every target from the `all` tab.
fn reload_active(state: &State, tx: &mpsc::UnboundedSender<ControlCommand>) {
    let command = match &state.tabs[state.active].target {
        Some(target) => ControlCommand::TriggerTargets {
            targets: vec![target.clone()],
            reason: format!("manual reload ({target})"),
        },
        None => ControlCommand::TriggerAll {
            reason: "manual reload (all)".to_string(),
        },
    };
    let _ = tx.send(command);
}

/// Lines the log moves per wheel notch.
const WHEEL_LINES: isize = 3;

/// Wheel over the logs scrolls them, wheel over the sidebar steps through the tabs, and a
/// click on a tab selects it. Returns whether anything changed.
fn on_mouse(mouse: MouseEvent, state: &mut State) -> bool {
    let (column, row) = (mouse.column, mouse.row);
    let in_sidebar = contains(state.sidebar, column, row);
    let active = state.active;
    let count = state.tabs.len();
    match mouse.kind {
        MouseEventKind::ScrollUp if in_sidebar => state.select(active.saturating_sub(1)),
        MouseEventKind::ScrollDown if in_sidebar => state.select((active + 1).min(count - 1)),
        MouseEventKind::ScrollUp if contains(state.body, column, row) => {
            state.tabs[active].scroll_by(WHEEL_LINES);
        }
        MouseEventKind::ScrollDown if contains(state.body, column, row) => {
            state.tabs[active].scroll_by(-WHEEL_LINES);
        }
        MouseEventKind::Down(MouseButton::Left) if in_sidebar => match tab_at(state, row) {
            Some(index) => state.select(index),
            None => return false,
        },
        _ => return false,
    }
    true
}

fn contains(area: Rect, column: u16, row: u16) -> bool {
    column >= area.x && column < area.right() && row >= area.y && row < area.bottom()
}

/// Rows above the tab list in the sidebar: the title and a blank row.
const SIDEBAR_HEAD: usize = 2;

/// First tab shown in a sidebar with room for `room` tabs, so the active one is visible.
fn sidebar_first(state: &State, room: usize) -> usize {
    (state.active + 1)
        .saturating_sub(room)
        .min(state.tabs.len().saturating_sub(room))
}

/// The tab drawn on screen row `row` of the sidebar, if any.
fn tab_at(state: &State, row: u16) -> Option<usize> {
    let offset = usize::from(row.checked_sub(state.sidebar.y)?).checked_sub(SIDEBAR_HEAD)?;
    let room = usize::from(state.sidebar.height).saturating_sub(SIDEBAR_HEAD);
    if offset >= room {
        return None;
    }
    let index = sidebar_first(state, room) + offset;
    (index < state.tabs.len()).then_some(index)
}

fn shut_down(state: &mut State, tx: &mpsc::UnboundedSender<ControlCommand>) {
    state.shutting_down = true;
    let _ = tx.send(ControlCommand::Shutdown);
}

/// Narrowest terminal that still gets a sidebar; below it the logs take the whole width.
const SIDEBAR_MIN_TERMINAL: u16 = 50;
/// Bounds of the sidebar width, in columns (the separator not included).
const SIDEBAR_MIN: usize = 12;
const SIDEBAR_MAX: usize = 32;

fn draw(frame: &mut ratatui::Frame<'_>, state: &mut State) {
    let [main, footer] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());

    let body = if main.width >= SIDEBAR_MIN_TERMINAL {
        let width = sidebar_width(state, main.width);
        let [sidebar, separator, body] = Layout::horizontal([
            Constraint::Length(width),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .areas(main);
        state.sidebar = sidebar;
        frame.render_widget(Paragraph::new(sidebar_rows(state, sidebar)), sidebar);
        let rule = Style::new().add_modifier(Modifier::DIM);
        let rows: Vec<Line<'static>> = (0..separator.height)
            .map(|_| Line::from(Span::styled("│", rule)))
            .collect();
        frame.render_widget(Paragraph::new(rows), separator);
        body
    } else {
        let [header, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(main);
        state.sidebar = Rect::default();
        frame.render_widget(Paragraph::new(compact_header(state)), header);
        body
    };

    state.body = body;
    state.page = usize::from(body.height);
    frame.render_widget(Paragraph::new(log_rows(state, body)), body);
    frame.render_widget(Paragraph::new(key_bar(state)), footer);
}

fn tab_name(tab: &Tab) -> &str {
    tab.target.as_deref().unwrap_or("all")
}

/// Wide enough for the longest target name, within bounds and at most a third of the screen.
fn sidebar_width(state: &State, total: u16) -> u16 {
    // " 0 " before the name, " ● " after it.
    let longest = state
        .tabs
        .iter()
        .map(|tab| tab_name(tab).chars().count() + 6)
        .max()
        .unwrap_or(SIDEBAR_MIN);
    let cap = (usize::from(total) / 3).max(SIDEBAR_MIN);
    longest.clamp(SIDEBAR_MIN, SIDEBAR_MAX.min(cap)) as u16
}

/// Title, blank row, then one row per tab. When the tabs don't fit, the list scrolls so the
/// active one stays visible.
fn sidebar_rows(state: &State, area: Rect) -> Vec<Line<'static>> {
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    let mut rows = vec![
        Line::from(Span::styled(
            " RAN",
            Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
        )),
        Line::raw(""),
    ];
    let room = height.saturating_sub(SIDEBAR_HEAD);
    if room == 0 {
        rows.truncate(height);
        return rows;
    }
    let count = state.tabs.len();
    let first = sidebar_first(state, room);
    let last = (first + room).min(count);
    let dim = Style::new().add_modifier(Modifier::DIM);

    for index in first..last {
        let tab = &state.tabs[index];
        let mut style = if tab.target.is_some() {
            Style::new().fg(tab.color)
        } else {
            Style::new()
        };
        if index == state.active {
            let bg = if tab.target.is_some() {
                tab.color
            } else {
                Color::Gray
            };
            style = Style::new()
                .fg(Color::Black)
                .bg(bg)
                .add_modifier(Modifier::BOLD);
        }
        let more_above = index == first && first > 0;
        let more_below = index + 1 == last && last < count;
        let key = if more_above {
            "↑".to_string()
        } else if more_below {
            "↓".to_string()
        } else if index <= 9 {
            index.to_string()
        } else {
            " ".to_string()
        };
        let (mark, mark_style) = if tab.error {
            ("●", Style::new().fg(Color::Red))
        } else if tab.unread {
            ("•", dim)
        } else {
            (" ", Style::new())
        };
        // " k name… " padded to fill the row, then the mark in the last column.
        let label_width = width.saturating_sub(2);
        let mut label = format!(" {key} ");
        let room_for_name = label_width.saturating_sub(label.chars().count());
        label.push_str(&truncate(tab_name(tab), room_for_name));
        let pad = label_width.saturating_sub(label.chars().count());
        label.push_str(&" ".repeat(pad));
        let mark_style = if index == state.active {
            mark_style.bg(style.bg.unwrap_or(Color::Reset))
        } else {
            mark_style
        };
        rows.push(Line::from(vec![
            Span::styled(label, style),
            Span::styled(mark, mark_style),
            Span::styled(" ", style),
        ]));
    }
    rows
}

/// Cuts `name` to `max` characters, ending in an ellipsis when it had to cut.
fn truncate(name: &str, max: usize) -> String {
    if name.chars().count() <= max {
        name.to_string()
    } else if max == 0 {
        String::new()
    } else {
        let mut cut: String = name.chars().take(max - 1).collect();
        cut.push('…');
        cut
    }
}

/// On a terminal too narrow for the sidebar: just the active tab and where it sits.
fn compact_header(state: &State) -> Line<'static> {
    let tab = &state.tabs[state.active];
    let style = if tab.target.is_some() {
        Style::new().fg(tab.color).add_modifier(Modifier::BOLD)
    } else {
        Style::new().add_modifier(Modifier::BOLD)
    };
    let mut spans = vec![
        Span::styled(
            " RAN ",
            Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(tab_name(tab).to_string(), style),
        Span::styled(
            format!("  {}/{}", state.active, state.tabs.len() - 1),
            Style::new().add_modifier(Modifier::DIM),
        ),
    ];
    if state.tabs.iter().any(|tab| tab.error) {
        spans.push(Span::styled("  ●", Style::new().fg(Color::Red)));
    }
    Line::from(spans)
}

fn key_bar(state: &State) -> Line<'static> {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut spans = vec![Span::raw(" ")];
    if state.shutting_down {
        spans.push(Span::styled("shutting down...", dim));
        return Line::from(spans);
    }
    let scroll = state.tabs[state.active].scroll;
    if scroll > 0 {
        spans.push(Span::styled(
            format!("↑ {scroll} newer lines below · End to follow"),
            Style::new().fg(Color::Yellow),
        ));
        spans.push(Span::styled("  │  ", dim));
    }
    let mut keys: Vec<(String, String)> = vec![
        ("Tab/⇧Tab".into(), "targets".into()),
        ("↑/↓".into(), "scroll".into()),
    ];
    let reload = match &state.tabs[state.active].target {
        Some(target) => format!("reload {target}"),
        None => "reload all".to_string(),
    };
    keys.push(("r".into(), reload));
    for (k, what) in [("o", "reopen"), ("c", "clear"), ("q", "quit")] {
        keys.push((k.into(), what.into()));
    }
    for (index, (key, what)) in keys.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ·  ", dim));
        }
        spans.push(Span::styled(key, bold));
        spans.push(Span::styled(format!(" {what}"), dim));
    }
    Line::from(spans)
}

/// The rows that fill `area`, newest at the bottom (or the newest above the scroll offset).
fn log_rows(state: &State, area: Rect) -> Vec<Line<'static>> {
    let tab = &state.tabs[state.active];
    let height = usize::from(area.height);
    let width = usize::from(area.width).max(1);
    let end = tab.lines.len().saturating_sub(tab.scroll);
    let mut rows: Vec<Line<'static>> = Vec::new();
    for record in tab.lines.range(..end).rev() {
        let spans = record_spans(state, tab, record);
        for row in wrap(spans, width).into_iter().rev() {
            rows.push(row);
        }
        if rows.len() >= height {
            break;
        }
    }
    rows.truncate(height);
    rows.reverse();
    rows
}

fn record_spans(state: &State, tab: &Tab, record: &Record) -> Vec<Span<'static>> {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let base = match record.tone {
        Tone::Red => Style::new().fg(Color::Red),
        Tone::Yellow => Style::new().fg(Color::Yellow),
        _ => Style::new(),
    };
    let mut spans = Vec::new();
    match &record.scope {
        None => {}
        Some(scope) => {
            let time = record.time.clone().unwrap_or_else(|| " ".repeat(8));
            spans.push(Span::styled(format!(" {time}  "), dim));
            if tab.target.is_none() {
                let tag_style = match state.color_of(scope) {
                    Some(color) => Style::new().fg(color),
                    None => tone_style(record.tone),
                };
                let tag_style = if record.time.is_none() {
                    tag_style.add_modifier(Modifier::DIM)
                } else {
                    tag_style
                };
                spans.push(Span::styled(
                    format!("{scope:<width$} ", width = state.tag_width),
                    tag_style,
                ));
            }
        }
    }
    spans.extend(ansi_spans(&record.text, base));
    spans
}

fn tone_style(tone: Tone) -> Style {
    match tone {
        Tone::Cyan => Style::new().fg(Color::Cyan),
        Tone::Green => Style::new().fg(Color::Green),
        Tone::Yellow => Style::new().fg(Color::Yellow),
        Tone::Red => Style::new().fg(Color::Red),
        Tone::Magenta => Style::new().fg(Color::Magenta),
        Tone::Dim => Style::new().add_modifier(Modifier::DIM),
        Tone::Bold => Style::new().add_modifier(Modifier::BOLD),
        Tone::BoldCyan => Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        Tone::BoldGreen => Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
    }
}

/// Splits styled text into rows no wider than `width` columns.
fn wrap(spans: Vec<Span<'static>>, width: usize) -> Vec<Line<'static>> {
    let mut rows = Vec::new();
    let mut row: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for span in spans {
        let mut chunk = String::new();
        for ch in span.content.chars() {
            let w = ch.width().unwrap_or(0);
            if used + w > width && used > 0 {
                if !chunk.is_empty() {
                    row.push(Span::styled(std::mem::take(&mut chunk), span.style));
                }
                rows.push(Line::from(std::mem::take(&mut row)));
                used = 0;
            }
            chunk.push(ch);
            used += w;
        }
        if !chunk.is_empty() {
            row.push(Span::styled(chunk, span.style));
        }
    }
    rows.push(Line::from(row));
    rows
}

/// Turns text with ANSI SGR color codes into styled spans; other escape sequences are dropped.
fn ansi_spans(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut style = base;
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => {
                match chars.peek() {
                    Some('[') => {
                        chars.next();
                        let mut params = String::new();
                        let mut last = None;
                        for c in chars.by_ref() {
                            if ('\x40'..='\x7e').contains(&c) {
                                last = Some(c);
                                break;
                            }
                            params.push(c);
                        }
                        if last == Some('m') {
                            if !current.is_empty() {
                                spans.push(Span::styled(std::mem::take(&mut current), style));
                            }
                            style = apply_sgr(style, base, &params);
                        }
                    }
                    Some(']') => {
                        // OSC: runs to BEL or ESC \.
                        chars.next();
                        while let Some(c) = chars.next() {
                            if c == '\x07' {
                                break;
                            }
                            if c == '\x1b' {
                                chars.next();
                                break;
                            }
                        }
                    }
                    _ => {
                        chars.next();
                    }
                }
            }
            '\t' => current.push_str("    "),
            c if c.is_control() => {}
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        spans.push(Span::styled(current, style));
    }
    spans
}

fn apply_sgr(mut style: Style, base: Style, params: &str) -> Style {
    let codes: Vec<u16> = if params.is_empty() {
        vec![0]
    } else {
        params
            .split([';', ':'])
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    };
    let mut iter = codes.into_iter();
    while let Some(code) = iter.next() {
        style = match code {
            0 => base,
            1 => style.add_modifier(Modifier::BOLD),
            2 => style.add_modifier(Modifier::DIM),
            3 => style.add_modifier(Modifier::ITALIC),
            4 => style.add_modifier(Modifier::UNDERLINED),
            7 => style.add_modifier(Modifier::REVERSED),
            9 => style.add_modifier(Modifier::CROSSED_OUT),
            22 => style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => style.remove_modifier(Modifier::ITALIC),
            24 => style.remove_modifier(Modifier::UNDERLINED),
            27 => style.remove_modifier(Modifier::REVERSED),
            29 => style.remove_modifier(Modifier::CROSSED_OUT),
            30..=37 => style.fg(Color::Indexed((code - 30) as u8)),
            39 => style.fg(base.fg.unwrap_or(Color::Reset)),
            40..=47 => style.bg(Color::Indexed((code - 40) as u8)),
            49 => style.bg(Color::Reset),
            90..=97 => style.fg(Color::Indexed((code - 90 + 8) as u8)),
            100..=107 => style.bg(Color::Indexed((code - 100 + 8) as u8)),
            38 | 48 => match extended_color(&mut iter) {
                Some(color) if code == 38 => style.fg(color),
                Some(color) => style.bg(color),
                None => style,
            },
            _ => style,
        };
    }
    style
}

fn extended_color(iter: &mut impl Iterator<Item = u16>) -> Option<Color> {
    match iter.next()? {
        5 => Some(Color::Indexed(iter.next()? as u8)),
        2 => {
            let r = iter.next()? as u8;
            let g = iter.next()? as u8;
            let b = iter.next()? as u8;
            Some(Color::Rgb(r, g, b))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn ansi_colors_become_styles_and_other_escapes_vanish() {
        let spans = ansi_spans("\x1b[31mred\x1b[0m plain\x1b[2K", Style::new());
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].content, "red");
        assert_eq!(spans[0].style.fg, Some(Color::Indexed(1)));
        assert_eq!(spans[1].content, " plain");
        assert_eq!(spans[1].style.fg, None);
    }

    #[test]
    fn wide_characters_wrap_by_display_width() {
        let rows = wrap(vec![Span::raw("ab中文cd")], 4);
        let texts: Vec<String> = rows.iter().map(text_of).collect();
        assert_eq!(texts, ["ab中", "文cd"]);
    }

    #[test]
    fn target_lines_land_in_their_tab_and_in_all() {
        let mut state = State::new(&["api".to_string(), "web".to_string()]);
        state.handle(LogEvent::Line {
            scope: Some("api".into()),
            tone: Tone::Dim,
            time: Some("10:00:00".into()),
            text: "hello".into(),
        });
        state.handle(LogEvent::Line {
            scope: Some("watch".into()),
            tone: Tone::Yellow,
            time: Some("10:00:01".into()),
            text: "src/main.rs".into(),
        });
        assert_eq!(state.tabs[0].lines.len(), 2);
        assert_eq!(state.tabs[1].lines.len(), 1);
        assert!(state.tabs[1].unread);
        assert!(state.tabs[2].lines.is_empty());

        state.select(1);
        assert!(!state.tabs[1].unread);
    }

    #[test]
    fn scrolled_back_view_stays_put_as_lines_arrive() {
        let mut state = State::new(&["api".to_string()]);
        let line = |n: usize| LogEvent::Line {
            scope: Some("api".into()),
            tone: Tone::Dim,
            time: None,
            text: format!("line {n}"),
        };
        for n in 0..10 {
            state.handle(line(n));
        }
        state.select(1);
        state.tabs[1].scroll_by(3);
        state.handle(line(10));
        let rows = log_rows(&state, Rect::new(0, 0, 80, 2));
        let texts: Vec<String> = rows.iter().map(text_of).collect();
        assert!(texts[1].ends_with("line 6"), "{texts:?}");
    }
    #[test]
    fn sidebar_scrolls_to_keep_the_active_tab_visible() {
        let targets: Vec<String> = (0..20).map(|n| format!("service-{n}")).collect();
        let mut state = State::new(&targets);
        // Title and blank row leave 5 rows for tabs.
        let area = Rect::new(0, 0, 20, 7);
        let texts = |state: &State| -> Vec<String> {
            sidebar_rows(state, area).iter().map(text_of).collect()
        };
        let rows = texts(&state);
        assert_eq!(rows.len(), 7);
        assert!(rows[2].contains("all"), "{rows:?}");
        assert!(rows[6].starts_with(" ↓"), "{rows:?}");

        state.select(15);
        let rows = texts(&state);
        assert!(rows[6].contains("service-14"), "{rows:?}");
        assert!(rows[2].starts_with(" ↑"), "{rows:?}");
        assert!(rows.iter().all(|row| row.chars().count() <= 20), "{rows:?}");
    }

    #[test]
    fn mouse_clicks_select_tabs_and_wheel_scrolls_logs() {
        let targets: Vec<String> = (0..20).map(|n| format!("service-{n}")).collect();
        let mut state = State::new(&targets);
        state.sidebar = Rect::new(0, 0, 16, 7);
        state.body = Rect::new(17, 0, 60, 7);
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        let click = MouseEventKind::Down(MouseButton::Left);

        // Rows 0 and 1 are the title; row 4 is the third tab.
        assert!(!on_mouse(mouse(click, 3, 1), &mut state));
        assert!(on_mouse(mouse(click, 3, 4), &mut state));
        assert_eq!(state.active, 2);

        // With the list scrolled, clicks map to the tabs actually drawn there.
        state.select(15);
        assert!(on_mouse(mouse(click, 3, 2), &mut state));
        assert_eq!(state.active, 11);

        assert!(on_mouse(
            mouse(MouseEventKind::ScrollDown, 3, 3),
            &mut state
        ));
        assert_eq!(state.active, 12);

        for n in 0..10 {
            state.handle(LogEvent::Line {
                scope: Some("service-10".into()),
                tone: Tone::Dim,
                time: None,
                text: format!("line {n}"),
            });
        }
        assert!(on_mouse(mouse(MouseEventKind::ScrollUp, 30, 3), &mut state));
        assert_eq!(state.tabs[12].scroll, 0, "empty tab has nothing to scroll");
        state.select(11);
        assert!(on_mouse(mouse(MouseEventKind::ScrollUp, 30, 3), &mut state));
        assert_eq!(state.tabs[11].scroll, 3);
    }

    #[test]
    fn r_reloads_the_active_target_or_everything_from_all() {
        let mut state = State::new(&["api".to_string(), "runtime".to_string()]);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let press = |state: &mut State, ch| {
            on_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                state,
                &tx,
            );
        };

        press(&mut state, 'r');
        assert!(matches!(
            rx.try_recv(),
            Ok(ControlCommand::TriggerAll { .. })
        ));

        state.select(1);
        press(&mut state, 'r');
        match rx.try_recv() {
            Ok(ControlCommand::TriggerTargets { targets, .. }) => assert_eq!(targets, ["api"]),
            _ => panic!("expected a reload of api"),
        }

        // Other letters do nothing.
        press(&mut state, 'a');
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn long_names_are_cut_with_an_ellipsis() {
        assert_eq!(truncate("frontend-gateway", 8), "fronten…");
        assert_eq!(truncate("api", 8), "api");
    }
}
