//! Word expansion engine.
//!
//! Expansions run in bash order: brace expansion, tilde expansion, parameter /
//! command / arithmetic expansion (left to right), word splitting, pathname
//! expansion, and quote removal (implicit in the piece model).
//!
//! A word is first parsed into [`Piece`]s that preserve quoting provenance
//! and distinguish literal text from expansion results. Field splitting and
//! globbing then operate only on the appropriate pieces, which is what makes
//! `"$x"`, `$x`, `"$@"`, `""` and `$empty` behave differently.

use std::io::Read;
use std::sync::{Arc, Mutex};

use crate::arith::{self, ArithEnv};
use crate::ast::Word;
use crate::error::ShellError;
use crate::glob::{self, GlobOpts};
use crate::io::{InTarget, IoSet, OutTarget};
use crate::pattern::{escape_pattern_char, fnmatch, match_prefix, match_suffix};
use crate::state::{home_dir_for_user, home_dir_from_passwd, ShellState};

const MAX_DEPTH: usize = 64;

/// One expanded command argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedArg {
    pub value: String,
    /// True when any part of the argument came from quoted context. Used by
    /// the Windows path dialect contract to decide whether an argument may be
    /// rewritten.
    pub quoted: bool,
}

impl ExpandedArg {
    pub fn new(value: impl Into<String>, quoted: bool) -> Self {
        Self {
            value: value.into(),
            quoted,
        }
    }
}

/// Intermediate expansion pieces.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    /// Unquoted literal text (not subject to field splitting or globbing).
    Lit(String),
    /// Quoted literal text. Empty text still creates an empty field.
    LitQuoted(String),
    /// Unquoted expansion result: subject to field splitting and globbing.
    Exp(String),
    /// Quoted expansion result: no splitting/globbing; preserves empty fields.
    ExpQuoted(String),
    /// Field boundary produced by `"$@"` / `"${arr[@]}"`.
    Sep,
}

/// Tilde handling context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TildeMode {
    /// Tilde expands only at the very start of a word.
    StartOnly,
    /// Assignment context: tilde also expands after unquoted `:` and `=`.
    Assignment,
}

/// Internal word parsing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mode {
    tilde: TildeMode,
    heredoc: bool,
}

impl Mode {
    const NORMAL: Mode = Mode {
        tilde: TildeMode::StartOnly,
        heredoc: false,
    };
    const ASSIGNMENT: Mode = Mode {
        tilde: TildeMode::Assignment,
        heredoc: false,
    };
}

/// Expansion error helper carrying the word position.
fn err<T>(msg: impl Into<String>, word: &Word) -> Result<T, ShellError> {
    Err(ShellError::new(msg, word.span.line, word.span.column))
}

// ===========================================================================
// Public API
// ===========================================================================

/// Expand a list of words as command arguments: brace, tilde, parameters,
/// command substitution, arithmetic, field splitting, pathname expansion.
pub fn expand_words(state: &mut ShellState, words: &[Word]) -> Result<Vec<ExpandedArg>, ShellError> {
    let mut out = Vec::new();
    for word in words {
        out.extend(expand_word(state, word, 0)?);
    }
    Ok(out)
}

/// Expand one word into zero or more arguments.
pub fn expand_word(state: &mut ShellState, word: &Word, depth: usize) -> Result<Vec<ExpandedArg>, ShellError> {
    if depth > MAX_DEPTH {
        return err("expansion recursion limit exceeded", word);
    }
    let brace_variants = if state.options.braceexpand {
        brace_expand_word(&word.raw)
    } else {
        vec![word.raw.clone()]
    };
    let mut args = Vec::new();
    for raw in brace_variants {
        let chars: Vec<char> = raw.chars().collect();
        let mut pieces = Vec::new();
        let mut idx = 0usize;
        parse_range(state, &chars, &mut idx, chars.len(), Mode::NORMAL, false, &mut pieces, depth + 1)?;
        let fields = split_pieces(state, &pieces);
        for field in fields {
            args.extend(pathname_expand(state, field, word)?);
        }
    }
    Ok(args)
}

/// Expand a word in a single-word context (assignments, redirection targets,
/// `case` word, `for` variable, `[[ ]]` operands): no splitting or globbing.
pub fn expand_single(state: &mut ShellState, word: &Word) -> Result<String, ShellError> {
    expand_single_mode(state, word, Mode::NORMAL)
}

/// Expand an assignment value: tilde expands at the start and after unquoted
/// `:` and `=`, no splitting or globbing.
pub fn expand_assignment(state: &mut ShellState, word: &Word) -> Result<String, ShellError> {
    expand_single_mode(state, word, Mode::ASSIGNMENT)
}

fn expand_single_mode(state: &mut ShellState, word: &Word, mode: Mode) -> Result<String, ShellError> {
    let chars: Vec<char> = word.raw.chars().collect();
    let mut pieces = Vec::new();
    let mut idx = 0;
    parse_range(state, &chars, &mut idx, chars.len(), mode, false, &mut pieces, 0)?;
    Ok(pieces_to_string(&pieces))
}

fn pieces_to_string(pieces: &[Piece]) -> String {
    let mut s = String::new();
    for p in pieces {
        match p {
            Piece::Lit(t) | Piece::LitQuoted(t) | Piece::Exp(t) | Piece::ExpQuoted(t) => s.push_str(t),
            Piece::Sep => s.push(' '),
        }
    }
    s
}

/// Expand a here-document body (parameter, command and arithmetic expansion,
/// plus backslash escapes for `$`, `` ` ``, `\` and newline).
pub fn expand_heredoc(state: &mut ShellState, body: &str, line: usize, column: usize) -> Result<String, ShellError> {
    let chars: Vec<char> = body.chars().collect();
    let mut pieces = Vec::new();
    let mut i = 0;
    let mut literal = String::new();
    while i < chars.len() {
        match chars[i] {
            '\\' => {
                if i + 1 < chars.len() {
                    let next = chars[i + 1];
                    if matches!(next, '$' | '`' | '\\') {
                        literal.push(next);
                        i += 2;
                    } else if next == '\n' {
                        i += 2; // line continuation
                    } else {
                        literal.push('\\');
                        i += 1;
                    }
                } else {
                    literal.push('\\');
                    i += 1;
                }
            }
            '$' => {
                if !literal.is_empty() {
                    pieces.push(Piece::LitQuoted(std::mem::take(&mut literal)));
                }
                i = expand_dollar(state, &chars, i, true, &mut pieces, 1)?;
            }
            '`' => {
                if !literal.is_empty() {
                    pieces.push(Piece::LitQuoted(std::mem::take(&mut literal)));
                }
                let (content, next) = scan_backtick(&chars, i + 1, line, column)?;
                let result = run_command_sub(state, &content, line, column)?;
                pieces.push(Piece::ExpQuoted(result.0));
                state.last_status = result.1;
                state.last_cmdsub_status = Some(result.1);
                i = next;
            }
            c => {
                literal.push(c);
                i += 1;
            }
        }
    }
    if !literal.is_empty() {
        pieces.push(Piece::LitQuoted(literal));
    }
    Ok(pieces_to_string(&pieces))
}

/// Expand a word in pattern context (`case` patterns, `[[ == ]]` RHS):
/// characters from quoted pieces are escaped so they match literally.
pub fn expand_pattern_word(state: &mut ShellState, word: &Word) -> Result<String, ShellError> {
    expand_pattern_raw(state, &word.raw, word.span.line, word.span.column, 0)
}

fn expand_pattern_raw(state: &mut ShellState, raw: &str, line: usize, column: usize, depth: usize) -> Result<String, ShellError> {
    let variants = if state.options.braceexpand {
        brace_expand_word(raw)
    } else {
        vec![raw.to_string()]
    };
    // Pattern context takes the first brace variant (multiple alternatives
    // in a pattern are unusual; join semantics are not defined by POSIX).
    let raw = variants.into_iter().next().unwrap_or_default();
    let chars: Vec<char> = raw.chars().collect();
    let mut pieces = Vec::new();
    let mut idx = 0;
    parse_range(state, &chars, &mut idx, chars.len(), Mode::NORMAL, false, &mut pieces, depth + 1)
        .map_err(|e| ShellError::new(e.message, if e.line > 0 { e.line } else { line }, if e.column > 0 { e.column } else { column }))?;
    Ok(pieces_to_pattern(&pieces))
}

fn pieces_to_pattern(pieces: &[Piece]) -> String {
    let mut s = String::new();
    for p in pieces {
        match p {
            Piece::Lit(t) | Piece::Exp(t) => s.push_str(t),
            Piece::LitQuoted(t) | Piece::ExpQuoted(t) => {
                for c in t.chars() {
                    s.push_str(&escape_pattern_char(c));
                }
            }
            Piece::Sep => s.push(' '),
        }
    }
    s
}

/// Perform only parameter, command and arithmetic expansion on a string, with
/// no splitting/globbing and no brace expansion. Used for arithmetic source
/// text (e.g. `(( ... ))` bodies) and associative subscripts.
pub fn expand_text(state: &mut ShellState, raw: &str, line: usize, column: usize) -> Result<String, ShellError> {
    let chars: Vec<char> = raw.chars().collect();
    let mut pieces = Vec::new();
    let mut idx = 0;
    parse_range(state, &chars, &mut idx, chars.len(), Mode::NORMAL, false, &mut pieces, 0)
        .map_err(|e| ShellError::new(e.message, line, column))?;
    Ok(pieces_to_string(&pieces))
}

// ===========================================================================
// Arithmetic integration
// ===========================================================================

struct StateArith<'a> {
    state: &'a mut ShellState,
}

fn split_subscript_name(name: &str) -> Option<(&str, &str)> {
    let open = name.find('[')?;
    if !name.ends_with(']') {
        return None;
    }
    Some((&name[..open], &name[open + 1..name.len() - 1]))
}

