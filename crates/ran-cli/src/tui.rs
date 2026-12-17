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
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::collections::VecDeque;
use std::io::{Stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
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
    /// Lines dropped from the front so far: line `i` of `lines` is line `dropped + i` of
    /// the tab, which is how a selection keeps to its text as the view moves.
    dropped: u64,
    /// Holds the view still while text is being selected in it.
    pinned: bool,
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
            dropped: 0,
            pinned: false,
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
        if self.scroll > 0 || self.pinned {
            // Keep a scrolled-back (or pinned) view still while new lines arrive.
            self.scroll += 1;
        }
        if self.lines.len() > MAX_LINES {
            self.lines.pop_front();
            self.dropped += 1;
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
    /// Plain text of the log rows at the last draw, for copying a selection.
    shown: Vec<ShownRow>,
    selection: Option<Selection>,
    /// Text waiting to be put on the clipboard by the UI thread.
    clipboard: Option<String>,
    notice: Option<(String, Instant)>,
    shutting_down: bool,
}

/// Which piece of which log line a screen row shows: `line` counts from the tab's first
/// line ever (see [`Tab::dropped`]), `piece` is the row within a wrapped line.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct RowId {
    line: u64,
    piece: u16,
}

struct ShownRow {
    id: RowId,
    text: String,
}

/// A spot in the text of a tab: it stays on the same text as new lines scroll the view.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Point {
    row: RowId,
    column: u16,
}

/// Text selected with the mouse in the log area.
#[derive(Clone, Copy)]
struct Selection {
    anchor: Point,
    cursor: Point,
    /// The view followed new output when the selection started, and does again on release.
    following: bool,
    /// The button is still down, and the view holds still meanwhile. Once released, the
    /// view moves on with new output and the selection moves with its text, until a click,
    /// a key, the wheel or another tab clears it.
    dragging: bool,
}

