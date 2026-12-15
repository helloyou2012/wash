//! Recursive-descent parser producing an [`crate::ast::Script`].

use std::collections::VecDeque;

use crate::ast::*;
use crate::error::ParseError;
use crate::lexer::{Lexer, PendingHeredoc, Token, TokenKind};

const REDIR_OPS: &[&str] = &[];

pub struct Parser {
    lexer: Lexer,
    cur: Token,
    peeked: VecDeque<Token>,
    heredocs: Vec<Heredoc>,
}

/// Parse a complete script.
pub fn parse(source: &str) -> Result<Script, ParseError> {
    Parser::new(source)?.parse_script()
}

/// True when a parse error is solely caused by reaching end of input, which
/// means the REPL should keep reading with a PS2 prompt.
pub fn is_incomplete(source: &str) -> bool {
    match parse(source) {
        Ok(_) => {
            // An unclosed heredoc at EOF is accepted by the parser; treat a
            // trailing line continuation as incomplete so the prompt waits.
            let mut it = source.chars().rev();
            let last = it.next();
            let prev = it.next();
            last == Some('\\') && !(prev == Some('\\'))
        }
        Err(e) => e.at_eof,
    }
}

impl Parser {
    pub fn new(source: &str) -> Result<Self, ParseError> {
        let mut lexer = Lexer::new(source);
        let first = lexer.next_token()?;
        let mut p = Self {
            lexer,
            cur: first,
            peeked: VecDeque::new(),
            heredocs: Vec::new(),
        };
        p.merge_heredocs();
        Ok(p)
    }

    fn merge_heredocs(&mut self) {
        for (id, body) in self.lexer.take_completed_heredocs() {
            if let Some(h) = self.heredocs.get_mut(id) {
                h.body = body;
            }
        }
    }

    fn pull(&mut self) -> Result<Token, ParseError> {
        let tok = self.lexer.next_token()?;
        self.merge_heredocs();
        Ok(tok)
    }

    fn next_from_stream(&mut self) -> Result<Token, ParseError> {
        if let Some(t) = self.peeked.pop_front() {
            Ok(t)
        } else {
            self.pull()
        }
    }

    fn ensure_peek(&mut self, n: usize) -> Result<(), ParseError> {
        while self.peeked.len() < n {
            let t = self.pull()?;
            self.peeked.push_back(t);
        }
        Ok(())
    }

    fn peek_n(&mut self, n: usize) -> Result<&Token, ParseError> {
        self.ensure_peek(n + 1)?;
        Ok(&self.peeked[n])
    }

    fn advance(&mut self) -> Result<Token, ParseError> {
        let next = self.next_from_stream()?;
        Ok(std::mem::replace(&mut self.cur, next))
    }

    fn is_word(&self, w: &str) -> bool {
        matches!(&self.cur.kind, TokenKind::Word(x) if x == w)
    }


    fn at_eof(&self) -> bool {
        matches!(self.cur.kind, TokenKind::Eof)
    }

    fn unexpected<T>(&self) -> Result<T, ParseError> {
        let s = self.cur.span;
        if self.at_eof() {
            return Err(ParseError::new(
                "syntax error: unexpected end of file",
                s.line,
                s.column,
                true,
            ));
        }
        Err(ParseError::new(
            format!("syntax error near unexpected token {}", self.cur.kind.describe()),
            s.line,
            s.column,
            false,
        ))
    }

    fn unexpected_at<T>(&self, tok: &Token) -> Result<T, ParseError> {
        if matches!(tok.kind, TokenKind::Eof) {
            return Err(ParseError::new(
                "syntax error: unexpected end of file",
                tok.span.line,
                tok.span.column,
                true,
            ));
        }
        Err(ParseError::new(
            format!("syntax error near unexpected token {}", tok.kind.describe()),
            tok.span.line,
            tok.span.column,
            false,
        ))
    }

