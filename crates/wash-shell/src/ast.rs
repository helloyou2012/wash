//! Abstract syntax tree for the wash shell language.
//!
//! Every node keeps a [`Span`] pointing into the original source so that
//! diagnostics can report an accurate line and column.

/// A half-open source range with 1-based line and column of its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    /// Byte offset of the start (informational).
    pub start: usize,
    /// Byte offset one past the end (informational).
    pub end: usize,
    pub line: usize,
    pub column: usize,
}

impl Span {
    pub fn new(start: usize, end: usize, line: usize, column: usize) -> Self {
        Self {
            start,
            end,
            line,
            column,
        }
    }
}

/// A shell word exactly as written, including quotes and expansions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub raw: String,
    pub span: Span,
}

impl Word {
    pub fn new(raw: impl Into<String>, span: Span) -> Self {
        Self {
            raw: raw.into(),
            span,
        }
    }
}

/// A complete parsed script: a sequence of lists separated by newlines.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Script {
    pub lists: Vec<List>,
    /// Heredoc bodies indexed by [`Redirect::heredoc`] id.
    pub heredocs: Vec<Heredoc>,
}

impl Script {
    pub fn is_empty(&self) -> bool {
        self.lists.iter().all(|l| l.items.is_empty())
    }
}

/// A sequence of and-or lists separated by `;`, newline or `&`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct List {
    pub items: Vec<ListItem>,
    pub span: Span,
}

impl List {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ListItem {
    pub and_or: AndOr,
    /// True when terminated by `&` (run asynchronously).
    pub background: bool,
    pub span: Span,
}

/// `pipeline && pipeline || pipeline ...`
#[derive(Debug, Clone, PartialEq)]
pub struct AndOr {
    pub first: Pipeline,
    pub rest: Vec<(AndOrOp, Pipeline)>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AndOrOp {
    And,
    Or,
}

/// `[!] [time [-p]] command | command ...`
#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    pub negated: bool,
    pub timed: Option<TimeStyle>,
    pub commands: Vec<Command>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeStyle {
    Default,
    Posix,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Simple(SimpleCommand),
    Compound {
        kind: CompoundCommand,
        redirects: Vec<Redirect>,
        span: Span,
    },
    FunctionDef {
        name: String,
        body: Box<Command>,
        redirects: Vec<Redirect>,
        span: Span,
    },
}

impl Command {
    pub fn span(&self) -> Span {
        match self {
            Command::Simple(s) => s.span,
            Command::Compound { span, .. } => *span,
            Command::FunctionDef { span, .. } => *span,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SimpleCommand {
    pub assignments: Vec<Assignment>,
    pub words: Vec<Word>,
    pub redirects: Vec<Redirect>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AssignmentValue {
    Scalar(Word),
    Array(Vec<Word>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    pub name: String,
    /// Optional array subscript text (e.g. `arr[2]=x`).
    pub index: Option<String>,
    pub append: bool,
    pub value: AssignmentValue,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirOp {
    /// `<`
    Less,
    /// `>`
    Great,
    /// `>>`
    DGreat,
    /// `<>`
    LessGreat,
    /// `>|`
    Clobber,
    /// `>&`
    GreatAnd,
    /// `<&`
    LessAnd,
    /// `&>`
    AndGreat,
    /// `&>>`
    AndDGreat,
    /// `<<`
    HereDoc,
    /// `<<-`
    HereDocStrip,
    /// `<<<`
    HereString,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Redirect {
    /// Explicit fd prefix (`2>` → `Some(2)`); `None` = default for the op.
    pub fd: Option<i32>,
    pub op: RedirOp,
    pub target: Word,
    /// Index into [`Script::heredocs`] for `<<` / `<<-`.
    pub heredoc: Option<usize>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Heredoc {
    pub body: String,
    /// True when the delimiter was quoted (body is used verbatim).
    pub quoted: bool,
    pub strip_tabs: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CompoundCommand {
    BraceGroup(List),
    Subshell(List),
    If {
        /// `(condition, body)` for `if` and each `elif`, in order.
        branches: Vec<(List, List)>,
        else_body: Option<List>,
    },
    For {
        var: String,
        /// `None` means "iterate over `"$@"`".
        words: Option<Vec<Word>>,
        body: List,
    },
    CFor {
        init: String,
        cond: String,
        step: String,
        body: List,
    },
    Select {
        var: String,
        words: Option<Vec<Word>>,
        body: List,
    },
    While {
        until: bool,
        cond: List,
        body: List,
    },
    Case {
        word: Word,
        arms: Vec<CaseArm>,
    },
    Arithmetic(String),
    Cond(CondExpr),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseTerminator {
    /// `;;`
    Break,
    /// `;&` — fall through to the next arm's body.
    FallThrough,
    /// `;;&` — continue testing subsequent patterns.
    ContinueMatch,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CaseArm {
    pub patterns: Vec<Word>,
    pub body: List,
    pub terminator: CaseTerminator,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CondExpr {
    Word(Word),
    Not(Box<CondExpr>),
    And(Box<CondExpr>, Box<CondExpr>),
    Or(Box<CondExpr>, Box<CondExpr>),
    Unary { op: String, operand: Word },
    Binary { left: Word, op: String, right: Word },
}