impl Selection {
    /// Start and end in reading order.
    fn bounds(&self) -> (Point, Point) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// Columns of row `id` that are selected, both ends included.
    fn columns(&self, id: RowId) -> Option<(u16, u16)> {
        let (start, end) = self.bounds();
        if id < start.row || id > end.row {
            return None;
        }
        let from = if id == start.row { start.column } else { 0 };
        let to = if id == end.row { end.column } else { u16::MAX };
        Some((from, to))
    }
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
            shown: Vec::new(),
            selection: None,
            clipboard: None,
            notice: None,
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
                self.end_selection();
                for tab in &mut self.tabs {
                    tab.dropped += tab.lines.len() as u64;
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
            self.end_selection();
            self.active = index;
            let tab = &mut self.tabs[index];
            tab.unread = false;
            tab.error = false;
        }
    }

    /// The text under screen cell (`row`, `column`) of the log area; below the last line,
    /// the end of that line.
    fn point_at(&self, row: u16, column: u16) -> Option<Point> {
        let last = self.shown.len().checked_sub(1)?;
        let index = usize::from(row);
        let shown = &self.shown[index.min(last)];
        let column = if index > last { u16::MAX } else { column };
        Some(Point {
            row: shown.id,
            column,
        })
    }

    fn start_selection(&mut self, point: Point) {
        self.end_selection();
        let tab = &mut self.tabs[self.active];
        self.selection = Some(Selection {
            anchor: point,
            cursor: point,
            following: tab.scroll == 0,
            dragging: true,
        });
        tab.pinned = true;
    }

    /// Lets the view move again once the button is up, following new output if it did
    /// before the selection started.
    fn finish_drag(&mut self) {
        let tab = &mut self.tabs[self.active];
        if let Some(selection) = self.selection.as_mut().filter(|s| s.dragging) {
            selection.dragging = false;
            tab.pinned = false;
            if selection.following {
                tab.scroll = 0;
            }
        }
    }

    fn end_selection(&mut self) {
        self.finish_drag();
        self.selection = None;
    }

    /// The selected text as drawn, wrapped lines joined back together.
    fn selected_text(&self) -> String {
        let Some(selection) = self.selection else {
            return String::new();
        };
        let mut out = String::new();
        for row in &self.shown {
            let Some((from, to)) = selection.columns(row.id) else {
                continue;
            };
            let mut column = 0u16;
            let mut piece = String::new();
            for ch in row.text.chars() {
                let width = ch.width().unwrap_or(0) as u16;
                if column <= to && column + width.max(1) > from {
                    piece.push(ch);
                }
                column += width;
            }
            // A row that carries on a wrapped line joins the row above it.
            if !out.is_empty() && row.id.piece == 0 {
                out.push('\n');
            }
            out.push_str(&piece);
        }
        out.lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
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
        {
            let mut state = shared.lock();
            if let Some(text) = state.clipboard.take() {
                copy_to_clipboard(terminal.backend_mut(), &text);
            }
            if state
                .notice
                .as_ref()
                .is_some_and(|(_, since)| since.elapsed() >= NOTICE_FOR)
            {
                state.notice = None;
                shared.dirty.store(true, Ordering::Release);
            }
        }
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
    state.end_selection();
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

/// How long a notice such as "copied" stays in the key bar.
const NOTICE_FOR: Duration = Duration::from_secs(2);

/// Wheel over the logs scrolls them, wheel over the sidebar steps through the tabs, a
/// click on a tab selects it, and a drag over the logs selects text and copies it on
/// release. Returns whether anything changed.
fn on_mouse(mouse: MouseEvent, state: &mut State) -> bool {
    let (column, row) = (mouse.column, mouse.row);
    let in_sidebar = contains(state.sidebar, column, row);
    let in_body = contains(state.body, column, row);
    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) if in_body => {
            match state.point_at(row - state.body.y, column - state.body.x) {
                Some(point) => state.start_selection(point),
                None => state.end_selection(),
            }
            return true;
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if !state.selection.is_some_and(|s| s.dragging) {
                return false;
            }
            // Clamp to the log area so a drag past its edge selects up to the edge.
            let body = state.body;
            let row = row.clamp(body.y, body.bottom().saturating_sub(1)) - body.y;
            let column = column.clamp(body.x, body.right().saturating_sub(1)) - body.x;
            let point = state.point_at(row, column);
            if let (Some(selection), Some(point)) = (state.selection.as_mut(), point) {
                selection.cursor = point;
            }
            return true;
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let Some(selection) = state.selection.filter(|s| s.dragging) else {
                return false;
            };
            if selection.anchor == selection.cursor {
                // A plain click: nothing selected, so let go and follow new output again.
                state.end_selection();
            } else {
                let text = state.selected_text();
                if !text.is_empty() {
                    let lines = text.lines().count();
                    let what = if lines == 1 {
                        format!("{} characters", text.chars().count())
                    } else {
                        format!("{lines} lines")
                    };
                    state.notice = Some((format!("copied {what}"), Instant::now()));
                    state.clipboard = Some(text);
                }
                state.finish_drag();
            }
            return true;
        }
        _ => {}
    }
    // A click or the wheel clears a held selection; moving the mouse does not (terminals
    // report plain motion too, which would otherwise drop it as soon as the mouse moved).
    let cleared = state.selection.is_some()
        && matches!(
            mouse.kind,
            MouseEventKind::Down(_)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        );
    if cleared {
        state.end_selection();
    }
    let active = state.active;
    let count = state.tabs.len();
    match mouse.kind {
        MouseEventKind::ScrollUp if in_sidebar => state.select(active.saturating_sub(1)),
        MouseEventKind::ScrollDown if in_sidebar => state.select((active + 1).min(count - 1)),
        MouseEventKind::ScrollUp if in_body => {
            state.tabs[active].scroll_by(WHEEL_LINES);
        }
        MouseEventKind::ScrollDown if in_body => {
            state.tabs[active].scroll_by(-WHEEL_LINES);
        }
        MouseEventKind::Down(MouseButton::Left) if in_sidebar => match tab_at(state, row) {
            Some(index) => state.select(index),
            None => return cleared,
        },
        _ => return cleared,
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
    let (rows, ids) = log_rows(state, body);
    state.shown = rows
        .iter()
        .zip(ids)
        .map(|(line, id)| ShownRow {
            id,
            text: line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect(),
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), body);
    if let Some(selection) = state.selection {
        highlight(frame.buffer_mut(), body, &state.shown, selection);
    }
    frame.render_widget(Paragraph::new(key_bar(state)), footer);
}

