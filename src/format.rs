use std::{
    borrow::Cow,
    env,
    ffi::OsStr,
    fs::File,
    io::{self, IsTerminal as _, Write},
    process::Command,
    sync::atomic::{AtomicU8, Ordering},
};

const DEFAULT_WIDTH: usize = 92;
const MIN_WIDTH: usize = 40;
const ANSI_RESET: &str = "\x1b[0m";

static COLOR: AtomicU8 = AtomicU8::new(0);

pub fn set_color_str(value: &str) {
    let code = match value {
        "always" => 1,
        "never" => 2,
        _ => 0,
    };
    COLOR.store(code, Ordering::Relaxed);
}

fn use_color(is_tty: bool) -> bool {
    match COLOR.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            is_tty
                && env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
                && env::var_os("TERM").as_deref() != Some(OsStr::new("dumb"))
        }
    }
}

fn terminal_width(is_tty: bool) -> usize {
    if let Some(cols) = env::var_os("COLUMNS")
        .and_then(|v| v.to_str().and_then(|s| s.trim().parse::<usize>().ok()))
        .filter(|&cols| cols > 0)
    {
        return cols.max(MIN_WIDTH);
    }
    if is_tty
        && let Some(cols) = File::open("/dev/tty")
            .ok()
            .and_then(|tty| Command::new("stty").arg("size").stdin(tty).output().ok())
            .filter(|out| out.status.success())
            .and_then(|out| {
                std::str::from_utf8(&out.stdout)
                    .ok()?
                    .split_whitespace()
                    .nth(1)?
                    .parse::<usize>()
                    .ok()
            })
            .filter(|&cols| cols > 0)
    {
        return cols.max(MIN_WIDTH);
    }
    DEFAULT_WIDTH
}

#[derive(Clone, Copy, Debug)]
pub struct RenderConfig {
    pub width: usize,
    pub color: bool,
}

impl RenderConfig {
    fn for_tty(is_tty: bool) -> Self {
        Self {
            width: terminal_width(is_tty),
            color: use_color(is_tty),
        }
    }
    pub fn stdout() -> Self {
        Self::for_tty(io::stdout().is_terminal())
    }
    pub fn stderr() -> Self {
        Self::for_tty(io::stderr().is_terminal())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Warning,
    Info,
    Success,
    Hint,
    Dim,
    Error,
}

impl Style {
    const fn ansi_code(self) -> &'static str {
        match self {
            Self::Warning => "\x1b[1;33m",
            Self::Info => "\x1b[1;36m",
            Self::Success => "\x1b[1;32m",
            Self::Hint => "\x1b[36m",
            Self::Dim => "\x1b[2m",
            Self::Error => "\x1b[1;31m",
        }
    }
}

pub fn display_path(path: &str) -> Cow<'_, str> {
    let needs_quoting = path.is_empty()
        || path.chars().any(|ch| {
            ch.is_control()
                || ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '\''
                        | '\\'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2066}'..='\u{2069}'
                )
        });
    if needs_quoting {
        Cow::Owned(format!("{path:?}"))
    } else {
        Cow::Borrowed(path)
    }
}