impl ArithEnv for StateArith<'_> {
    fn get(&mut self, name: &str) -> Option<String> {
        if let Some((base, idx)) = split_subscript_name(name) {
            if self.state.var_is_assoc(base) {
                return self.state.get_assoc_element(base, idx);
            }
            let i: i64 = idx.parse().ok()?;
            return self.state.get_indexed_element(base, i);
        }
        if let Some(s) = self.state.special_var(name) {
            return Some(s);
        }
        self.state.get_var(name)
    }

    fn set(&mut self, name: &str, value: i64) {
        let text = value.to_string();
        if let Some((base, idx)) = split_subscript_name(name) {
            if self.state.var_is_assoc(base) {
                let _ = self.state.set_assoc(base, idx, &text, false);
            } else {
                let i: i64 = idx.parse().unwrap_or(0);
                let _ = self.state.set_indexed(base, i, &text, false);
            }
        } else {
            let _ = self.state.set_var(name, text);
        }
    }
}

/// Evaluate an arithmetic expression against the shell state.
pub fn eval_arith(state: &mut ShellState, expr: &str) -> Result<i64, ShellError> {
    let mut env = StateArith { state };
    arith::eval(expr, &mut env).map_err(|e| ShellError::simple(e.message))
}

/// Expand parameter/command/arithmetic references inside arithmetic source
/// and evaluate it.
fn eval_arith_text(state: &mut ShellState, raw: &str, line: usize, column: usize) -> Result<i64, ShellError> {
    let expanded = expand_text(state, raw, line, column)?;
    eval_arith(state, &expanded).map_err(|e| ShellError::new(e.message, line, column))
}

// ===========================================================================
// Brace expansion
// ===========================================================================

/// Brace-expand a raw word. Returns the original word unchanged when no valid
/// brace expansion exists.
pub fn brace_expand_word(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    brace_expand_into(raw, 0, &mut out);
    if out.is_empty() {
        out.push(raw.to_string());
    }
    out
}

const MAX_BRACE_RESULTS: usize = 100_000;

fn brace_expand_into(raw: &str, depth: usize, out: &mut Vec<String>) {
    if out.len() >= MAX_BRACE_RESULTS || depth > 32 {
        out.push(raw.to_string());
        return;
    }
    let chars: Vec<char> = raw.chars().collect();
    let protected = brace_protection_mask(&chars);

    // Find the first unprotected '{' that has a valid expansion.
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '{' && !protected[i] {
            if let Some(close) = find_matching_brace(&chars, &protected, i) {
                let prefix: String = chars[..i].iter().collect();
                let body: Vec<char> = chars[i + 1..close].to_vec();
                let suffix: String = chars[close + 1..].iter().collect();
                // Comma alternatives at top level of the body.
                let alts = split_unprotected(&chars, &protected, i + 1, close, ',');
                if alts.len() >= 2 {
                    for (s, e) in alts {
                        let alt: String = chars[s..e].iter().collect();
                        let candidate = format!("{}{}{}", prefix, alt, suffix);
                        brace_expand_into(&candidate, depth + 1, out);
                        if out.len() >= MAX_BRACE_RESULTS {
                            return;
                        }
                    }
                    return;
                }
                // Sequence expression `a..b` or `a..b..step`.
                if let Some(items) = expand_sequence(&body) {
                    let mut produced = false;
                    for item in items {
                        let candidate = format!("{}{}{}", prefix, item, suffix);
                        produced = true;
                        brace_expand_into(&candidate, depth + 1, out);
                        if out.len() >= MAX_BRACE_RESULTS {
                            return;
                        }
                    }
                    if produced {
                        return;
                    }
                }
            }
        }
        i += 1;
    }
    out.push(raw.to_string());
}