    fn expect_word_value(&mut self, expected: &str) -> Result<Word, ParseError> {
        match &self.cur.kind {
            TokenKind::Word(raw) => {
                let w = Word::new(raw.clone(), self.cur.span);
                self.advance()?;
                Ok(w)
            }
            TokenKind::Eof => Err(ParseError::new(
                format!("syntax error: unexpected end of file (expecting `{}`)", expected),
                self.cur.span.line,
                self.cur.span.column,
                true,
            )),
            _ => self.unexpected(),
        }
    }

    fn expect_reserved(&mut self, kw: &str) -> Result<(), ParseError> {
        if self.is_word(kw) {
            self.advance()?;
            return Ok(());
        }
        if self.at_eof() {
            return Err(ParseError::new(
                format!("syntax error: unexpected end of file (expecting `{}`)", kw),
                self.cur.span.line,
                self.cur.span.column,
                true,
            ));
        }
        self.unexpected()
    }

    fn skip_newlines(&mut self) -> Result<(), ParseError> {
        while matches!(self.cur.kind, TokenKind::Newline) {
            self.advance()?;
        }
        Ok(())
    }

    pub fn parse_script(mut self) -> Result<Script, ParseError> {
        let mut lists = Vec::new();
        loop {
            let list = self.parse_list(&[])?;
            let nonempty = !list.items.is_empty();
            if nonempty {
                lists.push(list);
            }
            if self.at_eof() {
                break;
            }
            if !nonempty {
                return self.unexpected();
            }
        }
        Ok(Script {
            lists,
            heredocs: self.heredocs,
        })
    }

    fn at_stop(&self, stop_words: &[&str]) -> bool {
        match &self.cur.kind {
            TokenKind::Eof
            | TokenKind::DSemi
            | TokenKind::SemiAnd
            | TokenKind::DSemiAnd
            | TokenKind::RParen => true,
            TokenKind::Word(w) => stop_words.contains(&w.as_str()),
            _ => false,
        }
    }

    fn parse_list(&mut self, stop_words: &[&str]) -> Result<List, ParseError> {
        let start = self.cur.span;
        let mut items = Vec::new();
        let mut end = start;
        loop {
            while matches!(self.cur.kind, TokenKind::Newline | TokenKind::Semi | TokenKind::Amp) {
                self.advance()?;
            }
            if self.at_stop(stop_words) {
                break;
            }
            let and_or = self.parse_and_or()?;
            let mut background = false;
            match self.cur.kind {
                TokenKind::Semi | TokenKind::Newline => {
                    self.advance()?;
                }
                TokenKind::Amp => {
                    background = true;
                    self.advance()?;
                }
                _ => {
                    if !self.at_stop(stop_words) {
                        return self.unexpected();
                    }
                }
            }
            let span = and_or.span;
            items.push(ListItem {
                and_or,
                background,
                span,
            });
            end = self.cur.span;
        }
        Ok(List {
            items,
            span: Span::new(start.start, end.end.max(start.end), start.line, start.column),
        })
    }

    fn parse_and_or(&mut self) -> Result<AndOr, ParseError> {
        let first = self.parse_pipeline()?;
        let start = first.span;
        let mut rest = Vec::new();
        loop {
            let op = match self.cur.kind {
                TokenKind::AndIf => AndOrOp::And,
                TokenKind::OrIf => AndOrOp::Or,
                _ => break,
            };
            self.advance()?;
            self.skip_newlines()?;
            let rhs = self.parse_pipeline()?;
            rest.push((op, rhs));
        }
        Ok(AndOr {
            first,
            rest,
            span: start,
        })
    }

    fn at_pipeline_end(&self) -> bool {
        matches!(
            self.cur.kind,
            TokenKind::Eof
                | TokenKind::Newline
                | TokenKind::Semi
                | TokenKind::Amp
                | TokenKind::AndIf
                | TokenKind::OrIf
                | TokenKind::DSemi
                | TokenKind::SemiAnd
                | TokenKind::DSemiAnd
                | TokenKind::RParen
        )
    }

