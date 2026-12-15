//! sed script language: regex translation, AST and parser.
//!
//! The parser turns the concatenated `-e` / `-f` script text into a flat
//! instruction list. Blocks (`{ ... }`) become a [`CmdKind::BlockStart`] that
//! records the index just past its matching `}` so the interpreter can skip
//! the block in one step. Labels are resolved after parsing all scripts, so
//! branches may cross `-e` expression boundaries.

use regex::bytes::{Regex, RegexBuilder};

/// A compiled regular expression together with the source it came from.
#[derive(Clone, Debug)]
pub struct CompiledRegex {
    pub source: String,
    pub regex: Regex,
}

/// One address of a sed command.
#[derive(Clone, Debug)]
pub enum Address {
    /// An absolute line number.
    Line(u64),
    /// `$` — the last line of input (or of the current file with `-s`).
    Last,
    /// `/regex/`; `None` means the empty regex `//` that reuses the last one.
    Regex(Option<CompiledRegex>),
    /// `first~step` (GNU extension).
    Step(u64, u64),
    /// `+N` (only valid as the second address).
    Plus(u64),
    /// `~N` (only valid as the second address).
    Tilde(u64),
}

/// One piece of a substitution replacement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplacementToken {
    Literal(Vec<u8>),
    WholeMatch,
    Group(usize),
}

/// The `s` command.
#[derive(Clone, Debug)]
pub struct SubstCmd {
    /// `None` for `s//...` (reuse last regex at runtime).
    pub regex: Option<CompiledRegex>,
    pub replacement: Vec<ReplacementToken>,
    pub global: bool,
    pub print: bool,
    pub nth: Option<usize>,
    pub write_file: Option<String>,
}

/// Commands that carry an embedded text argument.
#[derive(Clone, Debug)]
pub enum TextCmd {
    Append(Vec<u8>),
    Insert(Vec<u8>),
    Change(Vec<u8>),
}

/// The operation of a sed command.
#[derive(Clone, Debug)]
pub enum CmdKind {
    BlockStart { end: usize },
    Subst(SubstCmd),
    Transliterate(Vec<(char, char)>),
    Delete,
    /// `D` — delete up to the first newline, restart cycle if non-empty.
    DeleteFirst,
    Print,
    /// `P` — print up to the first newline.
    PrintFirst,
    /// `n`
    Next,
    /// `N`
    AppendNext,
    Hold,
    HoldAppend,
    Get,
    GetAppend,
    Exchange,
    LineNumber,
    List(Option<usize>),
    ReadFile(String),
    ReadLine(String),
    WriteFile { path: String, first_only: bool },
    Text(TextCmd),
    Branch(Option<String>),
    Test(Option<String>),
    TestNot(Option<String>),
    Label(String),
    Quit { print: bool, code: Option<i32> },
    Clear,
    Filename,
    Version,
}

/// One parsed command with optional addresses and negation.
#[derive(Clone, Debug)]
pub struct Command {
    pub addr1: Option<Address>,
    pub addr2: Option<Address>,
    pub negate: bool,
    pub kind: CmdKind,
}

/// A fully parsed script.
#[derive(Clone, Debug)]
pub struct Script {
    pub commands: Vec<Command>,
    pub quiet: bool,
    pub extended: bool,
}

/// Compile a sed regex into a `regex::bytes::Regex`.
///
/// `extended` selects ERE (`-E`/`-r`) instead of BRE. The regex operates on
/// bytes with Unicode mode off so that arbitrary binary input is handled
/// without panics; `.` matches any byte except `\n`.
pub fn compile_regex(source: &str, extended: bool, icase: bool, multiline: bool) -> Result<CompiledRegex, String> {
    let translated = translate_regex(source, extended)?;
    let regex = RegexBuilder::new(&translated)
        .unicode(false)
        .multi_line(multiline)
        .dot_matches_new_line(false)
        .case_insensitive(icase)
        .size_limit(16 * 1024 * 1024)
        .build()
        .map_err(|e| format!("invalid regular expression: {}", first_line(&e.to_string())))?;
    Ok(CompiledRegex {
        source: translated,
        regex,
    })
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or(s).to_string()
}