/// Shows the selected cells of the log area in reverse video.
fn highlight(buffer: &mut Buffer, body: Rect, shown: &[ShownRow], selection: Selection) {
    let reverse = Style::new().add_modifier(Modifier::REVERSED);
    for (index, row) in shown.iter().enumerate() {
        let Ok(index) = u16::try_from(index) else {
            break;
        };
        let Some((from, to)) = selection.columns(row.id) else {
            continue;
        };
        let width = row
            .text
            .trim_end()
            .chars()
            .map(|ch| ch.width().unwrap_or(0))
            .sum::<usize>();
        // Up to the end of the text, as a terminal's own selection does.
        let Some(last) = u16::try_from(width).unwrap_or(u16::MAX).checked_sub(1) else {
            continue;
        };
        for column in from..=to.min(last).min(body.width.saturating_sub(1)) {
            buffer[(body.x + column, body.y + index)].set_style(reverse);
        }
    }
}

/// Puts `text` on the clipboard: through the system's copy command when ran runs on the
/// machine in front of the user, otherwise (or if that fails) with an OSC 52 sequence,
/// which the terminal itself handles, also over SSH.
fn copy_to_clipboard(out: &mut impl Write, text: &str) {
    let remote =
        std::env::var_os("SSH_TTY").is_some() || std::env::var_os("SSH_CONNECTION").is_some();
    if !remote && copy_with_command(text) {
        return;
    }
    let _ = write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()));
    let _ = out.flush();
}