    fn parse_pipeline(&mut self) -> Result<Pipeline, ParseError> {
        let start = self.cur.span;
        let mut negated = false;
        let mut timed = None;
        loop {
            if self.is_word("!") {
                self.advance()?;
                negated = !negated;
                continue;
            }
            if self.is_word("time") {
                self.advance()?;
                if self.is_word("-p") {
                    self.advance()?;
                    timed = Some(TimeStyle::Posix);
                } else {
                    timed = Some(TimeStyle::Default);
                }
                continue;
            }
            break;
        }
        let mut commands = Vec::new();
        if self.at_pipeline_end() {
            if timed.is_none() {
                return self.unexpected();
            }
        } else {
            commands.push(self.parse_command()?);
        }
        while matches!(self.cur.kind, TokenKind::Pipe) {
            self.advance()?;
            self.skip_newlines()?;
            commands.push(self.parse_command()?);
        }
        Ok(Pipeline {
            negated,
            timed,
            commands,
            span: start,
        })
    }

    fn parse_command(&mut self) -> Result<Command, ParseError> {
        if self.is_word("function") {
            return self.parse_function_keyword();
        }
        // `name() compound` function definition.
        if let TokenKind::Word(w) = &self.cur.kind {
            let candidate = if is_valid_name(w) { Some(w.clone()) } else { None };
            if let Some(name) = candidate {
            if matches!(self.peek_n(0)?.kind, TokenKind::LParen) {
                if matches!(self.peek_n(1)?.kind, TokenKind::RParen) {
                    let start = self.cur.span;
                    self.advance()?; // name
                    self.advance()?; // (
                    self.advance()?; // )
                    self.skip_newlines()?;
                    let body = self.parse_compound_command()?;
                    return Ok(Command::FunctionDef {
                        name,
                        body: Box::new(body),
                        redirects: Vec::new(),
                        span: start,
                    });
                }
            }
            }
        }
        match &self.cur.kind {
            TokenKind::Word(w) => match w.as_str() {
                "{" | "if" | "for" | "while" | "until" | "case" | "select" | "[[" => {
                    self.parse_compound_command()
                }
                "}" | "then" | "elif" | "else" | "fi" | "do" | "done" | "esac" | "]]" => {
                    self.unexpected()
                }
                _ => self.parse_simple_command(),
            },
            TokenKind::LParen | TokenKind::DLParen => self.parse_compound_command(),
            _ => self.parse_simple_command(),
        }
    }

    fn parse_function_keyword(&mut self) -> Result<Command, ParseError> {
        let start = self.cur.span;
        self.advance()?; // function
        let name = match &self.cur.kind {
            TokenKind::Word(w) if is_valid_name(w) => {
                let n = w.clone();
                self.advance()?;
                n
            }
            _ => return self.unexpected(),
        };
        if matches!(self.cur.kind, TokenKind::LParen) {
            self.advance()?;
            if !matches!(self.cur.kind, TokenKind::RParen) {
                return self.unexpected();
            }
            self.advance()?;
        }
        self.skip_newlines()?;
        let body = self.parse_compound_command()?;
        Ok(Command::FunctionDef {
            name,
            body: Box::new(body),
            redirects: Vec::new(),
            span: start,
        })
    }

    fn parse_trailing_redirects(&mut self) -> Result<Vec<Redirect>, ParseError> {
        let mut redirects = Vec::new();
        loop {
            if self.at_redirect_start()? {
                redirects.push(self.parse_redirect()?);
            } else {
                break;
            }
        }
        Ok(redirects)
    }

    fn at_redirect_start(&mut self) -> Result<bool, ParseError> {
        if self.cur.kind.is_redir_op() {
            return Ok(true);
        }
        if matches!(self.cur.kind, TokenKind::IoNumber(_)) {
            let next = self.peek_n(0)?;
            return Ok(next.kind.is_redir_op());
        }
        Ok(false)
    }

