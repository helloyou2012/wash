//! awk abstract syntax tree.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Concat,
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Plus,
    Minus,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redirect {
    Truncate,
    Append,
    Pipe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GetlineSource {
    File,
    Pipe,
}

#[derive(Clone, Debug)]
pub enum Expr {
    Number(f64),
    Str(String),
    /// Regex literal. In a boolean/value context this means `$0 ~ /re/`.
    Regex(String),
    Var(String),
    /// `arr[i]` or `arr[i,j]`.
    ArrayRef(String, Vec<Expr>),
    /// `$expr`
    Field(Box<Expr>),
    Assign(Box<Expr>, AssignOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Unary(UnOp, Box<Expr>),
    /// `++x`, `--x`, `x++`, `x--`.
    IncDec {
        target: Box<Expr>,
        delta: f64,
        prefix: bool,
    },
    Logical {
        and: bool,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Ternary(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `(a, b)` multi-index, only valid before `in`.
    Tuple(Vec<Expr>),
    /// `expr ~ expr` / `expr !~ expr`.
    Match {
        negate: bool,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// `(k1, k2) in arr` or `k in arr`.
    In {
        keys: Vec<Expr>,
        array: String,
    },
    Call(String, Vec<Expr>),
    /// `getline [var] [< file]` or `cmd | getline [var]`.
    Getline {
        var: Option<Box<Expr>>,
        source: Option<GetlineSource>,
        source_expr: Option<Box<Expr>>,
    },
}

#[derive(Clone, Debug)]
pub struct Stmt {
    pub kind: StmtKind,
    pub line: usize,
}

#[derive(Clone, Debug)]
pub enum StmtKind {
    Expr(Expr),
    Print {
        args: Vec<Expr>,
        redirect: Option<(Redirect, Expr)>,
    },
    Printf {
        args: Vec<Expr>,
        redirect: Option<(Redirect, Expr)>,
    },
    If {
        cond: Expr,
        then: Box<Stmt>,
        else_: Option<Box<Stmt>>,
    },
    While {
        cond: Expr,
        body: Box<Stmt>,
    },
    DoWhile {
        body: Box<Stmt>,
        cond: Expr,
    },
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        incr: Option<Expr>,
        body: Box<Stmt>,
    },
    ForIn {
        var: String,
        array: String,
        body: Box<Stmt>,
    },
    Block(Vec<Stmt>),
    Break,
    Continue,
    Next,
    NextFile,
    Exit(Option<Expr>),
    Return(Option<Expr>),
    Delete {
        array: String,
        indices: Option<Vec<Expr>>,
    },
    Empty,
}

#[derive(Clone, Debug)]
pub enum Pattern {
    Expr(Expr),
    Range(Expr, Expr),
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub pattern: Option<Pattern>,
    pub action: Option<Vec<Stmt>>,
    pub line: usize,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    pub params: Vec<String>,
    pub body: Vec<Stmt>,
    pub line: usize,
}

#[derive(Clone, Debug, Default)]
pub struct Program {
    pub begin: Vec<Vec<Stmt>>,
    pub rules: Vec<Rule>,
    pub end: Vec<Vec<Stmt>>,
    pub functions: Vec<Function>,
}
