//! awk lexer.
//!
//! The only context-sensitive decision is `/`: it starts a regex literal when
//! the previous token cannot end an expression, and is the division operator
//! otherwise. Regex literals are returned with their source text (escaped
//! `\/` unescaped) and are compiled later by the regex translator.

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Number(f64),
    Str(String),
    Regex(String),
    Ident(String),
    Keyword(Kw),

    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Semi,
    Comma,
    Newline,

    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    PlusPlus,
    MinusMinus,

    Assign,
    PlusAssign,
    MinusAssign,
    StarAssign,
    SlashAssign,
    PercentAssign,
    CaretAssign,

    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,

    AndAnd,
    OrOr,
    Bang,
    Tilde,
    NotTilde,
    Question,
    Colon,
    Dollar,
    Pipe,
    Append,

    Eof,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kw {
    Begin,
    End,
    Function,
    If,
    Else,
    While,
    For,
    In,
    Do,
    Break,
    Continue,
    Next,
    NextFile,
    Exit,
    Return,
    Delete,
    Print,
    Printf,
    Getline,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: Tok,
    pub line: usize,
}

pub struct LexError {
    pub message: String,
    pub line: usize,
}

fn kw_of(ident: &str) -> Option<Kw> {
    Some(match ident {
        "BEGIN" => Kw::Begin,
        "END" => Kw::End,
        "function" | "func" => Kw::Function,
        "if" => Kw::If,
        "else" => Kw::Else,
        "while" => Kw::While,
        "for" => Kw::For,
        "in" => Kw::In,
        "do" => Kw::Do,
        "break" => Kw::Break,
        "continue" => Kw::Continue,
        "next" => Kw::Next,
        "nextfile" => Kw::NextFile,
        "exit" => Kw::Exit,
        "return" => Kw::Return,
        "delete" => Kw::Delete,
        "print" => Kw::Print,
        "printf" => Kw::Printf,
        "getline" => Kw::Getline,
        _ => return None,
    })
}

/// True if a token can be the last token of an expression, meaning a
/// following `/` is division rather than the start of a regex literal.
fn ends_expression(tok: &Tok) -> bool {
    matches!(
        tok,
        Tok::Number(_)
            | Tok::Str(_)
            | Tok::Regex(_)
            | Tok::Ident(_)
            | Tok::RParen
            | Tok::RBracket
            | Tok::PlusPlus
            | Tok::MinusMinus
    )
}

