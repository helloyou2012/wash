//! `grep` — print lines that match patterns.
//!
//! Implements POSIX `grep` with the GNU features scripts commonly rely on:
//! BRE/ERE/fixed-string matching, `-e`/`-f`, `-i -v -w -x -o -c -m -q -s`,
//! `-n -b -H -h -l -L -Z`, `-A -B -C` context with group separators,
//! `--color`, `-a -I` binary handling, `-z`, and `-r/-R/-d` directory
//! traversal.
//!
//! Matching is byte oriented: input may contain arbitrary non-UTF-8 bytes and
//! is never required to be valid UTF-8. Regexes are compiled with
//! `unicode(false)`, so `.` matches any byte except newline and case folding
//! (`-i`) is ASCII-only. POSIX BRE patterns are translated by [`translate_bre`]
//! (the regex crate has no backreferences, so `\1`..`\9` are rejected).
//! Character classes such as `[[:alpha:]]` are understood by the regex
//! engine.
//!
//! Exit status: `0` if a line (or file, for `-L`) was selected, `1` if none,
//! `2` if an error occurred. With `-q`, a match wins over errors (exit 0).
//! Errors are written to stderr as `grep: <message>`; matches and normal
//! output go to stdout.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use regex::bytes::{Regex, RegexBuilder};

