//! Configuration and event types for a pseudo-terminal session.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

/// Callback invoked (after an event has been queued) whenever the session
/// produces output or exits. The UI uses it to schedule a repaint without
/// polling. It must return quickly and must not block on the session.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// Description of the child process to run behind a pseudo-terminal.
#[derive(Clone)]
pub struct PtyConfig {
    /// Program to execute. On Unix this is resolved with the usual `execvp`
    /// rules; on Windows it is passed as `lpApplicationName` (so it should be
    /// a full path or a name `CreateProcessW` can locate).
    pub program: OsString,
    /// Arguments excluding the program itself.
    pub args: Vec<OsString>,
    /// Working directory. `None` inherits the caller's.
    pub cwd: Option<PathBuf>,
    /// Complete environment to give the child. `None` inherits the caller's
    /// environment; `Some` starts from an empty environment and sets exactly
    /// these variables.
    pub env: Option<Vec<(OsString, OsString)>>,
    /// Terminal width in columns.
    pub cols: u16,
    /// Terminal height in rows.
    pub rows: u16,
    /// Optional wake callback.
    pub waker: Option<Waker>,
}

impl std::fmt::Debug for PtyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtyConfig")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &self.env.as_ref().map(|e| e.len()))
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .field("waker", &self.waker.as_ref().map(|_| "<fn>"))
            .finish()
    }
}

impl PtyConfig {
    /// Create a configuration with the default size 80×24.
    pub fn new(program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: None,
            cols: 80,
            rows: 24,
            waker: None,
        }
    }

    /// Append one argument.
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Append several arguments.
    pub fn args<I>(mut self, args: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Set the working directory.
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Set the complete child environment.
    pub fn env(mut self, env: Vec<(OsString, OsString)>) -> Self {
        self.env = Some(env);
        self
    }

    /// Set the terminal size. Zero dimensions are clamped to 1.
    pub fn size(mut self, cols: u16, rows: u16) -> Self {
        self.cols = cols.max(1);
        self.rows = rows.max(1);
        self
    }

    /// Install the wake callback.
    pub fn on_event(mut self, waker: Waker) -> Self {
        self.waker = Some(waker);
        self
    }

    /// Clamp dimensions and fill in defaults before the config reaches a
    /// backend.
    pub(crate) fn normalized(mut self) -> Self {
        self.cols = self.cols.max(1);
        self.rows = self.rows.max(1);
        self
    }
}

/// Events delivered by a [`crate::PtySession`] subscription.
///
/// Ordering guarantee: every [`PtyEvent::Data`] produced before the child
/// exited is delivered before [`PtyEvent::Exited`], and `Exited` is delivered
/// exactly once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    /// A chunk of bytes read from the terminal output stream.
    Data(Vec<u8>),
    /// The root process exited (and descendants have been cleaned up).
    /// `code` is the exit status, or `None` if the process was terminated by a
    /// signal / the status is otherwise unavailable.
    Exited { code: Option<i32> },
}