/// Mark characters that brace expansion must not touch: inside single/double
/// quotes, ANSI-C strings, backslash escapes, or `${...}`.
fn brace_protection_mask(chars: &[char]) -> Vec<bool> {
    let n = chars.len();
    let mut mask = vec![false; n];
    let mut i = 0;
    while i < n {
        match chars[i] {
            '\'' => {
                let start = i;
                i += 1;
                while i < n && chars[i] != '\'' {
                    i += 1;
                }
                let end = (i + 1).min(n);
                for m in mask.iter_mut().take(end).skip(start) {
                    *m = true;
                }
                i = end;
            }
            '"' => {
                let start = i;
                i += 1;
                while i < n {
                    if chars[i] == '\\' && i + 1 < n {
                        i += 2;
                        continue;
                    }
                    if chars[i] == '"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                let end = i.min(n);
                for m in mask.iter_mut().take(end).skip(start) {
                    *m = true;
                }
            }
            '\\' => {
                mask[i] = true;
                if i + 1 < n {
                    mask[i + 1] = true;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '$' if i + 1 < n && chars[i + 1] == '{' => {
                let start = i;
                // Find the matching '}'.
                let mut j = i + 2;
                let mut depth = 1usize;
                while j < n && depth > 0 {
                    match chars[j] {
                        '\\' => j += 2,
                        '\'' => {
                            j += 1;
                            while j < n && chars[j] != '\'' {
                                j += 1;
                            }
                            j += 1;
                        }
                        '"' => {
                            j += 1;
                            while j < n && chars[j] != '"' {
                                if chars[j] == '\\' {
                                    j += 1;
                                }
                                j += 1;
                            }
                            j += 1;
                        }
                        '{' => {
                            depth += 1;
                            j += 1;
                        }
                        '}' => {
                            depth -= 1;
                            j += 1;
                        }
                        _ => j += 1,
                    }
                }
                let end = j.min(n);
                for m in mask.iter_mut().take(end).skip(start) {
                    *m = true;
                }
                i = end;
            }
            '$' if i + 1 < n && chars[i + 1] == '\'' => {
                let start = i;
                let mut j = i + 2;
                while j < n {
                    if chars[j] == '\\' {
                        j += 2;
                    } else if chars[j] == '\'' {
                        j += 1;
                        break;
                    } else {
                        j += 1;
                    }
                }
                let end = j.min(n);
                for m in mask.iter_mut().take(end).skip(start) {
                    *m = true;
                }
                i = end;
            }
            _ => i += 1,
        }
    }
    mask
}

fn find_matching_brace(chars: &[char], protected: &[bool], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < chars.len() {
        if !protected[i] {
            if chars[i] == '{' {
                depth += 1;
            } else if chars[i] == '}' {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
        }
        i += 1;
    }
    None
}

/// Split chars in `[start, end)` at unprotected occurrences of `sep`.
fn split_unprotected(chars: &[char], protected: &[bool], start: usize, end: usize, sep: char) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut seg_start = start;
    for i in start..end {
        if protected[i] {
            continue;
        }
        match chars[i] {
            '{' => depth += 1,
            '}' => depth -= 1,
            c if c == sep && depth == 0 => {
                out.push((seg_start, i));
                seg_start = i + 1;
            }
            _ => {}
        }
    }
    out.push((seg_start, end));
    out
}

fn expand_sequence(body: &[char]) -> Option<Vec<String>> {
    let protected = brace_protection_mask(body);
    let mut pieces: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    let mut had_sep = false;
    while i < body.len() {
        if !protected[i] && body[i] == '.' && i + 1 < body.len() && !protected[i + 1] && body[i + 1] == '.' {
            pieces.push(std::mem::take(&mut cur));
            had_sep = true;
            i += 2;
        } else {
            cur.push(body[i]);
            i += 1;
        }
    }
    pieces.push(cur);
    if !had_sep || !(2..=3).contains(&pieces.len()) {
        return None;
    }
    let step: i64 = if pieces.len() == 3 {
        let s = pieces[2].trim();
        if s.is_empty() {
            return None;
        }
        match s.parse::<i64>() {
            Ok(0) | Err(_) => return None,
            Ok(n) => n.abs(),
        }
    } else {
        1
    };
    let a = pieces[0].clone();
    let b = pieces[1].clone();
    // Numeric range?
    if let (Ok(start), Ok(end)) = (a.parse::<i64>(), b.parse::<i64>()) {
        // Preserve leading-zero padding if either endpoint is padded.
        let width = zero_pad_width(&a).max(zero_pad_width(&b));
        let mut out = Vec::new();
        let descending = start > end;
        let mut cur = start;
        let mut count = 0usize;
        loop {
            if count > MAX_BRACE_RESULTS {
                return None;
            }
            count += 1;
            if width > 0 {
                if cur < 0 {
                    out.push(format!("-{:0width$}", -cur, width = width));
                } else {
                    out.push(format!("{:0width$}", cur, width = width));
                }
            } else {
                out.push(cur.to_string());
            }
            if descending {
                if cur - step < end {
                    break;
                }
                cur -= step;
            } else {
                if cur + step > end {
                    break;
                }
                cur += step;
            }
        }
        if !out.is_empty() {
            return Some(out);
        }
        return None;
    }
    // Character range?
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    if a_chars.len() == 1 && b_chars.len() == 1 && a_chars[0].is_ascii_alphabetic() && b_chars[0].is_ascii_alphabetic() {
        let start = a_chars[0] as u32;
        let end = b_chars[0] as u32;
        let mut out = Vec::new();
        if start <= end {
            let mut c = start;
            while c <= end {
                if let Some(ch) = char::from_u32(c) {
                    out.push(ch.to_string());
                }
                c += step as u32;
            }
        } else {
            let mut c = start as i64;
            let e = end as i64;
            while c >= e {
                if let Some(ch) = char::from_u32(c as u32) {
                    out.push(ch.to_string());
                }
                c -= step;
            }
        }
        if !out.is_empty() {
            return Some(out);
        }
    }
    None
}

fn zero_pad_width(s: &str) -> usize {
    let t = s.strip_prefix('-').unwrap_or(s);
    if t.len() > 1 && t.starts_with('0') && t.chars().all(|c| c.is_ascii_digit()) {
        t.len()
    } else {
        0
    }
}

// ===========================================================================
// Word parsing into pieces
// ===========================================================================

fn parse_range(
    state: &mut ShellState,
    chars: &[char],
    i: &mut usize,
    end: usize,
    mode: Mode,
    in_dquote: bool,
    out: &mut Vec<Piece>,
    depth: usize,
) -> Result<(), ShellError> {
    let mut literal = String::new();
    // Tracks the last unquoted character for assignment tilde expansion.
    let mut prev_unquoted: Option<char> = if *i == 0 { None } else { Some('\0') };
    let mut at_start = *i == 0;
    let flush_lit = |literal: &mut String, out: &mut Vec<Piece>| {
        if !literal.is_empty() {
            if in_dquote {
                out.push(Piece::LitQuoted(std::mem::take(literal)));
            } else {
                out.push(Piece::Lit(std::mem::take(literal)));
            }
        }
    };
    while *i < end {
        let c = chars[*i];
        match c {
            '\'' if !in_dquote && !mode.heredoc => {
                flush_lit(&mut literal, out);
                *i += 1;
                let mut content = String::new();
                let mut closed = false;
                while *i < end {
                    if chars[*i] == '\'' {
                        *i += 1;
                        closed = true;
                        break;
                    }
                    content.push(chars[*i]);
                    *i += 1;
                }
                if !closed {
                    return Err(ShellError::simple("unexpected EOF while looking for matching `''"));
                }
                out.push(Piece::LitQuoted(content));
                prev_unquoted = None;
                at_start = false;
            }
            '"' if !in_dquote && !mode.heredoc => {
                flush_lit(&mut literal, out);
                *i += 1;
                let start_len = out.len();
                let saw_at = parse_dquote(state, chars, i, end, out, depth)?;
                if out.len() == start_len && !saw_at {
                    out.push(Piece::LitQuoted(String::new()));
                }
                prev_unquoted = None;
                at_start = false;
            }
            '\\' if !mode.heredoc => {
                flush_lit(&mut literal, out);
                *i += 1;
                if *i < end {
                    let next = chars[*i];
                    if next != '\n' {
                        if in_dquote {
                            out.push(Piece::LitQuoted(next.to_string()));
                        } else {
                            out.push(Piece::LitQuoted(next.to_string()));
                        }
                    }
                    *i += 1;
                } else {
                    out.push(Piece::LitQuoted("\\".to_string()));
                }
                prev_unquoted = None;
                at_start = false;
            }
            '`' => {
                flush_lit(&mut literal, out);
                let (content, next) = scan_backtick(chars, *i + 1, 0, 0)?;
                let content = if in_dquote {
                    unescape_backtick_dquote(&content)
                } else {
                    unescape_backtick(&content)
                };
                let (res, status) = run_command_sub(state, &content, 0, 0)?;
                state.last_status = status;
                state.last_cmdsub_status = Some(status);
                out.push(if in_dquote { Piece::ExpQuoted(res) } else { Piece::Exp(res) });
                *i = next;
                prev_unquoted = None;
                at_start = false;
            }
            '$' => {
                flush_lit(&mut literal, out);
                let start_len = out.len();
                let new_i = expand_dollar(state, chars, *i, in_dquote, out, depth + 1)?;
                if out.len() == start_len && in_dquote {
                    // Expanding an empty quoted value still produces an empty
                    // piece; expand_dollar handles that, but guard anyway.
                }
                *i = new_i;
                prev_unquoted = None;
                at_start = false;
            }
            '~' if !in_dquote && !mode.heredoc && tilde_allowed(mode, at_start, prev_unquoted) => {
                flush_lit(&mut literal, out);
                let (expanded, next) = tilde_expand(state, chars, *i, end, mode);
                match expanded {
                    Some(text) => {
                        out.push(Piece::LitQuoted(text));
                        *i = next;
                    }
                    None => {
                        literal.push('~');
                        *i += 1;
                    }
                }
                prev_unquoted = None;
                at_start = false;
            }
            other => {
                literal.push(other);
                prev_unquoted = Some(other);
                at_start = false;
                *i += 1;
            }
        }
    }
    flush_lit(&mut literal, out);
    Ok(())
}

fn tilde_allowed(mode: Mode, at_start: bool, prev: Option<char>) -> bool {
    match mode.tilde {
        TildeMode::StartOnly => at_start,
        TildeMode::Assignment => at_start || matches!(prev, Some(':') | Some('=')),
    }
}

fn tilde_expand(state: &mut ShellState, chars: &[char], tilde_pos: usize, end: usize, mode: Mode) -> (Option<String>, usize) {
    let mut i = tilde_pos + 1;
    let mut prefix = String::new();
    while i < end {
        let c = chars[i];
        if c == '/' || (mode.tilde == TildeMode::Assignment && c == ':') {
            break;
        }
        prefix.push(c);
        i += 1;
    }
    let resolved = if prefix.is_empty() {
        state
            .get_var("HOME")
            .or_else(|| home_dir_from_passwd())
    } else if prefix == "+" {
        Some(state.cwd.to_string_lossy().into_owned())
    } else if prefix == "-" {
        state.oldpwd.as_ref().map(|p| p.to_string_lossy().into_owned())
    } else if prefix.chars().all(|c| c.is_ascii_digit()) {
        let n: usize = prefix.parse().unwrap_or(0);
        if n == 0 {
            Some(state.cwd.to_string_lossy().into_owned())
        } else {
            // dirs +N: N entries from the top of the stack counting cwd as 0.
            let mut stack = vec![state.cwd.clone()];
            for d in state.dir_stack.iter().rev() {
                stack.push(d.clone());
            }
            stack.get(n).map(|p| p.to_string_lossy().into_owned())
        }
    } else {
        home_dir_for_user(&prefix)
    };
    match resolved {
        Some(home) => (Some(home), i),
        None => (None, tilde_pos + 1),
    }
}

fn parse_dquote(
    state: &mut ShellState,
    chars: &[char],
    i: &mut usize,
    end: usize,
    out: &mut Vec<Piece>,
    depth: usize,
) -> Result<bool, ShellError> {
    let mut literal = String::new();
    let mut saw_at = false;
    let flush = |literal: &mut String, out: &mut Vec<Piece>| {
        if !literal.is_empty() {
            out.push(Piece::LitQuoted(std::mem::take(literal)));
        }
    };
    while *i < end {
        let c = chars[*i];
        match c {
            '"' => {
                flush(&mut literal, out);
                *i += 1;
                return Ok(saw_at);
            }
            '\\' => {
                if *i + 1 < end {
                    let next = chars[*i + 1];
                    match next {
                        '\n' => {
                            *i += 2;
                        }
                        '$' | '`' | '"' | '\\' => {
                            literal.push(next);
                            *i += 2;
                        }
                        _ => {
                            literal.push('\\');
                            literal.push(next);
                            *i += 2;
                        }
                    }
                } else {
                    literal.push('\\');
                    *i += 1;
                }
            }
            '`' => {
                flush(&mut literal, out);
                let (content, next) = scan_backtick(chars, *i + 1, 0, 0)?;
                let content = unescape_backtick_dquote(&content);
                let (res, status) = run_command_sub(state, &content, 0, 0)?;
                state.last_status = status;
                state.last_cmdsub_status = Some(status);
                out.push(Piece::ExpQuoted(res));
                *i = next;
            }
            '$' => {
                flush(&mut literal, out);
                let before = out.len();
                let dollar_pos = *i;
                *i = expand_dollar(state, chars, *i, true, out, depth + 1)?;
                if out.len() == before && is_at_style_expansion(chars, dollar_pos, end) {
                    saw_at = true;
                }
            }
            other => {
                literal.push(other);
                *i += 1;
            }
        }
    }
    Err(ShellError::simple("unexpected EOF while looking for matching `\"'"))
}

/// True if the expansion starting at `chars[dollar]` is an at-style
/// expansion (`$@`, `${@}`, `${arr[@]}`, `${!arr[@]}`) which expands to zero
/// fields when empty, even inside double quotes.
fn is_at_style_expansion(chars: &[char], dollar: usize, end: usize) -> bool {
    if dollar + 1 >= end {
        return false;
    }
    if chars[dollar + 1] == '@' {
        return true;
    }
    if chars[dollar + 1] != '{' {
        return false;
    }
    let slice: Vec<char> = chars[dollar + 2..end].to_vec();
    let Ok((inner, _)) = scan_brace_param(&slice, 0) else {
        return false;
    };
    let trimmed = inner.trim_start_matches('!');
    if trimmed == "@" || trimmed.starts_with('@') && (trimmed.len() == 1 || matches!(trimmed.chars().nth(1), Some(':'))) {
        return true;
    }
    // `${arr[@]...}` or `${#arr[@]}`
    let base = trimmed.split([':', '-', '+', '=', '?', '#', '%', '/']).next().unwrap_or("");
    base.ends_with("[@]") || base == "[@]" || base.ends_with("[@]")
}

/// Scan a backtick substitution starting after the opening backtick.
/// Returns the raw content and the index just past the closing backtick.
fn scan_backtick(chars: &[char], start: usize, line: usize, column: usize) -> Result<(String, usize), ShellError> {
    let mut content = String::new();
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                content.push('\\');
                content.push(chars[i + 1]);
                i += 2;
            }
            '`' => return Ok((content, i + 1)),
            c => {
                content.push(c);
                i += 1;
            }
        }
    }
    Err(ShellError::new("unexpected EOF while looking for matching ``'`", line, column))
}