use wash_uucore::{parse_args, parse_usize, OptSpec, ParseConfig, ToolContext, ToolError, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::value("regexp", Some('e')),
    OptSpec::value("file", Some('f')),
    OptSpec::flag("extended-regexp", Some('E')),
    OptSpec::flag("fixed-strings", Some('F')),
    OptSpec::flag("basic-regexp", Some('G')),
    OptSpec::flag("perl-regexp", Some('P')),
    OptSpec::flag("ignore-case", Some('i')),
    OptSpec::flag("invert-match", Some('v')),
    OptSpec::flag("word-regexp", Some('w')),
    OptSpec::flag("line-regexp", Some('x')),
    OptSpec::flag("only-matching", Some('o')),
    OptSpec::flag("count", Some('c')),
    OptSpec::value("max-count", Some('m')),
    OptSpec::flag("quiet", Some('q')),
    OptSpec::flag("silent", None),
    OptSpec::flag("no-messages", Some('s')),
    OptSpec::flag("line-number", Some('n')),
    OptSpec::flag("byte-offset", Some('b')),
    OptSpec::flag("with-filename", Some('H')),
    OptSpec::flag("no-filename", Some('h')),
    OptSpec::flag("files-with-matches", Some('l')),
    OptSpec::flag("files-without-match", Some('L')),
    OptSpec::flag("null", Some('Z')),
    OptSpec::flag("null-data", Some('z')),
    OptSpec::optional("color", None),
    OptSpec::optional("colour", None),
    OptSpec::value("label", None),
    OptSpec::flag("text", Some('a')),
    OptSpec::flag("ignore-binary", Some('I')),
    OptSpec::value("after-context", Some('A')),
    OptSpec::value("before-context", Some('B')),
    OptSpec::value("context", Some('C')),
    OptSpec::value("group-separator", None),
    OptSpec::flag("no-group-separator", None),
    OptSpec::flag("recursive", Some('r')),
    OptSpec::flag("dereference-recursive", Some('R')),
    OptSpec::value("directories", Some('d')),
    OptSpec::value("devices", Some('D')),
    OptSpec::flag("help", None),
    OptSpec::flag("version", None),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchMode {
    Basic,
    Extended,
    Fixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirAction {
    Read,
    Skip,
    Recurse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileListMode {
    None,
    WithMatches,
    WithoutMatch,
}

struct Options {
    fixed: bool,
    extended: bool,
    ignore_case: bool,
    invert: bool,
    word_regexp: bool,
    line_regexp: bool,
    only_matching: bool,
    count: bool,
    max_count: Option<usize>,
    quiet: bool,
    no_messages: bool,
    line_number: bool,
    byte_offset: bool,
    files_list: FileListMode,
    null_after_name: bool,
    null_data: bool,
    color: bool,
    text: bool,
    ignore_binary: bool,
    before_context: usize,
    after_context: usize,
    group_separator: Option<Vec<u8>>,
    no_group_separator: bool,
    recursive: bool,
    deref_recursive: bool,
    dir_action: DirAction,
}

impl Options {
    fn delimiter(&self) -> u8 {
        if self.null_data {
            0
        } else {
            b'\n'
        }
    }
}

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let parsed = parse_args(&ctx.args, SPECS, ParseConfig::default())?;

    if parsed.has("help") {
        print_help(&mut *ctx.stdout)?;
        return Ok(());
    }
    if parsed.has("version") {
        writeln!(ctx.stdout, "grep (wash) {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    if parsed.has("perl-regexp") {
        let _ = writeln!(
            ctx.stderr,
            "grep: support for the -P (perl-regexp) option is not available"
        );
        return Err(ToolError::reported(2));
    }

    // Matcher mode: the last of -E/-F/-G on the command line wins.
    let mut mode = MatchMode::Basic;
    for opt in &parsed.opts {
        match opt.long {
            "extended-regexp" => mode = MatchMode::Extended,
            "fixed-strings" => mode = MatchMode::Fixed,
            "basic-regexp" => mode = MatchMode::Basic,
            _ => {}
        }
    }

    // Colour mode.
    let mut color_mode = "never".to_string();
    for opt in &parsed.opts {
        if opt.long == "color" || opt.long == "colour" {
            color_mode = opt
                .value
                .as_ref()
                .map(|v| v.to_string_lossy().into_owned())
                .unwrap_or_else(|| "auto".to_string());
        }
    }
    let color = match color_mode.as_str() {
        "always" | "yes" | "force" => true,
        "never" | "no" | "none" => false,
        "auto" | "tty" | "if-tty" => match ctx.getenv_str("WASH_COLOR").as_deref() {
            Some("always") | Some("force") => true,
            _ => false,
        },
        other => {
            return Err(ToolError::usage(format!(
                "invalid argument '{}' for '--color'",
                other
            )))
        }
    };

    // Context options, in command-line order so later options override.
    let mut before_context = 0usize;
    let mut after_context = 0usize;
    for opt in &parsed.opts {
        let n = match opt.long {
            "context" | "before-context" | "after-context" => {
                match &opt.value {
                    Some(v) => parse_usize(v, &format!("--{}", opt.long))?,
                    None => 0,
                }
            }
            _ => continue,
        };
        match opt.long {
            "context" => {
                before_context = n;
                after_context = n;
            }
            "before-context" => before_context = n,
            "after-context" => after_context = n,
            _ => {}
        }
    }

    let max_count = match parsed.value("max-count") {
        Some(v) => Some(parse_usize(v, "--max-count")?),
        None => None,
    };

    let dir_action = match parsed.value("directories") {
        None => DirAction::Read,
        Some(v) => match v.to_string_lossy().as_ref() {
            "read" => DirAction::Read,
            "skip" => DirAction::Skip,
            "recurse" => DirAction::Recurse,
            other => {
                return Err(ToolError::usage(format!(
                    "invalid argument '{}' for '--directories'",
                    other
                )))
            }
        },
    };

    let quiet = parsed.has("quiet") || parsed.has("silent");
    let only_matching = parsed.has("only-matching");
    let files_list = if parsed.has("files-without-match") {
        FileListMode::WithoutMatch
    } else if parsed.has("files-with-matches") {
        FileListMode::WithMatches
    } else {
        FileListMode::None
    };

    let opts = Options {
        fixed: mode == MatchMode::Fixed,
        extended: mode == MatchMode::Extended,
        ignore_case: parsed.has("ignore-case"),
        invert: parsed.has("invert-match"),
        word_regexp: parsed.has("word-regexp"),
        line_regexp: parsed.has("line-regexp"),
        only_matching,
        count: parsed.has("count"),
        max_count,
        quiet,
        no_messages: parsed.has("no-messages"),
        line_number: parsed.has("line-number"),
        byte_offset: parsed.has("byte-offset"),
        files_list,
        null_after_name: parsed.has("null"),
        null_data: parsed.has("null-data"),
        color,
        text: parsed.has("text"),
        ignore_binary: parsed.has("ignore-binary"),
        before_context: if only_matching { 0 } else { before_context },
        after_context: if only_matching { 0 } else { after_context },
        group_separator: parsed
            .value("group-separator")
            .map(|v| v.to_string_lossy().into_owned().into_bytes()),
        no_group_separator: parsed.has("no-group-separator"),
        recursive: parsed.has("recursive") || parsed.has("dereference-recursive"),
        deref_recursive: parsed.has("dereference-recursive"),
        dir_action,
    };

    let explicit_with_filename = if parsed.has("with-filename") {
        Some(true)
    } else if parsed.has("no-filename") {
        Some(false)
    } else {
        None
    };

    // Pattern sources: -e and -f first, then the first operand if neither
    // was supplied.
    let mut patterns: Vec<Vec<u8>> = Vec::new();
    for raw in parsed.values("regexp") {
        patterns.push(os_bytes(raw));
    }
    let mut had_pattern_error = false;
    for raw in parsed.values("file") {
        let display = raw.to_string_lossy().into_owned();
        let data = if display == "-" {
            let mut buf = Vec::new();
            match ctx.stdin.read_to_end(&mut buf) {
                Ok(_) => buf,
                Err(e) => {
                    let _ = writeln!(ctx.stderr, "grep: -: {}", e);
                    had_pattern_error = true;
                    continue;
                }
            }
        } else {
            let path = ctx.path(raw);
            let mut buf = Vec::new();
            match ctx.fs.open_read(&path) {
                Ok(mut f) => match f.read_to_end(&mut buf) {
                    Ok(_) => buf,
                    Err(e) => {
                        let _ = writeln!(ctx.stderr, "grep: {}: {}", display, e);
                        had_pattern_error = true;
                        continue;
                    }
                },
                Err(e) => {
                    let _ = writeln!(ctx.stderr, "grep: {}: {}", display, e);
                    had_pattern_error = true;
                    continue;
                }
            }
        };
        for line in split_pattern_file(&data) {
            patterns.push(line.to_vec());
        }
    }
    let mut operand_args: Vec<OsString> = parsed.operands.clone();
    if !parsed.has("regexp") && !parsed.has("file") {
        if operand_args.is_empty() {
            return Err(ToolError::usage("missing search pattern"));
        }
        let pat = operand_args.remove(0);
        patterns.push(os_bytes(&pat));
    }
    if had_pattern_error {
        return Err(ToolError::reported(2));
    }

    // Compile the matcher.
    let matcher = match Matcher::compile(&opts, &patterns, &mut *ctx.stderr) {
        Ok(m) => m,
        Err(()) => return Err(ToolError::reported(2)),
    };

    let label = parsed
        .value("label")
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_else(|| "(standard input)".to_string());

    // Input operands.
    let recursive_mode = opts.recursive || opts.dir_action == DirAction::Recurse;
    let operands: Vec<(String, PathBuf)> = if operand_args.is_empty() {
        if recursive_mode {
            vec![(".".to_string(), ctx.path_str("."))]
        } else {
            vec![(label.clone(), PathBuf::from("-"))]
        }
    } else {
        operand_args
            .iter()
            .map(|o| {
                if o == "-" {
                    (label.clone(), PathBuf::from("-"))
                } else {
                    (o.to_string_lossy().into_owned(), ctx.path(o))
                }
            })
            .collect()
    };

    let show_filename = explicit_with_filename
        .unwrap_or_else(|| operand_args.len() > 1 || recursive_mode);

    // Disjoint borrows of the context fields.
    let fs = ctx.fs;
    let stdin = &mut *ctx.stdin;
    let stdout = &mut *ctx.stdout;
    let stderr = &mut *ctx.stderr;

    let delim = opts.delimiter();
    let mut searcher = Searcher {
        opts: &opts,
        matcher: &matcher,
        show_filename,
        fs,
        stdin,
        printer: Printer {
            w: stdout,
            opts: &opts,
        },
        stderr,
        delim,
        matched_any: false,
        had_error: false,
        active_dirs: HashSet::new(),
        any_printed_global: false,
    };

    for (display, path) in &operands {
        if path.as_os_str() == "-" {
            searcher.process_stdin(display);
        } else {
            searcher.process_operand(display, path);
        }
        if opts.quiet && searcher.matched_any {
            return Ok(());
        }
    }

    if opts.quiet && searcher.matched_any {
        return Ok(());
    }
    if searcher.had_error {
        return Err(ToolError::reported(2));
    }
    if searcher.matched_any {
        Ok(())
    } else {
        Err(ToolError::reported(1))
    }
}

fn os_bytes(s: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        s.to_string_lossy().into_owned().into_bytes()
    }
}

/// Split a `-f` pattern file into patterns: one per line, no extra empty
/// pattern after a trailing newline, zero patterns for an empty file.
fn split_pattern_file(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' {
            out.push(&data[start..i]);
            start = i + 1;
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

// ---------------------------------------------------------------------------
// Pattern translation
// ---------------------------------------------------------------------------

/// Escape a literal byte string into regex syntax (ASCII output, non-ASCII
/// and control bytes as `\xHH`).
fn escape_literal(pattern: &[u8]) -> String {
    let mut out = String::new();
    for &b in pattern {
        push_literal_byte(&mut out, b);
    }
    out
}

fn push_literal_byte(out: &mut String, b: u8) {
    match b {
        b'\\' | b'.' | b'+' | b'*' | b'?' | b'(' | b')' | b'|' | b'[' | b']' | b'{' | b'}' | b'^'
        | b'$' => {
            out.push('\\');
            out.push(b as char);
        }
        0x20..=0x7e => out.push(b as char),
        _ => out.push_str(&format!("\\x{:02x}", b)),
    }
}

fn push_hex(out: &mut String, b: u8) {
    out.push_str(&format!("\\x{:02x}", b));
}

/// Translate a POSIX basic regular expression to regex crate syntax.
pub fn translate_bre(pat: &[u8]) -> Result<String, String> {
    let mut out = String::new();
    let mut i = 0usize;
    let mut prev_atom = false;
    let mut at_branch_start = true;
    while i < pat.len() {
        let b = pat[i];
        match b {
            b'\\' => {
                if i + 1 >= pat.len() {
                    out.push_str("\\\\");
                    i += 1;
                    prev_atom = true;
                    at_branch_start = false;
                    continue;
                }
                let c = pat[i + 1];
                i += 2;
                match c {
                    b'(' => {
                        out.push('(');
                        prev_atom = false;
                        at_branch_start = true;
                    }
                    b')' => {
                        out.push(')');
                        prev_atom = true;
                        at_branch_start = false;
                    }
                    b'|' => {
                        out.push('|');
                        prev_atom = false;
                        at_branch_start = true;
                    }
                    b'+' | b'?' => {
                        out.push(c as char);
                        prev_atom = false;
                        at_branch_start = false;
                    }
                    b'{' => {
                        if prev_atom {
                            if let Some((after, content)) = scan_bre_interval(pat, i) {
                                out.push('{');
                                out.push_str(&content);
                                out.push('}');
                                prev_atom = false;
                                at_branch_start = false;
                                i = after;
                            } else {
                                push_literal_byte(&mut out, b'{');
                                prev_atom = true;
                                at_branch_start = false;
                            }
                        } else {
                            push_literal_byte(&mut out, b'{');
                            prev_atom = true;
                            at_branch_start = false;
                        }
                    }
                    b'}' => {
                        push_literal_byte(&mut out, b'}');
                        prev_atom = true;
                        at_branch_start = false;
                    }
                    b'1'..=b'9' => {
                        return Err("back references are not supported".to_string());
                    }
                    b'<' | b'>' => {
                        out.push_str("\\b");
                        prev_atom = false;
                        at_branch_start = false;
                    }
                    b'b' | b'B' | b'w' | b'W' | b's' | b'S' => {
                        out.push('\\');
                        out.push(c as char);
                        prev_atom = false;
                        at_branch_start = false;
                    }
                    _ => {
                        push_literal_byte(&mut out, c);
                        prev_atom = true;
                        at_branch_start = false;
                    }
                }
            }
            b'*' => {
                if prev_atom {
                    out.push('*');
                    prev_atom = false;
                } else {
                    push_literal_byte(&mut out, b'*');
                    prev_atom = true;
                }
                at_branch_start = false;
                i += 1;
            }
            b'^' => {
                if at_branch_start {
                    out.push('^');
                } else {
                    out.push_str("\\^");
                }
                prev_atom = false;
                at_branch_start = false;
                i += 1;
            }
            b'$' => {
                let at_branch_end = i + 1 >= pat.len()
                    || (i + 2 < pat.len()
                        && pat[i + 1] == b'\\'
                        && (pat[i + 2] == b')' || pat[i + 2] == b'|'));
                if at_branch_end {
                    out.push('$');
                } else {
                    out.push_str("\\$");
                }
                prev_atom = false;
                at_branch_start = false;
                i += 1;
            }
            b'.' => {
                out.push('.');
                prev_atom = true;
                at_branch_start = false;
                i += 1;
            }
            b'[' => {
                if let Some(next) = copy_bracket(pat, i, &mut out) {
                    i = next;
                    prev_atom = true;
                } else {
                    return Err("unmatched [ or [^".to_string());
                }
                at_branch_start = false;
            }
            b']' => {
                out.push_str("\\]");
                i += 1;
                prev_atom = true;
                at_branch_start = false;
            }
            b'(' | b')' | b'{' | b'}' | b'|' | b'+' | b'?' => {
                push_literal_byte(&mut out, b);
                i += 1;
                prev_atom = true;
                at_branch_start = false;
            }
            _ => {
                push_literal_byte(&mut out, b);
                i += 1;
                prev_atom = true;
                at_branch_start = false;
            }
        }
    }
    Ok(out)
}

/// Scan a BRE interval starting just after `\{`. Returns the index just past
/// the closing `\}` and the interval body (`m`, `m,`, `,n`, `m,n`).
fn scan_bre_interval(pat: &[u8], start: usize) -> Option<(usize, String)> {
    let mut j = start;
    let mut content = String::new();
    while j < pat.len() {
        let b = pat[j];
        if b == b'\\' && j + 1 < pat.len() && pat[j + 1] == b'}' {
            if content.is_empty() {
                return None;
            }
            return Some((j + 2, content));
        }
        if b.is_ascii_digit() || b == b',' {
            content.push(b as char);
            j += 1;
        } else {
            return None;
        }
    }
    None
}

/// Translate a POSIX extended regular expression to regex crate syntax.
pub fn translate_ere(pat: &[u8]) -> Result<String, String> {
    let mut out = String::new();
    let mut i = 0usize;
    let mut prev_atom = false;
    while i < pat.len() {
        let b = pat[i];
        match b {
            b'\\' => {
                if i + 1 >= pat.len() {
                    out.push_str("\\\\");
                    i += 1;
                    prev_atom = true;
                    continue;
                }
                let c = pat[i + 1];
                i += 2;
                match c {
                    b'1'..=b'9' => {
                        return Err("back references are not supported".to_string());
                    }
                    b'<' | b'>' => {
                        out.push_str("\\b");
                        prev_atom = false;
                    }
                    b'b' | b'B' | b'w' | b'W' | b's' | b'S' => {
                        out.push('\\');
                        out.push(c as char);
                        prev_atom = false;
                    }
                    _ => {
                        push_literal_byte(&mut out, c);
                        prev_atom = true;
                    }
                }
            }
            b'[' => {
                if pat[i..].starts_with(b"[[:<:]]") || pat[i..].starts_with(b"[[:>:]]") {
                    out.push_str("\\b");
                    i += 7;
                    prev_atom = false;
                } else if let Some(next) = copy_bracket(pat, i, &mut out) {
                    i = next;
                    prev_atom = true;
                } else {
                    return Err("unmatched [ or [^".to_string());
                }
            }
            b'*' | b'+' | b'?' => {
                if prev_atom {
                    out.push(b as char);
                    prev_atom = false;
                } else {
                    push_literal_byte(&mut out, b);
                    prev_atom = true;
                }
                i += 1;
            }
            b'{' => {
                if prev_atom {
                    if let Some(end) = scan_ere_interval(pat, i + 1) {
                        out.push('{');
                        out.push_str(&String::from_utf8_lossy(&pat[i + 1..end]));
                        out.push('}');
                        i = end + 1;
                        prev_atom = false;
                    } else {
                        push_literal_byte(&mut out, b'{');
                        i += 1;
                        prev_atom = true;
                    }
                } else {
                    push_literal_byte(&mut out, b'{');
                    i += 1;
                    prev_atom = true;
                }
            }
            b'}' => {
                out.push_str("\\}");
                i += 1;
                prev_atom = true;
            }
            b'(' | b'|' | b'^' | b'$' => {
                out.push(b as char);
                i += 1;
                prev_atom = false;
            }
            b')' => {
                out.push(')');
                i += 1;
                prev_atom = true;
            }
            b'.' => {
                out.push('.');
                i += 1;
                prev_atom = true;
            }
            b']' => {
                out.push_str("\\]");
                i += 1;
                prev_atom = true;
            }
            _ => {
                push_literal_byte(&mut out, b);
                i += 1;
                prev_atom = true;
            }
        }
    }
    Ok(out)
}

/// Find the `}` closing an ERE interval body made only of digits and commas.
fn scan_ere_interval(pat: &[u8], start: usize) -> Option<usize> {
    let mut j = start;
    let mut any = false;
    while j < pat.len() {
        let b = pat[j];
        if b == b'}' {
            return if any { Some(j) } else { None };
        }
        if b.is_ascii_digit() || b == b',' {
            any = any || b.is_ascii_digit();
            j += 1;
        } else {
            return None;
        }
    }
    None
}

/// Copy a bracket expression starting at `start` (which points at `[`).
/// Returns the index just past the closing `]`, or `None` if unterminated.
fn copy_bracket(pat: &[u8], start: usize, out: &mut String) -> Option<usize> {
    let mut i = start + 1;
    let mut content = String::new();
    if i < pat.len() && pat[i] == b'^' {
        content.push('^');
        i += 1;
    }
    let mut first = true;
    loop {
        if i >= pat.len() {
            return None;
        }
        let b = pat[i];
        if b == b']' && !first {
            out.push('[');
            out.push_str(&content);
            out.push(']');
            return Some(i + 1);
        }
        first = false;
        if b == b'[' && i + 1 < pat.len() && matches!(pat[i + 1], b':' | b'.' | b'=') {
            let kind = pat[i + 1];
            let mut j = i + 2;
            let mut found = None;
            while j + 1 < pat.len() {
                if pat[j] == kind && pat[j + 1] == b']' {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(j) = found {
                if kind == b':' {
                    // POSIX character class: keep as-is for the regex engine.
                    for &c in &pat[i..j + 2] {
                        push_class_raw(&mut content, c);
                    }
                } else {
                    // Collating element / equivalence class: treat the inner
                    // bytes as literal class members.
                    for &c in &pat[i + 2..j] {
                        push_class_member(&mut content, c);
                    }
                }
                i = j + 2;
                continue;
            }
        }
        if b == b'\\' && i + 1 < pat.len() {
            let next = pat[i + 1];
            match next {
                b']' | b'\\' | b'-' | b'^' | b'[' => {
                    content.push('\\');
                    content.push(next as char);
                }
                _ => push_class_member(&mut content, next),
            }
            i += 2;
            continue;
        }
        push_class_member(&mut content, b);
        i += 1;
    }
}

fn push_class_member(out: &mut String, b: u8) {
    match b {
        b']' => out.push_str("\\]"),
        b'\\' => out.push_str("\\\\"),
        b'^' => out.push_str("\\^"),
        b'[' => out.push_str("\\["),
        0x20..=0x7e => out.push(b as char),
        _ => push_hex(out, b),
    }
}

fn push_class_raw(out: &mut String, b: u8) {
    match b {
        0x20..=0x7e => out.push(b as char),
        _ => push_hex(out, b),
    }
}

// ---------------------------------------------------------------------------
// Matcher
// ---------------------------------------------------------------------------

struct Matcher {
    any: Option<Regex>,
    anchored: Option<Regex>,
}

impl Matcher {
    fn compile(opts: &Options, patterns: &[Vec<u8>], stderr: &mut dyn Write) -> Result<Self, ()> {
        if patterns.is_empty() {
            return Ok(Matcher {
                any: None,
                anchored: None,
            });
        }
        let mut translated: Vec<String> = Vec::with_capacity(patterns.len());
        for pattern in patterns {
            let result = if opts.fixed {
                Ok(escape_literal(pattern))
            } else if opts.extended {
                translate_ere(pattern)
            } else {
                translate_bre(pattern)
            };
            match result {
                Ok(t) => {
                    // Validate each pattern on its own so errors name the
                    // offending pattern.
                    if let Err(e) = build_regex(&t, opts.ignore_case) {
                        report_regex_error(stderr, pattern, &e);
                        return Err(());
                    }
                    translated.push(t);
                }
                Err(msg) => {
                    let _ = writeln!(
                        stderr,
                        "grep: {}: {}",
                        String::from_utf8_lossy(pattern),
                        msg
                    );
                    return Err(());
                }
            }
        }
        let combined = if translated.len() == 1 {
            translated[0].clone()
        } else {
            translated
                .iter()
                .map(|t| format!("(?:{})", t))
                .collect::<Vec<_>>()
                .join("|")
        };
        let any = match build_regex(&combined, opts.ignore_case) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(stderr, "grep: {}", first_error_line(&e));
                return Err(());
            }
        };
        let anchored_src = format!("^(?:{})$", combined);
        let anchored = match build_regex(&anchored_src, opts.ignore_case) {
            Ok(r) => Some(r),
            Err(_) => None,
        };
        Ok(Matcher {
            any: Some(any),
            anchored,
        })
    }

    /// True if the (uninverted) pattern matches `line` under -w/-x rules.
    fn raw_match(&self, line: &[u8], opts: &Options) -> bool {
        let Some(any) = &self.any else {
            return false;
        };
        if opts.line_regexp {
            return self
                .anchored
                .as_ref()
                .map(|r| r.is_match(line))
                .unwrap_or(false);
        }
        if opts.word_regexp {
            return self.first_word_match(line).is_some();
        }
        any.is_match(line)
    }

    fn first_word_match(&self, line: &[u8]) -> Option<(usize, usize)> {
        let any = self.any.as_ref()?;
        let mut pos = 0usize;
        while pos <= line.len() {
            let m = any.find_at(line, pos)?;
            if word_ok(line, m.start(), m.end()) {
                return Some((m.start(), m.end()));
            }
            pos = m.start() + 1;
        }
        None
    }

    /// All non-empty matches of the pattern on `line`, used for `-o` and for
    /// highlighting.
    fn find_all(&self, line: &[u8], opts: &Options) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let Some(any) = &self.any else {
            return out;
        };
        if opts.line_regexp {
            if let Some(anchored) = &self.anchored {
                if anchored.is_match(line) && !line.is_empty() {
                    out.push((0, line.len()));
                }
            }
            return out;
        }
        if opts.word_regexp {
            let mut pos = 0usize;
            while pos <= line.len() {
                let Some(m) = any.find_at(line, pos) else {
                    break;
                };
                if m.end() > m.start() && word_ok(line, m.start(), m.end()) {
                    out.push((m.start(), m.end()));
                    pos = m.end();
                } else {
                    pos = m.start() + 1;
                }
            }
            return out;
        }
        for m in any.find_iter(line) {
            if m.end() > m.start() {
                out.push((m.start(), m.end()));
            }
        }
        out
    }
}

fn build_regex(pattern: &str, ignore_case: bool) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .case_insensitive(ignore_case)
        .unicode(false)
        .multi_line(false)
        .dot_matches_new_line(false)
        .size_limit(64 * (1 << 20))
        .build()
}

fn first_error_line(e: &regex::Error) -> String {
    let text = e.to_string();
    let detail = text
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("invalid regular expression");
    detail
        .trim()
        .trim_start_matches("error:")
        .trim()
        .to_string()
}

fn report_regex_error(stderr: &mut dyn Write, pattern: &[u8], e: &regex::Error) {
    let _ = writeln!(
        stderr,
        "grep: {}: {}",
        String::from_utf8_lossy(pattern),
        first_error_line(e)
    );
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn word_ok(line: &[u8], start: usize, end: usize) -> bool {
    let before_ok = start == 0 || !is_word_byte(line[start - 1]);
    let after_ok = end >= line.len() || !is_word_byte(line[end]);
    before_ok && after_ok
}

// ---------------------------------------------------------------------------
// Lines and printer
// ---------------------------------------------------------------------------

struct Line<'a> {
    content: &'a [u8],
    offset: usize,
    had_term: bool,
    number: usize,
}

fn split_lines(data: &[u8], delim: u8) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut number = 1usize;
    for (i, &b) in data.iter().enumerate() {
        if b == delim {
            out.push(Line {
                content: &data[start..i],
                offset: start,
                had_term: true,
                number,
            });
            start = i + 1;
            number += 1;
        }
    }
    if start < data.len() {
        out.push(Line {
            content: &data[start..],
            offset: start,
            had_term: false,
            number,
        });
    }
    out
}