/// Translate POSIX BRE/ERE syntax to Rust `regex` syntax.
///
/// Differences handled:
/// * in BRE, `\( \) \{ \} \+ \? \|` are operators and the unescaped forms
///   are literals;
/// * in ERE the reverse holds for `\( \)` etc.;
/// * `\<` and `\>` become word boundaries `\b`;
/// * GNU escapes `\w \W \b \B \s \S` pass through;
/// * back-references (`\1`..`\9`) are rejected because the `regex` crate does
///   not support them;
/// * bracket expressions and POSIX classes (`[[:alpha:]]`) are copied.
pub fn translate_regex(pat: &str, extended: bool) -> Result<String, String> {
    let chars: Vec<char> = pat.chars().collect();
    let mut out = String::with_capacity(pat.len() + 8);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '[' {
            let (piece, next) = translate_bracket(&chars, i)?;
            out.push_str(&piece);
            i = next;
            continue;
        }
        if c == '\\' {
            if i + 1 >= chars.len() {
                return Err("trailing backslash in regular expression".into());
            }
            let n = chars[i + 1];
            i += 2;
            match n {
                '(' | ')' | '{' | '}' | '+' | '?' | '|' => {
                    if extended {
                        // Escaped operator in ERE: literal character.
                        out.push_str(&regex::escape(&n.to_string()));
                    } else {
                        out.push(n);
                    }
                }
                '1'..='9' => return Err("back references are not supported".into()),
                '<' | '>' => out.push_str("\\b"),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'f' => out.push('\x0c'),
                'v' => out.push('\x0b'),
                'a' => out.push('\x07'),
                'b' | 'B' | 'w' | 'W' | 's' | 'S' | 'd' | 'D' => {
                    out.push('\\');
                    out.push(n);
                }
                other => out.push_str(&regex::escape(&other.to_string())),
            }
            continue;
        }
        if extended {
            // ERE: these are operators in Rust regex too.
            if matches!(c, '(' | ')' | '{' | '}' | '+' | '?' | '|' | '.' | '*' | '^' | '$') {
                out.push(c);
            } else if c == ']' {
                out.push_str("\\]");
            } else {
                out.push(c);
            }
        } else {
            // BRE: unescaped grouping/quantifier characters are literals.
            if matches!(c, '(' | ')' | '{' | '}' | '+' | '?' | '|' | ']') {
                out.push_str(&regex::escape(&c.to_string()));
            } else {
                out.push(c);
            }
        }
        i += 1;
    }
    Ok(out)
}