fn unescape_backtick(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], '$' | '`' | '\\') {
            out.push(chars[i + 1]);
            i += 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn unescape_backtick_dquote(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && matches!(chars[i + 1], '$' | '`' | '\\' | '"') {
            out.push(chars[i + 1]);
            i += 2;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

// ===========================================================================
// `$` expansions
// ===========================================================================

/// Expand starting at a `$`. Returns the index after the construct.
fn expand_dollar(
    state: &mut ShellState,
    chars: &[char],
    i: usize,
    quoted: bool,
    out: &mut Vec<Piece>,
    depth: usize,
) -> Result<usize, ShellError> {
    if depth > MAX_DEPTH {
        return Err(ShellError::simple("expansion recursion limit exceeded"));
    }
    let n = chars.len();
    let next = chars.get(i + 1).copied();
    match next {
        None => {
            out.push(if quoted { Piece::LitQuoted("$".into()) } else { Piece::Lit("$".into()) });
            Ok(i + 1)
        }
        Some('\'') if !quoted => {
            // ANSI-C quoting: $'...'
            let mut j = i + 2;
            let mut raw = String::new();
            let mut closed = false;
            while j < n {
                if chars[j] == '\\' && j + 1 < n {
                    raw.push('\\');
                    raw.push(chars[j + 1]);
                    j += 2;
                } else if chars[j] == '\'' {
                    j += 1;
                    closed = true;
                    break;
                } else {
                    raw.push(chars[j]);
                    j += 1;
                }
            }
            if !closed {
                return Err(ShellError::simple("unexpected EOF while looking for matching `''"));
            }
            out.push(Piece::LitQuoted(decode_ansi_c(&raw)));
            Ok(j)
        }
        Some('"') if !quoted => {
            // $"..." — same semantics as "...".
            let mut j = i + 2;
            let start_len = out.len();
            let saw_at = parse_dquote(state, chars, &mut j, n, out, depth + 1)?;
            if out.len() == start_len && !saw_at {
                out.push(Piece::LitQuoted(String::new()));
            }
            Ok(j)
        }
        Some('(') => {
            if chars.get(i + 2) == Some(&'(') {
                let (inner, end) = scan_arith_inner(chars, i + 3)?;
                let value = eval_arith_text(state, &inner, 0, 0)?;
                out.push(if quoted { Piece::ExpQuoted(value.to_string()) } else { Piece::Exp(value.to_string()) });
                Ok(end)
            } else {
                let (inner, end) = scan_cmd_sub(chars, i + 2)?;
                let (res, status) = run_command_sub(state, &inner, 0, 0)?;
                state.last_status = status;
                state.last_cmdsub_status = Some(status);
                out.push(if quoted { Piece::ExpQuoted(res) } else { Piece::Exp(res) });
                Ok(end)
            }
        }
        Some('{') => {
            let (inner, end) = scan_brace_param(chars, i + 2)?;
            eval_brace_param(state, &inner, quoted, out, depth + 1)?;
            Ok(end)
        }
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {
            let mut j = i + 1;
            let mut name = String::new();
            while j < n && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                name.push(chars[j]);
                j += 1;
            }
            let pref = ParamRef { name, index: None };
            emit_plain_param(state, &pref, quoted, out, depth + 1)?;
            Ok(j)
        }
        Some(c) if c.is_ascii_digit() => {
            let pref = ParamRef { name: c.to_string(), index: None };
            emit_plain_param(state, &pref, quoted, out, depth + 1)?;
            Ok(i + 2)
        }
        Some(c) if matches!(c, '@' | '*' | '?' | '$' | '!' | '#' | '-' | '_') => {
            let pref = ParamRef { name: c.to_string(), index: None };
            emit_plain_param(state, &pref, quoted, out, depth + 1)?;
            Ok(i + 2)
        }
        Some(_) => {
            out.push(if quoted { Piece::LitQuoted("$".into()) } else { Piece::Lit("$".into()) });
            Ok(i + 1)
        }
    }
}

/// Decode ANSI-C quoting escapes (`$'...'`).
pub fn decode_ansi_c(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '\\' || i + 1 >= chars.len() {
            let mut buf = [0u8; 4];
            out.extend_from_slice(chars[i].encode_utf8(&mut buf).as_bytes());
            i += 1;
            continue;
        }
        i += 1;
        let c = chars[i];
        i += 1;
        match c {
            'a' => out.push(0x07),
            'b' => out.push(0x08),
            'e' | 'E' => out.push(0x1b),
            'f' => out.push(0x0c),
            'n' => out.push(b'\n'),
            'r' => out.push(b'\r'),
            't' => out.push(b'\t'),
            'v' => out.push(0x0b),
            '\\' => out.push(b'\\'),
            '\'' => out.push(b'\''),
            '"' => out.push(b'"'),
            '?' => out.push(b'?'),
            '0'..='7' => {
                let mut val = (c as u32) - ('0' as u32);
                let mut k = 1;
                while k < 3 && i < chars.len() && ('0'..='7').contains(&chars[i]) {
                    val = val * 8 + (chars[i] as u32 - '0' as u32);
                    i += 1;
                    k += 1;
                }
                out.push(val as u8);
            }
            'x' => {
                let mut val = 0u32;
                let mut k = 0;
                while k < 2 && i < chars.len() {
                    if let Some(d) = chars[i].to_digit(16) {
                        val = val * 16 + d;
                        i += 1;
                        k += 1;
                    } else {
                        break;
                    }
                }
                out.push(val as u8);
            }
            'u' | 'U' => {
                let max = if c == 'u' { 4 } else { 8 };
                let mut val = 0u32;
                let mut k = 0;
                while k < max && i < chars.len() {
                    if let Some(d) = chars[i].to_digit(16) {
                        val = val * 16 + d;
                        i += 1;
                        k += 1;
                    } else {
                        break;
                    }
                }
                if let Some(ch) = char::from_u32(val) {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
            }
            'c' => {
                // \cX produces control character.
                if i < chars.len() {
                    let x = chars[i];
                    i += 1;
                    let ctrl = (x as u32) & 0x1f;
                    out.push(ctrl as u8);
                }
            }
            other => {
                out.push(b'\\');
                let mut buf = [0u8; 4];
                out.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    match String::from_utf8(out.clone()) {
        Ok(s) => s,
        Err(_) => out.iter().map(|&b| b as char).collect(),
    }
}

fn scan_arith_inner(chars: &[char], start: usize) -> Result<(String, usize), ShellError> {
    let mut buf = String::new();
    let mut depth = 0usize;
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '(' => {
                depth += 1;
                buf.push('(');
                i += 1;
            }
            ')' if depth == 0 => {
                if chars.get(i + 1) == Some(&')') {
                    return Ok((buf, i + 2));
                }
                buf.push(')');
                i += 2.min(chars.len() - i);
            }
            ')' => {
                depth -= 1;
                buf.push(')');
                i += 1;
            }
            '\'' => {
                buf.push('\'');
                i += 1;
                while i < chars.len() {
                    buf.push(chars[i]);
                    if chars[i] == '\'' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '"' => {
                buf.push('"');
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        buf.push(chars[i]);
                        buf.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    buf.push(chars[i]);
                    if chars[i] == '"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '\\' if i + 1 < chars.len() => {
                buf.push(chars[i]);
                buf.push(chars[i + 1]);
                i += 2;
            }
            '$' if chars.get(i + 1) == Some(&'(') && chars.get(i + 2) == Some(&'(') => {
                // Nested arithmetic in arithmetic: keep and skip to its `))`.
                let (inner, end) = scan_arith_inner(chars, i + 3)?;
                buf.push_str("$((");
                buf.push_str(&inner);
                buf.push_str("))");
                i = end;
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                let (inner, end) = scan_cmd_sub(chars, i + 2)?;
                buf.push_str("$(");
                buf.push_str(&inner);
                buf.push(')');
                i = end;
            }
            '$' if chars.get(i + 1) == Some(&'{') => {
                let (inner, end) = scan_brace_param(chars, i + 2)?;
                buf.push_str("${");
                buf.push_str(&inner);
                buf.push('}');
                i = end;
            }
            c => {
                buf.push(c);
                i += 1;
            }
        }
    }
    Err(ShellError::simple("unexpected EOF while looking for matching `))'"))
}

/// Scan a `$(...)` body starting after `$(`. Returns inner text and index
/// after the closing `)`.
fn scan_cmd_sub(chars: &[char], start: usize) -> Result<(String, usize), ShellError> {
    let mut buf = String::new();
    let mut depth = 1usize;
    let mut i = start;
    // Case-pattern heuristic (see lexer for rationale).
    let mut case_stack: Vec<u8> = Vec::new();
    let mut word = String::new();
    let mut at_word_start = true;
    while i < chars.len() {
        let c = chars[i];
        if c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '/' || c == '*' {
            buf.push(c);
            word.push(c);
            at_word_start = false;
            i += 1;
            continue;
        }
        if !word.is_empty() {
            match word.as_str() {
                "case" => case_stack.push(0),
                "in" => {
                    if let Some(top) = case_stack.last_mut() {
                        if *top == 0 {
                            *top = 1;
                        }
                    }
                }
                "esac" => {
                    case_stack.pop();
                }
                _ => {}
            }
            word.clear();
        }
        match c {
            '#' if at_word_start => {
                while i < chars.len() && chars[i] != '\n' {
                    buf.push(chars[i]);
                    i += 1;
                }
            }
            ')' => {
                if depth == 1 && case_stack.last() == Some(&1) {
                    buf.push(')');
                    if let Some(top) = case_stack.last_mut() {
                        *top = 2;
                    }
                    at_word_start = true;
                    i += 1;
                    continue;
                }
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Ok((buf, i));
                }
                buf.push(')');
                at_word_start = true;
            }
            '(' => {
                depth += 1;
                buf.push('(');
                i += 1;
                at_word_start = true;
            }
            ';' => {
                buf.push(';');
                i += 1;
                if i < chars.len() && chars[i] == ';' {
                    buf.push(';');
                    i += 1;
                    if i < chars.len() && chars[i] == '&' {
                        buf.push('&');
                        i += 1;
                    }
                    if let Some(top) = case_stack.last_mut() {
                        if *top == 2 {
                            *top = 1;
                        }
                    }
                } else if i < chars.len() && chars[i] == '&' {
                    buf.push('&');
                    i += 1;
                    if let Some(top) = case_stack.last_mut() {
                        if *top == 2 {
                            *top = 1;
                        }
                    }
                }
                at_word_start = true;
            }
            ' ' | '\t' | '\r' | '\n' | '|' | '&' | '<' | '>' => {
                buf.push(c);
                i += 1;
                at_word_start = true;
            }
            '\'' => {
                buf.push('\'');
                i += 1;
                while i < chars.len() {
                    buf.push(chars[i]);
                    if chars[i] == '\'' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                at_word_start = false;
            }
            '"' => {
                buf.push('"');
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        buf.push(chars[i]);
                        buf.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    buf.push(chars[i]);
                    if chars[i] == '"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                at_word_start = false;
            }
            '`' => {
                buf.push('`');
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        buf.push(chars[i]);
                        buf.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    buf.push(chars[i]);
                    if chars[i] == '`' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                at_word_start = false;
            }
            '\\' if i + 1 < chars.len() => {
                buf.push(chars[i]);
                buf.push(chars[i + 1]);
                i += 2;
                at_word_start = false;
            }
            other => {
                buf.push(other);
                i += 1;
                at_word_start = false;
            }
        }
    }
    Err(ShellError::simple("unexpected EOF while looking for matching `)'"))
}

/// Scan a `${...}` body starting after `${`. Returns inner text and index
/// after the closing `}`.
fn scan_brace_param(chars: &[char], start: usize) -> Result<(String, usize), ShellError> {
    let mut buf = String::new();
    let mut depth = 1usize;
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '}' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Ok((buf, i));
                }
                buf.push('}');
            }
            '{' => {
                depth += 1;
                buf.push('{');
                i += 1;
            }
            '\\' if i + 1 < chars.len() => {
                buf.push(chars[i]);
                buf.push(chars[i + 1]);
                i += 2;
            }
            '\'' => {
                buf.push('\'');
                i += 1;
                while i < chars.len() {
                    buf.push(chars[i]);
                    if chars[i] == '\'' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '"' => {
                buf.push('"');
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        buf.push(chars[i]);
                        buf.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    buf.push(chars[i]);
                    if chars[i] == '"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '$' if chars.get(i + 1) == Some(&'{') => {
                let (inner, end) = scan_brace_param(chars, i + 2)?;
                buf.push_str("${");
                buf.push_str(&inner);
                buf.push('}');
                i = end;
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                if chars.get(i + 2) == Some(&'(') {
                    let (inner, end) = scan_arith_inner(chars, i + 3)?;
                    buf.push_str("$((");
                    buf.push_str(&inner);
                    buf.push_str("))");
                    i = end;
                } else {
                    let (inner, end) = scan_cmd_sub(chars, i + 2)?;
                    buf.push_str("$(");
                    buf.push_str(&inner);
                    buf.push(')');
                    i = end;
                }
            }
            c => {
                buf.push(c);
                i += 1;
            }
        }
    }
    Err(ShellError::simple("unexpected EOF while looking for matching `}'"))
}

// ===========================================================================
// Command substitution
// ===========================================================================

fn run_command_sub(state: &mut ShellState, cmd: &str, line: usize, column: usize) -> Result<(String, i32), ShellError> {
    let mut sub = state.clone();
    sub.is_subshell = true;
    let (reader, writer) = std::io::pipe()
        .map_err(|e| ShellError::new(format!("cannot create pipe: {}", e), line, column))?;
    let old_io = std::mem::replace(
        &mut sub.io,
        IoSet {
            stdin: state.io.stdin.clone(),
            stdout: OutTarget::Pipe(writer),
            stderr: state.io.stderr.clone(),
        },
    );
    let _ = old_io;
    let cmd_owned = cmd.to_string();
    let handle = std::thread::spawn(move || -> i32 {
        let mut sub = sub;
        let result = crate::executor::eval_subshell_source(&mut sub, &cmd_owned);
        // Dropping `sub` closes the pipe writer.
        match result {
            Ok(status) => status,
            Err(e) => {
                sub.write_stderr_str(&format!("{}: {}\n", sub.shell_name, e.message));
                1
            }
        }
    });
    let mut reader = reader;
    let mut buf = Vec::new();
    if let Err(e) = reader.read_to_end(&mut buf) {
        let _ = handle.join();
        return Err(ShellError::new(format!("command substitution read error: {}", e), line, column));
    }
    let status = handle.join().unwrap_or(1);
    while buf.last() == Some(&b'\n') {
        buf.pop();
    }
    Ok((String::from_utf8_lossy(&buf).into_owned(), status))
}

// ===========================================================================
// Parameter expansion
// ===========================================================================

#[derive(Debug, Clone)]
struct ParamRef {
    name: String,
    index: Option<String>,
}

#[derive(Debug, Clone)]
enum ParamValue {
    Scalar(Option<String>),
    List(Vec<String>),
}

#[derive(Debug, Clone, Copy)]
struct ParamEval {
    star: bool,
    is_at: bool,
    is_star: bool,
}

fn parse_param_ref(inner: &str) -> Result<(ParamRef, usize), ShellError> {
    let chars: Vec<char> = inner.chars().collect();
    if chars.is_empty() {
        return Err(ShellError::simple("bad substitution"));
    }
    let mut i = 0;
    let mut name = String::new();
    let first = chars[0];
    if first.is_ascii_alphabetic() || first == '_' {
        while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
            name.push(chars[i]);
            i += 1;
        }
    } else if first.is_ascii_digit() {
        while i < chars.len() && chars[i].is_ascii_digit() {
            name.push(chars[i]);
            i += 1;
        }
    } else if matches!(first, '@' | '*' | '#' | '?' | '-' | '$' | '!' | '_') {
        name.push(first);
        i += 1;
    } else {
        return Err(ShellError::simple(format!("${{{}}}: bad substitution", inner)));
    }
    let mut index = None;
    if i < chars.len() && chars[i] == '[' {
        let start = i + 1;
        let mut depth = 1usize;
        i += 1;
        while i < chars.len() && depth > 0 {
            match chars[i] {
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
            if depth > 0 {
                i += 1;
            }
        }
        if depth != 0 || i >= chars.len() {
            return Err(ShellError::simple(format!("${{{}}}: bad substitution", inner)));
        }
        let idx: String = chars[start..i].iter().collect();
        index = Some(idx);
        i += 1;
    }
    Ok((ParamRef { name, index }, i))
}

fn ifs_first_char(state: &ShellState) -> Option<char> {
    state.get_var("IFS").unwrap_or_else(|| " \t\n".to_string()).chars().next()
}

/// Resolve a parameter reference to a value (without applying operators).
fn lookup_param(
    state: &mut ShellState,
    pref: &ParamRef,
    line: usize,
    column: usize,
) -> Result<(ParamValue, ParamEval), ShellError> {
    let name = pref.name.as_str();
    let ev = ParamEval {
        star: pref.index.as_deref() == Some("*") || (pref.index.is_none() && name == "*"),
        is_at: pref.index.as_deref() == Some("@") || (pref.index.is_none() && name == "@"),
        is_star: pref.index.as_deref() == Some("*") || (pref.index.is_none() && name == "*"),
    };
    // Positional parameter list.
    if name == "@" || name == "*" {
        return Ok((ParamValue::List(state.positional.clone()), ev));
    }
    // Positional numbers / specials.
    if name.chars().all(|c| c.is_ascii_digit()) && !name.is_empty() {
        let value = state.resolve_scalar(name).unwrap_or_default();
        return Ok((ParamValue::Scalar(Some(value)), ev));
    }
    if matches!(name, "?" | "$" | "!" | "#" | "-" | "_" | "0") {
        let value = state.special_var(name).unwrap_or_default();
        return Ok((ParamValue::Scalar(Some(value)), ev));
    }
    // Arrays.
    if state.var_is_array(name) || pref.index.is_some() {
        if let Some(idx_raw) = &pref.index {
            if idx_raw == "@" {
                let mut e = ev;
                e.is_at = true;
                e.star = false;
                e.is_star = false;
                return Ok((ParamValue::List(state.array_values(name)), e));
            }
            if idx_raw == "*" {
                let mut e = ev;
                e.is_at = false;
                e.star = true;
                e.is_star = true;
                return Ok((ParamValue::List(state.array_values(name)), e));
            }
            if state.var_is_assoc(name) {
                let key = expand_conditional_text(state, idx_raw, 0, 0)?;
                let value = state.get_assoc_element(name, &key);
                return Ok((ParamValue::Scalar(value), ev));
            }
            let idx = eval_arith_text(state, idx_raw, line, column)?;
            let value = state.get_indexed_element(name, idx);
            return Ok((ParamValue::Scalar(value), ev));
        }
        if state.var_is_assoc(name) {
            return Ok((ParamValue::Scalar(Some(String::new())), ev));
        }
        // $arr → element 0.
        if state.vars.contains_key(name) {
            let v = state.get_indexed_element(name, 0).unwrap_or_default();
            return Ok((ParamValue::Scalar(Some(v)), ev));
        }
        return Ok((ParamValue::Scalar(None), ev));
    }
    // Dynamic specials.
    if let Some(s) = state.special_var(name) {
        return Ok((ParamValue::Scalar(Some(s)), ev));
    }
    match state.vars.get(name) {
        Some(v) => Ok((ParamValue::Scalar(v.scalar_value().map(|s| s.to_string())), ev)),
        None => Ok((ParamValue::Scalar(None), ev)),
    }
}

/// Expand text in a conditional/assignment style without tilde specials.
fn expand_conditional_text(state: &mut ShellState, raw: &str, line: usize, column: usize) -> Result<String, ShellError> {
    expand_text(state, raw, line, column)
}

fn emit_param_value(state: &ShellState, value: &ParamValue, ev: &ParamEval, quoted: bool, out: &mut Vec<Piece>) {
    match value {
        ParamValue::Scalar(Some(s)) => {
            if quoted {
                out.push(Piece::ExpQuoted(s.clone()));
            } else if !s.is_empty() {
                out.push(Piece::Exp(s.clone()));
            }
        }
        ParamValue::Scalar(None) => {}
        ParamValue::List(elems) => {
            if ev.is_star && quoted {
                let sep = ifs_first_char(state).map(|c| c.to_string()).unwrap_or_default();
                out.push(Piece::ExpQuoted(elems.join(&sep)));
            } else if ev.star {
                let sep = ifs_first_char(state).map(|c| c.to_string()).unwrap_or_default();
                let joined = elems.join(&sep);
                if !joined.is_empty() {
                    out.push(Piece::Exp(joined));
                }
            } else if quoted {
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        out.push(Piece::Sep);
                    }
                    out.push(Piece::ExpQuoted(e.clone()));
                }
            } else {
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        out.push(Piece::Sep);
                    }
                    if !e.is_empty() {
                        out.push(Piece::Exp(e.clone()));
                    }
                }
            }
        }
    }
}