struct Printer<'a> {
    w: &'a mut dyn Write,
    opts: &'a Options,
}

impl Printer<'_> {
    fn colored(&mut self, code: &str, bytes: &[u8]) -> std::io::Result<()> {
        if self.opts.color {
            self.w.write_all(b"\x1b[")?;
            self.w.write_all(code.as_bytes())?;
            self.w.write_all(b"m\x1b[K")?;
            self.w.write_all(bytes)?;
            self.w.write_all(b"\x1b[m\x1b[K")
        } else {
            self.w.write_all(bytes)
        }
    }

    fn separator(&mut self, sep: u8) -> std::io::Result<()> {
        if self.opts.color {
            self.w.write_all(b"\x1b[36m\x1b[K")?;
            self.w.write_all(&[sep])?;
            self.w.write_all(b"\x1b[m\x1b[K")
        } else {
            self.w.write_all(&[sep])
        }
    }

    /// Write the filename with a trailing separator (or NUL with -Z).
    fn filename_prefix(&mut self, name: &str, sep: u8) -> std::io::Result<()> {
        self.colored("35", name.as_bytes())?;
        if self.opts.null_after_name {
            self.w.write_all(&[0])
        } else {
            self.separator(sep)
        }
    }

    /// Write filename (if enabled), line number and byte offset prefixes.
    fn prefix(
        &mut self,
        show_filename: bool,
        name: &str,
        line_no: usize,
        offset: u64,
        sep: u8,
    ) -> std::io::Result<()> {
        if show_filename {
            self.filename_prefix(name, sep)?;
        }
        if self.opts.line_number {
            let s = line_no.to_string();
            self.colored("32", s.as_bytes())?;
            self.separator(sep)?;
        }
        if self.opts.byte_offset {
            let s = offset.to_string();
            self.colored("32", s.as_bytes())?;
            self.separator(sep)?;
        }
        Ok(())
    }

    fn content_with_highlight(&mut self, content: &[u8], matches: &[(usize, usize)]) -> std::io::Result<()> {
        if !self.opts.color || matches.is_empty() {
            return self.w.write_all(content);
        }
        let mut prev = 0usize;
        for &(s, e) in matches {
            if s < prev || e > content.len() || s >= e {
                continue;
            }
            self.w.write_all(&content[prev..s])?;
            self.colored("01;31", &content[s..e])?;
            prev = e;
        }
        self.w.write_all(&content[prev..])
    }

    fn group_separator(&mut self) -> std::io::Result<()> {
        if self.opts.no_group_separator {
            return Ok(());
        }
        let sep: Vec<u8> = match &self.opts.group_separator {
            Some(s) => s.clone(),
            None => b"--".to_vec(),
        };
        self.colored("36", &sep)?;
        self.w.write_all(b"\n")
    }
}

