//! `wash-uucore` — shared kernel for the wash Unix toolset.
//!
//! Every tool is a small crate with a `lib.rs` exposing
//! `pub fn run(ctx: &mut ToolContext) -> ToolResult` and a `main.rs` that calls
//! [`tool_main`]. The same `run` function is reused in-process by
//! `wash-shell` as a builtin, so tools never assume a real process boundary
//! and never touch process-global state such as the working directory.
//!
//! The kernel provides:
//!
//! * [`fs`] — the [`FileSystem`] trait and its [`RealFs`] implementation;
//! * [`args`] — GNU-style option parsing ([`parse_args`]);
//! * [`path`] — the deterministic POSIX/Win32 [`PathDialect`] contract;
//! * [`error`] — exit-code conventions and [`ToolError`];
//! * [`quote`] — POSIX and Win32 quoting primitives;
//! * [`ToolContext`] and [`tool_main`] — the execution environment.

pub mod args;
pub mod context;
pub mod error;
pub mod fs;
pub mod path;
pub mod quote;

pub use args::{
    parse_args, parse_i64, parse_size, parse_usize, ArgError, ArgKind, OptSpec, ParseConfig,
    ParsedArgs, ParsedOpt,
};
pub use context::{run_tool, run_tool_code, run_tool_with_env, tool_main, ToolContext};
pub use error::{ToolError, ToolResult, EXIT_FAILURE, EXIT_USAGE};
pub use fs::{DirEntryInfo, FileKind, FileSystem, Metadata, RealFs};
pub use path::{
    dialect_for_program, find_in_path, posix_to_win32, resolve_cli_path, translate_arg,
    translate_args, win32_to_posix, PathDialect, PathMapping,
};
pub use quote::{shell_quote, win32_join_args, win32_quote_arg};

/// Filter a byte slice for a line terminator, used by line-oriented tools.
/// Returns the index just past the terminator if present.
pub fn find_line_end(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(|&b| b == b'\n').map(|i| i + 1)
}