    fn parse_compound_command(&mut self) -> Result<Command, ParseError> {
        let start = self.cur.span;
        let kind = match &self.cur.kind {
            TokenKind::Word(w) => match w.as_str() {
                "{" => {
                    self.advance()?;
                    let list = self.parse_list(&["}"])?;
                    self.expect_reserved("}")?;
                    CompoundCommand::BraceGroup(list)
                }
                "if" => self.parse_if()?,
                "while" | "until" => {
                    let until = w == "until";
                    self.advance()?;
                    let cond = self.parse_list(&["do"])?;
                    self.expect_reserved("do")?;
                    let body = self.parse_list(&["done"])?;
                    self.expect_reserved("done")?;
                    CompoundCommand::While { until, cond, body }
                }
                "for" | "select" => self.parse_for_select(w == "select")?,
                "case" => self.parse_case()?,
                "[[" => self.parse_cond_command()?,
                _ => return self.unexpected(),
            },
            TokenKind::LParen => {
                self.advance()?;
                let list = self.parse_list(&[])?;
                if !matches!(self.cur.kind, TokenKind::RParen) {
                    if self.at_eof() {
                        return Err(ParseError::new(
                            "syntax error: unexpected end of file (expecting `)`)",
                            self.cur.span.line,
                            self.cur.span.column,
                            true,
                        ));
                    }
                    return self.unexpected();
                }
                self.advance()?;
                CompoundCommand::Subshell(list)
            }
            TokenKind::DLParen => {
                // Arithmetic command. The lexer is positioned right after
                // `((`; consume raw text up to the matching `))`.
                let raw = self.lexer.read_arith_command()?;
                self.cur = self.pull()?;
                CompoundCommand::Arithmetic(raw)
            }
            _ => return self.unexpected(),
        };
        let redirects = self.parse_trailing_redirects()?;
        let end = self.cur.span;
        Ok(Command::Compound {
            kind,
            redirects,
            span: Span::new(start.start, end.start.max(start.end), start.line, start.column),
        })
    }

    fn parse_if(&mut self) -> Result<CompoundCommand, ParseError> {
        self.advance()?; // if
        let mut branches = Vec::new();
        let cond = self.parse_list(&["then"])?;
        self.expect_reserved("then")?;
        let body = self.parse_list(&["elif", "else", "fi"])?;
        branches.push((cond, body));
        loop {
            if self.is_word("elif") {
                self.advance()?;
                let cond = self.parse_list(&["then"])?;
                self.expect_reserved("then")?;
                let body = self.parse_list(&["elif", "else", "fi"])?;
                branches.push((cond, body));
            } else {
                break;
            }
        }
        let else_body = if self.is_word("else") {
            self.advance()?;
            Some(self.parse_list(&["fi"])?)
        } else {
            None
        };
        self.expect_reserved("fi")?;
        Ok(CompoundCommand::If {
            branches,
            else_body,
        })
    }