pub fn format_path_list(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| display_path(p).into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

fn write_styled(out: &mut impl Write, color: bool, style: Style, text: &str) -> io::Result<()> {
    if color && !text.is_empty() {
        write!(out, "{}{text}{ANSI_RESET}", style.ansi_code())
    } else {
        out.write_all(text.as_bytes())
    }
}

pub fn eprintln_error(message: &str) {
    eprintln_labeled("", "overgit:", Style::Error, message);
}

pub fn eprintln_labeled(leading_indent: &str, label: &str, label_style: Style, body: &str) {
    let mut err = io::stderr().lock();
    drop(write_labeled(
        &mut err,
        RenderConfig::stderr(),
        leading_indent,
        label,
        label_style,
        body,
    ));
}

pub fn println_labeled(leading_indent: &str, label: &str, label_style: Style, body: &str) {
    let mut out = io::stdout().lock();
    drop(write_labeled(
        &mut out,
        RenderConfig::stdout(),
        leading_indent,
        label,
        label_style,
        body,
    ));
}

fn write_wrapped<'a>(
    out: &mut impl Write,
    cfg: RenderConfig,
    leading_indent: &str,
    label: &str,
    label_style: Style,
    tokens: impl IntoIterator<Item = (&'a str, usize)>,
) -> io::Result<()> {
    out.write_all(leading_indent.as_bytes())?;
    write_styled(out, cfg.color, label_style, label)?;
    let cont_width = leading_indent.chars().count() + label.chars().count() + 1;
    let continuation = " ".repeat(cont_width);
    let width = cfg.width.max(MIN_WIDTH);
    let mut col = cont_width;
    let mut started = false;
    for (token, gap) in tokens {
        let token_width = token.chars().count();
        if !started {
            out.write_all(b" ")?;
            out.write_all(token.as_bytes())?;
            col += token_width;
            started = true;
        } else if col + gap + token_width > width {
            writeln!(out)?;
            out.write_all(continuation.as_bytes())?;
            out.write_all(token.as_bytes())?;
            col = cont_width + token_width;
        } else {
            for _ in 0..gap {
                out.write_all(b" ")?;
            }
            out.write_all(token.as_bytes())?;
            col += gap + token_width;
        }
    }
    writeln!(out)
}

pub fn write_labeled(
    out: &mut impl Write,
    cfg: RenderConfig,
    leading_indent: &str,
    label: &str,
    label_style: Style,
    body: &str,
) -> io::Result<()> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        out.write_all(leading_indent.as_bytes())?;
        write_styled(out, cfg.color, label_style, label)?;
        return writeln!(out);
    }
    let words = split_preserving_quotes(trimmed);
    write_wrapped(
        out,
        cfg,
        leading_indent,
        label,
        label_style,
        words
            .iter()
            .map(|&(start, end, gap)| (&trimmed[start..end], gap)),
    )
}

pub fn write_path_list(
    out: &mut impl Write,
    cfg: RenderConfig,
    leading_indent: &str,
    label: &str,
    paths: &[&str],
    remaining_more: usize,
) -> io::Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut items: Vec<String> = paths
        .iter()
        .enumerate()
        .map(|(i, p)| {
            if i + 1 == paths.len() {
                format!("{p:?}")
            } else {
                format!("{p:?},")
            }
        })
        .collect();
    if remaining_more > 0 {
        items.push(format!("(+{remaining_more} more)"));
    }
    write_wrapped(
        out,
        cfg,
        leading_indent,
        label,
        Style::Dim,
        items.iter().map(|item| (item.as_str(), 1)),
    )
}

fn split_preserving_quotes(text: &str) -> Vec<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let ws = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let gap = if out.is_empty() {
            0
        } else if i - ws >= 2 {
            2
        } else {
            1
        };
        let start = i;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' && q == b'"' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                i += 1;
            } else if b.is_ascii_whitespace() {
                break;
            } else {
                let after_word =
                    i > start && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
                if (b == b'"' || b == b'\'') && !after_word && bytes[i + 1..].contains(&b) {
                    quote = Some(b);
                }
                i += 1;
            }
        }
        out.push((start, i, gap));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_and_color_preserve_indent_and_quoted_paths() {
        let mut buf = Vec::new();
        let cfg = RenderConfig {
            width: 48,
            color: true,
        };
        write_labeled(
            &mut buf,
            cfg,
            "  ",
            "hint:",
            Style::Hint,
            "run overgit doctor --fix on \"path with spaces.txt\" to repair",
        )
        .unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.starts_with("  \x1b[36mhint:\x1b[0m "));
        assert!(text.contains("\"path with spaces.txt\""));
        for line in text.lines().skip(1) {
            assert!(line.starts_with("        "), "line={line:?}");
        }
    }

    #[test]
    fn display_path_quotes_special_chars() {
        assert_eq!(display_path("plain/file.txt"), "plain/file.txt");
        assert_eq!(display_path("has space.txt"), "\"has space.txt\"");
        assert_eq!(display_path("bidi\u{202e}txt"), "\"bidi\\u{202e}txt\"");
    }
}
