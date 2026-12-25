use std::{
    env,
    ffi::OsStr,
    fs::File,
    io::{self, IsTerminal as _, Write},
    process::Command,
    sync::atomic::{AtomicU8, Ordering},
};

pub const DEFAULT_WIDTH: usize = 92;
pub const MIN_WIDTH: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ColorChoice {
    Auto = 0,
    Always = 1,
    Never = 2,
}

static COLOR: AtomicU8 = AtomicU8::new(ColorChoice::Auto as u8);

pub fn set_color(choice: ColorChoice) {
    COLOR.store(choice as u8, Ordering::Relaxed);
}

pub fn set_color_str(value: &str) {
    let choice = match value {
        "always" => ColorChoice::Always,
        "never" => ColorChoice::Never,
        _ => ColorChoice::Auto,
    };
    set_color(choice);
}

pub fn color_choice() -> ColorChoice {
    match COLOR.load(Ordering::Relaxed) {
        1 => ColorChoice::Always,
        2 => ColorChoice::Never,
        _ => ColorChoice::Auto,
    }
}

pub fn use_color(is_tty: bool) -> bool {
    use_color_with_env(
        color_choice(),
        is_tty,
        env::var_os("NO_COLOR").as_deref(),
        env::var_os("TERM").as_deref(),
    )
}

fn use_color_with_env(
    choice: ColorChoice,
    is_tty: bool,
    no_color: Option<&OsStr>,
    term: Option<&OsStr>,
) -> bool {
    match choice {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => {
            is_tty && no_color.is_none_or(OsStr::is_empty) && term != Some(OsStr::new("dumb"))
        }
    }
}

pub fn stdout_is_tty() -> bool {
    io::stdout().is_terminal()
}

pub fn stderr_is_tty() -> bool {
    io::stderr().is_terminal()
}

pub fn terminal_width(is_tty: bool) -> usize {
    if let Some(cols) = env::var_os("COLUMNS")
        .and_then(|value| value.to_str().and_then(|s| s.trim().parse::<usize>().ok()))
        .filter(|&cols| cols > 0)
    {
        return cols.max(MIN_WIDTH);
    }
    if is_tty && let Some(cols) = tty_columns() {
        return cols.max(MIN_WIDTH);
    }
    DEFAULT_WIDTH
}

fn tty_columns() -> Option<usize> {
    let tty = File::open("/dev/tty").ok()?;
    let output = Command::new("stty").arg("size").stdin(tty).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&output.stdout).ok()?;
    let cols = text.split_whitespace().nth(1)?.parse::<usize>().ok()?;
    (cols > 0).then_some(cols)
}

#[derive(Clone, Copy, Debug)]
pub struct RenderConfig {
    pub width: usize,
    pub color: bool,
}

impl RenderConfig {
    pub fn stdout() -> Self {
        let is_tty = stdout_is_tty();
        Self {
            width: terminal_width(is_tty),
            color: use_color(is_tty),
        }
    }