/// Translate a bracket expression starting at `chars[start] == '['`.
/// Returns the translated text and the index just past the closing `]`.
fn translate_bracket(chars: &[char], start: usize) -> Result<(String, usize), String> {
    let mut out = String::new();
    out.push('[');
    let mut i = start + 1;
    if i < chars.len() && chars[i] == '^' {
        out.push('^');
        i += 1;
    }
    // A `]` immediately after `[` or `[^` is a literal member.
    if i < chars.len() && chars[i] == ']' {
        out.push_str("\\]");
        i += 1;
    }
    let mut closed = false;
    while i < chars.len() {
        let c = chars[i];
        if c == ']' {
            out.push(']');
            i += 1;
            closed = true;
            break;
        }
        if c == '[' && i + 1 < chars.len() && matches!(chars[i + 1], ':' | '.' | '=') {
            let kind = chars[i + 1];
            // Copy a POSIX class / collating symbol up to its terminator.
            let mut j = i + 2;
            let mut found = None;
            while j + 1 < chars.len() {
                if chars[j] == kind && chars[j + 1] == ']' {
                    found = Some(j + 2);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                let inner: String = chars[i..end].iter().collect();
                if kind == ':' {
                    out.push_str(&inner);
                } else {
                    // Collating/equivalence classes are not supported by the
                    // regex crate: treat the contents as literal characters.
                    let content: String = chars[i + 2..end - 2].iter().collect();
                    for ch in content.chars() {
                        push_class_literal(&mut out, ch);
                    }
                }
                i = end;
                continue;
            }
        }
        if c == '\\' {
            if i + 1 < chars.len() {
                let n = chars[i + 1];
                match n {
                    '\\' | ']' | '-' | '^' | '[' => {
                        out.push('\\');
                        out.push(n);
                    }
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    other => push_class_literal(&mut out, other),
                }
                i += 2;
                continue;
            }
            return Err("unterminated character class".into());
        }
        // `[` inside a bracket expression is literal for Rust regex only if
        // escaped or nested character class; escape it to be safe.
        push_class_literal(&mut out, c);
        i += 1;
    }
    if !closed {
        return Err("unterminated character class".into());
    }
    Ok((out, i))
}

fn push_class_literal(out: &mut String, c: char) {
    if matches!(c, '\\' | ']' | '[' | '^') {
        out.push('\\');
    }
    out.push(c);
}

/// Parse the concatenated script text.
pub fn parse_script(src: &[u8], extended: bool) -> Result<Script, String> {
    let mut quiet = false;
    let mut body = src;
    if src.starts_with(b"#n") && (src.len() == 2 || matches!(src[2], b'\n' | b'\r')) {
        quiet = true;
        // Skip the `#n` line.
        let mut k = 2;
        while k < src.len() && src[k] != b'\n' {
            k += 1;
        }
        body = &src[k..];
    }
    let mut p = Parser {
        s: body,
        pos: 0,
        extended,
        commands: Vec::new(),
        blocks: Vec::new(),
        branch_fixups: Vec::new(),
    };
    p.parse_all()?;
    if let Some(open) = p.blocks.last() {
        let _ = open;
        return Err("unmatched `{'".into());
    }
    let commands = p.commands;
    Ok(Script {
        commands,
        quiet,
        extended,
    })
}

struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
    extended: bool,
    commands: Vec<Command>,
    /// Stack of indices into `commands` for open `{` blocks.
    blocks: Vec<usize>,
    /// (command index, optional label) pairs to resolve after parsing.
    branch_fixups: Vec<(usize, Option<String>)>,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_horiz(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r')) {
            self.pos += 1;
        }
    }

    fn skip_to_eol(&mut self) {
        while let Some(b) = self.peek() {
            if b == b'\n' {
                break;
            }
            self.pos += 1;
        }
    }

    /// Skip whitespace, newlines and semicolons between commands.
    fn skip_separators(&mut self) {
        loop {
            while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n' | b';')) {
                self.pos += 1;
            }
            if self.peek() == Some(b'#') {
                self.skip_to_eol();
                continue;
            }
            break;
        }
    }

    fn parse_all(&mut self) -> Result<(), String> {
        loop {
            self.skip_separators();
            let Some(c) = self.peek() else { break };
            if c == b'}' {
                self.pos += 1;
                match self.blocks.pop() {
                    Some(open_idx) => {
                        let end = self.commands.len();
                        if let CmdKind::BlockStart { end: ref mut e } = self.commands[open_idx].kind {
                            *e = end;
                        }
                        self.skip_horiz();
                        if matches!(self.peek(), Some(b';' | b'\n')) {
                            // allowed separator; consumed by next iteration
                        } else if self.peek().is_some() && self.peek() != Some(b'}') {
                            return Err(format!(
                                "extra characters after command at position {}",
                                self.pos + 1
                            ));
                        }
                        continue;
                    }
                    None => return Err("unexpected `}'".into()),
                }
            }
            let cmd = self.parse_command()?;
            self.commands.push(cmd);
        }
        self.resolve_branches()
    }

    fn resolve_branches(&mut self) -> Result<(), String> {
        // Build label table.
        let mut labels: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (idx, cmd) in self.commands.iter().enumerate() {
            if let CmdKind::Label(name) = &cmd.kind {
                labels.insert(name.clone(), idx);
            }
        }
        let fixups = std::mem::take(&mut self.branch_fixups);
        for (idx, label) in fixups {
            let target = match &label {
                Some(name) => match labels.get(name) {
                    Some(&t) => t,
                    None => return Err(format!("undefined label `{}'", name)),
                },
                None => self.commands.len(),
            };
            let kind = &mut self.commands[idx].kind;
            match kind {
                CmdKind::Branch(l) | CmdKind::Test(l) | CmdKind::TestNot(l) => *l = Some(format!("#{}", target)),
                _ => {}
            }
        }
        Ok(())
    }

    fn parse_command(&mut self) -> Result<Command, String> {
        let addr1 = self.parse_address()?;
        let mut addr2 = None;
        if addr1.is_some() {
            self.skip_horiz();
            if self.peek() == Some(b',') {
                self.pos += 1;
                self.skip_horiz();
                // Second address may be +N or ~N.
                let a2 = match self.peek() {
                    Some(b'+') => {
                        self.pos += 1;
                        let n = self.parse_uint("expected number after `+'")?;
                        Address::Plus(n)
                    }
                    Some(b'~') => {
                        self.pos += 1;
                        let n = self.parse_uint("expected number after `~'")?;
                        if n == 0 {
                            return Err("invalid usage of line address 0".into());
                        }
                        Address::Tilde(n)
                    }
                    _ => self
                        .parse_address()?
                        .ok_or_else(|| "expected address after `,'".to_string())?,
                };
                addr2 = Some(a2);
            }
        }
        self.skip_horiz();
        let mut negate = false;
        if self.peek() == Some(b'!') {
            negate = true;
            self.pos += 1;
            self.skip_horiz();
        }
        // Validate `0` usage: only `0,/re/`.
        if let Some(Address::Line(0)) = &addr1 {
            let ok = matches!(&addr2, Some(Address::Regex(_)));
            if !ok {
                return Err("invalid usage of line address 0".into());
            }
        }
        if let Some(Address::Step(_, 0)) = &addr1 {
            return Err("invalid usage of line address with step 0".into());
        }
        if matches!(addr2, Some(Address::Step(_, _))) {
            return Err("invalid address in second position".into());
        }
        if addr1.is_none() && addr2.is_some() {
            return Err("invalid address".into());
        }

        let Some(c) = self.bump() else {
            return Err("unexpected end of script".into());
        };
        let kind = match c {
            b'{' => {
                let idx = self.commands.len();
                self.blocks.push(idx);
                // A block may start with no separator before the first command.
                return Ok(Command {
                    addr1,
                    addr2,
                    negate,
                    kind: CmdKind::BlockStart { end: usize::MAX },
                });
            }
            b'}' => return Err("unexpected `}'".into()),
            b's' => self.parse_subst()?,
            b'y' => self.parse_transliterate()?,
            b'a' => CmdKind::Text(TextCmd::Append(self.parse_text()?)),
            b'i' => CmdKind::Text(TextCmd::Insert(self.parse_text()?)),
            b'c' => CmdKind::Text(TextCmd::Change(self.parse_text()?)),
            b'd' => CmdKind::Delete,
            b'D' => CmdKind::DeleteFirst,
            b'p' => CmdKind::Print,
            b'P' => CmdKind::PrintFirst,
            b'n' => CmdKind::Next,
            b'N' => CmdKind::AppendNext,
            b'h' => CmdKind::Hold,
            b'H' => CmdKind::HoldAppend,
            b'g' => CmdKind::Get,
            b'G' => CmdKind::GetAppend,
            b'x' => CmdKind::Exchange,
            b'=' => CmdKind::LineNumber,
            b'z' => CmdKind::Clear,
            b'F' => CmdKind::Filename,
            b'l' => {
                self.skip_horiz();
                let n = if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    Some(self.parse_uint("invalid line length")? as usize)
                } else {
                    None
                };
                CmdKind::List(n)
            }
            b'q' | b'Q' => {
                self.skip_horiz();
                let code = if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    Some(self.parse_uint("invalid exit code")? as i32)
                } else {
                    None
                };
                CmdKind::Quit {
                    print: c == b'q',
                    code,
                }
            }
            b'r' | b'R' | b'w' | b'W' => {
                self.skip_horiz();
                let name = self.read_rest_of_line();
                if name.is_empty() {
                    return Err(format!("missing filename in `{}' command", c as char));
                }
                match c {
                    b'r' => CmdKind::ReadFile(name),
                    b'R' => CmdKind::ReadLine(name),
                    b'w' => CmdKind::WriteFile { path: name, first_only: false },
                    _ => CmdKind::WriteFile { path: name, first_only: true },
                }
            }
            b'b' | b't' | b'T' => {
                let label = self.parse_optional_label();
                let kind = match c {
                    b'b' => CmdKind::Branch(label.clone()),
                    b't' => CmdKind::Test(label.clone()),
                    _ => CmdKind::TestNot(label.clone()),
                };
                self.branch_fixups.push((self.commands.len(), label));
                kind
            }
            b':' => {
                let name = self.parse_label_name();
                if name.is_empty() {
                    return Err("missing label in `:' command".into());
                }
                CmdKind::Label(name)
            }
            b'e' => return Err("`e' command is not supported".into()),
            b'v' => {
                self.skip_horiz();
                let _ = self.read_rest_of_line();
                CmdKind::Version
            }
            b'#' => {
                self.skip_to_eol();
                // A pure comment between commands: parser loop skips the newline.
                return Ok(Command {
                    addr1: None,
                    addr2: None,
                    negate: false,
                    kind: CmdKind::Version,
                });
            }
            other => {
                return Err(format!(
                    "unknown command: `{}'",
                    if other.is_ascii_graphic() {
                        (other as char).to_string()
                    } else {
                        format!("\\x{:02x}", other)
                    }
                ))
            }
        };

        // For commands that do not consume the rest of the line, verify the
        // trailing text is a valid separator.
        if !matches!(kind, CmdKind::Text(_) | CmdKind::ReadFile(_) | CmdKind::ReadLine(_) | CmdKind::WriteFile { .. }) {
            self.skip_horiz();
            match self.peek() {
                None | Some(b';') | Some(b'\n') | Some(b'}') => {}
                Some(b'#') => self.skip_to_eol(),
                Some(b) => {
                    return Err(format!(
                        "extra characters after command: `{}'",
                        b as char
                    ))
                }
            }
        }
        Ok(Command {
            addr1,
            addr2,
            negate,
            kind,
        })
    }

    fn read_rest_of_line(&mut self) -> String {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b == b'\n' {
                break;
            }
            self.pos += 1;
        }
        let mut s = String::from_utf8_lossy(&self.s[start..self.pos]).into_owned();
        while s.ends_with(['\r', ' ', '\t']) {
            s.pop();
        }
        s
    }

    fn parse_label_name(&mut self) -> String {
        self.skip_horiz();
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b';' | b'\n' | b'}' | b' ' | b'\t' | b'\r' | b'#') {
                break;
            }
            self.pos += 1;
        }
        String::from_utf8_lossy(&self.s[start..self.pos]).into_owned()
    }

    fn parse_optional_label(&mut self) -> Option<String> {
        self.skip_horiz();
        match self.peek() {
            None | Some(b';') | Some(b'\n') | Some(b'}') | Some(b'#') | Some(b'\r') => None,
            _ => {
                let name = self.parse_label_name();
                if name.is_empty() {
                    None
                } else {
                    Some(name)
                }
            }
        }
    }

    fn parse_uint(&mut self, err: &str) -> Result<u64, String> {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(err.to_string());
        }
        let s = std::str::from_utf8(&self.s[start..self.pos]).unwrap_or("0");
        s.parse::<u64>().map_err(|_| format!("number too large: {}", s))
    }

    fn parse_address(&mut self) -> Result<Option<Address>, String> {
        self.skip_horiz();
        match self.peek() {
            Some(b) if b.is_ascii_digit() => {
                let first = self.parse_uint("invalid address")?;
                if self.peek() == Some(b'~') {
                    self.pos += 1;
                    let step = self.parse_uint("expected step after `~'")?;
                    Ok(Some(Address::Step(first, step)))
                } else {
                    Ok(Some(Address::Line(first)))
                }
            }
            Some(b'$') => {
                self.pos += 1;
                Ok(Some(Address::Last))
            }
            Some(b'/') => {
                self.pos += 1;
                let pat = self.scan_delimited(b'/')?;
                Ok(Some(self.make_regex_address(pat)?))
            }
            Some(b'\\') => {
                // \%regex% with an arbitrary delimiter.
                let Some(&delim) = self.s.get(self.pos + 1) else {
                    return Err("unexpected end of script after `\\'".into());
                };
                if delim == b'\n' || delim == b' ' || delim == b'\t' {
                    return Ok(None);
                }
                self.pos += 2;
                let pat = self.scan_delimited(delim)?;
                Ok(Some(self.make_regex_address(pat)?))
            }
            _ => Ok(None),
        }
    }

    fn make_regex_address(&self, pat: Vec<u8>) -> Result<Address, String> {
        if pat.is_empty() {
            return Ok(Address::Regex(None));
        }
        let src = String::from_utf8_lossy(&pat);
        let re = compile_regex(&src, self.extended, false, false)?;
        Ok(Address::Regex(Some(re)))
    }

    /// Scan regex/replacement text up to an unescaped `delim`, honouring
    /// bracket expressions for regex patterns. Backslash escapes are kept
    /// in the returned bytes (including `\` + delimiter) so downstream
    /// translators can decide whether the delimiter is a metacharacter.
    fn scan_delimited(&mut self, delim: u8) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut in_bracket = false;
        let mut bracket_first = false;
        while let Some(b) = self.bump() {
            if b == b'\n' {
                return Err(format!("unterminated `{}' expression", delim as char));
            }
            if b == b'\\' {
                let Some(n) = self.bump() else {
                    return Err(format!("unterminated `{}' expression", delim as char));
                };
                if n == b'\n' {
                    // Backslash-newline inside a regex/replacement is a literal.
                    continue;
                }
                out.push(b'\\');
                out.push(n);
                bracket_first = false;
                continue;
            }
            if in_bracket {
                out.push(b);
                if bracket_first && b == b']' {
                    bracket_first = false;
                } else if b == b']' {
                    in_bracket = false;
                } else if b == b'[' && matches!(self.peek(), Some(b':' | b'.' | b'=')) {
                    // POSIX class inside brackets: copy through `:]`.
                    let kind = self.peek().unwrap();
                    out.push(self.bump().unwrap());
                    while let Some(c) = self.bump() {
                        out.push(c);
                        if c == kind && self.peek() == Some(b']') {
                            out.push(self.bump().unwrap());
                            break;
                        }
                    }
                    bracket_first = false;
                } else if !(b == b'^' && bracket_first) {
                    bracket_first = false;
                }
                continue;
            }
            if b == delim {
                return Ok(out);
            }
            if b == b'[' {
                in_bracket = true;
                bracket_first = true;
                out.push(b);
                continue;
            }
            out.push(b);
        }
        Err(format!("unterminated `{}' expression", delim as char))
    }

    fn parse_subst(&mut self) -> Result<CmdKind, String> {
        let Some(delim) = self.bump() else {
            return Err("unterminated `s' command".into());
        };
        if delim == b'\n' || delim == b'\\' {
            return Err("unterminated `s' command".into());
        }
        let pat_bytes = self.scan_delimited(delim)?;
        let rep_bytes = self.scan_delimited(delim)?;
        let replacement = parse_replacement(&rep_bytes, delim);

        let mut global = false;
        let mut print = false;
        let mut icase = false;
        let mut multiline = false;
        let mut nth: Option<usize> = None;
        let mut write_file: Option<String> = None;

        while let Some(b) = self.peek() {
            match b {
                b'g' => {
                    global = true;
                    self.pos += 1;
                }
                b'p' => {
                    print = true;
                    self.pos += 1;
                }
                b'i' | b'I' => {
                    icase = true;
                    self.pos += 1;
                }
                b'm' | b'M' => {
                    multiline = true;
                    self.pos += 1;
                }
                b'0'..=b'9' => {
                    let n = self.parse_uint("invalid number option to `s' command")? as usize;
                    if n == 0 {
                        return Err("number option to `s' command may not be zero".into());
                    }
                    nth = Some(n);
                }
                b'e' => return Err("`e' option to `s' command is not supported".into()),
                b'w' => {
                    self.pos += 1;
                    self.skip_horiz();
                    let name = self.read_rest_of_line();
                    if name.is_empty() {
                        return Err("missing filename in `s' command".into());
                    }
                    write_file = Some(name);
                    break;
                }
                b' ' | b'\t' | b'\r' => {
                    self.pos += 1;
                    self.skip_horiz();
                    match self.peek() {
                        None | Some(b';') | Some(b'\n') | Some(b'}') | Some(b'#') => break,
                        _ => return Err("unknown option to `s'".into()),
                    }
                }
                b';' | b'\n' | b'}' | b'#' => break,
                other => {
                    return Err(format!("unknown option to `s': `{}'", other as char));
                }
            }
        }

        let regex = if pat_bytes.is_empty() {
            None
        } else {
            let src = String::from_utf8_lossy(&pat_bytes);
            let re = compile_regex(&src, self.extended, icase, multiline)?;
            Some(re)
        };
        Ok(CmdKind::Subst(SubstCmd {
            regex,
            replacement,
            global,
            print,
            nth,
            write_file,
        }))
    }

    fn parse_transliterate(&mut self) -> Result<CmdKind, String> {
        let Some(delim) = self.bump() else {
            return Err("unterminated `y' command".into());
        };
        if delim == b'\n' || delim == b'\\' {
            return Err("unterminated `y' command".into());
        }
        let src_raw = self.scan_delimited_simple(delim)?;
        let dst_raw = self.scan_delimited_simple(delim)?;
        let src = unescape_y(&src_raw, delim);
        let dst = unescape_y(&dst_raw, delim);
        let src_chars: Vec<char> = src.chars().collect();
        let dst_chars: Vec<char> = dst.chars().collect();
        if src_chars.len() != dst_chars.len() {
            return Err("strings for `y' command are different lengths".into());
        }
        let mut map: Vec<(char, char)> = Vec::with_capacity(src_chars.len());
        for (s, d) in src_chars.into_iter().zip(dst_chars) {
            if map.iter().any(|(k, _)| *k == s) {
                return Err(format!("duplicate character `{}' in `y' command", s));
            }
            map.push((s, d));
        }
        self.skip_horiz();
        match self.peek() {
            None | Some(b';') | Some(b'\n') | Some(b'}') | Some(b'#') => {}
            _ => return Err("extra characters after command".into()),
        }
        Ok(CmdKind::Transliterate(map))
    }

    fn scan_delimited_simple(&mut self, delim: u8) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        while let Some(b) = self.bump() {
            if b == b'\n' {
                return Err("unterminated `y' command".into());
            }
            if b == b'\\' {
                let Some(n) = self.bump() else {
                    return Err("unterminated `y' command".into());
                };
                out.push(b'\\');
                out.push(n);
                continue;
            }
            if b == delim {
                return Ok(out);
            }
            out.push(b);
        }
        Err("unterminated `y' command".into())
    }

    /// Parse the text argument of `a`, `i`, `c`.
    ///
    /// Supported forms:
    /// * `a text` (GNU one-line extension) — rest of line, escapes processed;
    /// * `a\` followed by a newline and one or more text lines, where a
    ///   trailing backslash continues the text on the next line;
    /// * `a\``text` (backslash immediately followed by text).
    fn parse_text(&mut self) -> Result<Vec<u8>, String> {
        let mut raw = Vec::new();
        if self.peek() == Some(b'\\') {
            self.pos += 1;
            if self.peek() == Some(b'\n') {
                self.pos += 1;
            }
        } else {
            self.skip_horiz();
        }
        loop {
            let start = self.pos;
            while let Some(b) = self.peek() {
                if b == b'\n' {
                    break;
                }
                self.pos += 1;
            }
            let mut line = &self.s[start..self.pos];
            if line.ends_with(b"\r") {
                line = &line[..line.len() - 1];
            }
            // Count trailing backslashes to detect a continuation.
            let mut backslashes = 0usize;
            for &b in line.iter().rev() {
                if b == b'\\' {
                    backslashes += 1;
                } else {
                    break;
                }
            }
            if backslashes % 2 == 1 && self.peek() == Some(b'\n') {
                // Continuation: drop the trailing backslash, keep the newline.
                raw.extend_from_slice(&line[..line.len() - 1]);
                raw.push(b'\n');
                self.pos += 1;
                continue;
            }
            raw.extend_from_slice(line);
            break;
        }
        Ok(unescape_text(&raw))
    }

}