    fn parse_for_select(&mut self, select: bool) -> Result<CompoundCommand, ParseError> {
        self.advance()?; // for / select
        // C-style `for (( init; cond; step ))`
        if !select && matches!(self.cur.kind, TokenKind::DLParen) {
            let raw = self.lexer.read_arith_command()?;
            self.cur = self.pull()?;
            let parts = split_top_level(&raw, ';');
            if parts.len() != 3 {
                return Err(ParseError::new(
                    "syntax error: arithmetic for statement needs three expressions",
                    self.cur.span.line,
                    self.cur.span.column,
                    false,
                ));
            }
            if matches!(self.cur.kind, TokenKind::Semi | TokenKind::Newline) {
                self.advance()?;
            }
            self.skip_newlines()?;
            self.expect_reserved("do")?;
            let body = self.parse_list(&["done"])?;
            self.expect_reserved("done")?;
            return Ok(CompoundCommand::CFor {
                init: parts[0].trim().to_string(),
                cond: parts[1].trim().to_string(),
                step: parts[2].trim().to_string(),
                body,
            });
        }
        let var = match &self.cur.kind {
            TokenKind::Word(w) if is_valid_name(w) => {
                let n = w.clone();
                self.advance()?;
                n
            }
            _ => return self.unexpected(),
        };
        let mut words = None;
        self.skip_newlines()?;
        if self.is_word("in") {
            self.advance()?;
            let mut ws = Vec::new();
            while let TokenKind::Word(raw) = &self.cur.kind {
                ws.push(Word::new(raw.clone(), self.cur.span));
                self.advance()?;
            }
            words = Some(ws);
        }
        if matches!(self.cur.kind, TokenKind::Semi | TokenKind::Newline) {
            self.advance()?;
        } else if !self.is_word("do") {
            return self.unexpected();
        }
        self.skip_newlines()?;
        self.expect_reserved("do")?;
        let body = self.parse_list(&["done"])?;
        self.expect_reserved("done")?;
        if select {
            Ok(CompoundCommand::Select { var, words, body })
        } else {
            Ok(CompoundCommand::For { var, words, body })
        }
    }

    fn parse_case(&mut self) -> Result<CompoundCommand, ParseError> {
        self.advance()?; // case
        let word = self.expect_word_value("word")?;
        self.skip_newlines()?;
        self.expect_reserved("in")?;
        let mut arms = Vec::new();
        loop {
            self.skip_newlines()?;
            if self.is_word("esac") {
                self.advance()?;
                break;
            }
            if self.at_eof() {
                return Err(ParseError::new(
                    "syntax error: unexpected end of file (expecting `esac`)",
                    self.cur.span.line,
                    self.cur.span.column,
                    true,
                ));
            }
            let arm_start = self.cur.span;
            if matches!(self.cur.kind, TokenKind::LParen) {
                self.advance()?;
            }
            let mut patterns = Vec::new();
            loop {
                patterns.push(self.expect_word_value("pattern")?);
                if matches!(self.cur.kind, TokenKind::Pipe) {
                    self.advance()?;
                    continue;
                }
                break;
            }
            if !matches!(self.cur.kind, TokenKind::RParen) {
                return self.unexpected();
            }
            self.advance()?;
            let body = self.parse_list(&["esac"])?;
            let terminator = match &self.cur.kind {
                TokenKind::DSemi => {
                    self.advance()?;
                    CaseTerminator::Break
                }
                TokenKind::SemiAnd => {
                    self.advance()?;
                    CaseTerminator::FallThrough
                }
                TokenKind::DSemiAnd => {
                    self.advance()?;
                    CaseTerminator::ContinueMatch
                }
                TokenKind::Word(w) if w == "esac" => {
                    self.advance()?;
                    arms.push(CaseArm {
                        patterns,
                        body,
                        terminator: CaseTerminator::Break,
                        span: arm_start,
                    });
                    break;
                }
                TokenKind::Eof => {
                    return Err(ParseError::new(
                        "syntax error: unexpected end of file (expecting `esac`)",
                        self.cur.span.line,
                        self.cur.span.column,
                        true,
                    ));
                }
                _ => return self.unexpected(),
            };
            arms.push(CaseArm {
                patterns,
                body,
                terminator,
                span: arm_start,
            });
        }
        Ok(CompoundCommand::Case { word, arms })
    }

    fn parse_cond_command(&mut self) -> Result<CompoundCommand, ParseError> {
        self.advance()?; // [[
        let expr = self.parse_cond_or()?;
        if !self.is_word("]]") {
            if self.at_eof() {
                return Err(ParseError::new(
                    "syntax error: unexpected end of file (expecting `]]`)",
                    self.cur.span.line,
                    self.cur.span.column,
                    true,
                ));
            }
            return self.unexpected();
        }
        self.advance()?; // ]]
        Ok(CompoundCommand::Cond(expr))
    }