    pub fn stderr() -> Self {
        let is_tty = stderr_is_tty();
        Self {
            width: terminal_width(is_tty),
            color: use_color(is_tty),
        }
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

const ANSI_BOLD: &str = "\x1b[1m";
const ANSI_RESET: &str = "\x1b[0m";

pub fn display_path(path: &str) -> std::borrow::Cow<'_, str> {
    let needs_quoting = path.is_empty()
        || path.chars().any(|ch| {
            ch.is_control()
                || ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '\'' | '\\' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        });
    if needs_quoting {
        std::borrow::Cow::Owned(format!("{path:?}"))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

pub fn write_styled(out: &mut impl Write, color: bool, style: Style, text: &str) -> io::Result<()> {
    if color && !text.is_empty() {
        write!(out, "{}{text}{ANSI_RESET}", style.ansi_code())
    } else {
        out.write_all(text.as_bytes())
    }
}

pub fn write_error(out: &mut impl Write, cfg: RenderConfig, message: &str) -> io::Result<()> {
    write_labeled(out, cfg, "", "overgit:", Style::Error, message)
}

pub fn eprintln_error(message: &str) {
    let mut err = io::stderr().lock();
    drop(write_error(&mut err, RenderConfig::stderr(), message));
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

pub fn write_labeled(
    out: &mut impl Write,
    cfg: RenderConfig,
    leading_indent: &str,
    label: &str,
    label_style: Style,
    body: &str,
) -> io::Result<()> {
    out.write_all(leading_indent.as_bytes())?;
    write_styled(out, cfg.color, label_style, label)?;
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return writeln!(out);
    }
    let continuation = " ".repeat(visible_len(leading_indent) + visible_len(label) + 1);
    let cont_width = visible_len(&continuation);
    let width = cfg.width.max(MIN_WIDTH);
    let tokens = tokenize_body(trimmed);
    let mut col = cont_width;
    out.write_all(b" ")?;
    let mut line_has_token = false;
    let mut bold_open = false;
    for token in tokens {
        let gap = if line_has_token { token.gap_before } else { 0 };
        let token_width = visible_len(&token.text);
        if line_has_token && col + gap + token_width > width {
            if bold_open {
                out.write_all(ANSI_RESET.as_bytes())?;
                bold_open = false;
            }
            writeln!(out)?;
            out.write_all(continuation.as_bytes())?;
            col = cont_width;
            bold_open = write_token(out, cfg.color, &token, bold_open)?;
            col += token_width;
        } else {
            if gap > 0 {
                if cfg.color && token.join_bold {
                    if !bold_open {
                        out.write_all(ANSI_BOLD.as_bytes())?;
                        bold_open = true;
                    }
                } else if bold_open {
                    out.write_all(ANSI_RESET.as_bytes())?;
                    bold_open = false;
                }
                for _ in 0..gap {
                    out.write_all(b" ")?;
                }
                col += gap;
            }
            bold_open = write_token(out, cfg.color, &token, bold_open)?;
            col += token_width;
            line_has_token = true;
        }
    }
    if bold_open {
        out.write_all(ANSI_RESET.as_bytes())?;
    }
    writeln!(out)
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
    let mut items = Vec::with_capacity(paths.len() + usize::from(remaining_more > 0));
    for (idx, path) in paths.iter().enumerate() {
        let is_last = idx + 1 == paths.len();
        if is_last {
            items.push(format!("{path:?}"));
        } else {
            items.push(format!("{path:?},"));
        }
    }
    if remaining_more > 0 {
        items.push(format!("(+{remaining_more} more)"));
    }
    out.write_all(leading_indent.as_bytes())?;
    write_styled(out, cfg.color, Style::Dim, label)?;
    let continuation = " ".repeat(visible_len(leading_indent) + visible_len(label) + 1);
    let cont_width = visible_len(&continuation);
    let width = cfg.width.max(MIN_WIDTH);
    out.write_all(b" ")?;
    let mut col = cont_width;
    let mut line_has_item = false;
    for item in items {
        let item_width = visible_len(&item);
        let gap = usize::from(line_has_item);
        if line_has_item && col + gap + item_width > width {
            writeln!(out)?;
            out.write_all(continuation.as_bytes())?;
            col = cont_width;
            out.write_all(item.as_bytes())?;
            col += item_width;
        } else {
            if gap > 0 {
                out.write_all(b" ")?;
                col += 1;
            }
            out.write_all(item.as_bytes())?;
            col += item_width;
            line_has_item = true;
        }
    }
    writeln!(out)
}

fn visible_len(text: &str) -> usize {
    let mut count = 0usize;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' && chars.as_str().starts_with('[') {
            chars.next();
            for esc in chars.by_ref() {
                if ('@'..='~').contains(&esc) {
                    break;
                }
            }
        } else {
            count += 1;
        }
    }
    count
}

struct StyledToken {
    text: String,
    gap_before: usize,
    bold_ranges: Vec<(usize, usize)>,
    join_bold: bool,
}

fn write_token(
    out: &mut impl Write,
    color: bool,
    token: &StyledToken,
    mut bold_open: bool,
) -> io::Result<bool> {
    if !color || token.bold_ranges.is_empty() {
        if bold_open {
            out.write_all(ANSI_RESET.as_bytes())?;
            bold_open = false;
        }
        out.write_all(token.text.as_bytes())?;
        return Ok(bold_open);
    }
    let mut cursor = 0usize;
    for &(start, end) in &token.bold_ranges {
        if start > cursor {
            if bold_open {
                out.write_all(ANSI_RESET.as_bytes())?;
                bold_open = false;
            }
            out.write_all(&token.text.as_bytes()[cursor..start])?;
        }
        if !bold_open {
            out.write_all(ANSI_BOLD.as_bytes())?;
            bold_open = true;
        }
        out.write_all(&token.text.as_bytes()[start..end])?;
        cursor = end;
    }
    if cursor < token.text.len() {
        if bold_open {
            out.write_all(ANSI_RESET.as_bytes())?;
            bold_open = false;
        }
        out.write_all(&token.text.as_bytes()[cursor..])?;
    }
    Ok(bold_open)
}

fn tokenize_body(text: &str) -> Vec<StyledToken> {
    let spans = find_command_spans(text);
    let raw = split_preserving_quotes(text);
    let mut tokens = Vec::with_capacity(raw.len());
    let mut prev_end_in_span: Option<usize> = None;
    for (start, end, gap_before) in raw {
        let mut bold_ranges = Vec::new();
        let mut start_span_idx = None;
        let mut end_span_idx = None;
        for (idx, &(s, e)) in spans.iter().enumerate() {
            if s < end && e > start {
                let rs = s.max(start) - start;
                let re = e.min(end) - start;
                bold_ranges.push((rs, re));
                if rs == 0 {
                    start_span_idx = Some(idx);
                }
                if re == end - start {
                    end_span_idx = Some(idx);
                }
            }
        }
        let join_bold =
            prev_end_in_span.is_some() && prev_end_in_span == start_span_idx && gap_before == 1;
        prev_end_in_span = end_span_idx;
        tokens.push(StyledToken {
            text: text[start..end].to_owned(),
            gap_before,
            bold_ranges,
            join_bold,
        });
    }
    tokens
}

fn has_closing_quote(bytes: &[u8], start: usize, quote: u8) -> bool {
    let mut j = start;
    while j < bytes.len() {
        let b = bytes[j];
        if b == b'\\' && quote == b'"' && j + 1 < bytes.len() {
            j += 2;
            continue;
        }
        if b == quote {
            let followed_by_word = j + 1 < bytes.len()
                && (bytes[j + 1].is_ascii_alphanumeric() || bytes[j + 1] == b'_');
            if !followed_by_word {
                return true;
            }
        }
        j += 1;
    }
    false
}

fn split_preserving_quotes(text: &str) -> Vec<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let mut result = Vec::new();
    let mut i = 0usize;
    let len = bytes.len();
    while i < len {
        let ws_start = i;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let ws_len = i - ws_start;
        let gap_before = if result.is_empty() {
            0
        } else if ws_len >= 2 {
            2
        } else {
            1
        };
        let tok_start = i;
        let mut quote: Option<u8> = None;
        while i < len {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == b'\\' && q == b'"' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if b == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            if b.is_ascii_whitespace() {
                break;
            }
            let preceded_by_word =
                i > tok_start && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if (b == b'"' || b == b'\'') && !preceded_by_word && has_closing_quote(bytes, i + 1, b)
            {
                quote = Some(b);
            }
            i += 1;
        }
        result.push((tok_start, i, gap_before));
    }
    result
}

fn find_command_spans(text: &str) -> Vec<(usize, usize)> {
    let words = split_preserving_quotes(text);
    let mut spans = Vec::new();
    let mut idx = 0usize;
    while idx < words.len() {
        let (start, end, _) = words[idx];
        let raw = &text[start..end];
        let lead_trim = raw.len() - raw.trim_start_matches(['(', '[', '"', '\'']).len();
        let word_start = start + lead_trim;
        let word = strip_trailing_punct(&text[word_start..end]);
        if matches!(word, "overgit" | "git") {
            let is_overgit = word == "overgit";
            if let Some((span_end, next_idx)) = consume_command_span(text, &words, idx, is_overgit)
            {
                spans.push((word_start, span_end));
                idx = next_idx;
                continue;
            }
        }
        idx += 1;
    }
    spans
}

fn split_token_stop(text: &str, word: (usize, usize, usize)) -> (&str, usize, bool) {
    let raw = &text[word.0..word.1];
    let trimmed = strip_trailing_punct(raw);
    let stopped = trimmed.len() < raw.len()
        && matches!(
            raw[trimmed.len()..].chars().next(),
            Some(',' | ';' | '.' | ':' | ')')
        );
    (trimmed, word.0 + trimmed.len(), stopped)
}

fn nested_parent_for(is_overgit: bool, subcommand: &str) -> Option<&'static str> {
    if is_overgit {
        match subcommand {
            "base" => Some("base"),
            "worktree" => Some("worktree"),
            "hooks" => Some("hooks"),
            "git" => Some("git"),
            _ => None,
        }
    } else if subcommand == "worktree" {
        Some("git-worktree")
    } else {
        None
    }
}

