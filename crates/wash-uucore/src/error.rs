//! Error and exit-code conventions shared by every tool.
//!
//! Exit codes follow the common GNU coreutils convention:
//!
//! * `0`  — success
//! * `1`  — a runtime failure (missing file, permission denied, ...)
//! * `2`  — a usage error (unknown option, missing operand, ...)
//!
//! Tools return a [`ToolError`] from their entry point. [`crate::tool_main`]
//! prints the message to stderr (prefixed with the tool name) and exits with
//! the error's code.

use std::fmt;
use std::io;

/// Exit code for a generic runtime failure.
pub const EXIT_FAILURE: i32 = 1;
/// Exit code for a command-line usage error.
pub const EXIT_USAGE: i32 = 2;

/// An error produced by a tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    /// Process exit code to use.
    pub code: i32,
    /// Human readable diagnostic. Printed as `<tool>: <message>` on stderr.
    /// An empty message suppresses the diagnostic (the tool already wrote
    /// its own output, e.g. `grep` printing an error for each file).
    pub message: String,
}

impl ToolError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// A runtime failure (exit code 1). Prefer [`ToolError::from_io`] when an
    /// [`io::Error`] is available so that the OS message is preserved.
    pub fn failure(message: impl Into<String>) -> Self {
        Self::new(EXIT_FAILURE, message)
    }

    /// A usage error (exit code 2).
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(EXIT_USAGE, message)
    }

    /// A runtime failure carrying the OS error text for `path`.
    pub fn from_io(path: impl fmt::Display, err: &io::Error) -> Self {
        Self::new(EXIT_FAILURE, format!("{}: {}", path, err))
    }

    /// An error whose diagnostic has already been printed.
    pub fn reported(code: i32) -> Self {
        Self::new(code, String::new())
    }
}

impl fmt::Display for ToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

impl From<io::Error> for ToolError {
    fn from(err: io::Error) -> Self {
        Self::failure(err.to_string())
    }
}

pub type ToolResult<T = ()> = Result<T, ToolError>;
