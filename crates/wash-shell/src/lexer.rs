//! Hand-written shell lexer.
//!
//! The lexer is pull-based: the parser asks for one token at a time. Shell
//! words are returned verbatim (quotes and expansions preserved) because
//! quote-dependent interpretation happens during expansion. The only
//! context-sensitive work done here is:
//!
//! * scanning nested constructs (`$(...)`, `$((...))`, `${...}`, backticks,
//!   `$'...'`, `"..."`) so that operators inside them do not split words;
//! * recognising `((` so the parser can ask for a raw arithmetic command via
//!   [`Lexer::read_arith_command`];
//! * recognising `[[`-style regex operands via [`Lexer::read_regex_word`];
//! * reading here-document bodies as soon as the newline that ends the
//!   command line is scanned.

use crate::error::ParseError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Word(String),
    IoNumber(i32),
    Newline,
    Pipe,
    OrIf,
    AndIf,
    Semi,
    DSemi,
    SemiAnd,
    DSemiAnd,
    Amp,
    LParen,
    RParen,
    Less,
    Great,
    DGreat,
    DLess,
    DLessDash,
    TLess,
    LessGreat,
    GreatAnd,
    LessAnd,
    Clobber,
    AndGreat,
    AndDGreat,
    /// `((` — start of an arithmetic command or C-style `for` header.
    DLParen,
    Eof,
}

impl TokenKind {
    /// Human-readable representation used in syntax error messages.
    pub fn describe(&self) -> String {
        match self {
            TokenKind::Word(w) => format!("`{}`", w),
            TokenKind::IoNumber(n) => format!("`{}`", n),
            TokenKind::Newline => "newline".to_string(),
            TokenKind::Pipe => "`|`".to_string(),
            TokenKind::OrIf => "`||`".to_string(),
            TokenKind::AndIf => "`&&`".to_string(),
            TokenKind::Semi => "`;`".to_string(),
            TokenKind::DSemi => "`;;`".to_string(),
            TokenKind::SemiAnd => "`;&`".to_string(),
            TokenKind::DSemiAnd => "`;;&`".to_string(),
            TokenKind::Amp => "`&`".to_string(),
            TokenKind::LParen => "`(`".to_string(),
            TokenKind::RParen => "`)`".to_string(),
            TokenKind::Less => "`<`".to_string(),
            TokenKind::Great => "`>`".to_string(),
            TokenKind::DGreat => "`>>`".to_string(),
            TokenKind::DLess => "`<<`".to_string(),
            TokenKind::DLessDash => "`<<-`".to_string(),
            TokenKind::TLess => "`<<<`".to_string(),
            TokenKind::LessGreat => "`<>`".to_string(),
            TokenKind::GreatAnd => "`>&`".to_string(),
            TokenKind::LessAnd => "`<&`".to_string(),
            TokenKind::Clobber => "`>|`".to_string(),
            TokenKind::AndGreat => "`&>`".to_string(),
            TokenKind::AndDGreat => "`&>>`".to_string(),
            TokenKind::DLParen => "`((`".to_string(),
            TokenKind::Eof => "end of file".to_string(),
        }
    }