fn is_valid_nested_subcommand(parent: &str, token: &str) -> bool {
    match parent {
        "base" | "git" => is_git_subcommand(token),
        "worktree" | "git-worktree" => is_worktree_subcommand(token),
        "hooks" => matches!(token, "install" | "uninstall"),
        _ => false,
    }
}

fn consume_dash_dash_end(text: &str, words: &[(usize, usize, usize)], i: &mut usize) -> usize {
    let (_, mut last_end, _) = split_token_stop(text, words[*i]);
    *i += 1;
    if *i < words.len() && words[*i].2 < 2 {
        let (next, next_end, _) = split_token_stop(text, words[*i]);
        if next.starts_with('-') {
            last_end = next_end;
            *i += 1;
        }
    }
    last_end
}

fn consume_command_span(
    text: &str,
    words: &[(usize, usize, usize)],
    start_idx: usize,
    is_overgit: bool,
) -> Option<(usize, usize)> {
    let mut i = start_idx + 1;
    let mut last_end = words[start_idx].1;
    let mut saw_subcommand = false;
    let mut prev_took_value = false;
    let mut nested_parent: Option<&'static str> = None;
    while i < words.len() && words[i].2 < 2 {
        let (trimmed, token_end, stopped) = split_token_stop(text, words[i]);
        if prev_took_value {
            if trimmed.is_empty() {
                break;
            }
            last_end = token_end;
            prev_took_value = false;
            i += 1;
            if stopped {
                break;
            }
            continue;
        }
        if !saw_subcommand {
            if trimmed == "--" {
                return Some((consume_dash_dash_end(text, words, &mut i), i));
            }
            if is_flag(trimmed) {
                last_end = token_end;
                prev_took_value = option_takes_value(trimmed);
            } else {
                let valid = if is_overgit {
                    is_overgit_subcommand(trimmed)
                } else {
                    is_git_subcommand(trimmed)
                };
                if !valid {
                    return None;
                }
                saw_subcommand = true;
                nested_parent = nested_parent_for(is_overgit, trimmed);
                last_end = token_end;
            }
        } else if is_connector(trimmed) {
            break;
        } else if let Some(parent) = nested_parent
            && !is_flag(trimmed)
        {
            if is_valid_nested_subcommand(parent, trimmed) {
                nested_parent =
                    (parent == "git" && trimmed == "worktree").then_some("git-worktree");
                last_end = token_end;
            } else if is_command_arg(trimmed) {
                nested_parent = None;
                last_end = token_end;
            } else {
                break;
            }
        } else if is_flag(trimmed) {
            last_end = token_end;
            prev_took_value = option_takes_value(trimmed);
        } else if is_command_arg(trimmed) {
            last_end = token_end;
        } else {
            break;
        }
        i += 1;
        if stopped {
            break;
        }
    }
    saw_subcommand.then_some((last_end, i))
}

