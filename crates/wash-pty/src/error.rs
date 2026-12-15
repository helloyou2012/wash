//! Error type returned by every fallible `wash-pty` operation.

use std::fmt;

/// A pseudo-terminal failure.
///
/// The message is already formatted for users; display it as-is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PtyError {
    message: String,
}

impl PtyError {
    /// Create an error from a human-readable message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// The diagnostic text.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for PtyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PtyError {}

impl From<std::io::Error> for PtyError {
    fn from(err: std::io::Error) -> Self {
        Self::new(err.to_string())
    }
}

#[cfg(unix)]
impl From<nix::errno::Errno> for PtyError {
    fn from(err: nix::errno::Errno) -> Self {
        Self::new(err.desc())
    }
}
