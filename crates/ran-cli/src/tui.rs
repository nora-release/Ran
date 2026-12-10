//! Full-screen log viewer: one tab with everything, plus one tab per target.

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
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
        hotkeys: Vec<(char, String)>,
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
        if let Err(err) = execute!(stdout, EnterAlternateScreen) {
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
        let thread = std::thread::spawn(move || ui_loop(terminal, &ui_shared, &hotkeys, &tx));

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
    hotkeys: &[(char, String)],
    tx: &mpsc::UnboundedSender<ControlCommand>,
) {
    while !shared.stop.load(Ordering::Acquire) {
        if shared.dirty.swap(false, Ordering::AcqRel) {
            let mut state = shared.lock();
            let _ = terminal.draw(|frame| draw(frame, &mut state, hotkeys));
        }
        match event::poll(Duration::from_millis(50)) {
            Ok(true) => match event::read() {
                Ok(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                    on_key(key, &mut shared.lock(), hotkeys, tx);
                    shared.dirty.store(true, Ordering::Release);
                }
                Ok(Event::Resize(..)) => shared.dirty.store(true, Ordering::Release),
                _ => {}
            },
            Ok(false) => {}
            Err(_) => break,
        }
    }
}

fn on_key(
    key: KeyEvent,
    state: &mut State,
    hotkeys: &[(char, String)],
    tx: &mpsc::UnboundedSender<ControlCommand>,
) {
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
        KeyCode::Char(ch) => {
            if let Some((_, target)) = hotkeys.iter().find(|(k, _)| *k == ch) {
                let _ = tx.send(ControlCommand::TriggerTargets {
                    targets: vec![target.clone()],
                    reason: format!("manual rebuild ({target})"),
                });
                return;
            }
            match ch {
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
            }
        }
        _ => {}
    }
}

fn shut_down(state: &mut State, tx: &mpsc::UnboundedSender<ControlCommand>) {
    state.shutting_down = true;
    let _ = tx.send(ControlCommand::Shutdown);
}

fn draw(frame: &mut ratatui::Frame<'_>, state: &mut State, hotkeys: &[(char, String)]) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    frame.render_widget(Paragraph::new(tab_bar(state)), header);
    state.page = usize::from(body.height);
    frame.render_widget(Paragraph::new(log_rows(state, body)), body);
    frame.render_widget(Paragraph::new(key_bar(state, hotkeys)), footer);
}

fn tab_bar(state: &State) -> Line<'static> {
    let mut spans = vec![
        Span::styled(
            " RAN ",
            Style::new().fg(Color::Green).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    for (index, tab) in state.tabs.iter().enumerate() {
        let name = tab.target.as_deref().unwrap_or("all");
        let label = format!(" {index} {name} ");
        let style = if index == state.active {
            Style::new()
                .fg(Color::Black)
                .bg(if tab.target.is_some() {
                    tab.color
                } else {
                    Color::Gray
                })
                .add_modifier(Modifier::BOLD)
        } else if tab.target.is_some() {
            Style::new().fg(tab.color)
        } else {
            Style::new()
        };
        spans.push(Span::styled(label, style));
        if tab.error {
            spans.push(Span::styled("●", Style::new().fg(Color::Red)));
        } else if tab.unread {
            spans.push(Span::styled("•", Style::new().add_modifier(Modifier::DIM)));
        } else {
            spans.push(Span::raw(" "));
        }
    }
    Line::from(spans)
}

fn key_bar(state: &State, hotkeys: &[(char, String)]) -> Line<'static> {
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
        ("←/→".into(), "tabs".into()),
        ("↑/↓".into(), "scroll".into()),
    ];
    keys.extend(hotkeys.iter().map(|(k, id)| (k.to_string(), id.clone())));
    for (k, what) in [
        ("f", "full"),
        ("o", "reopen"),
        ("c", "clear"),
        ("q", "quit"),
    ] {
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
}