    fn parse_cond_or(&mut self) -> Result<CondExpr, ParseError> {
        let mut left = self.parse_cond_and()?;
        while matches!(self.cur.kind, TokenKind::OrIf) {
            self.advance()?;
            self.skip_newlines()?;
            let right = self.parse_cond_and()?;
            left = CondExpr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_cond_and(&mut self) -> Result<CondExpr, ParseError> {
        let mut left = self.parse_cond_not()?;
        while matches!(self.cur.kind, TokenKind::AndIf) {
            self.advance()?;
            self.skip_newlines()?;
            let right = self.parse_cond_not()?;
            left = CondExpr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_cond_not(&mut self) -> Result<CondExpr, ParseError> {
        if self.is_word("!") {
            self.advance()?;
            let inner = self.parse_cond_not()?;
            return Ok(CondExpr::Not(Box::new(inner)));
        }
        self.parse_cond_primary()
    }

    fn parse_cond_primary(&mut self) -> Result<CondExpr, ParseError> {
        if matches!(self.cur.kind, TokenKind::LParen) {
            self.advance()?;
            let inner = self.parse_cond_or()?;
            if !matches!(self.cur.kind, TokenKind::RParen) {
                return self.unexpected();
            }
            self.advance()?;
            return Ok(inner);
        }
        let left = match &self.cur.kind {
            TokenKind::Word(w) => {
                let word = Word::new(w.clone(), self.cur.span);
                self.advance()?;
                word
            }
            TokenKind::Eof => {
                return Err(ParseError::new(
                    "syntax error: unexpected end of file (expecting `]]`)",
                    self.cur.span.line,
                    self.cur.span.column,
                    true,
                ))
            }
            _ => return self.unexpected(),
        };

        // Binary operator? `=~` needs special lexing of its RHS.
        let binary_op: Option<String> = match &self.cur.kind {
            TokenKind::Word(w)
                if matches!(
                    w.as_str(),
                    "=" | "==" | "!=" | "=~" | "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" | "-nt" | "-ot" | "-ef"
                ) =>
            {
                Some(w.clone())
            }
            TokenKind::Less => Some("<".to_string()),
            TokenKind::Great => Some(">".to_string()),
            _ => None,
        };
        if let Some(op) = binary_op {
            if op == "=~" {
                // The regex operand may contain `(`, `)`, `|` which are
                // operators to the ordinary lexer. Read it as a single raw
                // regex word directly from the lexer.
                let tok = match self.lexer.read_regex_word()? {
                    Some(t) => t,
                    None => {
                        return Err(ParseError::new(
                            "syntax error: expected a regular expression after `=~`",
                            self.cur.span.line,
                            self.cur.span.column,
                            self.at_eof(),
                        ))
                    }
                };
                let right = match tok.kind {
                    TokenKind::Word(w) => Word::new(w, tok.span),
                    _ => return self.unexpected_at(&tok),
                };
                self.cur = self.pull()?;
                return Ok(CondExpr::Binary { left, op, right });
            }
            self.advance()?;
            let right = match &self.cur.kind {
                TokenKind::Word(w) => {
                    let word = Word::new(w.clone(), self.cur.span);
                    self.advance()?;
                    word
                }
                _ => return self.unexpected(),
            };
            return Ok(CondExpr::Binary { left, op, right });
        }

        // Unary operator?
        if is_cond_unary(&left.raw) {
            let operand = match &self.cur.kind {
                TokenKind::Word(w) => {
                    let word = Word::new(w.clone(), self.cur.span);
                    self.advance()?;
                    word
                }
                _ => return self.unexpected(),
            };
            return Ok(CondExpr::Unary {
                op: left.raw,
                operand,
            });
        }
        Ok(CondExpr::Word(left))
    }

    fn parse_redirect(&mut self) -> Result<Redirect, ParseError> {
        let start = self.cur.span;
        let fd = if let TokenKind::IoNumber(n) = self.cur.kind {
            self.advance()?;
            Some(n)
        } else {
            None
        };
        let (op, need_target) = match self.cur.kind {
            TokenKind::Less => (RedirOp::Less, true),
            TokenKind::Great => (RedirOp::Great, true),
            TokenKind::DGreat => (RedirOp::DGreat, true),
            TokenKind::LessGreat => (RedirOp::LessGreat, true),
            TokenKind::Clobber => (RedirOp::Clobber, true),
            TokenKind::GreatAnd => (RedirOp::GreatAnd, true),
            TokenKind::LessAnd => (RedirOp::LessAnd, true),
            TokenKind::AndGreat => (RedirOp::AndGreat, true),
            TokenKind::AndDGreat => (RedirOp::AndDGreat, true),
            TokenKind::DLess => (RedirOp::HereDoc, false),
            TokenKind::DLessDash => (RedirOp::HereDocStrip, false),
            TokenKind::TLess => (RedirOp::HereString, true),
            _ => return self.unexpected(),
        };
        let _ = need_target;
        self.advance()?; // operator
        let (target_raw, target_span) = match &self.cur.kind {
            TokenKind::Word(w) => (w.clone(), self.cur.span),
            _ => return self.unexpected(),
        };
        let target = Word::new(target_raw, target_span);
        let mut heredoc = None;
        if matches!(op, RedirOp::HereDoc | RedirOp::HereDocStrip) {
            let (delimiter, quoted) = unquote_delimiter(&target.raw);
            let id = self.heredocs.len();
            let strip_tabs = op == RedirOp::HereDocStrip;
            self.heredocs.push(Heredoc {
                body: String::new(),
                quoted,
                strip_tabs,
            });
            // Queue BEFORE advancing past the delimiter word: advancing may
            // pull the newline token, which triggers the lexer to read all
            // pending heredoc bodies.
            self.lexer.queue_heredoc(PendingHeredoc {
                id,
                delimiter,
                quoted,
                strip_tabs,
            });
            heredoc = Some(id);
        }
        self.advance()?; // consume delimiter word
        Ok(Redirect {
            fd,
            op,
            target,
            heredoc,
            span: start,
        })
    }

    fn parse_simple_command(&mut self) -> Result<Command, ParseError> {
        let start = self.cur.span;
        let mut assignments = Vec::new();
        let mut words: Vec<Word> = Vec::new();
        let mut redirects = Vec::new();
        loop {
            if self.cur.kind.is_redir_op() {
                redirects.push(self.parse_redirect()?);
                continue;
            }
            if let TokenKind::IoNumber(_) = self.cur.kind {
                if self.peek_n(0)?.kind.is_redir_op() {
                    redirects.push(self.parse_redirect()?);
                    continue;
                }
                return self.unexpected();
            }
            let TokenKind::Word(raw) = &self.cur.kind else {
                break;
            };
            let raw = raw.clone();
            let span = self.cur.span;
            if words.is_empty() {
                if let Some((name, index, append, value_raw)) = split_assignment(&raw) {
                    // Array literal `name=( ... )` / `name+=( ... )`.
                    let is_array = value_raw.is_empty()
                        && matches!(self.peek_n(0)?.kind, TokenKind::LParen);
                    if is_array {
                        self.advance()?; // assignment word
                        self.advance()?; // (
                        let mut elements = Vec::new();
                        loop {
                            self.skip_newlines()?;
                            match &self.cur.kind {
                                TokenKind::RParen => {
                                    self.advance()?;
                                    break;
                                }
                                TokenKind::Word(w) => {
                                    elements.push(Word::new(w.clone(), self.cur.span));
                                    self.advance()?;
                                }
                                TokenKind::Eof => {
                                    return Err(ParseError::new(
                                        "syntax error: unexpected end of file (expecting `)`)",
                                        self.cur.span.line,
                                        self.cur.span.column,
                                        true,
                                    ));
                                }
                                _ => return self.unexpected(),
                            }
                        }
                        assignments.push(Assignment {
                            name,
                            index,
                            append,
                            value: AssignmentValue::Array(elements),
                            span,
                        });
                        continue;
                    }
                    self.advance()?;
                    let value = Word::new(value_raw, span);
                    assignments.push(Assignment {
                        name,
                        index,
                        append,
                        value: AssignmentValue::Scalar(value),
                        span,
                    });
                    continue;
                }
            }
            self.advance()?;
            words.push(Word::new(raw, span));
        }
        if assignments.is_empty() && words.is_empty() && redirects.is_empty() {
            return self.unexpected();
        }
        let _ = REDIR_OPS;
        let end = self.cur.span;
        Ok(Command::Simple(SimpleCommand {
            assignments,
            words,
            redirects,
            span: Span::new(start.start, end.start.max(start.end), start.line, start.column),
        }))
    }
}

/// Valid shell identifier (used for variable and function names).
pub fn is_valid_name(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_cond_unary(op: &str) -> bool {
    matches!(
        op,
        "-a" | "-b"
            | "-c"
            | "-d"
            | "-e"
            | "-f"
            | "-g"
            | "-h"
            | "-k"
            | "-L"
            | "-n"
            | "-o"
            | "-p"
            | "-r"
            | "-s"
            | "-S"
            | "-t"
            | "-u"
            | "-v"
            | "-w"
            | "-x"
            | "-z"
            | "-G"
            | "-O"
            | "-N"
    )
}

/// Split a raw word of the form `NAME=value`, `NAME+=value` or `NAME[idx]=value`.
/// Returns `(name, index, append, value_raw)`.
pub fn split_assignment(raw: &str) -> Option<(String, Option<String>, bool, String)> {
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    // First char must be a letter or underscore (unquoted).
    if !(chars.first().is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')) {
        return None;
    }
    let mut name = String::new();
    while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
        name.push(chars[i]);
        i += 1;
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
        if depth != 0 || i >= chars.len() || chars[i] != ']' {
            return None;
        }
        let idx: String = chars[start..i].iter().collect();
        index = Some(idx);
        i += 1;
    }
    let mut append = false;
    if i < chars.len() && chars[i] == '+' {
        append = true;
        i += 1;
    }
    if i >= chars.len() || chars[i] != '=' {
        return None;
    }
    i += 1;
    let value: String = chars[i..].iter().collect();
    Some((name, index, append, value))
}

/// Remove quoting from a here-document delimiter, returning the literal
/// delimiter and whether any quoting was present.
pub fn unquote_delimiter(raw: &str) -> (String, bool) {
    let mut out = String::new();
    let mut quoted = false;
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\'' => {
                quoted = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    out.push(chars[i]);
                    i += 1;
                }
                i += 1;
            }
            '"' => {
                quoted = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        let next = chars[i + 1];
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            out.push(next);
                            i += 2;
                            continue;
                        }
                    }
                    out.push(chars[i]);
                    i += 1;
                }
                i += 1;
            }
            '\\' => {
                quoted = true;
                i += 1;
                if i < chars.len() {
                    out.push(chars[i]);
                    i += 1;
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    (out, quoted)
}

/// Split `s` on `sep` at top level (outside parentheses, quotes, brackets and
/// backslash escapes).
pub fn split_top_level(s: &str, sep: char) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut chars = s.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(c) = chars.next() {
        if in_single {
            cur.push(c);
            if c == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            cur.push(c);
            if c == '\\' {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            } else if c == '"' {
                in_double = false;
            }
            continue;
        }
        match c {
            '\\' => {
                cur.push(c);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            '\'' => {
                in_single = true;
                cur.push(c);
            }
            '"' => {
                in_double = true;
                cur.push(c);
            }
            '(' | '[' | '{' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' | '}' => {
                depth -= 1;
                cur.push(c);
            }
            c if c == sep && depth == 0 => {
                parts.push(std::mem::take(&mut cur));
            }
            other => cur.push(other),
        }
    }
    parts.push(cur);
    parts
}
