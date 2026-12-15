//! Recursive-descent parser for the awk language.

use std::collections::HashMap;

use crate::ast::*;
use crate::lexer::{Kw, Tok, Token};

pub struct ParseError {
    pub message: String,
    pub line: usize,
}

type PResult<T> = Result<T, ParseError>;

pub fn parse(tokens: Vec<Token>) -> PResult<Program> {
    let mut p = Parser {
        toks: tokens,
        pos: 0,
        print_ctx: false,
    };
    p.parse_program()
}

struct Parser {
    toks: Vec<Token>,
    pos: usize,
    /// True while parsing the argument list of `print`/`printf` at top level:
    /// `>` and `|` terminate the argument list instead of being operators.
    print_ctx: bool,
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos.min(self.toks.len() - 1)].tok
    }

    fn peek_at(&self, n: usize) -> &Tok {
        &self.toks[(self.pos + n).min(self.toks.len() - 1)].tok
    }

    fn line(&self) -> usize {
        self.toks[self.pos.min(self.toks.len() - 1)].line
    }

    fn advance(&mut self) -> Token {
        let t = self.toks[self.pos.min(self.toks.len() - 1)].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn is(&self, tok: &Tok) -> bool {
        token_eq(self.peek(), tok)
    }

    fn eat(&mut self, tok: &Tok) -> bool {
        if self.is(tok) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn is_kw(&self, kw: Kw) -> bool {
        matches!(self.peek(), Tok::Keyword(k) if *k == kw)
    }

    fn eat_kw(&mut self, kw: Kw) -> bool {
        if self.is_kw(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek(), Tok::Eof)
    }

    fn err<T>(&self, msg: impl Into<String>) -> PResult<T> {
        Err(ParseError {
            message: msg.into(),
            line: self.line(),
        })
    }

    fn syntax_error<T>(&self) -> PResult<T> {
        self.err("syntax error")
    }

    fn expect(&mut self, tok: &Tok, what: &str) -> PResult<Token> {
        if self.is(tok) {
            Ok(self.advance())
        } else {
            self.err(format!("syntax error: expected {}", what))
        }
    }

    fn expect_ident(&mut self, what: &str) -> PResult<String> {
        if let Tok::Ident(name) = self.peek().clone() {
            self.advance();
            Ok(name)
        } else {
            self.err(format!("syntax error: expected {}", what))
        }
    }

    fn skip_newlines(&mut self) {
        while matches!(self.peek(), Tok::Newline) {
            self.advance();
        }
    }

    fn skip_seps(&mut self) {
        while matches!(self.peek(), Tok::Newline | Tok::Semi) {
            self.advance();
        }
    }

    fn stmt(&self, kind: StmtKind, line: usize) -> Stmt {
        Stmt { kind, line }
    }

    // ---- program / rules ---------------------------------------------------

    fn parse_program(&mut self) -> PResult<Program> {
        let mut prog = Program::default();
        let mut fn_names: HashMap<String, ()> = HashMap::new();
        self.skip_seps();
        while !self.at_eof() {
            let line = self.line();
            if self.is_kw(Kw::Function) {
                let f = self.parse_function()?;
                if fn_names.insert(f.name.clone(), ()).is_some() {
                    return Err(ParseError {
                        message: format!("function `{}' already defined", f.name),
                        line: f.line,
                    });
                }
                prog.functions.push(f);
            } else if self.eat_kw(Kw::Begin) {
                self.skip_newlines();
                self.expect(&Tok::LBrace, "`{' after BEGIN")?;
                let body = self.parse_block_body()?;
                prog.begin.push(body);
            } else if self.eat_kw(Kw::End) {
                self.skip_newlines();
                self.expect(&Tok::LBrace, "`{' after END")?;
                let body = self.parse_block_body()?;
                prog.end.push(body);
            } else if self.is(&Tok::LBrace) {
                self.advance();
                let body = self.parse_block_body()?;
                prog.rules.push(Rule {
                    pattern: None,
                    action: Some(body),
                    line,
                });
            } else {
                let e1 = self.parse_expr()?;
                let pattern = if self.eat(&Tok::Comma) {
                    self.skip_newlines();
                    let e2 = self.parse_expr()?;
                    Pattern::Range(e1, e2)
                } else {
                    Pattern::Expr(e1)
                };
                let action = if self.eat(&Tok::LBrace) {
                    Some(self.parse_block_body()?)
                } else {
                    None
                };
                prog.rules.push(Rule {
                    pattern: Some(pattern),
                    action,
                    line,
                });
            }
            // Rules are separated by newlines/semicolons; after a compound
            // block they may also follow immediately.
            self.skip_seps();
        }
        Ok(prog)
    }

    fn parse_function(&mut self) -> PResult<Function> {
        let line = self.line();
        self.advance(); // function
        let name = self.expect_ident("function name")?;
        self.expect(&Tok::LParen, "`(' after function name")?;
        let mut params = Vec::new();
        if !self.is(&Tok::RParen) {
            loop {
                params.push(self.expect_ident("parameter name")?);
                if self.eat(&Tok::Comma) {
                    self.skip_newlines();
                    continue;
                }
                break;
            }
        }
        self.expect(&Tok::RParen, "`)' after parameters")?;
        self.skip_newlines();
        self.expect(&Tok::LBrace, "`{' before function body")?;
        let body = self.parse_block_body()?;
        Ok(Function {
            name,
            params,
            body,
            line,
        })
    }

    /// Parse statements after `{` up to and including the closing `}`.
    fn parse_block_body(&mut self) -> PResult<Vec<Stmt>> {
        let mut out = Vec::new();
        loop {
            self.skip_seps();
            if self.eat(&Tok::RBrace) {
                break;
            }
            if self.at_eof() {
                return self.err("unexpected end of program: missing `}'");
            }
            let stmt = self.parse_statement()?;
            let block_ended = stmt_ends_with_block(&stmt);
            out.push(stmt);
            // A simple statement must be followed by a separator or `}`;
            // a compound statement that ends with `}` may be followed
            // directly by the next statement (awk accepts `{ ... } print`).
            if !block_ended
                && !matches!(self.peek(), Tok::Semi | Tok::Newline | Tok::RBrace | Tok::Eof)
            {
                return self.syntax_error();
            }
        }
        Ok(out)
    }

    // ---- statements --------------------------------------------------------

    fn parse_statement(&mut self) -> PResult<Stmt> {
        let line = self.line();
        match self.peek().clone() {
            Tok::LBrace => {
                self.advance();
                let body = self.parse_block_body()?;
                Ok(self.stmt(StmtKind::Block(body), line))
            }
            Tok::Keyword(Kw::If) => {
                self.advance();
                self.expect(&Tok::LParen, "`(' after if")?;
                let cond = self.parse_expr()?;
                self.expect(&Tok::RParen, "`)' after if condition")?;
                self.skip_newlines();
                let then = Box::new(self.parse_statement()?);
                // Look ahead past optional separators for `else`.
                let save = self.pos;
                self.skip_seps();
                let else_ = if self.eat_kw(Kw::Else) {
                    self.skip_newlines();
                    Some(Box::new(self.parse_statement()?))
                } else {
                    self.pos = save;
                    None
                };
                Ok(self.stmt(StmtKind::If { cond, then, else_ }, line))
            }
            Tok::Keyword(Kw::While) => {
                self.advance();
                self.expect(&Tok::LParen, "`(' after while")?;
                let cond = self.parse_expr()?;
                self.expect(&Tok::RParen, "`)' after while condition")?;
                self.skip_newlines();
                let body = Box::new(self.parse_statement()?);
                Ok(self.stmt(StmtKind::While { cond, body }, line))
            }
            Tok::Keyword(Kw::Do) => {
                self.advance();
                self.skip_newlines();
                let body = Box::new(self.parse_statement()?);
                self.skip_seps();
                if !self.eat_kw(Kw::While) {
                    return self.err("syntax error: expected `while' after do body");
                }
                self.expect(&Tok::LParen, "`(' after while")?;
                let cond = self.parse_expr()?;
                self.expect(&Tok::RParen, "`)' after while condition")?;
                Ok(self.stmt(StmtKind::DoWhile { body, cond }, line))
            }
            Tok::Keyword(Kw::For) => self.parse_for(line),
            Tok::Keyword(Kw::Break) => {
                self.advance();
                Ok(self.stmt(StmtKind::Break, line))
            }
            Tok::Keyword(Kw::Continue) => {
                self.advance();
                Ok(self.stmt(StmtKind::Continue, line))
            }
            Tok::Keyword(Kw::Next) => {
                self.advance();
                Ok(self.stmt(StmtKind::Next, line))
            }
            Tok::Keyword(Kw::NextFile) => {
                self.advance();
                Ok(self.stmt(StmtKind::NextFile, line))
            }
            Tok::Keyword(Kw::Exit) => {
                self.advance();
                let e = if self.stmt_end() {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                Ok(self.stmt(StmtKind::Exit(e), line))
            }
            Tok::Keyword(Kw::Return) => {
                self.advance();
                let e = if self.stmt_end() {
                    None
                } else {
                    Some(self.parse_expr()?)
                };
                Ok(self.stmt(StmtKind::Return(e), line))
            }
            Tok::Keyword(Kw::Delete) => {
                self.advance();
                let parenthesized = self.eat(&Tok::LParen);
                let array = self.expect_ident("array name after delete")?;
                let indices = if self.eat(&Tok::LBracket) {
                    let mut idx = Vec::new();
                    let old = self.print_ctx;
                    self.print_ctx = false;
                    loop {
                        idx.push(self.parse_expr()?);
                        if self.eat(&Tok::Comma) {
                            self.skip_newlines();
                            continue;
                        }
                        break;
                    }
                    self.print_ctx = old;
                    self.expect(&Tok::RBracket, "`]'")?;
                    Some(idx)
                } else {
                    None
                };
                if parenthesized {
                    self.expect(&Tok::RParen, "`)'")?;
                }
                Ok(self.stmt(StmtKind::Delete { array, indices }, line))
            }
            Tok::Keyword(Kw::Print) => {
                self.advance();
                self.parse_print(false, line)
            }
            Tok::Keyword(Kw::Printf) => {
                self.advance();
                self.parse_print(true, line)
            }
            Tok::Semi => {
                self.advance();
                Ok(self.stmt(StmtKind::Empty, line))
            }
            _ => {
                let e = self.parse_expr()?;
                Ok(self.stmt(StmtKind::Expr(e), line))
            }
        }
    }

    fn stmt_end(&self) -> bool {
        matches!(
            self.peek(),
            Tok::Semi | Tok::Newline | Tok::RBrace | Tok::Eof
        )
    }

    fn parse_for(&mut self, line: usize) -> PResult<Stmt> {
        self.advance(); // for
        self.expect(&Tok::LParen, "`(' after for")?;
        self.skip_newlines();
        // for (var in array)
        let save = self.pos;
        if let Tok::Ident(var) = self.peek().clone() {
            self.advance();
            if self.eat_kw(Kw::In) {
                let array = self.expect_ident("array name after `in'")?;
                self.expect(&Tok::RParen, "`)' after for-in")?;
                self.skip_newlines();
                let body = Box::new(self.parse_statement()?);
                return Ok(self.stmt(StmtKind::ForIn { var, array, body }, line));
            }
        }
        self.pos = save;

        let init = if self.is(&Tok::Semi) {
            None
        } else {
            let l = self.line();
            let e = self.parse_expr()?;
            Some(Box::new(self.stmt(StmtKind::Expr(e), l)))
        };
        self.expect(&Tok::Semi, "`;' in for header")?;
        self.skip_newlines();
        let cond = if self.is(&Tok::Semi) {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect(&Tok::Semi, "`;' in for header")?;
        self.skip_newlines();
        let incr = if self.is(&Tok::RParen) {
            None
        } else {
            Some(self.parse_expr()?)
        };
        self.expect(&Tok::RParen, "`)' after for header")?;
        self.skip_newlines();
        let body = Box::new(self.parse_statement()?);
        Ok(self.stmt(StmtKind::For { init, cond, incr, body }, line))
    }

    fn parse_print(&mut self, is_printf: bool, line: usize) -> PResult<Stmt> {
        let mut args = Vec::new();
        if is_printf && self.is(&Tok::LParen) {
            // printf("%s\n", x) — parenthesized argument list.
            self.advance();
            let old = self.print_ctx;
            self.print_ctx = false;
            self.skip_newlines();
            if !self.is(&Tok::RParen) {
                loop {
                    args.push(self.parse_expr()?);
                    if self.eat(&Tok::Comma) {
                        self.skip_newlines();
                        continue;
                    }
                    break;
                }
            }
            self.expect(&Tok::RParen, "`)' after printf arguments")?;
            self.print_ctx = old;
            if args.is_empty() {
                return self.err("syntax error: printf requires a format argument");
            }
        } else if !self.stmt_end() && !matches!(self.peek(), Tok::Gt | Tok::Append | Tok::Pipe) {
            let old = self.print_ctx;
            self.print_ctx = true;
            loop {
                match self.parse_expr() {
                    Ok(e) => args.push(e),
                    Err(e) => {
                        self.print_ctx = old;
                        return Err(e);
                    }
                }
                if self.eat(&Tok::Comma) {
                    self.skip_newlines();
                    continue;
                }
                break;
            }
            self.print_ctx = old;
        }
        if is_printf && args.is_empty() {
            return self.err("syntax error: printf requires a format argument");
        }
        // Optional redirection.
        let redirect = if self.is(&Tok::Gt) || self.is(&Tok::Append) || self.is(&Tok::Pipe) {
            let kind = match self.advance().tok {
                Tok::Gt => Redirect::Truncate,
                Tok::Append => Redirect::Append,
                _ => Redirect::Pipe,
            };
            let dest = self.parse_expr()?;
            Some((kind, dest))
        } else {
            None
        };
        let kind = if is_printf {
            StmtKind::Printf { args, redirect }
        } else {
            StmtKind::Print { args, redirect }
        };
        Ok(self.stmt(kind, line))
    }

    // ---- expressions -------------------------------------------------------

    fn parse_expr(&mut self) -> PResult<Expr> {
        self.parse_assign()
    }

    fn parse_assign(&mut self) -> PResult<Expr> {
        let left = self.parse_ternary()?;
        let op = match self.peek() {
            Tok::Assign => Some(AssignOp::Assign),
            Tok::PlusAssign => Some(AssignOp::Add),
            Tok::MinusAssign => Some(AssignOp::Sub),
            Tok::StarAssign => Some(AssignOp::Mul),
            Tok::SlashAssign => Some(AssignOp::Div),
            Tok::PercentAssign => Some(AssignOp::Mod),
            Tok::CaretAssign => Some(AssignOp::Pow),
            _ => None,
        };
        if let Some(op) = op {
            if !is_lvalue(&left) {
                return self.err("syntax error: assignment to non-lvalue");
            }
            self.advance();
            self.skip_newlines();
            let right = self.parse_assign()?;
            return Ok(Expr::Assign(Box::new(left), op, Box::new(right)));
        }
        Ok(left)
    }

    fn parse_ternary(&mut self) -> PResult<Expr> {
        let cond = self.parse_or()?;
        if self.eat(&Tok::Question) {
            self.skip_newlines();
            let then = self.parse_expr()?;
            self.expect(&Tok::Colon, "`:' in conditional expression")?;
            self.skip_newlines();
            let else_ = self.parse_expr()?;
            return Ok(Expr::Ternary(Box::new(cond), Box::new(then), Box::new(else_)));
        }
        Ok(cond)
    }

    fn parse_or(&mut self) -> PResult<Expr> {
        let mut left = self.parse_and()?;
        while self.eat(&Tok::OrOr) {
            self.skip_newlines();
            let right = self.parse_and()?;
            left = Expr::Logical {
                and: false,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> PResult<Expr> {
        let mut left = self.parse_in()?;
        while self.eat(&Tok::AndAnd) {
            self.skip_newlines();
            let right = self.parse_in()?;
            left = Expr::Logical {
                and: true,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_in(&mut self) -> PResult<Expr> {
        let left = self.parse_match()?;
        if self.eat_kw(Kw::In) {
            let array = self.expect_ident("array name after `in'")?;
            let keys = match left {
                Expr::Tuple(keys) => keys,
                other => vec![other],
            };
            return Ok(Expr::In { keys, array });
        }
        Ok(left)
    }

    fn parse_match(&mut self) -> PResult<Expr> {
        let mut left = self.parse_rel()?;
        loop {
            let negate = if self.eat(&Tok::Tilde) {
                false
            } else if self.eat(&Tok::NotTilde) {
                true
            } else {
                break;
            };
            let right = self.parse_rel()?;
            left = Expr::Match {
                negate,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_rel(&mut self) -> PResult<Expr> {
        let left = self.parse_pipe_getline()?;
        let op = match self.peek() {
            Tok::Lt => Some(BinOp::Lt),
            Tok::Le => Some(BinOp::Le),
            Tok::Ge => Some(BinOp::Ge),
            Tok::Eq => Some(BinOp::Eq),
            Tok::Ne => Some(BinOp::Ne),
            Tok::Gt if !self.print_ctx => Some(BinOp::Gt),
            _ => None,
        };
        if let Some(op) = op {
            self.advance();
            self.skip_newlines();
            let right = self.parse_pipe_getline()?;
            return Ok(Expr::Binary(op, Box::new(left), Box::new(right)));
        }
        Ok(left)
    }

    fn parse_pipe_getline(&mut self) -> PResult<Expr> {
        let left = self.parse_concat()?;
        if !self.print_ctx && self.is(&Tok::Pipe) && matches!(self.peek_at(1), Tok::Keyword(Kw::Getline)) {
            self.advance(); // |
            self.advance(); // getline
            let var = self.try_parse_lvalue()?;
            return Ok(Expr::Getline {
                var: var.map(Box::new),
                source: Some(GetlineSource::Pipe),
                source_expr: Some(Box::new(left)),
            });
        }
        Ok(left)
    }

    fn starts_concat(&self) -> bool {
        matches!(
            self.peek(),
            Tok::Number(_)
                | Tok::Str(_)
                | Tok::Regex(_)
                | Tok::Ident(_)
                | Tok::LParen
                | Tok::Dollar
                | Tok::Keyword(Kw::Getline)
        )
    }

    fn parse_concat(&mut self) -> PResult<Expr> {
        let mut left = self.parse_add()?;
        while self.starts_concat() {
            // Function-call syntax is consumed by parse_primary; here we only
            // see genuinely adjacent operands.
            let right = self.parse_add()?;
            left = Expr::Binary(BinOp::Concat, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_add(&mut self) -> PResult<Expr> {
        let mut left = self.parse_mul()?;
        loop {
            let op = match self.peek() {
                Tok::Plus => BinOp::Add,
                Tok::Minus => BinOp::Sub,
                _ => break,
            };
            self.advance();
            let right = self.parse_mul()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_mul(&mut self) -> PResult<Expr> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Tok::Star => BinOp::Mul,
                Tok::Slash => BinOp::Div,
                Tok::Percent => BinOp::Mod,
                _ => break,
            };
            self.advance();
            let right = self.parse_unary()?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> PResult<Expr> {
        match self.peek() {
            Tok::Bang => {
                self.advance();
                let e = self.parse_unary()?;
                Ok(Expr::Unary(UnOp::Not, Box::new(e)))
            }
            Tok::Plus => {
                self.advance();
                let e = self.parse_unary()?;
                Ok(Expr::Unary(UnOp::Plus, Box::new(e)))
            }
            Tok::Minus => {
                self.advance();
                let e = self.parse_unary()?;
                Ok(Expr::Unary(UnOp::Minus, Box::new(e)))
            }
            Tok::PlusPlus | Tok::MinusMinus => {
                let delta = if matches!(self.advance().tok, Tok::PlusPlus) { 1.0 } else { -1.0 };
                let target = self.parse_unary()?;
                if !is_lvalue(&target) {
                    return self.err("syntax error: increment of non-lvalue");
                }
                Ok(Expr::IncDec {
                    target: Box::new(target),
                    delta,
                    prefix: true,
                })
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> PResult<Expr> {
        let base = self.parse_postfix()?;
        if self.eat(&Tok::Caret) {
            let exp = self.parse_unary()?;
            return Ok(Expr::Binary(BinOp::Pow, Box::new(base), Box::new(exp)));
        }
        Ok(base)
    }

    fn parse_postfix(&mut self) -> PResult<Expr> {
        let mut e = self.parse_field_primary()?;
        loop {
            let delta = if self.eat(&Tok::PlusPlus) {
                1.0
            } else if self.eat(&Tok::MinusMinus) {
                -1.0
            } else {
                break;
            };
            if !is_lvalue(&e) {
                return self.err("syntax error: increment of non-lvalue");
            }
            e = Expr::IncDec {
                target: Box::new(e),
                delta,
                prefix: false,
            };
        }
        Ok(e)
    }

    fn parse_field_primary(&mut self) -> PResult<Expr> {
        if self.eat(&Tok::Dollar) {
            let operand = self.parse_field_operand()?;
            return Ok(Expr::Field(Box::new(operand)));
        }
        self.parse_primary()
    }

    fn parse_field_operand(&mut self) -> PResult<Expr> {
        match self.peek().clone() {
            Tok::Dollar => {
                self.advance();
                let inner = self.parse_field_operand()?;
                Ok(Expr::Field(Box::new(inner)))
            }
            Tok::PlusPlus | Tok::MinusMinus => {
                let delta = if matches!(self.advance().tok, Tok::PlusPlus) { 1.0 } else { -1.0 };
                let target = self.parse_field_primary()?;
                if !is_lvalue(&target) {
                    return self.err("syntax error: increment of non-lvalue");
                }
                Ok(Expr::IncDec {
                    target: Box::new(target),
                    delta,
                    prefix: true,
                })
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> PResult<Expr> {
        let tok = self.peek().clone();
        match tok {
            Tok::Number(n) => {
                self.advance();
                Ok(Expr::Number(n))
            }
            Tok::Str(s) => {
                self.advance();
                Ok(Expr::Str(s))
            }
            Tok::Regex(p) => {
                self.advance();
                Ok(Expr::Regex(p))
            }
            Tok::Keyword(Kw::Getline) => self.parse_getline(),
            Tok::Ident(name) => {
                self.advance();
                if self.eat(&Tok::LParen) {
                    let old = self.print_ctx;
                    self.print_ctx = false;
                    let mut args = Vec::new();
                    self.skip_newlines();
                    if !self.is(&Tok::RParen) {
                        loop {
                            match self.parse_expr() {
                                Ok(e) => args.push(e),
                                Err(e) => {
                                    self.print_ctx = old;
                                    return Err(e);
                                }
                            }
                            if self.eat(&Tok::Comma) {
                                self.skip_newlines();
                                continue;
                            }
                            break;
                        }
                    }
                    self.print_ctx = old;
                    self.expect(&Tok::RParen, "`)' after function arguments")?;
                    return Ok(Expr::Call(name, args));
                }
                if self.eat(&Tok::LBracket) {
                    let old = self.print_ctx;
                    self.print_ctx = false;
                    let mut subs = Vec::new();
                    loop {
                        match self.parse_expr() {
                            Ok(e) => subs.push(e),
                            Err(e) => {
                                self.print_ctx = old;
                                return Err(e);
                            }
                        }
                        if self.eat(&Tok::Comma) {
                            self.skip_newlines();
                            continue;
                        }
                        break;
                    }
                    self.print_ctx = old;
                    self.expect(&Tok::RBracket, "`]' after array subscript")?;
                    return Ok(Expr::ArrayRef(name, subs));
                }
                if name == "length" {
                    // Bare `length` is `length($0)`.
                    return Ok(Expr::Call(name, Vec::new()));
                }
                Ok(Expr::Var(name))
            }
            Tok::LParen => {
                self.advance();
                let old = self.print_ctx;
                self.print_ctx = false;
                self.skip_newlines();
                let first = match self.parse_expr() {
                    Ok(e) => e,
                    Err(e) => {
                        self.print_ctx = old;
                        return Err(e);
                    }
                };
                let result = if self.eat(&Tok::Comma) {
                    let mut keys = vec![first];
                    self.skip_newlines();
                    loop {
                        match self.parse_expr() {
                            Ok(e) => keys.push(e),
                            Err(e) => {
                                self.print_ctx = old;
                                return Err(e);
                            }
                        }
                        if self.eat(&Tok::Comma) {
                            self.skip_newlines();
                            continue;
                        }
                        break;
                    }
                    self.expect(&Tok::RParen, "`)'")?;
                    if !self.is_kw(Kw::In) {
                        self.print_ctx = old;
                        return self.err("syntax error: expected `in' after subscript list");
                    }
                    Expr::Tuple(keys)
                } else {
                    self.expect(&Tok::RParen, "`)'")?;
                    first
                };
                self.print_ctx = old;
                Ok(result)
            }
            _ => self.syntax_error(),
        }
    }

    fn parse_getline(&mut self) -> PResult<Expr> {
        self.advance(); // getline
        let var = self.try_parse_lvalue()?;
        let (source, source_expr) = if self.eat(&Tok::Lt) {
            let old = self.print_ctx;
            self.print_ctx = false;
            let e = self.parse_concat();
            self.print_ctx = old;
            (Some(GetlineSource::File), Some(Box::new(e?)))
        } else {
            (None, None)
        };
        Ok(Expr::Getline {
            var: var.map(Box::new),
            source,
            source_expr,
        })
    }

    /// Try to parse an lvalue for `getline`. Returns `None` without consuming
    /// input if the next token cannot start an lvalue.
    fn try_parse_lvalue(&mut self) -> PResult<Option<Expr>> {
        match self.peek().clone() {
            Tok::Dollar => {
                self.advance();
                let operand = self.parse_field_operand()?;
                Ok(Some(Expr::Field(Box::new(operand))))
            }
            Tok::Ident(name) => {
                if matches!(self.peek_at(1), Tok::LParen) {
                    return Ok(None);
                }
                self.advance();
                if self.eat(&Tok::LBracket) {
                    let old = self.print_ctx;
                    self.print_ctx = false;
                    let mut subs = Vec::new();
                    loop {
                        match self.parse_expr() {
                            Ok(e) => subs.push(e),
                            Err(e) => {
                                self.print_ctx = old;
                                return Err(e);
                            }
                        }
                        if self.eat(&Tok::Comma) {
                            self.skip_newlines();
                            continue;
                        }
                        break;
                    }
                    self.print_ctx = old;
                    self.expect(&Tok::RBracket, "`]'")?;
                    Ok(Some(Expr::ArrayRef(name, subs)))
                } else {
                    Ok(Some(Expr::Var(name)))
                }
            }
            _ => Ok(None),
        }
    }
}


/// True when a statement's last token is `}` (a compound body), in which
/// case awk allows the next statement without an intervening separator.
fn stmt_ends_with_block(s: &Stmt) -> bool {
    match &s.kind {
        StmtKind::Block(_) => true,
        StmtKind::If { then, else_, .. } => match else_ {
            Some(e) => stmt_ends_with_block(e),
            None => stmt_ends_with_block(then),
        },
        StmtKind::While { body, .. }
        | StmtKind::For { body, .. }
        | StmtKind::ForIn { body, .. } => stmt_ends_with_block(body),
        _ => false,
    }
}

pub fn is_lvalue(e: &Expr) -> bool {
    matches!(e, Expr::Var(_) | Expr::ArrayRef(_, _) | Expr::Field(_))
}

fn token_eq(a: &Tok, b: &Tok) -> bool {
    match (a, b) {
        (Tok::Keyword(x), Tok::Keyword(y)) => x == y,
        (Tok::Ident(x), Tok::Ident(y)) => x == y,
        (x, y) => {
            !matches!(x, Tok::Keyword(_) | Tok::Ident(_) | Tok::Number(_) | Tok::Str(_) | Tok::Regex(_))
                && !matches!(y, Tok::Keyword(_) | Tok::Ident(_) | Tok::Number(_) | Tok::Str(_) | Tok::Regex(_))
                && std::mem::discriminant(x) == std::mem::discriminant(y)
        }
    }
}