fn emit_plain_param(
    state: &mut ShellState,
    pref: &ParamRef,
    quoted: bool,
    out: &mut Vec<Piece>,
    depth: usize,
) -> Result<(), ShellError> {
    let (value, ev) = lookup_param(state, pref, 0, 0)?;
    if let ParamValue::Scalar(None) = value {
        if state.nounset() && !pref.name.is_empty() {
            return Err(ShellError::simple(format!("{}: unbound variable", pref.name)));
        }
        return Ok(());
    }
    let _ = depth;
    emit_param_value(state, &value, &ev, quoted, out);
    Ok(())
}

/// Evaluate `${...}` with the text between the braces.
fn eval_brace_param(
    state: &mut ShellState,
    inner: &str,
    quoted: bool,
    out: &mut Vec<Piece>,
    depth: usize,
) -> Result<(), ShellError> {
    if depth > MAX_DEPTH {
        return Err(ShellError::simple("expansion recursion limit exceeded"));
    }
    if inner.is_empty() {
        return Err(ShellError::simple("bad substitution"));
    }
    let chars: Vec<char> = inner.chars().collect();

    // `${#...}` — length.
    if chars[0] == '#' && chars.len() > 1 {
        let rest: String = chars[1..].iter().collect();
        let (pref, consumed) = parse_param_ref(&rest)?;
        if consumed != rest.chars().count() {
            return Err(ShellError::simple(format!("${{{}}}: bad substitution", inner)));
        }
        let (value, _ev) = lookup_param(state, &pref, 0, 0)?;
        let len = match value {
            ParamValue::List(elems) => {
                if pref.index.is_none() && pref.name == "@" || pref.index.is_none() && pref.name == "*" {
                    elems.len()
                } else if pref.index.is_none() {
                    elems.len()
                } else {
                    // ${#arr[@]} counts elements; handled above via List.
                    elems.len()
                }
            }
            ParamValue::Scalar(Some(s)) => s.chars().count(),
            ParamValue::Scalar(None) => {
                if state.nounset() && !is_special_name(&pref.name) {
                    return Err(ShellError::simple(format!("{}: unbound variable", pref.name)));
                }
                0
            }
        };
        let s = len.to_string();
        out.push(if quoted { Piece::ExpQuoted(s) } else { Piece::Exp(s) });
        return Ok(());
    }

    // `${!...}` — indirection, keys, or variable-name prefixes.
    if chars[0] == '!' && chars.len() > 1 {
        let rest: String = chars[1..].iter().collect();
        // `${!prefix*}` / `${!prefix@}`
        if let Some(prefix) = rest.strip_suffix('*').or_else(|| rest.strip_suffix('@')) {
            if !prefix.contains('[') {
                let is_at = rest.ends_with('@');
                let mut names: Vec<String> = state
                    .vars
                    .keys()
                    .filter(|k| k.starts_with(prefix))
                    .cloned()
                    .collect();
                names.sort();
                // Special variables matching the prefix.
                for sp in ["?", "$", "!", "#", "-", "_", "0"] {
                    if sp.starts_with(prefix) {
                        names.push(sp.to_string());
                    }
                }
                if is_at && quoted {
                    for (i, name) in names.iter().enumerate() {
                        if i > 0 {
                            out.push(Piece::Sep);
                        }
                        out.push(Piece::ExpQuoted(name.clone()));
                    }
                } else if is_at {
                    for (i, name) in names.iter().enumerate() {
                        if i > 0 {
                            out.push(Piece::Sep);
                        }
                        out.push(Piece::Exp(name.clone()));
                    }
                } else if quoted {
                    out.push(Piece::ExpQuoted(names.join(" ")));
                } else {
                    out.push(Piece::Exp(names.join(" ")));
                }
                return Ok(());
            }
        }
        // `${!arr[@]}` / `${!arr[*]}` — array keys.
        if let Some(open) = rest.find('[') {
            if rest.ends_with(']') {
                let idx = &rest[open + 1..rest.len() - 1];
                let name = &rest[..open];
                if idx == "@" || idx == "*" {
                    let keys = state.array_keys(name);
                    let ev = ParamEval {
                        star: idx == "*",
                        is_at: idx == "@",
                        is_star: idx == "*",
                    };
                    emit_param_value(state, &ParamValue::List(keys), &ev, quoted, out);
                    return Ok(());
                }
            }
        }
        // Indirect: `${!name}`.
        let (pref, consumed) = parse_param_ref(&rest)?;
        if consumed != rest.chars().count() {
            return Err(ShellError::simple(format!("${{{}}}: bad substitution", inner)));
        }
        let (value, _ev) = lookup_param(state, &pref, 0, 0)?;
        let target = match value {
            ParamValue::Scalar(Some(s)) => s,
            _ => String::new(),
        };
        if target.is_empty() {
            if quoted {
                out.push(Piece::ExpQuoted(String::new()));
            }
            return Ok(());
        }
        let target_ref = parse_param_ref(&target)
            .map(|(p, _)| p)
            .unwrap_or(ParamRef { name: target, index: None });
        let (value2, ev2) = lookup_param(state, &target_ref, 0, 0)?;
        if let ParamValue::Scalar(None) = value2 {
            if state.nounset() && !is_special_name(&target_ref.name) {
                return Err(ShellError::simple(format!("{}: unbound variable", target_ref.name)));
            }
            return Ok(());
        }
        emit_param_value(state, &value2, &ev2, quoted, out);
        return Ok(());
    }

    let (pref, consumed) = parse_param_ref(inner)?;
    let rest: String = chars[consumed..].iter().collect();
    if rest.is_empty() {
        let (value, ev) = lookup_param(state, &pref, 0, 0)?;
        if let ParamValue::Scalar(None) = value {
            if state.nounset() && !is_special_name(&pref.name) {
                return Err(ShellError::simple(format!("{}: unbound variable", pref.name)));
            }
            return Ok(());
        }
        emit_param_value(state, &value, &ev, quoted, out);
        return Ok(());
    }

    // Operators.
    let rest_chars: Vec<char> = rest.chars().collect();
    let c0 = rest_chars[0];

    // Default / assign / error / alternate family.
    if matches!(c0, ':' | '-' | '=' | '?' | '+') {
        let (colon, op, word_start) = if c0 == ':' {
            let Some(&c1) = rest_chars.get(1) else {
                return Err(ShellError::simple(format!("${{{}}}: bad substitution", inner)));
            };
            if !matches!(c1, '-' | '=' | '?' | '+') {
                // `${v:offset...}` substring handled below.
                return eval_substring(state, &pref, &rest, quoted, out);
            }
            (true, c1, 2)
        } else if matches!(c0, '-' | '=' | '?' | '+') {
            (false, c0, 1)
        } else {
            return Err(ShellError::simple(format!("${{{}}}: bad substitution", inner)));
        };
        let word_raw: String = rest_chars[word_start..].iter().collect();
        let (value, ev) = lookup_param(state, &pref, 0, 0)?;
        let (is_set, is_null) = match &value {
            ParamValue::Scalar(Some(s)) => (true, s.is_empty()),
            ParamValue::Scalar(None) => (false, true),
            ParamValue::List(elems) => (!elems.is_empty(), elems.is_empty()),
        };
        let use_value = if colon { is_set && !is_null } else { is_set };
        match op {
            '-' => {
                if use_value {
                    emit_param_value(state, &value, &ev, quoted, out);
                } else {
                    append_word_fragment(state, &word_raw, quoted, out, depth + 1)?;
                }
            }
            '+' => {
                if use_value {
                    append_word_fragment(state, &word_raw, quoted, out, depth + 1)?;
                }
            }
            '=' => {
                if use_value {
                    emit_param_value(state, &value, &ev, quoted, out);
                } else {
                    let text = expand_fragment_to_string(state, &word_raw, false, depth + 1)?;
                    if let Err(e) = assign_param(state, &pref, &text) {
                        return Err(ShellError::simple(e));
                    }
                    if quoted {
                        out.push(Piece::ExpQuoted(text));
                    } else if !text.is_empty() {
                        out.push(Piece::Exp(text));
                    }
                }
            }
            '?' => {
                if use_value {
                    emit_param_value(state, &value, &ev, quoted, out);
                } else {
                    let msg = expand_fragment_to_string(state, &word_raw, false, depth + 1)?;
                    let full = if msg.is_empty() {
                        if colon {
                            format!("{}: parameter null or not set", pref.name)
                        } else {
                            format!("{}: parameter not set", pref.name)
                        }
                    } else {
                        format!("{}: {}", pref.name, msg)
                    };
                    return Err(ShellError::simple(full));
                }
            }
            _ => return Err(ShellError::simple(format!("${{{}}}: bad substitution", inner))),
        }
        return Ok(());
    }

    // Prefix/suffix removal: # ## % %%
    if c0 == '#' || c0 == '%' {
        let double = rest_chars.get(1) == Some(&c0);
        let pat_raw: String = rest_chars[if double { 2 } else { 1 }..].iter().collect();
        let pat = expand_pattern_raw(state, &pat_raw, 0, 0, depth + 1)?;
        let (value, ev) = lookup_param(state, &pref, 0, 0)?;
        let apply = |s: &str| -> String {
            if c0 == '#' {
                match match_prefix(&pat, s, double, false) {
                    Some(len) => s[len..].to_string(),
                    None => s.to_string(),
                }
            } else {
                match match_suffix(&pat, s, double, false) {
                    Some(len) => s[..s.len() - len].to_string(),
                    None => s.to_string(),
                }
            }
        };
        let new_value = match value {
            ParamValue::Scalar(Some(s)) => ParamValue::Scalar(Some(apply(&s))),
            ParamValue::Scalar(None) => ParamValue::Scalar(Some(String::new())),
            ParamValue::List(elems) => ParamValue::List(elems.iter().map(|e| apply(e)).collect()),
        };
        emit_param_value(state, &new_value, &ev, quoted, out);
        return Ok(());
    }

    // Pattern replacement: / // /# /%
    if c0 == '/' {
        let mut idx = 1;
        let mut all = false;
        if rest_chars.get(idx) == Some(&'/') {
            all = true;
            idx += 1;
        }
        let mut anchor: Option<char> = None;
        if matches!(rest_chars.get(idx), Some('#') | Some('%')) {
            anchor = Some(rest_chars[idx]);
            idx += 1;
        }
        // Find the unescaped '/' separating pattern and replacement at depth 0.
        let mut pat = String::new();
        let mut repl = String::new();
        let mut in_repl = false;
        let mut depth_brace = 0i32;
        let mut k = idx;
        while k < rest_chars.len() {
            let ch = rest_chars[k];
            if in_repl {
                repl.push(ch);
                k += 1;
                continue;
            }
            match ch {
                '\\' if k + 1 < rest_chars.len() => {
                    pat.push(ch);
                    pat.push(rest_chars[k + 1]);
                    k += 2;
                }
                '$' if rest_chars.get(k + 1) == Some(&'{') => {
                    depth_brace += 1;
                    pat.push(ch);
                    k += 1;
                }
                '}' if depth_brace > 0 => {
                    depth_brace -= 1;
                    pat.push(ch);
                    k += 1;
                }
                '/' if depth_brace == 0 => {
                    in_repl = true;
                    k += 1;
                }
                other => {
                    pat.push(other);
                    k += 1;
                }
            }
        }
        let pat = expand_pattern_raw(state, &pat, 0, 0, depth + 1)?;
        let repl = expand_fragment_to_string(state, &repl, false, depth + 1)?;
        let (value, ev) = lookup_param(state, &pref, 0, 0)?;
        let apply = |s: &str| replace_pattern(s, &pat, &repl, all, anchor);
        let new_value = match value {
            ParamValue::Scalar(Some(s)) => ParamValue::Scalar(Some(apply(&s))),
            ParamValue::Scalar(None) => ParamValue::Scalar(Some(String::new())),
            ParamValue::List(elems) => ParamValue::List(elems.iter().map(|e| apply(e)).collect()),
        };
        emit_param_value(state, &new_value, &ev, quoted, out);
        return Ok(());
    }

    // Case conversion: ^ ^^ , ,,
    if c0 == '^' || c0 == ',' {
        let double = rest_chars.get(1) == Some(&c0);
        let pat_raw: String = rest_chars[if double { 2 } else { 1 }..].iter().collect();
        let pat = if pat_raw.is_empty() {
            "?".to_string()
        } else {
            expand_pattern_raw(state, &pat_raw, 0, 0, depth + 1)?
        };
        let upper = c0 == '^';
        let (value, ev) = lookup_param(state, &pref, 0, 0)?;
        let apply = |s: &str| -> String {
            let mut result = String::new();
            let mut done = false;
            for ch in s.chars() {
                if !done && fnmatch(&pat, &ch.to_string(), false) {
                    if upper {
                        result.extend(ch.to_uppercase());
                    } else {
                        result.extend(ch.to_lowercase());
                    }
                    if !double {
                        done = true;
                    }
                } else {
                    result.push(ch);
                }
            }
            result
        };
        let new_value = match value {
            ParamValue::Scalar(Some(s)) => ParamValue::Scalar(Some(apply(&s))),
            ParamValue::Scalar(None) => ParamValue::Scalar(Some(String::new())),
            ParamValue::List(elems) => ParamValue::List(elems.iter().map(|e| apply(e)).collect()),
        };
        emit_param_value(state, &new_value, &ev, quoted, out);
        return Ok(());
    }

    // Substring `${v:off}` / `${v:off:len}` (reached when c0 == ':' and next
    // char is not one of - = ? +).
    if c0 == ':' {
        return eval_substring(state, &pref, &rest, quoted, out);
    }

    Err(ShellError::simple(format!("${{{}}}: bad substitution", inner)))
}

