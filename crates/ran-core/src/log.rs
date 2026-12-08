use chrono::Local;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

static RAW_MODE: AtomicBool = AtomicBool::new(false);
static STDOUT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn lock_stdout() -> std::sync::MutexGuard<'static, ()> {
    STDOUT_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn set_raw_mode(enabled: bool) {
    RAW_MODE.store(enabled, Ordering::Relaxed);
}

#[derive(Debug, Clone, Copy)]
pub enum Tone {
    Cyan,
    Green,
    Yellow,
    Red,
    Magenta,
    Dim,
    Bold,
    BoldCyan,
    BoldGreen,
}

impl Tone {
    fn code(self) -> &'static str {
        match self {
            Self::Cyan => "\x1b[36m",
            Self::Green => "\x1b[32m",
            Self::Yellow => "\x1b[33m",
            Self::Red => "\x1b[31m",
            Self::Magenta => "\x1b[35m",
            Self::Dim => "\x1b[2m",
            Self::Bold => "\x1b[1m",
            Self::BoldCyan => "\x1b[1;36m",
            Self::BoldGreen => "\x1b[1;32m",
        }
    }
}

pub fn use_color() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

pub fn paint(tone: Tone, text: &str) -> String {
    if use_color() {
        format!("{}{}\x1b[0m", tone.code(), text)
    } else {
        text.to_string()
    }
}

fn line_ending() -> &'static str {
    if RAW_MODE.load(Ordering::Relaxed) {
        "\r\n"
    } else {
        "\n"
    }
}

/// Prints a single line safely in both normal and raw terminal modes (never staircases).
pub fn print_raw_line(line: &str) {
    let _guard = lock_stdout();
    let mut out = std::io::stdout().lock();
    if RAW_MODE.load(Ordering::Relaxed) {
        let _ = write!(out, "\r{line}\r\n");
    } else {
        let _ = writeln!(out, "{line}");
    }
    let _ = out.flush();
}

pub fn print_blank() {
    let _guard = lock_stdout();
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "{}", line_ending());
    let _ = out.flush();
}

pub fn clear_screen() {
    let _guard = lock_stdout();
    let mut out = std::io::stdout().lock();
    let _ = write!(out, "\x1b[2J\x1b[H");
    let _ = out.flush();
}

pub fn log_line(scope: &str, tone: Tone, message: impl AsRef<str>) {
    let ts = Local::now().format("%H:%M:%S").to_string();
    let ts = paint(Tone::Dim, &ts);
    let padded = format!("{scope:<9}");
    let tag = paint(tone, &padded);
    print_raw_line(&format!("  {ts}  {tag} {}", message.as_ref()));
}

pub fn log_status(icon: &str, icon_tone: Tone, target: &str, detail: &str, elapsed: Option<f64>) {
    let icon_str = paint(icon_tone, icon);
    let target_str = paint(Tone::Bold, &format!("{target:<10}"));
    let line = match elapsed {
        Some(secs) => {
            let timing = paint(Tone::Dim, &format!("{secs:.1}s"));
            format!("  {icon_str}  {target_str} {detail}  {timing}")
        }
        None => format!("  {icon_str}  {target_str} {detail}"),
    };
    print_raw_line(&line);
}

/// Prints multi-line build/compiler output cleanly indented with CRLF safety.
pub fn log_output_block(target: &str, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let header = paint(Tone::Red, &format!("  ── {target} output ──"));
    print_raw_line(&header);
    for line in trimmed.lines() {
        print_raw_line(&format!("  │ {line}"));
    }
    let footer = paint(Tone::Red, "  ────────────────────");
    print_raw_line(&footer);
}