fn copy_with_command(text: &str) -> bool {
    use std::process::{Command, Stdio};
    let commands: &[&[&str]] = if cfg!(target_os = "macos") {
        &[&["pbcopy"]]
    } else if cfg!(windows) {
        &[&["clip"]]
    } else {
        &[
            &["wl-copy"],
            &["xclip", "-selection", "clipboard"],
            &["xsel", "--clipboard", "--input"],
        ]
    };
    commands.iter().any(|command| {
        let Ok(mut child) = Command::new(command[0])
            .args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        let written = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        child.wait().is_ok_and(|status| status.success()) && written
    })
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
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
    if let Some((notice, _)) = &state.notice {
        spans.push(Span::styled(
            format!("✓ {notice}"),
            Style::new().fg(Color::Green),
        ));
        spans.push(Span::styled("  │  ", dim));
    }
    let scroll = state.tabs[state.active].scroll;
    if scroll > 0 && !state.selection.is_some_and(|s| s.dragging) {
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

/// The rows that fill `area`, newest at the bottom (or the newest above the scroll offset),
/// and which piece of which line each one shows.
fn log_rows(state: &State, area: Rect) -> (Vec<Line<'static>>, Vec<RowId>) {
    let tab = &state.tabs[state.active];
    let height = usize::from(area.height);
    let width = usize::from(area.width).max(1);
    let end = tab.lines.len().saturating_sub(tab.scroll);
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut ids: Vec<RowId> = Vec::new();
    for (index, record) in tab.lines.range(..end).enumerate().rev() {
        let line = tab.dropped + index as u64;
        let spans = record_spans(state, tab, record);
        for (piece, row) in wrap(spans, width).into_iter().enumerate().rev() {
            rows.push(row);
            ids.push(RowId {
                line,
                piece: u16::try_from(piece).unwrap_or(u16::MAX),
            });
        }
        if rows.len() >= height {
            break;
        }
    }
    rows.truncate(height);
    ids.truncate(height);
    rows.reverse();
    ids.reverse();
    (rows, ids)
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
        let (rows, _) = log_rows(&state, Rect::new(0, 0, 80, 2));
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

    /// What `draw` keeps of the log area, without a terminal.
    fn redraw(state: &mut State) {
        let (rows, ids) = log_rows(state, state.body);
        state.shown = rows
            .iter()
            .zip(ids)
            .map(|(line, id)| ShownRow {
                id,
                text: text_of(line),
            })
            .collect();
    }

    #[test]
    fn dragging_over_the_logs_copies_the_text_and_keeps_it_selected() {
        let mut state = State::new(&["api".to_string()]);
        state.select(1);
        let line = |text: &str| LogEvent::Line {
            scope: Some("api".into()),
            tone: Tone::Dim,
            time: Some("12:00:00".into()),
            text: text.into(),
        };
        state.handle(line("first line"));
        state.handle(line("a line long enough to wrap"));
        state.body = Rect::new(17, 0, 30, 4);
        redraw(&mut state);
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        // " 12:00:00  " is 11 columns, so the text starts at column 17 + 11; the second
        // line wraps onto rows 1 and 2.
        assert!(on_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 30, 0),
            &mut state
        ));
        // New output while dragging does not move the view.
        state.handle(line("later"));
        assert_eq!(state.tabs[1].scroll, 1);
        redraw(&mut state);
        // Dragging past the bottom right corner selects to the end.
        assert!(on_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 90, 9),
            &mut state
        ));
        assert_eq!(
            state.selected_text(),
            "rst line\n 12:00:00  a line long enough to wrap"
        );
        assert!(on_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 90, 9),
            &mut state
        ));
        assert_eq!(
            state.clipboard.as_deref(),
            Some("rst line\n 12:00:00  a line long enough to wrap")
        );
        assert!(state.notice.is_some());

        // After release the view follows new output again, and the selection stays on
        // its text as that text moves up.
        assert!(state.selection.is_some_and(|s| !s.dragging));
        assert_eq!(state.tabs[1].scroll, 0);
        state.handle(line("even later"));
        redraw(&mut state);
        let texts: Vec<&str> = state.shown.iter().map(|row| row.text.as_str()).collect();
        assert!(texts[0].ends_with("a line long enough "), "{texts:?}");
        let selection = state.selection.unwrap();
        assert_eq!(selection.columns(state.shown[0].id), Some((0, u16::MAX)));
        assert_eq!(
            selection.columns(state.shown[2].id),
            None,
            "\"later\" is not selected"
        );

        // Moving the mouse with the button up changes nothing.
        assert!(!on_mouse(
            mouse(MouseEventKind::Drag(MouseButton::Left), 30, 0),
            &mut state
        ));
        assert!(!on_mouse(mouse(MouseEventKind::Moved, 40, 2), &mut state));
        assert!(!on_mouse(
            mouse(MouseEventKind::Up(MouseButton::Right), 40, 2),
            &mut state
        ));
        assert!(state.selection.is_some());
        // Esc clears it.
        let (tx, _rx) = mpsc::unbounded_channel();
        on_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &tx,
        );
        assert!(state.selection.is_none());
        assert_eq!(state.tabs[1].scroll, 0);

        // A plain click copies nothing.
        state.clipboard = None;
        on_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 30, 1),
            &mut state,
        );
        on_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 30, 1),
            &mut state,
        );
        assert!(state.clipboard.is_none());
        assert!(state.selection.is_none());
        assert_eq!(state.tabs[1].scroll, 0);
    }

    #[test]
    fn base64_matches_the_standard_alphabet() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64("日志".as_bytes()), "5pel5b+X");
    }

    #[test]
    fn long_names_are_cut_with_an_ellipsis() {
        assert_eq!(truncate("frontend-gateway", 8), "fronten…");
        assert_eq!(truncate("api", 8), "api");
    }
}