fn is_special_name(name: &str) -> bool {
    matches!(name, "?" | "$" | "!" | "#" | "-" | "_" | "0" | "@" | "*")
        || (!name.is_empty() && name.chars().all(|c| c.is_ascii_digit()))
}

fn assign_param(state: &mut ShellState, pref: &ParamRef, value: &str) -> Result<(), String> {
    let name = pref.name.as_str();
    if matches!(name, "@" | "*" | "?" | "$" | "!" | "#" | "-" | "0" | "_")
        || name.chars().all(|c| c.is_ascii_digit())
    {
        return Err(format!("${}: cannot assign in this way", name));
    }
    if let Some(idx_raw) = &pref.index {
        if state.var_is_assoc(name) {
            let key = crate::expand::expand_text(state, idx_raw, 0, 0).map_err(|e| e.message)?;
            return state.set_assoc(name, &key, value, false);
        }
        let expanded = expand_text(state, idx_raw, 0, 0).map_err(|e| e.message)?;
        let idx = arith::eval(&expanded, &mut StateArith { state }).map_err(|e| e.message)?;
        return state.set_indexed(name, idx, value, false);
    }
    state.set_var(name, value.to_string())
}

/// Expand a raw word fragment in the given quoting context and append pieces.
fn append_word_fragment(
    state: &mut ShellState,
    raw: &str,
    quoted: bool,
    out: &mut Vec<Piece>,
    depth: usize,
) -> Result<(), ShellError> {
    if quoted {
        let text = expand_fragment_to_string(state, raw, true, depth)?;
        out.push(Piece::ExpQuoted(text));
    } else {
        // The operator word is itself an expansion result in an unquoted
        // context, so its unquoted text is subject to field splitting just
        // like any other unquoted expansion; quoted pieces stay intact.
        let chars: Vec<char> = raw.chars().collect();
        let mut idx = 0;
        let mut tmp = Vec::new();
        parse_range(state, &chars, &mut idx, chars.len(), Mode::NORMAL, false, &mut tmp, depth)?;
        for p in tmp {
            match p {
                Piece::Lit(t) | Piece::Exp(t) => out.push(Piece::Exp(t)),
                Piece::LitQuoted(t) | Piece::ExpQuoted(t) => out.push(Piece::ExpQuoted(t)),
                Piece::Sep => out.push(Piece::Sep),
            }
        }
    }
    Ok(())
}