pub fn lex(src: &str) -> Result<Vec<Token>, LexError> {
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut out: Vec<Token> = Vec::new();
    let push = |out: &mut Vec<Token>, tok: Tok, line: usize| out.push(Token { tok, line });

    while i < chars.len() {
        let c = chars[i];
        // Line continuation.
        if c == '\\' && i + 1 < chars.len() && chars[i + 1] == '\n' {
            i += 2;
            line += 1;
            continue;
        }
        match c {
            ' ' | '\t' | '\r' | '\x0c' | '\x0b' => {
                i += 1;
            }
            '\n' => {
                // Collapse consecutive newlines into one token.
                if !matches!(out.last().map(|t| &t.tok), Some(Tok::Newline)) {
                    push(&mut out, Tok::Newline, line);
                }
                line += 1;
                i += 1;
            }
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '"' => {
                let start_line = line;
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < chars.len() {
                    let ch = chars[i];
                    if ch == '"' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    if ch == '\n' {
                        return Err(LexError {
                            message: "unterminated string".into(),
                            line: start_line,
                        });
                    }
                    if ch == '\\' {
                        i += 1;
                        if i >= chars.len() {
                            break;
                        }
                        let e = chars[i];
                        i += 1;
                        match e {
                            'n' => s.push('\n'),
                            't' => s.push('\t'),
                            'r' => s.push('\r'),
                            'b' => s.push('\x08'),
                            'f' => s.push('\x0c'),
                            'v' => s.push('\x0b'),
                            'a' => s.push('\x07'),
                            '\\' => s.push('\\'),
                            '"' => s.push('"'),
                            '/' => s.push('/'),
                            '\n' => {
                                line += 1;
                            }
                            '0'..='7' => {
                                let mut val = (e as u32) - ('0' as u32);
                                let mut n = 1;
                                while n < 3 && i < chars.len() && ('0'..='7').contains(&chars[i]) {
                                    val = val * 8 + (chars[i] as u32 - '0' as u32);
                                    i += 1;
                                    n += 1;
                                }
                                if let Some(ch) = char::from_u32(val & 0xff) {
                                    s.push(ch);
                                }
                            }
                            'x' => {
                                let mut val = 0u32;
                                let mut n = 0;
                                while n < 2 && i < chars.len() {
                                    if let Some(d) = chars[i].to_digit(16) {
                                        val = val * 16 + d;
                                        i += 1;
                                        n += 1;
                                    } else {
                                        break;
                                    }
                                }
                                if n == 0 {
                                    s.push('x');
                                } else if let Some(ch) = char::from_u32(val) {
                                    s.push(ch);
                                }
                            }
                            other => s.push(other),
                        }
                        continue;
                    }
                    s.push(ch);
                    i += 1;
                }
                if !closed {
                    return Err(LexError {
                        message: "unterminated string".into(),
                        line: start_line,
                    });
                }
                push(&mut out, Tok::Str(s), start_line);
            }
            '/' if !ends_expression(&out.last().map(|t| t.tok.clone()).unwrap_or(Tok::Newline)) => {
                // Regex literal.
                let start_line = line;
                i += 1;
                let mut pat = String::new();
                let mut in_bracket = false;
                let mut bracket_first = false;
                let mut closed = false;
                while i < chars.len() {
                    let ch = chars[i];
                    if ch == '\n' {
                        return Err(LexError {
                            message: "unterminated regex".into(),
                            line: start_line,
                        });
                    }
                    if ch == '\\' {
                        if i + 1 >= chars.len() {
                            break;
                        }
                        let n = chars[i + 1];
                        i += 2;
                        if n == '/' {
                            pat.push('/');
                        } else if n == '\n' {
                            return Err(LexError {
                                message: "unterminated regex".into(),
                                line: start_line,
                            });
                        } else {
                            pat.push('\\');
                            pat.push(n);
                        }
                        bracket_first = false;
                        continue;
                    }
                    if in_bracket {
                        pat.push(ch);
                        i += 1;
                        if bracket_first && ch == ']' {
                            bracket_first = false;
                        } else if ch == ']' {
                            in_bracket = false;
                        } else if ch == '[' && i < chars.len() && matches!(chars[i], ':' | '.' | '=') {
                            let kind = chars[i];
                            pat.push(kind);
                            i += 1;
                            while i < chars.len() {
                                let d = chars[i];
                                pat.push(d);
                                i += 1;
                                if d == kind && i < chars.len() && chars[i] == ']' {
                                    pat.push(']');
                                    i += 1;
                                    break;
                                }
                            }
                            bracket_first = false;
                        } else if !(ch == '^' && bracket_first) {
                            bracket_first = false;
                        }
                        continue;
                    }
                    if ch == '/' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    if ch == '[' {
                        in_bracket = true;
                        bracket_first = true;
                        pat.push(ch);
                        i += 1;
                        continue;
                    }
                    pat.push(ch);
                    i += 1;
                }
                if !closed {
                    return Err(LexError {
                        message: "unterminated regex".into(),
                        line: start_line,
                    });
                }
                push(&mut out, Tok::Regex(pat), start_line);
            }
            '0'..='9' | '.' if c != '.' || (i + 1 < chars.len() && chars[i + 1].is_ascii_digit()) => {
                let start = i;
                // Hex literal (gawk extension).
                if c == '0' && i + 1 < chars.len() && (chars[i + 1] == 'x' || chars[i + 1] == 'X') {
                    i += 2;
                    let hstart = i;
                    while i < chars.len() && chars[i].is_ascii_hexdigit() {
                        i += 1;
                    }
                    let text: String = chars[hstart..i].iter().collect();
                    let n = u64::from_str_radix(&text, 16).unwrap_or(0) as f64;
                    push(&mut out, Tok::Number(n), line);
                    continue;
                }
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                if i < chars.len() && chars[i] == '.' {
                    i += 1;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
                    let save = i;
                    i += 1;
                    if i < chars.len() && (chars[i] == '+' || chars[i] == '-') {
                        i += 1;
                    }
                    let dstart = i;
                    while i < chars.len() && chars[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i == dstart {
                        i = save;
                    }
                }
                let text: String = chars[start..i].iter().collect();
                let n = text.parse::<f64>().unwrap_or(0.0);
                push(&mut out, Tok::Number(n), line);
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let text: String = chars[start..i].iter().collect();
                let tok = match kw_of(&text) {
                    Some(k) => Tok::Keyword(k),
                    None => Tok::Ident(text),
                };
                push(&mut out, tok, line);
            }
            _ => {
                let next = chars.get(i + 1).copied();
                let (tok, len) = match (c, next) {
                    ('+', Some('+')) => (Tok::PlusPlus, 2),
                    ('-', Some('-')) => (Tok::MinusMinus, 2),
                    ('+', Some('=')) => (Tok::PlusAssign, 2),
                    ('-', Some('=')) => (Tok::MinusAssign, 2),
                    ('*', Some('=')) => (Tok::StarAssign, 2),
                    ('/', Some('=')) => (Tok::SlashAssign, 2),
                    ('%', Some('=')) => (Tok::PercentAssign, 2),
                    ('^', Some('=')) => (Tok::CaretAssign, 2),
                    ('*', Some('*')) => {
                        if next == Some('*') && chars.get(i + 2) == Some(&'=') {
                            (Tok::CaretAssign, 3)
                        } else {
                            (Tok::Caret, 2)
                        }
                    }
                    ('=', Some('=')) => (Tok::Eq, 2),
                    ('!', Some('=')) => (Tok::Ne, 2),
                    ('<', Some('=')) => (Tok::Le, 2),
                    ('>', Some('=')) => (Tok::Ge, 2),
                    ('>', Some('>')) => (Tok::Append, 2),
                    ('&', Some('&')) => (Tok::AndAnd, 2),
                    ('|', Some('|')) => (Tok::OrOr, 2),
                    ('!', Some('~')) => (Tok::NotTilde, 2),
                    ('{', _) => (Tok::LBrace, 1),
                    ('}', _) => (Tok::RBrace, 1),
                    ('(', _) => (Tok::LParen, 1),
                    (')', _) => (Tok::RParen, 1),
                    ('[', _) => (Tok::LBracket, 1),
                    (']', _) => (Tok::RBracket, 1),
                    (';', _) => (Tok::Semi, 1),
                    (',', _) => (Tok::Comma, 1),
                    ('+', _) => (Tok::Plus, 1),
                    ('-', _) => (Tok::Minus, 1),
                    ('*', _) => (Tok::Star, 1),
                    ('/', _) => (Tok::Slash, 1),
                    ('%', _) => (Tok::Percent, 1),
                    ('^', _) => (Tok::Caret, 1),
                    ('=', _) => (Tok::Assign, 1),
                    ('<', _) => (Tok::Lt, 1),
                    ('>', _) => (Tok::Gt, 1),
                    ('!', _) => (Tok::Bang, 1),
                    ('~', _) => (Tok::Tilde, 1),
                    ('?', _) => (Tok::Question, 1),
                    (':', _) => (Tok::Colon, 1),
                    ('$', _) => (Tok::Dollar, 1),
                    ('|', _) => (Tok::Pipe, 1),
                    _ => {
                        return Err(LexError {
                            message: format!("unexpected character `{}'", c),
                            line,
                        })
                    }
                };
                i += len;
                push(&mut out, tok, line);
            }
        }
    }
    push(&mut out, Tok::Eof, line);
    Ok(out)
}
