use chrono::Local;
use std::io::IsTerminal;

#[derive(Debug, Clone, Copy)]
pub enum Tone {
    Cyan,
    Green,
    Yellow,
    Red,
    Magenta,
    Dim,
    BoldCyan,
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
            Self::BoldCyan => "\x1b[1m\x1b[36m",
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

pub fn log_line(scope: &str, tone: Tone, message: impl AsRef<str>) {
    let ts = Local::now().format("%H:%M:%S").to_string();
    let ts = paint(Tone::Dim, &ts);
    let tag = paint(tone, &format!("[{scope}]"));
    println!("{ts} {tag} {}", message.as_ref());
}