/// Expand a fragment inside a quoted context (`"${v:-word}"`) to a single
/// string.
fn expand_fragment_to_string(
    state: &mut ShellState,
    raw: &str,
    quoted_ctx: bool,
    depth: usize,
) -> Result<String, ShellError> {
    if depth > MAX_DEPTH {
        return Err(ShellError::simple("expansion recursion limit exceeded"));
    }
    let variants = if state.options.braceexpand && !quoted_ctx {
        brace_expand_word(raw)
    } else {
        vec![raw.to_string()]
    };
    let mut result = String::new();
    for (vi, variant) in variants.iter().enumerate() {
        if vi > 0 {
            result.push(' ');
        }
        let chars: Vec<char> = variant.chars().collect();
        let mut pieces = Vec::new();
        {
            // Inside double quotes quotes within the operator word are still
            // processed as quoting (e.g. "${x:-"a b"}"), and expansions are
            // flattened to one string without field splitting.
            let mut idx = 0;
            parse_range(state, &chars, &mut idx, chars.len(), Mode::NORMAL, false, &mut pieces, depth + 1)?;
        }
        result.push_str(&pieces_to_string(&pieces));
    }
    Ok(result)
}

fn eval_substring(
    state: &mut ShellState,
    pref: &ParamRef,
    rest: &str,
    quoted: bool,
    out: &mut Vec<Piece>,
) -> Result<(), ShellError> {
    // rest starts with ':'
    let body = &rest[1..];
    // Split at first top-level ':' (outside parentheses).
    let chars: Vec<char> = body.chars().collect();
    let mut depth = 0i32;
    let mut split_at = None;
    for (i, &c) in chars.iter().enumerate() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ':' if depth == 0 => {
                split_at = Some(i);
                break;
            }
            _ => {}
        }
    }
    let (off_raw, len_raw) = match split_at {
        Some(i) => (chars[..i].iter().collect::<String>(), Some(chars[i + 1..].iter().collect::<String>())),
        None => (body.to_string(), None),
    };
    let off = eval_arith_text(state, off_raw.trim(), 0, 0)?;
    let len = match &len_raw {
        Some(l) => Some(eval_arith_text(state, l.trim(), 0, 0)?),
        None => None,
    };
    let (value, ev) = lookup_param(state, pref, 0, 0)?;
    match value {
        ParamValue::List(elems) => {
            let n = elems.len() as i64;
            let start = if off < 0 { (n + off).max(0) } else { off.min(n) } as usize;
            let end = match len {
                None => elems.len(),
                Some(l) if l < 0 => ((n + l).max(0) as usize).max(start),
                Some(l) => ((start as i64 + l).max(start as i64) as usize).min(elems.len()),
            };
            let sliced: Vec<String> = elems.into_iter().skip(start).take(end.saturating_sub(start)).collect();
            emit_param_value(state, &ParamValue::List(sliced), &ev, quoted, out);
        }
        ParamValue::Scalar(value_opt) => {
            let s = value_opt.unwrap_or_default();
            let cs: Vec<char> = s.chars().collect();
            let n = cs.len() as i64;
            let start = if off < 0 { (n + off).max(0) } else { off.min(n) } as usize;
            let end = match len {
                None => cs.len(),
                Some(l) if l < 0 => ((n + l).max(0) as usize).max(start),
                Some(l) => ((start as i64 + l).max(start as i64) as usize).min(cs.len()),
            };
            let sub: String = cs[start.min(cs.len())..end.min(cs.len())].iter().collect();
            if quoted {
                out.push(Piece::ExpQuoted(sub));
            } else if !sub.is_empty() {
                out.push(Piece::Exp(sub));
            }
        }
    }
    Ok(())
}