/// Parse a substitution replacement into tokens.
fn parse_replacement(raw: &[u8], delim: u8) -> Vec<ReplacementToken> {
    let mut tokens: Vec<ReplacementToken> = Vec::new();
    let mut lit: Vec<u8> = Vec::new();
    let mut i = 0;
    let flush = |tokens: &mut Vec<ReplacementToken>, lit: &mut Vec<u8>| {
        if !lit.is_empty() {
            tokens.push(ReplacementToken::Literal(std::mem::take(lit)));
        }
    };
    while i < raw.len() {
        let b = raw[i];
        if b == b'&' {
            flush(&mut tokens, &mut lit);
            tokens.push(ReplacementToken::WholeMatch);
            i += 1;
            continue;
        }
        if b != b'\\' {
            lit.push(b);
            i += 1;
            continue;
        }
        // Backslash escape.
        if i + 1 >= raw.len() {
            lit.push(b'\\');
            break;
        }
        let n = raw[i + 1];
        i += 2;
        match n {
            b'&' => lit.push(b'&'),
            b'\\' => lit.push(b'\\'),
            b'n' => lit.push(b'\n'),
            b't' => lit.push(b'\t'),
            b'r' => lit.push(b'\r'),
            b'a' => lit.push(0x07),
            b'f' => lit.push(0x0c),
            b'v' => lit.push(0x0b),
            b'1'..=b'9' => {
                flush(&mut tokens, &mut lit);
                tokens.push(ReplacementToken::Group((n - b'0') as usize));
            }
            x if x == delim => lit.push(delim),
            other => lit.push(other),
        }
    }
    flush(&mut tokens, &mut lit);
    tokens
}