fn strip_trailing_punct(token: &str) -> &str {
    // Keep trailing '.' when it is part of a path/flag like `...` or `.`,
    // and strip sentence punctuation that closes a command span.
    let mut end = token.len();
    let bytes = token.as_bytes();
    while end > 0 {
        match bytes[end - 1] {
            b',' | b';' | b':' | b')' => end -= 1,
            b'.' if end > 1 && bytes[end - 2] != b'.' && bytes[end - 2] != b'/' => end -= 1,
            _ => break,
        }
    }
    &token[..end]
}

fn is_flag(token: &str) -> bool {
    token.starts_with('-') && token.len() > 1
}

fn option_takes_value(token: &str) -> bool {
    if token.contains('=') {
        return false;
    }
    matches!(
        token,
        "-C" | "-c"
            | "-m"
            | "-b"
            | "-p"
            | "--pattern"
            | "--channel"
            | "--style"
            | "--only"
            | "--inspect"
            | "--base"
            | "--branch"
            | "--remote"
            | "--kind"
            | "--color"
    )
}

fn is_overgit_subcommand(word: &str) -> bool {
    matches!(
        word,
        "init"
            | "clone"
            | "add"
            | "rm"
            | "untrack"
            | "list"
            | "which"
            | "inspect"
            | "status"
            | "commit"
            | "diff"
            | "log"
            | "push"
            | "fetch"
            | "pull"
            | "base"
            | "git"
            | "attach"
            | "detach"
            | "sync"
            | "resolve"
            | "doctor"
            | "hooks"
            | "worktree"
            | "update"
    )
}