fn replace_pattern(s: &str, pat: &str, repl: &str, all: bool, anchor: Option<char>) -> String {
    if pat.is_empty() {
        return s.to_string();
    }
    let char_starts: Vec<usize> = s.char_indices().map(|(i, _)| i).collect();
    let mut result = String::new();
    match anchor {
        Some('#') => {
            // Longest match at the start.
            let mut best: Option<usize> = None;
            for &start in char_starts.iter().rev().chain(std::iter::once(&s.len())) {
                let _ = start;
            }
            // Try end from longest to shortest.
            let mut ends: Vec<usize> = char_starts.clone();
            ends.push(s.len());
            for &e in ends.iter().rev() {
                if fnmatch(pat, &s[..e], false) {
                    best = Some(e);
                    break;
                }
            }
            if let Some(e) = best {
                result.push_str(repl);
                result.push_str(&s[e..]);
            } else {
                result.push_str(s);
            }
            result
        }
        Some('%') => {
            let mut starts: Vec<usize> = char_starts.clone();
            starts.sort();
            let mut best: Option<usize> = None;
            for &st in &starts {
                if fnmatch(pat, &s[st..], false) {
                    best = Some(st);
                    break;
                }
            }
            if let Some(st) = best {
                result.push_str(&s[..st]);
                result.push_str(repl);
            } else {
                result.push_str(s);
            }
            result
        }
        _ => {
            let mut bounds: Vec<usize> = char_starts.clone();
            bounds.push(s.len());
            let mut pos_idx = 0usize; // index into bounds of current position
            while pos_idx < bounds.len() {
                let pos = bounds[pos_idx];
                // Find longest match starting at pos.
                let mut matched_len: Option<usize> = None;
                for &e in bounds[pos_idx + 1..].iter().rev() {
                    if fnmatch(pat, &s[pos..e], false) {
                        matched_len = Some(e - pos);
                        break;
                    }
                }
                match matched_len {
                    Some(len) if len > 0 => {
                        result.push_str(repl);
                        let new_pos = pos + len;
                        // Find bounds index for new_pos.
                        pos_idx = bounds.iter().position(|&b| b == new_pos).unwrap_or(bounds.len());
                        if !all {
                            result.push_str(&s[new_pos..]);
                            return result;
                        }
                    }
                    _ => {
                        if pos_idx + 1 >= bounds.len() {
                            break;
                        }
                        let next = bounds[pos_idx + 1];
                        result.push_str(&s[pos..next]);
                        pos_idx += 1;
                    }
                }
            }
            result
        }
    }
}

// ===========================================================================
// Field splitting and pathname expansion
// ===========================================================================

struct Field {
    text: String,
    /// Per-byte quoted mask.
    mask: Vec<bool>,
    quoted: bool,
}

fn push_mask(mask: &mut Vec<bool>, s: &str, quoted: bool) {
    for _ in 0..s.len() {
        mask.push(quoted);
    }
}

#[allow(unused_assignments)]
fn split_pieces(state: &ShellState, pieces: &[Piece]) -> Vec<Field> {
    let ifs = state.ifs();
    let mut fields: Vec<Field> = Vec::new();
    let mut cur_text = String::new();
    let mut cur_mask: Vec<bool> = Vec::new();
    let mut has_content = false;
    let mut cur_quoted = false;

    macro_rules! flush {
        () => {
            if has_content {
                fields.push(Field {
                    text: std::mem::take(&mut cur_text),
                    mask: std::mem::take(&mut cur_mask),
                    quoted: cur_quoted,
                });
            } else {
                cur_text.clear();
                cur_mask.clear();
            }
            has_content = false;
            cur_quoted = false;
        };
    }

    for piece in pieces {
        match piece {
            Piece::Lit(s) => {
                if !s.is_empty() {
                    has_content = true;
                    cur_text.push_str(s);
                    push_mask(&mut cur_mask, s, false);
                }
            }
            Piece::LitQuoted(s) => {
                has_content = true;
                cur_quoted = true;
                cur_text.push_str(s);
                push_mask(&mut cur_mask, s, true);
            }
            Piece::Exp(s) => {
                if s.is_empty() {
                    continue;
                }
                // Split on IFS characters; only IFS whitespace and non-ws
                // rules apply to expansion results.
                let ifs_ws: Vec<char> = ifs.chars().filter(|c| matches!(c, ' ' | '\t' | '\n')).collect();
                let ifs_nonws: Vec<char> = ifs.chars().filter(|c| !matches!(c, ' ' | '\t' | '\n')).collect();
                if ifs.is_empty() {
                    has_content = true;
                    cur_text.push_str(s);
                    push_mask(&mut cur_mask, s, false);
                    continue;
                }
                let chars: Vec<char> = s.chars().collect();
                let mut i = 0;
                while i < chars.len() {
                    let c = chars[i];
                    if ifs_ws.contains(&c) {
                        let mut j = i;
                        while j < chars.len() && ifs_ws.contains(&chars[j]) {
                            j += 1;
                        }
                        let mut had_nonws = false;
                        if j < chars.len() && ifs_nonws.contains(&chars[j]) {
                            had_nonws = true;
                            j += 1;
                            while j < chars.len() && ifs_ws.contains(&chars[j]) {
                                j += 1;
                            }
                        }
                        if has_content {
                            flush!();
                        } else if had_nonws {
                            fields.push(Field {
                                text: String::new(),
                                mask: Vec::new(),
                                quoted: false,
                            });
                        }
                        i = j;
                        continue;
                    }
                    if ifs_nonws.contains(&c) {
                        i += 1;
                        if has_content {
                            flush!();
                        } else {
                            fields.push(Field {
                                text: String::new(),
                                mask: Vec::new(),
                                quoted: false,
                            });
                        }
                        continue;
                    }
                    has_content = true;
                    cur_text.push(c);
                    cur_mask.push(false);
                    i += 1;
                }
            }
            Piece::ExpQuoted(s) => {
                has_content = true;
                cur_quoted = true;
                cur_text.push_str(s);
                push_mask(&mut cur_mask, s, true);
            }
            Piece::Sep => {
                flush!();
            }
        }
    }
    flush!();
    fields
}

fn pathname_expand(state: &ShellState, field: Field, word: &Word) -> Result<Vec<ExpandedArg>, ShellError> {
    if state.options.noglob || !glob::has_active_glob(&field.text, &field.mask) {
        return Ok(vec![ExpandedArg {
            value: field.text,
            quoted: field.quoted,
        }]);
    }
    let opts = GlobOpts {
        dotglob: state.shopt_enabled("dotglob"),
        nocaseglob: state.shopt_enabled("nocaseglob"),
        globstar: state.shopt_enabled("globstar"),
    };
    let matches = glob::glob(&field.text, &field.mask, &state.cwd, &opts);
    if matches.is_empty() {
        if state.shopt_enabled("failglob") {
            return err(format!("no match: {}", field.text), word);
        }
        if state.shopt_enabled("nullglob") {
            return Ok(Vec::new());
        }
        return Ok(vec![ExpandedArg {
            value: field.text,
            quoted: field.quoted,
        }]);
    }
    Ok(matches
        .into_iter()
        .map(|m| ExpandedArg {
            value: m,
            quoted: field.quoted,
        })
        .collect())
}

// ===========================================================================
// Misc helpers used by executor/builtins
// ===========================================================================

/// Expand an array literal assignment `arr=(words...)` into element values.
pub fn expand_array_words(state: &mut ShellState, words: &[Word]) -> Result<Vec<String>, ShellError> {
    let args = expand_words(state, words)?;
    Ok(args.into_iter().map(|a| a.value).collect())
}

/// Split a string on IFS for the `read` builtin (POSIX-ish splitting with
/// trailing delimiter handling).
pub fn split_ifs_for_read(line: &str, ifs: &str) -> Vec<String> {
    if ifs.is_empty() {
        return vec![line.to_string()];
    }
    let ifs_ws: Vec<char> = ifs.chars().filter(|c| matches!(c, ' ' | '\t' | '\n')).collect();
    let ifs_nonws: Vec<char> = ifs.chars().filter(|c| !matches!(c, ' ' | '\t' | '\n')).collect();
    let chars: Vec<char> = line.chars().collect();
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    // Skip leading IFS whitespace.
    while i < chars.len() && ifs_ws.contains(&chars[i]) {
        i += 1;
    }
    while i < chars.len() {
        let c = chars[i];
        if ifs_ws.contains(&c) || ifs_nonws.contains(&c) {
            let had_content = !cur.is_empty();
            if had_content {
                fields.push(std::mem::take(&mut cur));
            } else if ifs_nonws.contains(&c) {
                fields.push(String::new());
            }
            // Consume delimiter: ws* [nonws] ws*
            while i < chars.len() && ifs_ws.contains(&chars[i]) {
                i += 1;
            }
            if i < chars.len() && ifs_nonws.contains(&chars[i]) {
                i += 1;
                while i < chars.len() && ifs_ws.contains(&chars[i]) {
                    i += 1;
                }
            }
        } else {
            cur.push(c);
            i += 1;
        }
    }
    if !cur.is_empty() {
        fields.push(cur);
    }
    // For `read`, a line with no content yields one empty field? The caller
    // handles assigning empty values; we return empty vec so caller sets
    // variables to "".
    fields
}

/// Construct an `InTarget` from bytes (used in tests/helpers).
pub fn data_input(bytes: impl Into<Vec<u8>>) -> InTarget {
    InTarget::data(bytes)
}

/// Construct a capture output target (used in tests/helpers).
pub fn capture_output() -> (OutTarget, Arc<Mutex<Vec<u8>>>) {
    OutTarget::capture()
}
