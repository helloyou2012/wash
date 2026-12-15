//! Execution context handed to tools, plus the standalone binary entry point.

use std::env;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::error::{ToolError, ToolResult};
use crate::fs::{FileSystem, RealFs};
use crate::path::resolve_cli_path;

/// Everything a tool needs from its environment.
///
/// The same `run(&mut ToolContext)` function serves both a standalone tool
/// binary (constructed by [`tool_main`]) and an in-process builtin invocation
/// from `wash-shell` (constructed by the shell with pipes or captured buffers).
pub struct ToolContext<'a> {
    /// Program name used in diagnostics (`cat`, `grep`, ...).
    pub name: &'static str,
    /// Command-line arguments, excluding argv[0].
    pub args: Vec<OsString>,
    pub stdin: &'a mut dyn Read,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    pub fs: &'a dyn FileSystem,
    /// Working directory used to resolve relative operands.
    pub cwd: PathBuf,
    /// Environment variables visible to the tool. Populated from the process
    /// environment for standalone binaries, and from the shell state when a
    /// tool is invoked in-process as a builtin.
    pub env: Vec<(OsString, OsString)>,
    /// True when `stdin`/`stdout`/`stderr` are the real process standard
    /// streams (standalone binary). Tools that spawn children (such as `env`)
    /// can then hand the child the inherited descriptors directly instead of
    /// pumping bytes through the context streams.
    pub process_stdio: bool,
}

impl<'a> ToolContext<'a> {
    /// Resolve an operand against the context's working directory and apply
    /// the POSIX path dialect mapping (identity outside Windows).
    pub fn path(&self, arg: &std::ffi::OsStr) -> PathBuf {
        let raw = Path::new(arg);
        let joined = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            self.cwd.join(raw)
        };
        resolve_cli_path(&joined)
    }

    /// Convenience wrapper for string operands already validated as UTF-8.
    pub fn path_str(&self, arg: &str) -> PathBuf {
        self.path(std::ffi::OsStr::new(arg))
    }

    /// Look up an environment variable in the tool's environment snapshot.
    pub fn getenv(&self, key: &str) -> Option<&std::ffi::OsStr> {
        self.env
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_os_str())
    }

    /// Look up an environment variable as a lossy string.
    pub fn getenv_str(&self, key: &str) -> Option<String> {
        self.getenv(key).map(|v| v.to_string_lossy().into_owned())
    }

    /// Write an error line in GNU format: `<name>: <message>`.
    pub fn error(&mut self, msg: impl AsRef<str>) {
        let _ = writeln!(self.stderr, "{}: {}", self.name, msg.as_ref());
    }

    /// Write an error about a specific path.
    pub fn path_error(&mut self, path: &Path, err: &io::Error) {
        let _ = writeln!(self.stderr, "{}: {}: {}", self.name, path.display(), err);
    }
}

/// Entry point used by every standalone tool binary. Never returns.
pub fn tool_main(name: &'static str, run: fn(&mut ToolContext<'_>) -> ToolResult) -> ! {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let fs = RealFs::new();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let stderr = io::stderr();
    let mut sin = stdin.lock();
    let mut sout = io::BufWriter::new(stdout.lock());
    let mut serr = stderr.lock();
    let mut ctx = ToolContext {
        name,
        args,
        stdin: &mut sin,
        stdout: &mut sout,
        stderr: &mut serr,
        fs: &fs,
        cwd,
        env: env::vars_os().collect(),
        process_stdio: true,
    };
    let code = match run(&mut ctx) {
        Ok(()) => 0,
        Err(ToolError { code, message }) => {
            if !message.is_empty() {
                let _ = writeln!(ctx.stderr, "{}: {}", name, message);
            }
            code
        }
    };
    let _ = ctx.stdout.flush();
    let _ = ctx.stderr.flush();
    std::process::exit(code);
}

/// Like [`run_tool`] but returns the raw exit code as an `i32`, which is what
/// tests and embedders usually want (`ExitCode` does not expose its value on
/// stable Rust).
pub fn run_tool_code(
    name: &'static str,
    args: &[OsString],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    fs: &dyn FileSystem,
    cwd: &Path,
    run: fn(&mut ToolContext<'_>) -> ToolResult,
) -> i32 {
    run_tool_with_env(
        name,
        args,
        stdin,
        stdout,
        stderr,
        fs,
        cwd,
        env::vars_os().collect(),
        run,
    )
}

/// Run a tool in-process with an explicit environment snapshot and return the
/// raw exit code. Used by `wash-shell` to invoke tools as builtins and by
/// tests that exercise `env`/`which`.
#[allow(clippy::too_many_arguments)]
pub fn run_tool_with_env(
    name: &'static str,
    args: &[OsString],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    fs: &dyn FileSystem,
    cwd: &Path,
    env: Vec<(OsString, OsString)>,
    run: fn(&mut ToolContext<'_>) -> ToolResult,
) -> i32 {
    let mut ctx = ToolContext {
        name,
        args: args.to_vec(),
        stdin,
        stdout,
        stderr,
        fs,
        cwd: cwd.to_path_buf(),
        env,
        process_stdio: false,
    };
    let code = match run(&mut ctx) {
        Ok(()) => 0,
        Err(ToolError { code, message }) => {
            if !message.is_empty() {
                let _ = writeln!(ctx.stderr, "{}: {}", name, message);
            }
            code
        }
    };
    let _ = ctx.stdout.flush();
    let _ = ctx.stderr.flush();
    code
}

/// Run a tool function in-process against explicit streams. Useful for tests
/// and for embedding tools. Returns the exit code and any stderr output is
/// written to `stderr`.
pub fn run_tool(
    name: &'static str,
    args: &[OsString],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    fs: &dyn FileSystem,
    cwd: &Path,
    run: fn(&mut ToolContext<'_>) -> ToolResult,
) -> ExitCode {
    let mut ctx = ToolContext {
        name,
        args: args.to_vec(),
        stdin,
        stdout,
        stderr,
        fs,
        cwd: cwd.to_path_buf(),
        env: env::vars_os().collect(),
        process_stdio: false,
    };
    let code = match run(&mut ctx) {
        Ok(()) => 0,
        Err(ToolError { code, message }) => {
            if !message.is_empty() {
                let _ = writeln!(ctx.stderr, "{}: {}", name, message);
            }
            code
        }
    };
    let _ = ctx.stdout.flush();
    let _ = ctx.stderr.flush();
    ExitCode::from(code.clamp(0, 255) as u8)
}
