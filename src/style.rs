//! Terminal presentation shared by report, gc, and doctor.

use std::env;
use std::io::{self, IsTerminal, Write};
use std::time::Instant;

pub const RESET: &str = "\x1b[0m";
pub const MIN_WIDTH: usize = 60;
pub const DEFAULT_WIDTH: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

fn ansi_code(name: &str) -> Option<&'static str> {
    match name {
        "bold" => Some("1"),
        "dim" => Some("2"),
        "red" => Some("31"),
        "green" => Some("32"),
        "yellow" => Some("33"),
        "blue" => Some("34"),
        "magenta" => Some("35"),
        "cyan" => Some("36"),
        _ => None,
    }
}

pub fn supports_color() -> bool {
    if env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if env::var_os("FORCE_COLOR").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    if env::var("TERM").ok().as_deref() == Some("dumb") {
        return false;
    }
    if !io::stdout().is_terminal() {
        return false;
    }
    enable_windows_vt()
}

#[cfg(not(windows))]
fn enable_windows_vt() -> bool {
    true
}

#[cfg(windows)]
fn enable_windows_vt() -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, SetConsoleMode, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    };
    let handle = io::stdout().as_raw_handle();
    let mut mode: u32 = 0;
    // SAFETY: handle is the process stdout handle.
    unsafe {
        if GetConsoleMode(handle, &mut mode) == 0 {
            return false;
        }
        if (mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0 {
            return true;
        }
        SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

#[derive(Debug, Clone, Default)]
pub struct Style {
    pub enabled: bool,
    width: Option<usize>,
}

impl Style {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    pub fn with_width(mut self, width: usize) -> Self {
        self.width = Some(width);
        self
    }

    pub fn detect() -> Self {
        Self::new(supports_color())
    }

    pub fn width(&self) -> usize {
        if let Some(w) = self.width {
            return w;
        }
        env::var("COLUMNS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_WIDTH)
            .max(MIN_WIDTH)
    }

    pub fn paint(&self, text: &str, names: &[&str]) -> String {
        if !self.enabled || names.is_empty() {
            return text.to_string();
        }
        let codes: Vec<&str> = names.iter().filter_map(|n| ansi_code(n)).collect();
        if codes.is_empty() {
            text.to_string()
        } else {
            format!("\x1b[{}m{text}{RESET}", codes.join(";"))
        }
    }

    pub fn heading(&self, text: &str) -> String {
        self.paint(text, &["bold"])
    }

    pub fn dim(&self, text: &str) -> String {
        self.paint(text, &["dim"])
    }

    pub fn note(&self, text: &str) -> String {
        let wrapped = self.wrap(&format!("note: {text}"), "  ");
        self.dim(&wrapped)
    }

    pub fn warn(&self, text: &str) -> String {
        let wrapped = self.wrap(text, "  ");
        self.paint(&wrapped, &["yellow"])
    }

    pub fn wrap(&self, text: &str, indent: &str) -> String {
        wrap_words(text, self.width(), indent)
    }
}

/// Word-wrap matching Python's `textwrap.wrap(..., break_long_words=False, break_on_hyphens=False)`.
pub fn wrap_words(text: &str, width: usize, subsequent_indent: &str) -> String {
    let mut chunks: Vec<(&str, &str)> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < bytes.len() {
        let w_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let w_end = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        chunks.push((&text[w_start..w_end], &text[w_end..i]));
    }
    if chunks.is_empty() {
        return text.to_string();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = chunks[0].0.to_string();
    let mut pending_ws = chunks[0].1;
    for &(word, trailing_ws) in &chunks[1..] {
        if current.chars().count() + pending_ws.len() + word.chars().count() <= width {
            current.push_str(pending_ws);
            current.push_str(word);
        } else {
            lines.push(current);
            current = format!("{subsequent_indent}{word}");
        }
        pending_ws = trailing_ws;
    }
    lines.push(current);
    lines.join("\n")
}

pub fn table(
    rows: &[Vec<String>],
    aligns: &[Align],
    styles: Option<&[Option<&[&str]>]>,
    style: &Style,
) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let mut out = Vec::with_capacity(rows.len());
    for (pos, row) in rows.iter().enumerate() {
        let row_style = styles.and_then(|s| s.get(pos)).copied().flatten();
        let last = row.iter().rposition(|c| !c.is_empty());
        let Some(last_idx) = last else {
            out.push(String::new());
            continue;
        };
        let mut cells = Vec::with_capacity(last_idx + 1);
        for (i, width) in widths.iter().enumerate().take(last_idx + 1) {
            let text = row.get(i).map(String::as_str).unwrap_or("");
            let align = aligns.get(i).copied().unwrap_or(Align::Left);
            let pad = width.saturating_sub(text.chars().count());
            let mut padded = match align {
                Align::Right => format!("{}{text}", " ".repeat(pad)),
                Align::Left => format!("{text}{}", " ".repeat(pad)),
            };
            if let Some(names) = row_style {
                padded = style.paint(&padded, names);
            }
            cells.push(padded);
        }
        out.push(cells.join("  ").trim_end().to_string());
    }
    out.join("\n")
}

pub fn share(part: u64, whole: u64) -> String {
    if whole == 0 || part == 0 {
        return "-".to_string();
    }
    let fraction = (part as f64) / (whole as f64);
    if fraction < 0.01 {
        "<1%".to_string()
    } else {
        format!("{:.0}%", fraction * 100.0)
    }
}

pub fn labelled(
    label: &str,
    detail: &str,
    label_width: usize,
    style: &Style,
    indent: usize,
) -> String {
    let pad_len = indent + label_width + 2;
    let pad = " ".repeat(pad_len);
    let body_width = style.width().saturating_sub(pad_len).max(20);
    let wrapped = wrap_words(detail, body_width, "");
    let mut lines = wrapped.lines();
    let first_body = lines.next().unwrap_or(detail);
    let label_pad = " ".repeat(label_width.saturating_sub(label.chars().count()));
    let mut out = vec![format!("{label}{label_pad}  {first_body}")];
    for line in lines {
        out.push(format!("{pad}{line}"));
    }
    out.join("\n")
}

pub struct Progress {
    enabled: bool,
    delay_secs: f64,
    start: Option<Instant>,
    shown: bool,
    count: u64,
}

impl Progress {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled: enabled && io::stderr().is_terminal(),
            delay_secs: 1.5,
            start: None,
            shown: false,
            count: 0,
        }
    }

    pub fn tick(&mut self) {
        if !self.enabled {
            return;
        }
        self.count += 1;
        if self.count == 1 || self.count.is_multiple_of(2000) {
            self.update(self.count);
        }
    }

    fn update(&mut self, count: u64) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        let Some(start) = self.start else {
            self.start = Some(now);
            return;
        };
        if now.duration_since(start).as_secs_f64() < self.delay_secs {
            return;
        }
        self.shown = true;
        let _ = write!(
            io::stderr(),
            "\r  scanning cache... {} entries",
            fmt_commas(count)
        );
        let _ = io::stderr().flush();
    }

    pub fn finish(&mut self) {
        if self.shown {
            let _ = write!(io::stderr(), "\r{}\r", " ".repeat(46));
            let _ = io::stderr().flush();
            self.shown = false;
        }
        self.start = None;
        self.count = 0;
    }
}

fn fmt_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}