/// Unescape the source or destination string of `y`.
fn unescape_y(raw: &[u8], delim: u8) -> String {
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b == b'\\' && i + 1 < raw.len() {
            let n = raw[i + 1];
            i += 2;
            match n {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'\\' => out.push(b'\\'),
                x if x == delim => out.push(delim),
                other => out.push(other),
            }
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Process GNU escapes inside the text of `a`, `i`, `c`.
fn unescape_text(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let b = raw[i];
        if b != b'\\' || i + 1 >= raw.len() {
            out.push(b);
            i += 1;
            continue;
        }
        let n = raw[i + 1];
        i += 2;
        match n {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'v' => out.push(0x0b),
            b'\\' => out.push(b'\\'),
            other => out.push(other),
        }
    }
    out
}

/// Resolve the target index encoded in a branch label.
///
/// Branch labels are rewritten to `#<index>` after parsing. Returns `None`
/// when the branch should go to the end of the script.
pub fn branch_target(label: &Option<String>, script_len: usize) -> Option<usize> {
    match label {
        Some(s) => s
            .strip_prefix('#')
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&n| n <= script_len),
        None => Some(script_len),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bre_translation() {
        assert_eq!(translate_regex("a+b", false).unwrap(), "a\\+b");
        assert_eq!(translate_regex("a\\+b", false).unwrap(), "a+b");
        assert_eq!(translate_regex("\\(ab\\)\\{2\\}", false).unwrap(), "(ab){2}");
        assert_eq!(translate_regex("a\\|b", false).unwrap(), "a|b");
        assert_eq!(translate_regex("a|b", false).unwrap(), "a\\|b");
        assert!(translate_regex("\\(a\\)\\1", false).is_err());
    }

    #[test]
    fn ere_translation() {
        assert_eq!(translate_regex("a+b(c|d)", true).unwrap(), "a+b(c|d)");
        assert_eq!(translate_regex("a\\(b\\)", true).unwrap(), "a\\(b\\)");
        assert_eq!(translate_regex("\\<word\\>", true).unwrap(), "\\bword\\b");
        assert!(translate_regex("(a)\\1", true).is_err());
    }

    #[test]
    fn brackets() {
        assert_eq!(translate_regex("[a-z]+", false).unwrap(), "[a-z]\\+");
        assert_eq!(translate_regex("[[:digit:]]", false).unwrap(), "[[:digit:]]");
        assert_eq!(translate_regex("[]a]", false).unwrap(), "[\\]a]");
        assert_eq!(translate_regex("[^]]", false).unwrap(), "[^\\]]");
    }

    #[test]
    fn replacement_tokens() {
        let toks = parse_replacement(b"a&b\\1\\&c\\nd", b'/');
        assert_eq!(
            toks,
            vec![
                ReplacementToken::Literal(b"a".to_vec()),
                ReplacementToken::WholeMatch,
                ReplacementToken::Literal(b"b".to_vec()),
                ReplacementToken::Group(1),
                ReplacementToken::Literal(b"&c\nd".to_vec()),
            ]
        );
    }
}

