//! Diagnostics for syntax and runtime errors.

use std::fmt;

/// A syntax error produced by the lexer or parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub line: usize,
    pub column: usize,
    /// True when the error was caused by reaching the end of input, which
    /// means more input could complete the construct (used for PS2 prompts).
    pub at_eof: bool,
}

impl ParseError {
    pub fn new(message: impl Into<String>, line: usize, column: usize, at_eof: bool) -> Self {
        Self {
            message: message.into(),
            line,
            column,
            at_eof,
        }
    }

    pub fn to_shell_error(&self) -> ShellError {
        ShellError::new(self.message.clone(), self.line, self.column)
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

/// A runtime error raised while evaluating a script (bad substitution,
/// unbound variable under `set -u`, `${var:?msg}`, arithmetic errors, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellError {
    pub message: String,
    pub line: usize,
    pub column: usize,
}

impl ShellError {
    pub fn new(message: impl Into<String>, line: usize, column: usize) -> Self {
        Self {
            message: message.into(),
            line,
            column,
        }
    }

    pub fn simple(message: impl Into<String>) -> Self {
        Self::new(message, 0, 0)
    }

    /// Render a bash-style diagnostic including the originating script name.
    pub fn diagnostic(&self, script_name: &str) -> String {
        if self.line > 0 {
            if script_name.is_empty() {
                format!("line {}: {}", self.line, self.message)
            } else {
                format!("{}: line {}: {}", script_name, self.line, self.message)
            }
        } else {
            self.message.clone()
        }
    }
}

impl fmt::Display for ShellError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line > 0 {
            write!(f, "line {}: {}", self.line, self.message)
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for ShellError {}