fn is_git_subcommand(word: &str) -> bool {
    matches!(
        word,
        "add"
            | "am"
            | "apply"
            | "bisect"
            | "branch"
            | "checkout"
            | "cherry-pick"
            | "clean"
            | "clone"
            | "commit"
            | "config"
            | "diff"
            | "fetch"
            | "init"
            | "log"
            | "ls-files"
            | "merge"
            | "mv"
            | "pull"
            | "push"
            | "rebase"
            | "reset"
            | "restore"
            | "revert"
            | "rm"
            | "stash"
            | "status"
            | "switch"
            | "update-index"
            | "worktree"
    )
}

fn is_worktree_subcommand(word: &str) -> bool {
    matches!(
        word,
        "add" | "list" | "remove" | "prune" | "lock" | "unlock" | "repair" | "move"
    )
}

fn is_connector(word: &str) -> bool {
    matches!(
        word,
        "to" | "then"
            | "and"
            | "or"
            | "before"
            | "after"
            | "when"
            | "if"
            | "with"
            | "from"
            | "for"
            | "in"
            | "on"
            | "once"
            | "first"
            | "instead"
            | "manually"
            | "explicitly"
            | "is"
            | "are"
            | "will"
            | "may"
            | "can"
            | "does"
            | "should"
            | "while"
            | "without"
            | "because"
            | "although"
            | "unless"
            | "until"
            | "else"
            | "but"
    )
}

