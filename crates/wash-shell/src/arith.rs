//! Shell arithmetic evaluation (`$(( ... ))`, `(( ... ))`, `let`, array
//! subscripts).
//!
//! A complete C-like expression grammar with 64-bit wrapping semantics:
//! assignment operators, the comma operator, ternary `?:`, logical and
//! bitwise operators, comparisons, shifts, arithmetic, `**`, unary operators
//! including prefix/postfix `++`/`--`, parentheses, decimal/hex/octal and
//! `base#digits` literals, and variables whose string values are themselves
//! evaluated recursively as arithmetic expressions.

use std::fmt;

/// Variable access for the evaluator. Names include array subscripts already
/// reduced to decimal indices (e.g. `a[2]`).
pub trait ArithEnv {
    fn get(&mut self, name: &str) -> Option<String>;
    fn set(&mut self, name: &str, value: i64);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArithError {
    pub message: String,
}

impl ArithError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ArithError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ArithError {}

const MAX_DEPTH: usize = 64;

/// Evaluate an arithmetic expression.
pub fn eval(expr: &str, env: &mut dyn ArithEnv) -> Result<i64, ArithError> {
    let ast = parse(expr)?;
    let mut ev = Evaluator { env, depth: 0 };
    ev.eval(&ast)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssignOp {
    Set,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Shl,
    Shr,
    BitAnd,
    BitXor,
    BitOr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BinOp {
    Mul,
    Div,
    Mod,
    Add,
    Sub,
    Shl,
    Shr,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    BitAnd,
    BitXor,
    BitOr,
    And,
    Or,
    Pow,
}

#[derive(Debug, Clone)]
struct VarRef {
    name: String,
    index: Option<Box<Expr>>,
}

#[derive(Debug, Clone)]
enum Expr {
    Num(i64),
    Var(VarRef),
    Unary(char, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Assign(VarRef, AssignOp, Box<Expr>),
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    Comma(Box<Expr>, Box<Expr>),
    PreInc(VarRef, i64),
    PostInc(VarRef, i64),
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

struct Parser {
    chars: Vec<char>,
    pos: usize,
}

fn parse(input: &str) -> Result<Expr, ArithError> {
    let mut p = Parser {
        chars: input.chars().collect(),
        pos: 0,
    };
    p.skip_ws();
    if p.peek().is_none() {
        return Err(ArithError::new("syntax error: operand expected"));
    }
    let expr = p.parse_comma()?;
    p.skip_ws();
    if p.peek().is_some() {
        return Err(ArithError::new(format!(
            "syntax error: unexpected token `{}`",
            p.peek().unwrap()
        )));
    }
    Ok(expr)
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.chars.get(self.pos + n).copied()
    }


    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(' ') | Some('\t') | Some('\n') | Some('\r')) {
            self.pos += 1;
        }
    }

    fn parse_comma(&mut self) -> Result<Expr, ArithError> {
        let mut left = self.parse_assign()?;
        loop {
            self.skip_ws();
            if self.peek() == Some(',') {
                self.pos += 1;
                let right = self.parse_assign()?;
                left = Expr::Comma(Box::new(left), Box::new(right));
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn peek_assign_op(&mut self) -> Option<AssignOp> {
        self.skip_ws();
        let ops: &[(&str, AssignOp)] = &[
            ("<<=", AssignOp::Shl),
            (">>=", AssignOp::Shr),
            ("+=", AssignOp::Add),
            ("-=", AssignOp::Sub),
            ("*=", AssignOp::Mul),
            ("/=", AssignOp::Div),
            ("%=", AssignOp::Mod),
            ("&=", AssignOp::BitAnd),
            ("^=", AssignOp::BitXor),
            ("|=", AssignOp::BitOr),
            ("=", AssignOp::Set),
        ];
        for (text, op) in ops {
            let tc: Vec<char> = text.chars().collect();
            if self.pos + tc.len() <= self.chars.len()
                && self.chars[self.pos..self.pos + tc.len()] == tc[..]
            {
                if *text == "=" && self.peek_at(1) == Some('=') {
                    return None;
                }
                return Some(*op);
            }
        }
        None
    }

    fn parse_assign(&mut self) -> Result<Expr, ArithError> {
        let left = self.parse_conditional()?;
        if let Some(op) = self.peek_assign_op() {
            // Consume the operator text.
            let text = match op {
                AssignOp::Set => "=",
                AssignOp::Add => "+=",
                AssignOp::Sub => "-=",
                AssignOp::Mul => "*=",
                AssignOp::Div => "/=",
                AssignOp::Mod => "%=",
                AssignOp::Shl => "<<=",
                AssignOp::Shr => ">>=",
                AssignOp::BitAnd => "&=",
                AssignOp::BitXor => "^=",
                AssignOp::BitOr => "|=",
            };
            self.pos += text.chars().count();
            let rhs = self.parse_assign()?;
            return match left {
                Expr::Var(v) => Ok(Expr::Assign(v, op, Box::new(rhs))),
                _ => Err(ArithError::new("attempted assignment to non-variable")),
            };
        }
        Ok(left)
    }

    fn parse_conditional(&mut self) -> Result<Expr, ArithError> {
        let cond = self.parse_binary(0)?;
        self.skip_ws();
        if self.peek() == Some('?') {
            self.pos += 1;
            let then = self.parse_comma()?;
            self.skip_ws();
            if self.peek() != Some(':') {
                return Err(ArithError::new("syntax error: `:` expected in conditional"));
            }
            self.pos += 1;
            let otherwise = self.parse_conditional()?;
            return Ok(Expr::Ternary(Box::new(cond), Box::new(then), Box::new(otherwise)));
        }
        Ok(cond)
    }

    /// Precedence-climbing over all left-associative binary operators.
    fn parse_binary(&mut self, min_prec: u8) -> Result<Expr, ArithError> {
        let mut left = self.parse_unary()?;
        loop {
            let Some((op, prec, len)) = self.peek_binop() else {
                break;
            };
            if prec < min_prec {
                break;
            }
            self.pos += len;
            let right = self.parse_binary(prec + 1)?;
            left = Expr::Binary(op, Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn peek_binop(&mut self) -> Option<(BinOp, u8, usize)> {
        self.skip_ws();
        let ops: &[(&str, BinOp, u8)] = &[
            ("||", BinOp::Or, 1),
            ("&&", BinOp::And, 2),
            ("|", BinOp::BitOr, 3),
            ("^", BinOp::BitXor, 4),
            ("&", BinOp::BitAnd, 5),
            ("==", BinOp::Eq, 6),
            ("!=", BinOp::Ne, 6),
            ("<=", BinOp::Le, 7),
            (">=", BinOp::Ge, 7),
            ("<<", BinOp::Shl, 8),
            (">>", BinOp::Shr, 8),
            ("<", BinOp::Lt, 7),
            (">", BinOp::Gt, 7),
            ("+", BinOp::Add, 9),
            ("-", BinOp::Sub, 9),
            ("*", BinOp::Mul, 10),
            ("/", BinOp::Div, 10),
            ("%", BinOp::Mod, 10),
        ];
        for (text, op, prec) in ops {
            let tc: Vec<char> = text.chars().collect();
            if self.pos + tc.len() <= self.chars.len()
                && self.chars[self.pos..self.pos + tc.len()] == tc[..]
            {
                // `=` after here would be an assignment; leave it.
                if tc.len() == 1 && self.peek_at(1) == Some('=') && !matches!(text, &"<" | &">" | &"!" | &"=") {
                    continue;
                }
                if *text == "*" && self.peek_at(1) == Some('*') {
                    continue;
                }
                if *text == "<" && matches!(self.peek_at(1), Some('<') | Some('=')) {
                    continue;
                }
                if *text == ">" && matches!(self.peek_at(1), Some('>') | Some('=')) {
                    continue;
                }
                // Do not consume the prefix of a compound assignment
                // operator (`<<=`, `+=`, ...).
                if matches!(*text, "<<" | ">>" | "|" | "^" | "&" | "+" | "-" | "*" | "/" | "%")
                    && self.peek_at(tc.len()) == Some('=')
                {
                    continue;
                }
                return Some((*op, *prec, tc.len()));
            }
        }
        None
    }

    fn parse_unary(&mut self) -> Result<Expr, ArithError> {
        self.skip_ws();
        // Prefix increment / decrement.
        if self.peek() == Some('+') && self.peek_at(1) == Some('+') {
            self.pos += 2;
            let operand = self.parse_unary()?;
            return match operand {
                Expr::Var(v) => Ok(Expr::PreInc(v, 1)),
                _ => Err(ArithError::new("attempted assignment to non-variable")),
            };
        }
        if self.peek() == Some('-') && self.peek_at(1) == Some('-') {
            self.pos += 2;
            let operand = self.parse_unary()?;
            return match operand {
                Expr::Var(v) => Ok(Expr::PreInc(v, -1)),
                _ => Err(ArithError::new("attempted assignment to non-variable")),
            };
        }
        if let Some(op @ ('+' | '-' | '!' | '~')) = self.peek() {
            // Do not treat `+=`-style sequences as unary (parser positions
            // make that impossible here, but a trailing `=` is suspicious).
            if !matches!(op, '+' | '-') || self.peek_at(1) != Some('=') {
                self.pos += 1;
                let operand = self.parse_unary()?;
                return Ok(Expr::Unary(op, Box::new(operand)));
            }
        }
        self.parse_power()
    }

    fn parse_power(&mut self) -> Result<Expr, ArithError> {
        let base = self.parse_postfix()?;
        self.skip_ws();
        if self.peek() == Some('*') && self.peek_at(1) == Some('*') {
            self.pos += 2;
            let exp = self.parse_unary()?;
            return Ok(Expr::Binary(BinOp::Pow, Box::new(base), Box::new(exp)));
        }
        Ok(base)
    }

    fn parse_postfix(&mut self) -> Result<Expr, ArithError> {
        let expr = self.parse_primary()?;
        self.skip_ws();
        if self.peek() == Some('+') && self.peek_at(1) == Some('+') && !matches!(self.peek_at(2), Some('=')) {
            self.pos += 2;
            return match expr {
                Expr::Var(v) => Ok(Expr::PostInc(v, 1)),
                _ => Err(ArithError::new("attempted assignment to non-variable")),
            };
        }
        if self.peek() == Some('-') && self.peek_at(1) == Some('-') {
            self.pos += 2;
            return match expr {
                Expr::Var(v) => Ok(Expr::PostInc(v, -1)),
                _ => Err(ArithError::new("attempted assignment to non-variable")),
            };
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, ArithError> {
        self.skip_ws();
        let Some(c) = self.peek() else {
            return Err(ArithError::new("syntax error: operand expected"));
        };
        if c == '(' {
            self.pos += 1;
            let inner = self.parse_comma()?;
            self.skip_ws();
            if self.peek() != Some(')') {
                return Err(ArithError::new("syntax error: missing `)`"));
            }
            self.pos += 1;
            return Ok(inner);
        }
        if c.is_ascii_digit() {
            return self.parse_number();
        }
        if c.is_ascii_alphabetic() || c == '_' {
            let mut name = String::new();
            while let Some(ch) = self.peek() {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    name.push(ch);
                    self.pos += 1;
                } else {
                    break;
                }
            }
            self.skip_ws();
            let mut index = None;
            if self.peek() == Some('[') {
                self.pos += 1;
                let idx = self.parse_comma()?;
                self.skip_ws();
                if self.peek() != Some(']') {
                    return Err(ArithError::new("syntax error: missing `]`"));
                }
                self.pos += 1;
                index = Some(Box::new(idx));
            }
            return Ok(Expr::Var(VarRef { name, index }));
        }
        Err(ArithError::new(format!(
            "syntax error: operand expected (error token is \"{}\")",
            c
        )))
    }

    fn parse_number(&mut self) -> Result<Expr, ArithError> {
        let start = self.pos;
        // Scan alphanumeric token; hex, base#base and octal handled below.
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || ch == '#' || ch == '_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let raw: String = self.chars[start..self.pos].iter().collect();
        let value = parse_number_literal(&raw)?;
        Ok(Expr::Num(value))
    }
}

fn parse_number_literal(raw: &str) -> Result<i64, ArithError> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16)
            .map(|v| v as i64)
            .map_err(|_| ArithError::new(format!("value too great for base (error token is \"{}\")", raw)));
    }
    if let Some((base_str, digits)) = raw.split_once('#') {
        let base: u32 = base_str
            .parse()
            .map_err(|_| ArithError::new(format!("invalid arithmetic base (error token is \"{}\")", raw)))?;
        if !(2..=64).contains(&base) {
            return Err(ArithError::new(format!(
                "invalid arithmetic base (error token is \"{}\")",
                raw
            )));
        }
        let mut acc: u64 = 0;
        if digits.is_empty() {
            return Err(ArithError::new(format!(
                "invalid number (error token is \"{}\")",
                raw
            )));
        }
        for ch in digits.chars() {
            let d = match ch {
                '0'..='9' => ch as u32 - '0' as u32,
                'a'..='z' => {
                    if base <= 36 {
                        ch as u32 - 'a' as u32 + 10
                    } else {
                        ch as u32 - 'a' as u32 + 10
                    }
                }
                'A'..='Z' => {
                    if base <= 36 {
                        ch as u32 - 'A' as u32 + 10
                    } else {
                        ch as u32 - 'A' as u32 + 36
                    }
                }
                '@' => 62,
                '_' => 63,
                _ => {
                    return Err(ArithError::new(format!(
                        "value too great for base (error token is \"{}\")",
                        raw
                    )))
                }
            };
            if d >= base {
                return Err(ArithError::new(format!(
                    "value too great for base (error token is \"{}\")",
                    raw
                )));
            }
            acc = acc.wrapping_mul(base as u64).wrapping_add(d as u64);
        }
        return Ok(acc as i64);
    }
    if raw.len() > 1 && raw.starts_with('0') {
        return u64::from_str_radix(&raw[1..], 8)
            .map(|v| v as i64)
            .map_err(|_| ArithError::new(format!("value too great for base (error token is \"{}\")", raw)));
    }
    raw.parse::<u64>()
        .map(|v| v as i64)
        .map_err(|_| ArithError::new(format!("number out of range (error token is \"{}\")", raw)))
}

// ---------------------------------------------------------------------------
// Evaluator
// ---------------------------------------------------------------------------

struct Evaluator<'a> {
    env: &'a mut dyn ArithEnv,
    depth: usize,
}

impl Evaluator<'_> {
    fn resolve(&mut self, v: &VarRef) -> Result<String, ArithError> {
        match &v.index {
            Some(idx) => {
                let i = self.eval(idx)?;
                Ok(format!("{}[{}]", v.name, i))
            }
            None => Ok(v.name.clone()),
        }
    }

    /// Read a variable and evaluate its string value as arithmetic.
    fn read_var(&mut self, name: &str) -> Result<i64, ArithError> {
        let Some(text) = self.env.get(name) else {
            return Ok(0);
        };
        if text.trim().is_empty() {
            return Ok(0);
        }
        if self.depth >= MAX_DEPTH {
            return Err(ArithError::new("expression recursion level exceeded"));
        }
        let ast = parse(&text)?;
        let mut inner = Evaluator {
            env: self.env,
            depth: self.depth + 1,
        };
        inner.eval(&ast)
    }

    fn assign(&mut self, name: &str, value: i64) {
        self.env.set(name, value);
    }

    fn eval(&mut self, expr: &Expr) -> Result<i64, ArithError> {
        match expr {
            Expr::Num(n) => Ok(*n),
            Expr::Var(v) => {
                let name = self.resolve(v)?;
                self.read_var(&name)
            }
            Expr::Unary(op, inner) => {
                let v = self.eval(inner)?;
                Ok(match op {
                    '+' => v,
                    '-' => v.wrapping_neg(),
                    '!' => (v == 0) as i64,
                    '~' => !v,
                    _ => v,
                })
            }
            Expr::Binary(BinOp::And, l, r) => {
                let lv = self.eval(l)?;
                if lv == 0 {
                    Ok(0)
                } else {
                    Ok((self.eval(r)? != 0) as i64)
                }
            }
            Expr::Binary(BinOp::Or, l, r) => {
                let lv = self.eval(l)?;
                if lv != 0 {
                    Ok(1)
                } else {
                    Ok((self.eval(r)? != 0) as i64)
                }
            }
            Expr::Binary(op, l, r) => {
                let a = self.eval(l)?;
                let b = self.eval(r)?;
                eval_binop(*op, a, b)
            }
            Expr::Ternary(c, t, e) => {
                if self.eval(c)? != 0 {
                    self.eval(t)
                } else {
                    self.eval(e)
                }
            }
            Expr::Comma(l, r) => {
                self.eval(l)?;
                self.eval(r)
            }
            Expr::Assign(v, op, rhs) => {
                let name = self.resolve(v)?;
                let rv = self.eval(rhs)?;
                let result = if *op == AssignOp::Set {
                    rv
                } else {
                    let cur = self.read_var(&name)?;
                    apply_assign(*op, cur, rv)?
                };
                self.assign(&name, result);
                Ok(result)
            }
            Expr::PreInc(v, delta) => {
                let name = self.resolve(v)?;
                let cur = self.read_var(&name)?;
                let new = cur.wrapping_add(*delta);
                self.assign(&name, new);
                Ok(new)
            }
            Expr::PostInc(v, delta) => {
                let name = self.resolve(v)?;
                let cur = self.read_var(&name)?;
                let new = cur.wrapping_add(*delta);
                self.assign(&name, new);
                Ok(cur)
            }
        }
    }
}

fn eval_binop(op: BinOp, a: i64, b: i64) -> Result<i64, ArithError> {
    Ok(match op {
        BinOp::Mul => a.wrapping_mul(b),
        BinOp::Div => {
            if b == 0 {
                return Err(ArithError::new("division by 0"));
            }
            a.wrapping_div(b)
        }
        BinOp::Mod => {
            if b == 0 {
                return Err(ArithError::new("division by 0"));
            }
            a.wrapping_rem(b)
        }
        BinOp::Add => a.wrapping_add(b),
        BinOp::Sub => a.wrapping_sub(b),
        BinOp::Shl => a.wrapping_shl((b & 63) as u32),
        BinOp::Shr => a.wrapping_shr((b & 63) as u32),
        BinOp::Lt => (a < b) as i64,
        BinOp::Le => (a <= b) as i64,
        BinOp::Gt => (a > b) as i64,
        BinOp::Ge => (a >= b) as i64,
        BinOp::Eq => (a == b) as i64,
        BinOp::Ne => (a != b) as i64,
        BinOp::BitAnd => a & b,
        BinOp::BitXor => a ^ b,
        BinOp::BitOr => a | b,
        BinOp::Pow => {
            if b < 0 {
                0
            } else {
                wrapping_pow(a, b as u64)
            }
        }
        BinOp::And | BinOp::Or => unreachable!("handled lazily"),
    })
}

fn apply_assign(op: AssignOp, cur: i64, rv: i64) -> Result<i64, ArithError> {
    Ok(match op {
        AssignOp::Set => rv,
        AssignOp::Add => cur.wrapping_add(rv),
        AssignOp::Sub => cur.wrapping_sub(rv),
        AssignOp::Mul => cur.wrapping_mul(rv),
        AssignOp::Div => {
            if rv == 0 {
                return Err(ArithError::new("division by 0"));
            }
            cur.wrapping_div(rv)
        }
        AssignOp::Mod => {
            if rv == 0 {
                return Err(ArithError::new("division by 0"));
            }
            cur.wrapping_rem(rv)
        }
        AssignOp::Shl => cur.wrapping_shl((rv & 63) as u32),
        AssignOp::Shr => cur.wrapping_shr((rv & 63) as u32),
        AssignOp::BitAnd => cur & rv,
        AssignOp::BitXor => cur ^ rv,
        AssignOp::BitOr => cur | rv,
    })
}

fn wrapping_pow(mut base: i64, mut exp: u64) -> i64 {
    let mut result: i64 = 1;
    while exp > 0 {
        if exp & 1 == 1 {
            result = result.wrapping_mul(base);
        }
        exp >>= 1;
        if exp > 0 {
            base = base.wrapping_mul(base);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct MapEnv(HashMap<String, String>);
    impl ArithEnv for MapEnv {
        fn get(&mut self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }
        fn set(&mut self, name: &str, value: i64) {
            self.0.insert(name.to_string(), value.to_string());
        }
    }

    fn ev(expr: &str) -> i64 {
        let mut env = MapEnv(HashMap::new());
        eval(expr, &mut env).unwrap()
    }

    #[test]
    fn precedence_and_ops() {
        assert_eq!(ev("2+3*4"), 14);
        assert_eq!(ev("(2+3)*4"), 20);
        assert_eq!(ev("2**10"), 1024);
        assert_eq!(ev("2**3**2"), 512);
        assert_eq!(ev("-2**2"), -4);
        assert_eq!(ev("7/2"), 3);
        assert_eq!(ev("7%3"), 1);
        assert_eq!(ev("1 << 4"), 16);
        assert_eq!(ev("1 | 6"), 7);
        assert_eq!(ev("5 & 3"), 1);
        assert_eq!(ev("0xff + 1"), 256);
        assert_eq!(ev("010"), 8);
        assert_eq!(ev("2#1010"), 10);
        assert_eq!(ev("16#ff"), 255);
        assert_eq!(ev("1 ? 10 : 20"), 10);
        assert_eq!(ev("0 ? 10 : 20"), 20);
        assert_eq!(ev("1, 2, 3"), 3);
        assert_eq!(ev("!0"), 1);
        assert_eq!(ev("~0"), -1);
    }

    #[test]
    fn short_circuit_avoids_division_by_zero() {
        assert_eq!(ev("0 && 1/0"), 0);
        assert_eq!(ev("1 || 1/0"), 1);
        assert_eq!(ev("1 && 0 || 1"), 1);
    }

    #[test]
    fn variables_and_side_effects() {
        let mut env = MapEnv(HashMap::new());
        env.0.insert("x".into(), "5".into());
        assert_eq!(eval("x += 2", &mut env).unwrap(), 7);
        assert_eq!(env.0["x"], "7");
        assert_eq!(eval("x++", &mut env).unwrap(), 7);
        assert_eq!(env.0["x"], "8");
        assert_eq!(eval("++x", &mut env).unwrap(), 9);
        assert_eq!(eval("y = x * 2", &mut env).unwrap(), 18);
        assert_eq!(env.0["y"], "18");
        assert_eq!(eval("x <<= 1", &mut env).unwrap(), 18);
        assert_eq!(eval("z", &mut env).unwrap(), 0);
        // Variable values evaluate as expressions.
        env.0.insert("expr".into(), "3 + 4".into());
        assert_eq!(eval("expr * 2", &mut env).unwrap(), 14);
        // Array element via arithmetic.
        env.0.insert("a[2]".into(), "40".into());
        assert_eq!(eval("a[1+1] += 2", &mut env).unwrap(), 42);
        assert_eq!(env.0["a[2]"], "42");
    }

    #[test]
    fn errors() {
        let mut env = MapEnv(HashMap::new());
        assert!(eval("1/0", &mut env).is_err());
        assert!(eval("1 +", &mut env).is_err());
        assert!(eval("(1", &mut env).is_err());
        assert!(eval("1 = 2", &mut env).is_err());
        env.0.insert("loop".into(), "loop + 1".into());
        assert!(eval("loop", &mut env).is_err());
    }
}