    pub fn is_redir_op(&self) -> bool {
        matches!(
            self,
            TokenKind::Less
                | TokenKind::Great
                | TokenKind::DGreat
                | TokenKind::DLess
                | TokenKind::DLessDash
                | TokenKind::TLess
                | TokenKind::LessGreat
                | TokenKind::GreatAnd
                | TokenKind::LessAnd
                | TokenKind::Clobber
                | TokenKind::AndGreat
                | TokenKind::AndDGreat
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: crate::ast::Span,
}

/// A here-document waiting for its body.
#[derive(Debug, Clone)]
pub struct PendingHeredoc {
    pub id: usize,
    pub delimiter: String,
    pub quoted: bool,
    pub strip_tabs: bool,
}

pub struct Lexer {
    chars: Vec<char>,
    /// Index into `chars`.
    pos: usize,
    line: usize,
    column: usize,
    pending_heredocs: Vec<PendingHeredoc>,
    completed_heredocs: Vec<(usize, String)>,
}

impl Lexer {
    pub fn new(source: &str) -> Self {
        Self {
            chars: source.chars().collect(),
            pos: 0,
            line: 1,
            column: 1,
            pending_heredocs: Vec::new(),
            completed_heredocs: Vec::new(),
        }
    }

    /// Register a here-document whose body should be read when the lexer
    /// reaches the next newline.
    pub fn queue_heredoc(&mut self, spec: PendingHeredoc) {
        self.pending_heredocs.push(spec);
    }

    /// Drain here-doc bodies read since the last call.
    pub fn take_completed_heredocs(&mut self) -> Vec<(usize, String)> {
        std::mem::take(&mut self.completed_heredocs)
    }

    pub fn has_pending_heredocs(&self) -> bool {
        !self.pending_heredocs.is_empty()
    }

    pub fn line(&self) -> usize {
        self.line
    }

    pub fn column(&self) -> usize {
        self.column
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.chars.get(self.pos + n).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.chars.get(self.pos).copied()?;
        self.pos += 1;
        if c == '\n' {
            self.line += 1;
            self.column = 1;
        } else {
            self.column += 1;
        }
        Some(c)
    }


    fn unterminated(&self, message: impl Into<String>, line: usize, column: usize) -> ParseError {
        // Unterminated constructs are reported at their opening position but
        // flagged as recoverable by more input (PS2 continuation).
        ParseError::new(message, line, column, true)
    }

    /// Skip blanks, comments and line continuations that do not produce
    /// tokens. Returns true if a newline was consumed.
    fn skip_trivia(&mut self) -> Result<(), ParseError> {
        loop {
            match self.peek() {
                Some(' ') | Some('\t') | Some('\r') => {
                    self.bump();
                }
                Some('\\') => {
                    // Line continuation outside quotes.
                    if self.peek_at(1) == Some('\n') {
                        self.bump();
                        self.bump();
                    } else if self.peek_at(1) == Some('\r') && self.peek_at(2) == Some('\n') {
                        self.bump();
                        self.bump();
                        self.bump();
                    } else {
                        break;
                    }
                }
                Some('#') => {
                    // Comment runs to (but not including) the newline.
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        self.bump();
                    }
                }
                _ => break,
            }
        }
        Ok(())
    }

    pub fn next_token(&mut self) -> Result<Token, ParseError> {
        self.skip_trivia()?;
        let line = self.line;
        let column = self.column;
        let start = self.pos;
        let Some(c) = self.peek() else {
            // Drain pending heredocs at EOF (unterminated: body runs to EOF).
            self.read_pending_heredocs();
            return Ok(Token {
                kind: TokenKind::Eof,
                span: crate::ast::Span::new(start, start, line, column),
            });
        };

        let kind = match c {
            '\n' => {
                self.bump();
                self.read_pending_heredocs();
                TokenKind::Newline
            }
            '|' => {
                self.bump();
                if self.peek() == Some('|') {
                    self.bump();
                    TokenKind::OrIf
                } else {
                    TokenKind::Pipe
                }
            }
            '&' => {
                self.bump();
                if self.peek() == Some('&') {
                    self.bump();
                    TokenKind::AndIf
                } else if self.peek() == Some('>') {
                    self.bump();
                    if self.peek() == Some('>') {
                        self.bump();
                        TokenKind::AndDGreat
                    } else {
                        TokenKind::AndGreat
                    }
                } else {
                    TokenKind::Amp
                }
            }
            ';' => {
                self.bump();
                if self.peek() == Some(';') {
                    self.bump();
                    if self.peek() == Some('&') {
                        self.bump();
                        TokenKind::DSemiAnd
                    } else {
                        TokenKind::DSemi
                    }
                } else if self.peek() == Some('&') {
                    self.bump();
                    TokenKind::SemiAnd
                } else {
                    TokenKind::Semi
                }
            }
            '(' => {
                self.bump();
                if self.peek() == Some('(') {
                    self.bump();
                    TokenKind::DLParen
                } else {
                    TokenKind::LParen
                }
            }
            ')' => {
                self.bump();
                TokenKind::RParen
            }
            '<' => {
                self.bump();
                match self.peek() {
                    Some('<') => {
                        self.bump();
                        match self.peek() {
                            Some('-') => {
                                self.bump();
                                TokenKind::DLessDash
                            }
                            Some('<') => {
                                self.bump();
                                TokenKind::TLess
                            }
                            _ => TokenKind::DLess,
                        }
                    }
                    Some('>') => {
                        self.bump();
                        TokenKind::LessGreat
                    }
                    Some('&') => {
                        self.bump();
                        TokenKind::LessAnd
                    }
                    _ => TokenKind::Less,
                }
            }
            '>' => {
                self.bump();
                match self.peek() {
                    Some('>') => {
                        self.bump();
                        TokenKind::DGreat
                    }
                    Some('&') => {
                        self.bump();
                        TokenKind::GreatAnd
                    }
                    Some('|') => {
                        self.bump();
                        TokenKind::Clobber
                    }
                    _ => TokenKind::Great,
                }
            }
            c if c.is_ascii_digit() => {
                // IO number only when immediately followed by `<` or `>`.
                let mut j = 0;
                while self.peek_at(j).is_some_and(|c| c.is_ascii_digit()) {
                    j += 1;
                }
                if matches!(self.peek_at(j), Some('<') | Some('>')) {
                    let mut num = String::new();
                    for _ in 0..j {
                        num.push(self.bump().unwrap());
                    }
                    let n: i32 = num.parse().unwrap_or(0);
                    TokenKind::IoNumber(n)
                } else {
                    let raw = self.scan_word()?;
                    TokenKind::Word(raw)
                }
            }
            _ => {
                let raw = self.scan_word()?;
                TokenKind::Word(raw)
            }
        };

        Ok(Token {
            kind,
            span: crate::ast::Span::new(start, self.pos, line, column),
        })
    }

    /// Read the raw text of an arithmetic command after `((` has been
    /// consumed, up to and including the matching `))`.
    pub fn read_arith_command(&mut self) -> Result<String, ParseError> {
        self.scan_arith_inner()
    }

    /// Read a single operand word for the right-hand side of `[[ ... =~ ... ]]`.
    /// Regex metacharacters such as `(`, `)`, `|` are taken literally; the
    /// operand ends at unquoted whitespace.
    pub fn read_regex_word(&mut self) -> Result<Option<Token>, ParseError> {
        loop {
            match self.peek() {
                Some(' ') | Some('\t') | Some('\r') => {
                    self.bump();
                }
                Some('\\') if self.peek_at(1) == Some('\n') => {
                    self.bump();
                    self.bump();
                }
                Some('\n') => {
                    // Newline allowed inside [[ ]]; consume.
                    self.bump();
                    self.read_pending_heredocs();
                }
                _ => break,
            }
        }
        let line = self.line;
        let column = self.column;
        let start = self.pos;
        let Some(c) = self.peek() else {
            return Ok(None);
        };
        // A close bracket token means "no operand".
        if c == ']' && self.peek_at(1) == Some(']') {
            return Ok(None);
        }
        let mut buf = String::new();
        while let Some(c) = self.peek() {
            if c == ' ' || c == '\t' || c == '\r' || c == '\n' {
                break;
            }
            match c {
                '\'' => self.scan_single_quote(&mut buf)?,
                '"' => self.scan_double_quote(&mut buf)?,
                '`' => self.scan_backtick(&mut buf)?,
                '\\' => {
                    buf.push(self.bump().unwrap());
                    if let Some(n) = self.bump() {
                        buf.push(n);
                    }
                }
                '$' => self.scan_dollar(&mut buf, false)?,
                other => {
                    self.bump();
                    buf.push(other);
                }
            }
        }
        Ok(Some(Token {
            kind: TokenKind::Word(buf),
            span: crate::ast::Span::new(start, self.pos, line, column),
        }))
    }

    fn read_pending_heredocs(&mut self) {
        let pending = std::mem::take(&mut self.pending_heredocs);
        for spec in pending {
            let body = self.read_heredoc_body(&spec);
            self.completed_heredocs.push((spec.id, body));
        }
    }

    fn read_heredoc_body(&mut self, spec: &PendingHeredoc) -> String {
        let mut body = String::new();
        loop {
            if self.peek().is_none() {
                break;
            }
            let mut line = String::new();
            let mut hit_eof = false;
            loop {
                match self.bump() {
                    Some('\n') => break,
                    Some('\r') => {
                        if self.peek() == Some('\n') {
                            // CRLF: skip the CR, next iteration consumes LF.
                            continue;
                        }
                        line.push('\r');
                    }
                    Some(c) => line.push(c),
                    None => {
                        hit_eof = true;
                        break;
                    }
                }
            }
            let stripped = if spec.strip_tabs {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if stripped == spec.delimiter {
                break;
            }
            if !line.is_empty() || !hit_eof {
                body.push_str(stripped);
                body.push('\n');
            }
            if hit_eof {
                break;
            }
        }
        body
    }

    fn scan_word(&mut self) -> Result<String, ParseError> {
        let mut buf = String::new();
        while let Some(c) = self.peek() {
            if is_word_break(c) {
                break;
            }
            match c {
                '\'' => self.scan_single_quote(&mut buf)?,
                '"' => self.scan_double_quote(&mut buf)?,
                '`' => self.scan_backtick(&mut buf)?,
                '\\' => {
                    // Consume backslash.
                    self.bump();
                    match self.peek() {
                        Some('\n') => {
                            // Line continuation: disappears from the raw word.
                            self.bump();
                        }
                        Some('\r') if self.peek_at(1) == Some('\n') => {
                            self.bump();
                            self.bump();
                        }
                        Some(other) => {
                            self.bump();
                            buf.push('\\');
                            buf.push(other);
                        }
                        None => buf.push('\\'),
                    }
                }
                '$' => self.scan_dollar(&mut buf, false)?,
                other => {
                    self.bump();
                    buf.push(other);
                }
            }
        }
        Ok(buf)
    }

    fn scan_single_quote(&mut self, buf: &mut String) -> Result<(), ParseError> {
        let line = self.line;
        let column = self.column;
        buf.push(self.bump().unwrap()); // opening '
        loop {
            match self.bump() {
                Some('\'') => {
                    buf.push('\'');
                    return Ok(());
                }
                Some(c) => buf.push(c),
                None => {
                    return Err(self.unterminated("unexpected EOF while looking for matching `''", line, column));
                }
            }
        }
    }

    fn scan_double_quote(&mut self, buf: &mut String) -> Result<(), ParseError> {
        let line = self.line;
        let column = self.column;
        buf.push(self.bump().unwrap()); // opening "
        loop {
            match self.peek() {
                None => {
                    return Err(self.unterminated("unexpected EOF while looking for matching `\"'", line, column));
                }
                Some('"') => {
                    buf.push(self.bump().unwrap());
                    return Ok(());
                }
                Some('\\') => {
                    buf.push(self.bump().unwrap());
                    if let Some(n) = self.bump() {
                        buf.push(n);
                    }
                }
                Some('`') => self.scan_backtick(buf)?,
                Some('$') => self.scan_dollar(buf, true)?,
                Some(c) => {
                    self.bump();
                    buf.push(c);
                }
            }
        }
    }

    fn scan_backtick(&mut self, buf: &mut String) -> Result<(), ParseError> {
        let line = self.line;
        let column = self.column;
        buf.push(self.bump().unwrap()); // opening `
        loop {
            match self.bump() {
                None => {
                    return Err(self.unterminated("unexpected EOF while looking for matching ``'`", line, column));
                }
                Some('`') => {
                    buf.push('`');
                    return Ok(());
                }
                Some('\\') => {
                    buf.push('\\');
                    if let Some(n) = self.bump() {
                        buf.push(n);
                    }
                }
                Some(c) => buf.push(c),
            }
        }
    }

    /// Scan starting at `$`. `in_dquote` disables `$'...'` / `$"..."` forms.
    fn scan_dollar(&mut self, buf: &mut String, in_dquote: bool) -> Result<(), ParseError> {
        buf.push(self.bump().unwrap()); // $
        match self.peek() {
            Some('\'') if !in_dquote => {
                buf.push(self.bump().unwrap()); // '
                // ANSI-C quoting: scan until unescaped quote.
                self.scan_ansi_c_body(buf)
            }
            Some('"') if !in_dquote => {
                // $"..." — behaves like "..."
                self.scan_double_quote(buf)
            }
            Some('{') => {
                buf.push(self.bump().unwrap()); // {
                self.scan_brace_body(buf)
            }
            Some('(') => {
                buf.push(self.bump().unwrap()); // (
                if self.peek() == Some('(') {
                    buf.push(self.bump().unwrap()); // (
                    let inner = self.scan_arith_inner()?;
                    buf.push_str(&inner);
                    buf.push_str("))");
                    Ok(())
                } else {
                    self.scan_paren_body(buf)
                }
            }
            _ => Ok(()),
        }
    }

    /// Continuation of `$'...'`: opening `$'` already in `buf`.
    fn scan_ansi_c_body(&mut self, buf: &mut String) -> Result<(), ParseError> {
        let line = self.line;
        let column = self.column;
        loop {
            match self.bump() {
                Some('\'') => {
                    buf.push('\'');
                    return Ok(());
                }
                Some('\\') => {
                    buf.push('\\');
                    if let Some(n) = self.bump() {
                        buf.push(n);
                    }
                }
                Some(c) => buf.push(c),
                None => {
                    return Err(self.unterminated("unexpected EOF while looking for matching `''", line, column));
                }
            }
        }
    }

    /// Continuation of `${...}`: `${` already consumed.
    fn scan_brace_body(&mut self, buf: &mut String) -> Result<(), ParseError> {
        let line = self.line;
        let column = self.column;
        let mut depth = 1usize;
        while let Some(c) = self.peek() {
            match c {
                '}' => {
                    buf.push(self.bump().unwrap());
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                '{' => {
                    buf.push(self.bump().unwrap());
                    depth += 1;
                }
                '\'' => self.scan_single_quote(buf)?,
                '"' => self.scan_double_quote(buf)?,
                '`' => self.scan_backtick(buf)?,
                '\\' => {
                    buf.push(self.bump().unwrap());
                    if let Some(n) = self.bump() {
                        buf.push(n);
                    }
                }
                '$' => self.scan_dollar(buf, false)?,
                other => {
                    self.bump();
                    buf.push(other);
                }
            }
        }
        Err(self.unterminated("unexpected EOF while looking for matching `}'", line, column))
    }

    /// Continuation of `$(...)`: `$(` already consumed.
    fn scan_paren_body(&mut self, buf: &mut String) -> Result<(), ParseError> {
        let line = self.line;
        let column = self.column;
        let mut depth = 1usize;
        // 0 = waiting for `in`, 1 = pattern position, 2 = body of an arm.
        let mut case_stack: Vec<u8> = Vec::new();
        let mut word = String::new();
        let mut at_word_start = true;
        loop {
            let Some(c) = self.peek() else {
                return Err(self.unterminated("unexpected EOF while looking for matching `)'", line, column));
            };
            // Gather simple word characters so keywords like `case`, `in`,
            // `esac` can be recognised for the case-pattern heuristic.
            if is_word_char_simple(c) {
                self.bump();
                buf.push(c);
                word.push(c);
                at_word_start = false;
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
                    // Comment to end of line; preserved in raw.
                    while let Some(ch) = self.peek() {
                        if ch == '\n' {
                            break;
                        }
                        self.bump();
                        buf.push(ch);
                    }
                }
                ')' => {
                    if depth == 1 && case_stack.last() == Some(&1) {
                        // Pattern terminator `)` inside a case arm.
                        self.bump();
                        buf.push(')');
                        if let Some(top) = case_stack.last_mut() {
                            *top = 2;
                        }
                        at_word_start = true;
                        continue;
                    }
                    self.bump();
                    buf.push(')');
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                    at_word_start = true;
                }
                '(' => {
                    self.bump();
                    buf.push('(');
                    depth += 1;
                    at_word_start = true;
                }
                ';' => {
                    // Consume a `;;`, `;&` or `;;&` operator; after it a new
                    // pattern begins in the innermost case.
                    self.bump();
                    buf.push(';');
                    if self.peek() == Some(';') {
                        buf.push(self.bump().unwrap());
                        if self.peek() == Some('&') {
                            buf.push(self.bump().unwrap());
                        }
                        if let Some(top) = case_stack.last_mut() {
                            if *top == 2 {
                                *top = 1;
                            }
                        }
                    } else if self.peek() == Some('&') {
                        buf.push(self.bump().unwrap());
                        if let Some(top) = case_stack.last_mut() {
                            if *top == 2 {
                                *top = 1;
                            }
                        }
                    }
                    at_word_start = true;
                }
                ' ' | '\t' | '\r' | '\n' | '|' | '&' | '<' | '>' => {
                    self.bump();
                    buf.push(c);
                    at_word_start = true;
                }
                '\'' => {
                    self.scan_single_quote(buf)?;
                    at_word_start = false;
                }
                '"' => {
                    self.scan_double_quote(buf)?;
                    at_word_start = false;
                }
                '`' => {
                    self.scan_backtick(buf)?;
                    at_word_start = false;
                }
                '\\' => {
                    buf.push(self.bump().unwrap());
                    if let Some(n) = self.bump() {
                        buf.push(n);
                    }
                    at_word_start = false;
                }
                '$' => {
                    self.scan_dollar(buf, false)?;
                    at_word_start = false;
                }
                other => {
                    self.bump();
                    buf.push(other);
                    at_word_start = false;
                }
            }
        }
    }

    /// Scan arithmetic text after an opening `((` (or `$((`) has been
    /// consumed, returning everything up to (not including) the matching
    /// `))`. Both closing parentheses are consumed.
    fn scan_arith_inner(&mut self) -> Result<String, ParseError> {
        let line = self.line;
        let column = self.column;
        let mut buf = String::new();
        let mut depth = 0usize;
        while let Some(c) = self.peek() {
            match c {
                ')' if depth == 0 => {
                    if self.peek_at(1) == Some(')') {
                        self.bump();
                        self.bump();
                        return Ok(buf);
                    }
                    // Lone ')' inside arithmetic: keep it (evaluator errors).
                    self.bump();
                    buf.push(')');
                }
                '(' => {
                    self.bump();
                    buf.push('(');
                    depth += 1;
                }
                ')' => {
                    self.bump();
                    buf.push(')');
                    depth -= 1;
                }
                '\'' => self.scan_single_quote(&mut buf)?,
                '"' => self.scan_double_quote(&mut buf)?,
                '`' => self.scan_backtick(&mut buf)?,
                '\\' => {
                    buf.push(self.bump().unwrap());
                    if let Some(n) = self.bump() {
                        buf.push(n);
                    }
                }
                '$' => {
                    // Nested expansions inside arithmetic; keep raw.
                    self.scan_dollar(&mut buf, false)?;
                }
                other => {
                    self.bump();
                    buf.push(other);
                }
            }
        }
        Err(self.unterminated("unexpected EOF while looking for matching `))'", line, column))
    }
}

fn is_word_break(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t' | '\r' | '\n' | '|' | '&' | ';' | '(' | ')' | '<' | '>'
    )
}

fn is_word_char_simple(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '/' || c == '*'
}