fn is_command_arg(token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    if token.starts_with('<') && token.ends_with('>') {
        return true;
    }
    if (token.starts_with('"') && token.ends_with('"'))
        || (token.starts_with('\'') && token.ends_with('\''))
    {
        return true;
    }
    if token.len() >= 2
        && token
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && token.bytes().any(|b| b.is_ascii_uppercase())
    {
        return true;
    }
    if token.contains('/') || token.contains('*') {
        return true;
    }
    // Filenames with extensions like `.overgit/gitdir`, `SPEC.md`, `foo.txt`.
    token.starts_with('.') || token.contains('.')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_choice_respects_tty_no_color_and_dumb_term() {
        assert!(use_color_with_env(
            ColorChoice::Always,
            false,
            Some(OsStr::new("1")),
            Some(OsStr::new("dumb"))
        ));
        assert!(!use_color_with_env(
            ColorChoice::Never,
            true,
            None,
            Some(OsStr::new("xterm-256color"))
        ));
        assert!(use_color_with_env(
            ColorChoice::Auto,
            true,
            None,
            Some(OsStr::new("xterm-256color"))
        ));
        assert!(use_color_with_env(
            ColorChoice::Auto,
            true,
            Some(OsStr::new("")),
            Some(OsStr::new("xterm-256color"))
        ));
        assert!(!use_color_with_env(
            ColorChoice::Auto,
            false,
            None,
            Some(OsStr::new("xterm-256color"))
        ));
        assert!(!use_color_with_env(
            ColorChoice::Auto,
            true,
            Some(OsStr::new("1")),
            Some(OsStr::new("xterm-256color"))
        ));
        assert!(!use_color_with_env(
            ColorChoice::Auto,
            true,
            None,
            Some(OsStr::new("dumb"))
        ));
    }

    #[test]
    fn wrapping_uses_hanging_indents_and_keeps_unbreakable_paths_intact() {
        let cfg = RenderConfig {
            width: 52,
            color: false,
        };
        let mut out = Vec::new();
        let long_path = "/very/long/filesystem/path/with/many/segments/file.txt";
        write_labeled(
            &mut out,
            cfg,
            "  ",
            "hint:",
            Style::Hint,
            &format!("inspect {long_path} before retrying overgit doctor --fix"),
        )
        .unwrap();
        let rendered = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = rendered.lines().collect();
        assert!(lines.len() >= 3, "{rendered}");
        assert!(lines[0].starts_with("  hint: inspect"), "{rendered}");
        for line in &lines[1..] {
            assert!(
                line.starts_with("        "),
                "expected 8-space hanging indent in {rendered:?}"
            );
        }
        assert!(rendered.contains(long_path), "{rendered}");
    }

    #[test]
    fn path_list_keeps_quoted_paths_with_spaces_indivisible() {
        let cfg = RenderConfig {
            width: 48,
            color: false,
        };
        let mut out = Vec::new();
        let paths = [
            "dir with spaces/alpha.txt",
            "dir with spaces/beta.txt",
            "gamma.txt",
        ];
        write_path_list(&mut out, cfg, "  ", "paths:", &paths, 2).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(
            rendered.contains("\"dir with spaces/alpha.txt\","),
            "{rendered}"
        );
        assert!(
            rendered.contains("\"dir with spaces/beta.txt\","),
            "{rendered}"
        );
        assert!(rendered.contains("\"gamma.txt\""), "{rendered}");
        assert!(rendered.contains("(+2 more)"), "{rendered}");
        for line in rendered.lines().skip(1) {
            assert!(line.starts_with("         "), "{rendered:?}");
        }
    }

    #[test]
    fn ansi_escapes_do_not_affect_visible_line_wrapping() {
        let plain_cfg = RenderConfig {
            width: 60,
            color: false,
        };
        let color_cfg = RenderConfig {
            width: 60,
            color: true,
        };
        let body = "run overgit doctor --fix to prune stale unlocked worktrees and migrate, or run overgit worktree prune first";
        let mut plain = Vec::new();
        let mut colored = Vec::new();
        write_labeled(&mut plain, plain_cfg, "  ", "hint:", Style::Hint, body).unwrap();
        write_labeled(&mut colored, color_cfg, "  ", "hint:", Style::Hint, body).unwrap();
        let plain_text = String::from_utf8(plain).unwrap();
        let color_text = String::from_utf8(colored).unwrap();
        assert!(
            color_text.contains("\x1b[36mhint:\x1b[0m"),
            "{color_text:?}"
        );
        assert!(
            color_text.contains("\x1b[1movergit doctor --fix\x1b[0m"),
            "{color_text:?}"
        );
        assert!(
            color_text.contains("\x1b[1movergit worktree prune\x1b[0m"),
            "{color_text:?}"
        );
        assert!(!plain_text.contains('\x1b'), "{plain_text:?}");
        let stripped: String = strip_ansi(&color_text);
        assert_eq!(stripped, plain_text);
    }

    #[test]
    fn command_span_highlighting_stops_at_punctuation_and_connectors() {
        let text = "unlock with overgit git worktree unlock <path> or remove its lock file, then retry overgit worktree prune";
        let spans = find_command_spans(text);
        let highlighted: Vec<&str> = spans.into_iter().map(|(s, e)| &text[s..e]).collect();
        assert_eq!(
            highlighted,
            vec![
                "overgit git worktree unlock <path>",
                "overgit worktree prune"
            ]
        );

        let text2 = "run overgit base pull, then overgit sync; also check git status and overgit resolve --keep \"my file.txt\"";
        let spans2 = find_command_spans(text2);
        let highlighted2: Vec<&str> = spans2.into_iter().map(|(s, e)| &text2[s..e]).collect();
        assert_eq!(
            highlighted2,
            vec![
                "overgit base pull",
                "overgit sync",
                "git status",
                "overgit resolve --keep \"my file.txt\"",
            ]
        );
    }

    #[test]
    fn base_flags_before_nested_subcommand_keep_full_command_span() {
        let text =
            "use a single -f with overgit base -c clean.requireForce=true clean -f and your paths";
        let spans = find_command_spans(text);
        let highlighted: Vec<&str> = spans.into_iter().map(|(s, e)| &text[s..e]).collect();
        assert_eq!(
            highlighted,
            vec!["overgit base -c clean.requireForce=true clean -f"]
        );
    }

    #[test]
    fn contractions_and_unmatched_quotes_do_not_break_wrapping_or_highlighting() {
        let text = "can't read 'unmatched value; run overgit doctor --fix after it doesn't fail";
        let spans = find_command_spans(text);
        let highlighted: Vec<&str> = spans.into_iter().map(|(s, e)| &text[s..e]).collect();
        assert_eq!(highlighted, vec!["overgit doctor --fix"]);

        let cfg = RenderConfig {
            width: 44,
            color: false,
        };
        let mut out = Vec::new();
        write_labeled(&mut out, cfg, "", "warning:", Style::Warning, text).unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.lines().count() >= 2, "{rendered}");
        assert!(
            rendered.split_whitespace().collect::<Vec<_>>().join(" ") == format!("warning: {text}"),
            "{rendered:?}"
        );

        let unmatched_dbl = "saw \"unclosed path; run overgit worktree prune";
        let dbl_spans = find_command_spans(unmatched_dbl);
        let dbl_highlighted: Vec<&str> = dbl_spans
            .into_iter()
            .map(|(s, e)| &unmatched_dbl[s..e])
            .collect();
        assert_eq!(dbl_highlighted, vec!["overgit worktree prune"]);
    }

    fn strip_ansi(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut chars = input.chars();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.as_str().starts_with('[') {
                chars.next();
                for esc in chars.by_ref() {
                    if ('@'..='~').contains(&esc) {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }
}
