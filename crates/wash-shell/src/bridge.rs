//! Optional in-process execution of the bundled wash tools as shell
//! builtins (feature `inprocess-tools`).
//!
//! Utilities such as `ls`, `grep` and `sed` are reachable both in-process
//! (through their tool crates) and as external binaries. When the executor
//! resolves a bare command name that has no function or shell builtin and the
//! feature is enabled, the matching tool crate's `run` function is invoked
//! with a [`ToolContext`] wired directly to the shell's current IO targets,
//! working directory and environment. Explicit paths containing a separator
//! bypass this bridge and run the external binary.

use std::ffi::OsString;

use wash_uucore::{RealFs, ToolContext, ToolResult};

use crate::executor::{ExecResult, Flow};
use crate::expand::ExpandedArg;
use crate::state::ShellState;

type ToolRun = for<'a, 'b> fn(&'a mut ToolContext<'b>) -> ToolResult;

fn lookup(name: &str) -> Option<(&'static str, ToolRun)> {
    let entry: (&'static str, ToolRun) = match name {
        "cat" => ("cat", wash_tool_cat::run),
        "cp" => ("cp", wash_tool_cp::run),
        "mv" => ("mv", wash_tool_mv::run),
        "rm" => ("rm", wash_tool_rm::run),
        "mkdir" => ("mkdir", wash_tool_mkdir::run),
        "touch" => ("touch", wash_tool_touch::run),
        "ls" => ("ls", wash_tool_ls::run),
        "grep" => ("grep", wash_tool_grep::run),
        "sed" => ("sed", wash_tool_sed::run),
        "awk" => ("awk", wash_tool_awk::run),
        "cut" => ("cut", wash_tool_cut::run),
        "sort" => ("sort", wash_tool_sort::run),
        "uniq" => ("uniq", wash_tool_uniq::run),
        "wc" => ("wc", wash_tool_wc::run),
        "tr" => ("tr", wash_tool_tr::run),
        "head" => ("head", wash_tool_head::run),
        "tail" => ("tail", wash_tool_tail::run),
        "env" => ("env", wash_tool_env::run),
        "which" => ("which", wash_tool_which::run),
        "sleep" => ("sleep", wash_tool_sleep::run),
        _ => return None,
    };
    Some(entry)
}

/// True if `name` maps to one of the bundled tools available in-process.
pub fn is_tool(name: &str) -> bool {
    lookup(name).is_some()
}

/// Run a bundled tool in-process against the shell's current IO and return
/// its exit status. `argv` includes the command name at index 0.
pub fn run_tool(
    state: &mut ShellState,
    name: &str,
    argv: &[String],
    extra_env: &[(String, String)],
) -> i32 {
    let Some((tool_name, run)) = lookup(name) else {
        state.error(&format!("{}: command not found", name));
        return 127;
    };
    let tool_args: Vec<OsString> = argv.iter().skip(1).map(OsString::from).collect();
    let cwd = state.cwd.clone();
    let mut env = state.export_env();
    for (k, v) in extra_env {
        env.push((OsString::from(k), OsString::from(v)));
    }
    let fs = RealFs::new();
    let io = &mut state.io;
    let mut ctx = ToolContext {
        name: tool_name,
        args: tool_args,
        stdin: &mut io.stdin,
        stdout: &mut io.stdout,
        stderr: &mut io.stderr,
        fs: &fs,
        cwd,
        env,
        process_stdio: false,
    };
    match run(&mut ctx) {
        Ok(()) => 0,
        Err(e) => {
            if !e.message.is_empty() {
                let _ = writeln!(ctx.stderr, "{}: {}", tool_name, e.message);
            }
            e.code
        }
    }
}

/// Execute a bundled tool in-process if `name` refers to one, using the
/// shell's current IO, working directory and environment plus `extra_env`
/// (temporary prefix assignments). Returns `None` if `name` is not a bundled
/// tool so the executor can fall back to normal external resolution.
pub fn run_inprocess_tool(
    state: &mut ShellState,
    name: &str,
    args: &[ExpandedArg],
    extra_env: &[(String, String)],
) -> Option<ExecResult> {
    if !is_tool(name) {
        return None;
    }
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(name.to_string());
    for a in args {
        argv.push(a.value.clone());
    }
    let code = run_tool(state, name, &argv, extra_env);
    Some(Ok(Flow::Normal(code)))
}