// ---------------------------------------------------------------------------
// Searcher
// ---------------------------------------------------------------------------

struct Searcher<'a> {
    opts: &'a Options,
    matcher: &'a Matcher,
    show_filename: bool,
    fs: &'a dyn wash_uucore::FileSystem,
    stdin: &'a mut dyn Read,
    printer: Printer<'a>,
    stderr: &'a mut dyn Write,
    delim: u8,
    matched_any: bool,
    had_error: bool,
    active_dirs: HashSet<PathBuf>,
    any_printed_global: bool,
}

impl Searcher<'_> {
    fn diagnostic(&mut self, msg: std::fmt::Arguments<'_>) {
        if !self.opts.no_messages {
            let _ = writeln!(self.stderr, "grep: {}", msg);
        }
    }

    fn is_selected(&self, line: &[u8]) -> bool {
        let raw = self.matcher.raw_match(line, self.opts);
        if self.opts.invert {
            !raw
        } else {
            raw
        }
    }

    fn stop_for_quiet(&mut self) -> bool {
        self.opts.quiet && self.matched_any
    }

    fn process_stdin(&mut self, display: &str) {
        let mut data = Vec::new();
        if let Err(e) = self.stdin.read_to_end(&mut data) {
            self.had_error = true;
            self.diagnostic(format_args!("-: {}", e));
            return;
        }
        self.search_data(display, &data);
    }

    fn process_operand(&mut self, display: &str, path: &Path) {
        let md = match self.fs.metadata(path) {
            Ok(m) => m,
            Err(e) => {
                self.had_error = true;
                self.diagnostic(format_args!("{}: {}", display, e));
                return;
            }
        };
        if md.is_dir() {
            let recurse = (self.opts.recursive && self.opts.dir_action != DirAction::Skip)
                || self.opts.dir_action == DirAction::Recurse;
            if recurse {
                self.walk_dir(path, display);
            } else if self.opts.dir_action == DirAction::Skip {
                // Explicitly skipped.
            } else {
                self.had_error = true;
                self.diagnostic(format_args!("{}: Is a directory", display));
            }
            return;
        }
        self.process_file(display, path);
    }

    fn process_file(&mut self, display: &str, path: &Path) {
        let mut data = Vec::new();
        match self.fs.open_read(path) {
            Ok(mut f) => {
                if let Err(e) = f.read_to_end(&mut data) {
                    self.had_error = true;
                    self.diagnostic(format_args!("{}: {}", display, e));
                    return;
                }
            }
            Err(e) => {
                self.had_error = true;
                self.diagnostic(format_args!("{}: {}", display, e));
                return;
            }
        }
        self.search_data(display, &data);
    }

    fn walk_dir(&mut self, dir_path: &Path, dir_display: &str) {
        // Cycle guard: refuse to descend into a directory that is already an
        // ancestor of the current traversal (symlink loops), while still
        // visiting the same real directory through different non-ancestor
        // paths as GNU -R does.
        let canon = self.fs.canonicalize(dir_path).ok();
        if let Some(c) = &canon {
            if !self.active_dirs.insert(c.clone()) {
                return;
            }
        }
        self.walk_dir_inner(dir_path, dir_display);
        if let Some(c) = canon {
            self.active_dirs.remove(&c);
        }
    }

    fn walk_dir_inner(&mut self, dir_path: &Path, dir_display: &str) {
        let mut entries = match self.fs.read_dir(dir_path) {
            Ok(e) => e,
            Err(e) => {
                self.had_error = true;
                self.diagnostic(format_args!("{}: {}", dir_display, e));
                return;
            }
        };
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        for entry in entries {
            if self.stop_for_quiet() {
                return;
            }
            let name = entry.name.to_string_lossy().into_owned();
            let child_display = if dir_display.ends_with('/') {
                format!("{}{}", dir_display, name)
            } else {
                format!("{}/{}", dir_display, name)
            };
            let child_path = entry.path.clone();
            // Determine type without following symlinks first.
            let lmd = match self.fs.symlink_metadata(&child_path) {
                Ok(m) => m,
                Err(e) => {
                    self.had_error = true;
                    self.diagnostic(format_args!("{}: {}", child_display, e));
                    continue;
                }
            };
            if lmd.is_symlink() {
                if !self.opts.deref_recursive {
                    // -r follows only command-line symlinks, never entries.
                    continue;
                }
                match self.fs.metadata(&child_path) {
                    Ok(target_md) => {
                        if target_md.is_dir() {
                            self.walk_dir(&child_path, &child_display);
                        } else {
                            self.process_file(&child_display, &child_path);
                        }
                    }
                    Err(e) => {
                        self.had_error = true;
                        self.diagnostic(format_args!("{}: {}", child_display, e));
                    }
                }
            } else if lmd.is_dir() {
                self.walk_dir(&child_path, &child_display);
            } else if lmd.is_file() {
                self.process_file(&child_display, &child_path);
            }
        }
    }

    fn find_first_selected(&self, lines: &[Line<'_>]) -> Option<usize> {
        if self.opts.max_count == Some(0) {
            return None;
        }
        for (i, line) in lines.iter().enumerate() {
            if self.is_selected(line.content) {
                return Some(i);
            }
        }
        None
    }

    fn selected_flags(&self, lines: &[Line<'_>]) -> Vec<bool> {
        let mut flags = vec![false; lines.len()];
        if self.opts.max_count == Some(0) {
            return flags;
        }
        let mut count = 0usize;
        for (i, line) in lines.iter().enumerate() {
            if let Some(m) = self.opts.max_count {
                if count >= m {
                    break;
                }
            }
            if self.is_selected(line.content) {
                flags[i] = true;
                count += 1;
            }
        }
        flags
    }

    fn count_selected(&self, lines: &[Line<'_>], stop_at_first: bool) -> usize {
        if self.opts.max_count == Some(0) {
            return 0;
        }
        let mut count = 0usize;
        for line in lines {
            if let Some(m) = self.opts.max_count {
                if count >= m {
                    break;
                }
            }
            if self.is_selected(line.content) {
                count += 1;
                if stop_at_first {
                    break;
                }
            }
        }
        count
    }

    fn search_data(&mut self, display: &str, data: &[u8]) {
        let binary = !self.opts.text && !self.opts.null_data && data.contains(&0);
        if binary && self.opts.ignore_binary {
            return;
        }
        let lines = split_lines(data, self.delim);

        // -q: stop at the first selected line and suppress all output.
        if self.opts.quiet {
            if self.find_first_selected(&lines).is_some() {
                self.matched_any = true;
            }
            return;
        }

        // -l / -L
        if self.opts.files_list != FileListMode::None {
            let has = self.find_first_selected(&lines).is_some();
            let list_it = match self.opts.files_list {
                FileListMode::WithMatches => has,
                FileListMode::WithoutMatch => !has,
                FileListMode::None => false,
            };
            if list_it {
                let mut name = display.as_bytes().to_vec();
                name.push(if self.opts.null_after_name { 0 } else { b'\n' });
                let _ = self.printer.w.write_all(&name);
                self.matched_any = true;
            }
            return;
        }

        // -c
        if self.opts.count {
            let n = self.count_selected(&lines, binary);
            if self.show_filename {
                let _ = self.printer.filename_prefix(display, b':');
            }
            let _ = write!(self.printer.w, "{}", n);
            let _ = self.printer.w.write_all(&[self.delim]);
            if n > 0 {
                self.matched_any = true;
            }
            return;
        }

        // -o
        if self.opts.only_matching {
            self.search_only_matching(display, &lines);
            return;
        }

        // Binary file (without -a/-z/-I): report at most one message.
        if binary {
            if self.find_first_selected(&lines).is_some() {
                let _ = self.printer.w.write_all(b"Binary file ");
                let _ = self.printer.w.write_all(display.as_bytes());
                let _ = self.printer.w.write_all(b" matches\n");
                self.matched_any = true;
            }
            return;
        }

        if self.opts.before_context > 0 || self.opts.after_context > 0 {
            self.search_with_context(display, &lines);
        } else {
            self.search_plain(display, &lines);
        }
    }

    fn search_plain(&mut self, display: &str, lines: &[Line<'_>]) {
        if self.opts.max_count == Some(0) {
            return;
        }
        let mut selected_count = 0usize;
        for line in lines {
            if let Some(m) = self.opts.max_count {
                if selected_count >= m {
                    break;
                }
            }
            if !self.is_selected(line.content) {
                continue;
            }
            selected_count += 1;
            self.matched_any = true;
            let _ = self.printer.prefix(
                self.show_filename,
                display,
                line.number,
                line.offset as u64,
                b':',
            );
            let matches = if self.opts.color && !self.opts.invert {
                self.matcher.find_all(line.content, self.opts)
            } else {
                Vec::new()
            };
            let _ = self.printer.content_with_highlight(line.content, &matches);
            if line.had_term {
                let _ = self.printer.w.write_all(&[self.delim]);
            }
        }
    }

    fn search_only_matching(&mut self, display: &str, lines: &[Line<'_>]) {
        if self.opts.max_count == Some(0) {
            return;
        }
        let mut selected_count = 0usize;
        for line in lines {
            if let Some(m) = self.opts.max_count {
                if selected_count >= m {
                    break;
                }
            }
            if !self.is_selected(line.content) {
                continue;
            }
            selected_count += 1;
            self.matched_any = true;
            if self.opts.invert {
                continue;
            }
            let matches = self.matcher.find_all(line.content, self.opts);
            for (s, e) in matches {
                let offset = line.offset as u64 + if self.opts.byte_offset { s as u64 } else { 0 };
                let _ = self
                    .printer
                    .prefix(self.show_filename, display, line.number, offset, b':');
                let _ = self.printer.colored("01;31", &line.content[s..e]);
                let _ = self.printer.w.write_all(&[self.delim]);
            }
        }
    }

    fn search_with_context(&mut self, display: &str, lines: &[Line<'_>]) {
        let flags = self.selected_flags(lines);
        let n = lines.len();
        let b = self.opts.before_context;
        let a = self.opts.after_context;
        let mut i = 0usize;
        while i < n {
            if !flags[i] {
                i += 1;
                continue;
            }
            // Build a hunk around this selected line, merging any later
            // selected line whose own hunk would touch or overlap it.
            let start = i.saturating_sub(b);
            let mut end = (i + a).min(n.saturating_sub(1));
            let mut next = i + 1;
            while next < n {
                while next < n && !flags[next] {
                    next += 1;
                }
                if next >= n {
                    break;
                }
                if next.saturating_sub(b) <= end.saturating_add(1) {
                    end = (next + a).min(n.saturating_sub(1));
                    next += 1;
                } else {
                    break;
                }
            }
            if self.any_printed_global {
                let _ = self.printer.group_separator();
            }
            for k in start..=end {
                let line = &lines[k];
                let is_match = flags[k];
                let sep = if is_match { b':' } else { b'-' };
                let _ = self.printer.prefix(
                    self.show_filename,
                    display,
                    line.number,
                    line.offset as u64,
                    sep,
                );
                let matches = if is_match && self.opts.color && !self.opts.invert {
                    self.matcher.find_all(line.content, self.opts)
                } else {
                    Vec::new()
                };
                let _ = self.printer.content_with_highlight(line.content, &matches);
                if line.had_term {
                    let _ = self.printer.w.write_all(&[self.delim]);
                }
            }
            self.any_printed_global = true;
            if self.stop_for_quiet() {
                return;
            }
            i = end + 1;
        }
    }
}

fn print_help(w: &mut dyn Write) -> std::io::Result<()> {
    write!(
        w,
        "Usage: grep [OPTION]... PATTERNS [FILE]...\n\
Search for PATTERNS in each FILE.\n\n\
  -e, --regexp=PATTERNS     use PATTERNS for matching\n\
  -f, --file=FILE           take PATTERNS from FILE\n\
  -E, --extended-regexp     PATTERNS are extended regular expressions\n\
  -F, --fixed-strings       PATTERNS are strings\n\
  -G, --basic-regexp        PATTERNS are basic regular expressions\n\
  -i, --ignore-case         ignore case distinctions\n\
  -v, --invert-match        select non-matching lines\n\
  -w, --word-regexp         match only whole words\n\
  -x, --line-regexp         match only whole lines\n\
  -o, --only-matching       show only nonempty parts of lines that match\n\
  -c, --count               print only a count of selected lines per FILE\n\
  -m, --max-count=NUM       stop after NUM selected lines\n\
  -q, --quiet, --silent     suppress all normal output\n\
  -s, --no-messages         suppress error messages\n\
  -n, --line-number         print line number with output lines\n\
  -b, --byte-offset         print the byte offset with output lines\n\
  -H, --with-filename       print file name with output lines\n\
  -h, --no-filename         suppress the file name prefix on output\n\
  -l, --files-with-matches  print only names of FILEs with selected lines\n\
  -L, --files-without-match print only names of FILEs with no selected lines\n\
  -Z, --null                print 0 byte after FILE name\n\
  -z, --null-data           a data line ends in 0 byte, not newline\n\
  -a, --text                equivalent to --binary-files=text\n\
  -I                        equivalent to --binary-files=without-match\n\
  -A, --after-context=NUM   print NUM lines of trailing context\n\
  -B, --before-context=NUM  print NUM lines of leading context\n\
  -C, --context=NUM         print NUM lines of output context\n\
      --group-separator=SEP use SEP on a separator line\n\
      --no-group-separator  use empty string as a group separator\n\
  -r, --recursive           recursively search directories\n\
  -R, --dereference-recursive  likewise, but follow all symlinks\n\
  -d, --directories=ACTION  how to handle directories; ACTION is\n\
                            'read', 'recurse' or 'skip'\n\
      --color[=WHEN]        highlight the matching strings\n\
  -a, --text                process a binary file as if it were text\n\
      --label=LABEL         use LABEL as the standard input file name prefix\n\
      --help                display this help and exit\n\
      --version             output version information and exit\n\n\
Exit status is 0 if any line is selected, 1 otherwise;\n\
if any error occurs, the exit status is 2.\n"
    )
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use wash_uucore::{run_tool, RealFs};

    fn invoke(args: &[&str], stdin: &[u8]) -> (i32, Vec<u8>, Vec<u8>) {
        let osargs: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut sin: &[u8] = stdin;
        let mut sout = Vec::new();
        let mut serr = Vec::new();
        let fs = RealFs;
        let cwd = std::env::current_dir().unwrap();
        let code = run_tool(
            "grep",
            &osargs,
            &mut sin,
            &mut sout,
            &mut serr,
            &fs,
            &cwd,
            crate::run,
        );
        let dbg = format!("{:?}", code);
        let n = dbg
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .next()
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        (n, sout, serr)
    }

    fn s(b: &[u8]) -> String {
        String::from_utf8_lossy(b).into_owned()
    }

    #[test]
    fn basic_matching_and_exit_codes() {
        let (c, out, _) = invoke(&["b"], b"abc\nxyz\nbcd\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"abc\nbcd\n");
        let (c, out, err) = invoke(&["zzz"], b"abc\n");
        assert_eq!(c, 1);
        assert!(out.is_empty());
        assert!(err.is_empty());
    }

    #[test]
    fn anchors_and_dot() {
        // BRE: ^ and $ are anchors at branch edges.
        let (_, out, _) = invoke(&["^a"], b"abc\nbac\n");
        assert_eq!(out, b"abc\n");
        let (_, out, _) = invoke(&["c$"], b"abc\ncba\n");
        assert_eq!(out, b"abc\n");
        let (_, out, _) = invoke(&["^a.c$"], b"abc\na c\nab\nac\n");
        assert_eq!(out, b"abc\na c\n");
        // $ in the middle of a BRE is literal.
        let (_, out, _) = invoke(&["a$b"], b"a$b\nab\n");
        assert_eq!(out, b"a$b\n");
        // ^ in the middle of a BRE is literal.
        let (_, out, _) = invoke(&["a^b"], b"a^b\nab\n");
        assert_eq!(out, b"a^b\n");
    }

    #[test]
    fn ignore_case_and_invert() {
        let (_, out, _) = invoke(&["-i", "hello"], b"Hello\nHELLO\nworld\n");
        assert_eq!(out, b"Hello\nHELLO\n");
        let (_, out, _) = invoke(&["-v", "a"], b"abc\nxyz\nbcd\n");
        assert_eq!(out, b"xyz\nbcd\n");
    }

    #[test]
    fn word_and_line_regexp() {
        let (_, out, _) = invoke(&["-w", "foo"], b"foo\nfoobar\nbar foo baz\nbarfoo\nfoo-bar\n");
        assert_eq!(out, b"foo\nbar foo baz\nfoo-bar\n");
        let (_, out, _) = invoke(&["-x", "foo"], b"foo\nfoobar\nfoo bar\n");
        assert_eq!(out, b"foo\n");
        // -x with alternation must anchor the whole alternation.
        let (_, out, _) = invoke(&["-E", "-x", "a|ab"], b"a\nab\nabc\n");
        assert_eq!(out, b"a\nab\n");
    }

    #[test]
    fn line_number_and_byte_offset() {
        let (_, out, _) = invoke(&["-n", "b"], b"abc\ndef\nbcd\n");
        assert_eq!(out, b"1:abc\n3:bcd\n");
        let (_, out, _) = invoke(&["-b", "b"], b"abc\ndef\nbcd\n");
        assert_eq!(out, b"0:abc\n8:bcd\n");
        let (_, out, _) = invoke(&["-n", "-b", "b"], b"abc\ndef\nbcd\n");
        assert_eq!(out, b"1:0:abc\n3:8:bcd\n");
    }

    #[test]
    fn multiple_patterns_with_e() {
        let (_, out, _) = invoke(&["-e", "foo", "-e", "bar"], b"foo\nbar\nbaz\n");
        assert_eq!(out, b"foo\nbar\n");
        // An empty pattern matches every line.
        let (_, out, _) = invoke(&["-e", ""], b"foo\n\nbar\n");
        assert_eq!(out, b"foo\n\nbar\n");
        // -e with pattern starting with a dash.
        let (_, out, _) = invoke(&["-e", "-x"], b"-x\nx\n");
        assert_eq!(out, b"-x\n");
    }

    #[test]
    fn pattern_file() {
        let dir = tempfile::tempdir().unwrap();
        let pf = dir.path().join("pats");
        std::fs::write(&pf, b"foo\n\nbar\n").unwrap();
        let (_, out, _) = invoke(&["-f", pf.to_str().unwrap()], b"foo\nbar\nbaz\n");
        // The empty pattern line matches everything.
        assert_eq!(out, b"foo\nbar\nbaz\n");
        std::fs::write(&pf, b"foo\nbar\n").unwrap();
        let (_, out, _) = invoke(&["-f", pf.to_str().unwrap()], b"foo\nbar\nbaz\n");
        assert_eq!(out, b"foo\nbar\n");
        // Empty pattern file matches nothing.
        std::fs::write(&pf, b"").unwrap();
        let (c, out, _) = invoke(&["-f", pf.to_str().unwrap()], b"foo\nbar\n");
        assert_eq!(c, 1);
        assert!(out.is_empty());
        // Missing pattern file is an error before searching.
        let missing = dir.path().join("missing");
        let (c, _, err) = invoke(&["-f", missing.to_str().unwrap()], b"foo\n");
        assert_eq!(c, 2);
        assert!(s(&err).contains("missing"));
    }

    #[test]
    fn missing_pattern_is_usage_error() {
        let (c, _, err) = invoke(&[], b"x\n");
        assert_eq!(c, 2);
        assert!(s(&err).contains("missing search pattern"));
    }

    #[test]
    fn fixed_strings() {
        let (_, out, _) = invoke(&["-F", "a.c"], b"abc\na.c\naxc\n");
        assert_eq!(out, b"a.c\n");
        let (_, out, _) = invoke(&["-F", "-e", "a+", "-e", "x[0]"], b"a+\nxa\naa\nx[0]\n");
        assert_eq!(out, b"a+\nx[0]\n");
        let (_, out, _) = invoke(&["-F", "-i", "AbC"], b"abc\nABC\n");
        assert_eq!(out, b"abc\nABC\n");
    }

    #[test]
    fn extended_regexp() {
        let (_, out, _) = invoke(&["-E", "a(b|c)+d"], b"ad\nabcbcd\nabd\nabxd\n");
        assert_eq!(out, b"abcbcd\nabd\n");
        let (_, out, _) = invoke(&["-E", "-x", "x{2,3}"], b"x\nxx\nxxx\nxxxx\n");
        assert_eq!(out, b"xx\nxxx\n");
        let (_, out, _) = invoke(&["-E", "^(foo|bar)$"], b"foo\nbar\nfoobar\n");
        assert_eq!(out, b"foo\nbar\n");
    }

    #[test]
    fn bre_translation_details() {
        // Grouping and quantifiers use backslash in BRE.
        let (_, out, _) = invoke(&["\\(ab\\)\\+"], b"ab\nabab\nababab\nb\n");
        assert_eq!(out, b"ab\nabab\nababab\n");
        // Intervals.
        let (_, out, _) = invoke(&["a\\{2,3\\}"], b"a\naa\naaa\naaaa\n");
        assert_eq!(out, b"aa\naaa\naaaa\n");
        // Unescaped ( ) { } | + ? are literals in BRE.
        let (_, out, _) = invoke(&["a(b)c"], b"abc\na(b)c\n");
        assert_eq!(out, b"a(b)c\n");
        let (_, out, _) = invoke(&["a+b"], b"a+b\naab\n");
        assert_eq!(out, b"a+b\n");
        let (_, out, _) = invoke(&["a|b"], b"a|b\na\nb\n");
        assert_eq!(out, b"a|b\n");
        let (_, out, _) = invoke(&["a?b"], b"a?b\nb\nab\n");
        assert_eq!(out, b"a?b\n");
        // Alternation with \|.
        let (_, out, _) = invoke(&["foo\\|bar"], b"foo\nbar\nbaz\n");
        assert_eq!(out, b"foo\nbar\n");
        // Leading * is literal.
        let (_, out, _) = invoke(&["*a"], b"*a\nxa\na\n");
        assert_eq!(out, b"*a\n");
        // GNU word boundaries.
        let (_, out, _) = invoke(&["\\<foo\\>"], b"foo\nfoobar\nbar foo baz\n");
        assert_eq!(out, b"foo\nbar foo baz\n");
    }

    #[test]
    fn invalid_regex_reports_error() {
        let (c, out, err) = invoke(&["["], b"x\n");
        assert_eq!(c, 2);
        assert!(out.is_empty());
        assert!(s(&err).starts_with("grep: [:"), "{}", s(&err));
        let (c, _, err) = invoke(&["-E", "(abc"], b"x\n");
        assert_eq!(c, 2);
        assert!(s(&err).starts_with("grep: (abc:"), "{}", s(&err));
    }

    #[test]
    fn back_references_are_rejected() {
        let (c, _, err) = invoke(&["\\(a\\)\\1"], b"aa\n");
        assert_eq!(c, 2);
        assert!(s(&err).contains("back references"), "{}", s(&err));
        let (c, _, err) = invoke(&["-E", "(a)\\1"], b"aa\n");
        assert_eq!(c, 2);
        assert!(s(&err).contains("back references"), "{}", s(&err));
    }

    #[test]
    fn max_count() {
        let (_, out, _) = invoke(&["-m", "2", "a"], b"a\na\na\na\n");
        assert_eq!(out, b"a\na\n");
        let (c, out, _) = invoke(&["-m", "0", "a"], b"a\n");
        assert_eq!(c, 1);
        assert!(out.is_empty());
        let (_, out, _) = invoke(&["-m2", "-v", "a"], b"x\na\nx\na\nx\n");
        assert_eq!(out, b"x\nx\n");
        let (_, out, _) = invoke(&["-m", "2", "-c", "a"], b"a\na\na\n");
        assert_eq!(out, b"2\n");
    }

    #[test]
    fn only_matching() {
        let (_, out, _) = invoke(&["-o", "[a-z]\\+"], b"ab12cd34ef\n");
        assert_eq!(out, b"ab\ncd\nef\n");
        let (_, out, _) = invoke(&["-o", "-i", "abc"], b"xxABCyyabc\n");
        assert_eq!(out, b"ABC\nabc\n");
        let (_, out, _) = invoke(&["-o", "-n", "-b", "b"], b"abc\ndef\nbcd\n");
        assert_eq!(out, b"1:1:b\n3:8:b\n");
        let (_, out, _) = invoke(&["-o", "-v", "a"], b"abc\nxyz\n");
        assert_eq!(out, b"");
        let (_, out, _) = invoke(&["-o", "-w", "foo"], b"foo foobar foo\n");
        assert_eq!(out, b"foo\nfoo\n");
        // Matches in one line each get their own output line.
        let (_, out, _) = invoke(&["-o", "aa"], b"aaaa\n");
        assert_eq!(out, b"aa\naa\n");
    }

    #[test]
    fn count_files_with_and_without_matches() {
        let (_, out, _) = invoke(&["-c", "a"], b"a\nb\na\n");
        assert_eq!(out, b"2\n");
        let (c, out, _) = invoke(&["-c", "z"], b"a\nb\n");
        assert_eq!(c, 1);
        assert_eq!(out, b"0\n");

        let (c, out, _) = invoke(&["-l", "a"], b"x\na\ny\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"(standard input)\n");
        let (c, out, _) = invoke(&["-l", "z"], b"x\n");
        assert_eq!(c, 1);
        assert!(out.is_empty());
        let (c, out, _) = invoke(&["-L", "a"], b"x\ny\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"(standard input)\n");
        let (c, out, _) = invoke(&["-L", "a"], b"x\na\n");
        assert_eq!(c, 1);
        assert!(out.is_empty());
        let (_, out, _) = invoke(&["-l", "-Z", "a"], b"a\n");
        assert_eq!(out, b"(standard input)\0");
    }

    #[test]
    fn multiple_files_prefixes_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("one.txt");
        let f2 = dir.path().join("two.txt");
        std::fs::write(&f1, b"apple\nbanana\n").unwrap();
        std::fs::write(&f2, b"banana\ncherry\napricot\n").unwrap();
        let p1 = f1.to_str().unwrap();
        let p2 = f2.to_str().unwrap();
        let (c, out, _) = invoke(&["an", p1, p2], b"");
        assert_eq!(c, 0);
        assert_eq!(s(&out), format!("{}:banana\n{}:banana\n", p1, p2));
        // -h suppresses filenames even with multiple files.
        let (_, out, _) = invoke(&["-h", "an", p1, p2], b"");
        assert_eq!(out, b"banana\nbanana\n");
        // -H forces filenames with a single file.
        let (_, out, _) = invoke(&["-H", "an", p1], b"");
        assert_eq!(s(&out), format!("{}:banana\n", p1));
        // -c with multiple files.
        let (_, out, _) = invoke(&["-c", "an", p1, p2], b"");
        assert_eq!(s(&out), format!("{}:1\n{}:1\n", p1, p2));
        // -l prints matching file names.
        let (_, out, _) = invoke(&["-l", "cherry", p1, p2], b"");
        assert_eq!(s(&out), format!("{}\n", p2));
        // Stdin label with -H.
        let (_, out, _) = invoke(&["-H", "--label=STDIN", "x"], b"x\n");
        assert_eq!(s(&out), "STDIN:x\n");
        // Stdin among multiple files uses (standard input).
        let (_, out, _) = invoke(&["x", p1, "-"], b"x\n");
        assert_eq!(s(&out), format!("(standard input):x\n"));
        // Missing file error, match in other file, exit 2.
        let missing = dir.path().join("missing.txt");
        let (c, out, err) = invoke(&["an", p1, missing.to_str().unwrap()], b"");
        assert_eq!(c, 2);
        assert_eq!(s(&out), format!("{}:banana\n", p1));
        assert!(s(&err).contains("missing.txt"));
        // -s suppresses the diagnostic but keeps exit status 2.
        let (c, _, err) = invoke(&["-s", "an", p1, missing.to_str().unwrap()], b"");
        assert_eq!(c, 2);
        assert!(err.is_empty());
    }

    #[test]
    fn quiet_mode() {
        let (c, out, _) = invoke(&["-q", "a"], b"b\na\n");
        assert_eq!(c, 0);
        assert!(out.is_empty());
        let (c, out, _) = invoke(&["-q", "z"], b"b\na\n");
        assert_eq!(c, 1);
        assert!(out.is_empty());
        // A match makes -q exit 0 even if another operand was an error.
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let (c, out, _err) = invoke(&["-q", "a", missing.to_str().unwrap(), "-"], b"a\n");
        assert_eq!(c, 0);
        assert!(out.is_empty());
        // Only an error: exit 2 and the diagnostic is still reported.
        let (c, out, err) = invoke(&["-q", "a", missing.to_str().unwrap()], b"a\n");
        assert_eq!(c, 2);
        assert!(out.is_empty());
        assert!(s(&err).contains("missing"));
    }

    #[test]
    fn context_after_before_and_combined() {
        let input = b"1\n2\n3\n4\n5\n6\n7\n8\n";
        let (_, out, _) = invoke(&["-A", "1", "3"], input);
        assert_eq!(out, b"3\n4\n");
        let (_, out, _) = invoke(&["-B", "1", "3"], input);
        assert_eq!(out, b"2\n3\n");
        let (_, out, _) = invoke(&["-C", "1", "3"], input);
        assert_eq!(out, b"2\n3\n4\n");
        let (_, out, _) = invoke(&["-A", "1", "-n", "3"], input);
        assert_eq!(s(&out), "3:3\n4-4\n");
        let (_, out, _) = invoke(&["-A", "1", "-b", "3"], input);
        assert_eq!(out, b"4:3\n6-4\n");
    }

    #[test]
    fn context_hunks_and_separators() {
        let input = b"a\nb\nc\nd\ne\nf\ng\n";
        let (_, out, _) = invoke(&["-C", "1", "a\\|e"], input);
        // BRE alternation needs \|; a and e: hunks [a,b] and [d,e,f], separated.
        assert_eq!(out, b"a\nb\n--\nd\ne\nf\n");
        let (_, out, _) = invoke(&["-C", "1", "--group-separator=###", "a\\|e"], input);
        assert_eq!(out, b"a\nb\n###\nd\ne\nf\n");
        let (_, out, _) = invoke(&["-C", "1", "--no-group-separator", "a\\|e"], input);
        assert_eq!(out, b"a\nb\nd\ne\nf\n");
        // Overlapping hunks merge without a separator.
        let (_, out, _) = invoke(&["-C", "1", "c\\|e"], b"a\nb\nc\nd\ne\nf\ng\n");
        assert_eq!(out, b"b\nc\nd\ne\nf\n");
        // With -v, unselected lines serve as context, so hunks that would
        // only be separated by a single context line merge.
        let (_, out, _) = invoke(&["-C", "1", "-v", "c"], b"a\nb\nc\nd\n");
        assert_eq!(out, b"a\nb\nc\nd\n");
        // Three lines that are neither matches nor context leave a real gap.
        let (_, out, _) = invoke(&["-C", "1", "a\\|d"], b"a\nx1\nx2\nx3\nd\n");
        assert_eq!(out, b"a\nx1\n--\nx3\nd\n");
    }

    #[test]
    fn context_across_files() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("f1");
        let f2 = dir.path().join("f2");
        std::fs::write(&f1, b"a\nb\n").unwrap();
        std::fs::write(&f2, b"c\nd\n").unwrap();
        let (_, out, _) = invoke(&["-A", "1", "a", f1.to_str().unwrap(), f2.to_str().unwrap()], b"");
        assert_eq!(s(&out), format!("{}:a\n{}-b\n", f1.to_str().unwrap(), f1.to_str().unwrap()));
        let (_, out, _) = invoke(&["-A", "1", "-e", "a", "-e", "c", f1.to_str().unwrap(), f2.to_str().unwrap()], b"");
        assert_eq!(s(&out), format!("{}:a\n{}-b\n--\n{}:c\n{}-d\n", f1.to_str().unwrap(), f1.to_str().unwrap(), f2.to_str().unwrap(), f2.to_str().unwrap()));
    }

    #[test]
    fn zero_terminated_records() {
        let (c, out, _) = invoke(&["-z", "b"], b"abc\0xyz\0bcd\0");
        assert_eq!(c, 0);
        assert_eq!(out, b"abc\0bcd\0");
        let (_, out, _) = invoke(&["-z", "-n", "b"], b"abc\0xyz\0bcd\0");
        assert_eq!(out, b"1:abc\x003:bcd\x00");
        // A record may contain newlines under -z.
        let (_, out, _) = invoke(&["-z", "a"], b"x\na\ny\0b\0");
        assert_eq!(out, b"x\na\ny\0");
    }

    #[test]
    fn binary_handling() {
        let (c, out, _) = invoke(&["b"], b"abc\x00def\nxyz\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"Binary file (standard input) matches\n");
        let (_, out, _) = invoke(&["-a", "b"], b"abc\x00def\nxyz\n");
        assert_eq!(out, b"abc\x00def\n");
        let (c, out, _) = invoke(&["-I", "b"], b"abc\x00def\n");
        assert_eq!(c, 1);
        assert!(out.is_empty());
        let (_, out, _) = invoke(&["-c", "b"], b"abc\x00def\nxyz\n");
        assert_eq!(out, b"1\n");
        // No match in binary file: exit 1 and no message.
        let (c, out, _) = invoke(&["zzz"], b"abc\x00def\n");
        assert_eq!(c, 1);
        assert!(out.is_empty());
        // Binary file on disk uses its name in the message.
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("bin");
        std::fs::write(&f, b"abc\x00def\n").unwrap();
        let (c, out, _) = invoke(&["b", f.to_str().unwrap()], b"");
        assert_eq!(c, 0);
        assert_eq!(s(&out), format!("Binary file {} matches\n", f.to_str().unwrap()));
    }

    #[test]
    fn color_output() {
        let (_, out, _) = invoke(&["--color=always", "-n", "-H", "b"], b"abc\n");
        let text = s(&out);
        assert!(text.contains("\x1b[32m\x1b[K1\x1b[m\x1b[K"), "{}", text);
        assert!(text.contains("\x1b[35m\x1b[K(standard input)\x1b[m\x1b[K"), "{}", text);
        assert!(text.contains("\x1b[01;31m\x1b[Kb\x1b[m\x1b[K"), "{}", text);
        let (_, out, _) = invoke(&["--color=never", "b"], b"abc\n");
        assert_eq!(out, b"abc\n");
        let (_, out, _) = invoke(&["--color", "b"], b"abc\n");
        assert_eq!(out, b"abc\n");
    }

    #[test]
    fn recursive_search_and_directory_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("b.txt"), b"needle in b\n").unwrap();
        std::fs::write(root.join("a.txt"), b"nothing\nneedle in a\n").unwrap();
        std::fs::write(root.join("sub/c.txt"), b"needle in c\n").unwrap();
        let (c, out, _) = invoke(&["-r", "needle", root.to_str().unwrap()], b"");
        assert_eq!(c, 0);
        let expected = format!(
            "{0}/a.txt:needle in a\n{0}/b.txt:needle in b\n{0}/sub/c.txt:needle in c\n",
            root.to_str().unwrap()
        );
        assert_eq!(s(&out), expected);
        // A directory without -r is an error.
        let (c, out, err) = invoke(&["needle", root.to_str().unwrap()], b"");
        assert_eq!(c, 2);
        assert!(out.is_empty());
        assert!(s(&err).contains("Is a directory"));
        // -d skip silently skips.
        let (c, out, err) = invoke(&["-d", "skip", "needle", root.to_str().unwrap()], b"");
        assert_eq!(c, 1);
        assert!(out.is_empty());
        assert!(err.is_empty());
        // -d recurse lists filenames.
        let (c, out, _) = invoke(&["-d", "recurse", "needle in c", root.to_str().unwrap()], b"");
        assert_eq!(c, 0);
        assert!(s(&out).contains(&format!("{}/sub/c.txt:needle in c\n", root.to_str().unwrap())));
        // -l with -r prints only file names.
        let (_, out, _) = invoke(&["-rl", "needle in c", root.to_str().unwrap()], b"");
        assert_eq!(s(&out), format!("{}/sub/c.txt\n", root.to_str().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn recursive_symlink_handling() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real/target.txt"), b"needle\n").unwrap();
        symlink(root.join("real"), root.join("link_dir")).unwrap();
        symlink(root.join("real/target.txt"), root.join("link_file")).unwrap();
        symlink(root.join("real"), root.join("real/loop")).unwrap();
        // -r does not follow symlinks inside the tree.
        let (c, out, _) = invoke(&["-r", "needle", root.to_str().unwrap()], b"");
        assert_eq!(c, 0);
        assert_eq!(s(&out), format!("{}/real/target.txt:needle\n", root.to_str().unwrap()));
        // -R follows symlinks but must not loop forever.
        let (c, out, _) = invoke(&["-R", "needle", root.to_str().unwrap()], b"");
        assert_eq!(c, 0);
        let text = s(&out);
        assert!(text.contains(&format!("{}/real/target.txt:needle\n", root.to_str().unwrap())));
        assert!(text.contains(&format!("{}/link_file:needle\n", root.to_str().unwrap())));
        assert!(text.contains(&format!("{}/link_dir/target.txt:needle\n", root.to_str().unwrap())));
        assert!(text.len() < 2000, "cycle guard failed: {}", text);
    }

    #[test]
    fn empty_and_unterminated_lines() {
        // Empty pattern matches empty lines and unterminated trailing lines.
        let (_, out, _) = invoke(&["-e", ""], b"a\n\nb");
        assert_eq!(out, b"a\n\nb");
        // Selected line without terminator keeps it that way.
        let (_, out, _) = invoke(&["b"], b"a\nb");
        assert_eq!(out, b"b");
    }

    #[test]
    fn invalid_utf8_input_is_handled() {
        let (c, out, _) = invoke(&["-F", "x"], b"a\xffbx\n\xffx\xfe\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"a\xffbx\n\xffx\xfe\n");
    }

    #[test]
    fn double_dash_and_dash_files() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f");
        std::fs::write(&f, b"-x\n").unwrap();
        let (_, out, _) = invoke(&["-H", "--", "-x", f.to_str().unwrap()], b"");
        assert_eq!(s(&out), format!("{}:-x\n", f.to_str().unwrap()));
    }

    #[test]
    fn help_and_version() {
        let (c, out, _) = invoke(&["--help"], b"");
        assert_eq!(c, 0);
        assert!(s(&out).contains("Usage: grep"));
        let (c, out, _) = invoke(&["--version"], b"");
        assert_eq!(c, 0);
        assert!(s(&out).contains("grep (wash)"));
    }
}
