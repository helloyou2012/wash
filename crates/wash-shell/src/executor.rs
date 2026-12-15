//! AST execution engine.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::Instant;

use wash_uucore::{find_in_path, FileSystem, RealFs};

use crate::ast::*;
use crate::builtins;
use crate::error::ShellError;
use crate::expand::{self, ExpandedArg};
use crate::io::{InTarget, IoSet, OutTarget};
use crate::pattern::fnmatch;
use crate::state::{FunctionDef, Job, JobProc, ShellState, Var};

/// Control-flow result of executing a command or list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Normal(i32),
    Break(u32),
    Continue(u32),
    Return(i32),
    Exit(i32),
}

impl Flow {
    pub fn status(&self) -> i32 {
        match self {
            Flow::Normal(s) | Flow::Return(s) | Flow::Exit(s) => *s,
            Flow::Break(_) | Flow::Continue(_) => 0,
        }
    }

    pub fn is_normal(&self) -> bool {
        matches!(self, Flow::Normal(_))
    }
}

pub type ExecResult = Result<Flow, ShellError>;

/// Dispatch behaviour for the `command` and `builtin` prefix builtins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchMode {
    Normal,
    /// Skip shell functions (`command`).
    NoFunctions,
    /// Only shell builtins (`builtin`).
    BuiltinOnly,
}

// ===========================================================================
// Top-level entry points
// ===========================================================================

/// Parse and execute `source` as a complete script, running any EXIT trap at
/// the end. Used by `Shell::eval`, `run_cli` and script sourced at top level.
pub fn eval_source(state: &mut ShellState, source: &str, name: &str, run_exit_trap: bool) -> Result<i32, ShellError> {
    let script = match crate::parser::parse(source) {
        Ok(s) => s,
        Err(e) => return Err(e.to_shell_error()),
    };
    let prev_name = std::mem::replace(&mut state.script_name, name.to_string());
    let flow = exec_script(state, &script, false);
    state.script_name = prev_name;
    let flow = match flow {
        Ok(f) => f,
        Err(mut e) => {
            if e.line == 0 {
                e.line = state.current_line;
            }
            return Err(e);
        }
    };
    let (mut status, exited) = match flow {
        Flow::Normal(s) | Flow::Return(s) => (s, false),
        Flow::Exit(s) => (s, true),
        Flow::Break(_) | Flow::Continue(_) => {
            state.error("break/continue: only meaningful in a loop");
            (state.last_status, false)
        }
    };
    if exited {
        state.exit_requested = Some(status);
    }
    if run_exit_trap && !state.in_exit_trap {
        if let Some(code) = run_exit_trap_now(state, status)? {
            status = code;
        }
    }
    state.last_status = status;
    Ok(status)
}

/// Execute a script in a subshell / command substitution context (runs the
/// EXIT trap and never propagates `exit` to the parent).
pub fn eval_subshell_source(state: &mut ShellState, source: &str) -> Result<i32, ShellError> {
    eval_source(state, source, &format!("{}", state.shell_name), true)
}

/// Parse and execute `source` in the current shell without running the EXIT
/// trap. Returns the raw [`Flow`] so `eval`, `source` and traps can observe
/// `return`/`exit`/`break`/`continue`.
pub fn exec_source_flow(state: &mut ShellState, source: &str, name: &str) -> ExecResult {
    let script = crate::parser::parse(source).map_err(|e| e.to_shell_error())?;
    let prev_name = std::mem::replace(&mut state.script_name, name.to_string());
    let result = exec_script(state, &script, false);
    state.script_name = prev_name;
    result
}

/// Run the EXIT trap (if any). Returns `Some(code)` when the trap executed
/// `exit`, overriding the script's exit status.
pub fn run_exit_trap_now(state: &mut ShellState, status: i32) -> Result<Option<i32>, ShellError> {
    let Some(trap) = state.traps.get("EXIT").cloned() else {
        return Ok(None);
    };
    if state.in_exit_trap {
        return Ok(None);
    }
    state.traps.remove("EXIT");
    state.in_exit_trap = true;
    let saved = state.last_status;
    state.last_status = status;
    let flow = exec_source_flow(state, &trap, "<trap>");
    state.in_exit_trap = false;
    match flow {
        Ok(Flow::Exit(code)) => Ok(Some(code)),
        Ok(_) => Ok(None),
        Err(e) => {
            state.error(&e.message);
            let _ = saved;
            Ok(None)
        }
    }
}

fn exec_script(state: &mut ShellState, script: &Script, conditional: bool) -> ExecResult {
    let mut last = Flow::Normal(0);
    for list in &script.lists {
        if state.options.noexec {
            continue;
        }
        let flow = exec_list(state, list, conditional, script)?;
        match flow {
            Flow::Normal(s) => {
                state.last_status = s;
                last = Flow::Normal(s);
            }
            other => return Ok(other),
        }
        if state.options.onecmd && !state.options.interactive {
            // `set -t` exits after reading and executing one command.
            return Ok(Flow::Exit(last.status()));
        }
    }
    Ok(last)
}

fn exec_list(state: &mut ShellState, list: &List, conditional: bool, script: &Script) -> ExecResult {
    let mut last = state.last_status;
    if list.span.line > 0 {
        state.current_line = list.span.line;
    }
    for item in &list.items {
        if item.span.line > 0 {
            state.current_line = item.span.line;
        }
        if state.options.noexec {
            continue;
        }
        let flow = if item.background {
            exec_background_and_or(state, &item.and_or, script)?
        } else {
            exec_and_or(state, &item.and_or, conditional, script)?
        };
        match flow {
            Flow::Normal(s) => {
                last = s;
                state.last_status = s;
            }
            other => return Ok(other),
        }
    }
    Ok(Flow::Normal(last))
}

fn exec_background_and_or(state: &mut ShellState, and_or: &AndOr, script: &Script) -> ExecResult {
    // Fast path: a single simple external command spawns directly so `$!`
    // holds its real pid.
    if and_or.rest.is_empty() && and_or.first.commands.len() == 1 {
        if let Command::Simple(simple) = &and_or.first.commands[0] {
            if let Some(pid) = try_spawn_simple_background(state, simple, script)? {
                state.last_bg_pid = Some(pid);
                return Ok(Flow::Normal(0));
            }
        }
    }
    // General path: clone the shell state and run the list on a thread.
    let mut child_state = state.clone();
    child_state.is_subshell = true;
    let and_or_owned = and_or.clone();
    let script_owned = script.clone();
    let handle = std::thread::spawn(move || -> i32 {
        let flow = match exec_and_or(&mut child_state, &and_or_owned, false, &script_owned) {
            Ok(f) => f,
            Err(e) => {
                child_state.error(&e.message);
                Flow::Normal(1)
            }
        };
        flow.status()
    });
    let pid = state.alloc_synthetic_pid();
    let job = Job {
        id: state.alloc_job_id(),
        pid,
        command: describe_and_or(and_or),
        proc: JobProc::Threads(vec![handle]),
        status: None,
        done: false,
    };
    if let Ok(mut jobs) = state.jobs.lock() {
        jobs.push(job);
    }
    state.last_bg_pid = Some(pid);
    Ok(Flow::Normal(0))
}

fn describe_and_or(and_or: &AndOr) -> String {
    let mut parts = Vec::new();
    for cmd in &and_or.first.commands {
        parts.push(describe_command(cmd));
    }
    parts.join(" | ")
}

fn describe_command(cmd: &Command) -> String {
    match cmd {
        Command::Simple(s) => {
            let mut parts: Vec<String> = Vec::new();
            for a in &s.assignments {
                parts.push(a.name.clone());
            }
            for w in &s.words {
                parts.push(w.raw.clone());
            }
            parts.join(" ")
        }
        Command::Compound { .. } => "compound-command".to_string(),
        Command::FunctionDef { name, .. } => format!("{}()", name),
    }
}

fn try_spawn_simple_background(state: &mut ShellState, simple: &SimpleCommand, script: &Script) -> Result<Option<u32>, ShellError> {
    if simple.words.is_empty() {
        return Ok(None);
    }
    // Expand just enough to find an external command; if it is a builtin,
    // function or alias let the general path handle it.
    let first_raw = &simple.words[0].raw;
    if state.aliases.contains_key(first_raw) && state.shopt_enabled("expand_aliases") {
        return Ok(None);
    }
    let args = expand::expand_words(state, &simple.words)?;
    let Some(cmd_name) = args.first().map(|a| a.value.clone()) else {
        return Ok(None);
    };
    if state.functions.contains_key(&cmd_name) || builtins::is_builtin(&cmd_name) {
        return Ok(None);
    }
    // Prefix assignments are exported for the child only.
    let mut extra_env: Vec<(String, String)> = Vec::new();
    for a in &simple.assignments {
        if let AssignmentValue::Scalar(w) = &a.value {
            let v = expand::expand_assignment(state, w)?;
            extra_env.push((a.name.clone(), v));
        }
    }
    // Redirections for the background child.
    let saved_io = state.io.clone();
    let mut io = state.io.clone();
    if apply_redirects(state, &mut io, &simple.redirects, script).is_err() {
        // Let the general path report the redirection error in the
        // background job's own subshell.
        state.io = saved_io;
        return Ok(None);
    }
    let saved = std::mem::replace(&mut state.io, io);
    let result = spawn_external(state, &cmd_name, &args[1..], &extra_env, true);
    state.io = saved_io;
    match result {
        Ok(SpawnOutcome::Background(pid)) => {
            let _ = saved;
            Ok(Some(pid))
        }
        Ok(SpawnOutcome::Foreground(status)) => {
            let _ = (saved, status);
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn exec_and_or(state: &mut ShellState, and_or: &AndOr, conditional: bool, script: &Script) -> ExecResult {
    let has_rest = !and_or.rest.is_empty();
    let mut status = match exec_pipeline(state, &and_or.first, conditional || has_rest, script)? {
        Flow::Normal(s) => s,
        other => return Ok(other),
    };
    for (i, (op, pipeline)) in and_or.rest.iter().enumerate() {
        let is_last = i + 1 == and_or.rest.len();
        let run = match op {
            AndOrOp::And => status == 0,
            AndOrOp::Or => status != 0,
        };
        if !run {
            continue;
        }
        status = match exec_pipeline(state, pipeline, conditional || !is_last, script)? {
            Flow::Normal(s) => s,
            other => return Ok(other),
        };
    }
    state.last_status = status;
    Ok(Flow::Normal(status))
}

fn exec_pipeline(state: &mut ShellState, pipeline: &Pipeline, conditional: bool, script: &Script) -> ExecResult {
    let start = Instant::now();
    if pipeline.commands.is_empty() {
        if pipeline.timed.is_some() {
            print_timing(state, pipeline, start);
        }
        return Ok(Flow::Normal(0));
    }
    let mut status;
    if pipeline.commands.len() == 1 {
        let flow = exec_command(state, &pipeline.commands[0], conditional || pipeline.negated, script)?;
        if !flow.is_normal() {
            return Ok(flow);
        }
        status = flow.status();
    } else {
        let statuses = run_pipeline_stages(state, &pipeline.commands, script)?;
        status = *statuses.last().unwrap_or(&0);
        if state.options.pipefail {
            for s in statuses.iter().rev() {
                if *s != 0 {
                    status = *s;
                    break;
                }
            }
        }
    }
    if pipeline.negated {
        status = if status == 0 { 1 } else { 0 };
    }
    if pipeline.timed.is_some() {
        print_timing(state, pipeline, start);
    }
    state.last_status = status;
    // ERR trap and errexit: negated pipelines and conditional contexts are
    // exempt from both.
    if status != 0 && !conditional && !pipeline.negated && !state.in_exit_trap {
        if state.traps.contains_key("ERR") {
            state.last_status = status;
            run_err_trap(state);
        }
        if state.options.errexit {
            return Ok(Flow::Exit(status));
        }
    }
    Ok(Flow::Normal(status))
}

fn run_err_trap(state: &mut ShellState) {
    if state.trap_running {
        return;
    }
    if let Some(cmd) = state.traps.get("ERR").cloned() {
        let saved = state.last_status;
        state.trap_running = true;
        let flow = exec_source_flow(state, &cmd, "<trap>");
        state.trap_running = false;
        state.last_status = saved;
        let _ = flow;
    }
}

fn print_timing(state: &mut ShellState, pipeline: &Pipeline, start: Instant) {
    let elapsed = start.elapsed();
    let real = elapsed.as_secs_f64();
    let msg = match pipeline.timed {
        Some(TimeStyle::Posix) => format!(
            "real {}\nuser {}\nsys {}\n",
            fmt_time_posix(real),
            fmt_time_posix(0.0),
            fmt_time_posix(0.0)
        ),
        _ => format!(
            "\nreal\t{}\nuser\t{}\nsys\t{}\n",
            fmt_time_default(real),
            fmt_time_default(0.0),
            fmt_time_default(0.0)
        ),
    };
    state.write_stderr_str(&msg);
}

fn fmt_time_posix(secs: f64) -> String {
    let m = (secs / 60.0).floor() as u64;
    let s = secs - (m as f64) * 60.0;
    format!("{}m{:.3}s", m, s)
}

fn fmt_time_default(secs: f64) -> String {
    let m = (secs / 60.0).floor() as u64;
    let s = secs - (m as f64) * 60.0;
    format!("{}m{:.3}s", m, s)
}

fn run_pipeline_stages(state: &ShellState, commands: &[Command], script: &Script) -> Result<Vec<i32>, ShellError> {
    let n = commands.len();
    let mut readers: Vec<Option<std::io::PipeReader>> = Vec::with_capacity(n);
    let mut writers: Vec<Option<std::io::PipeWriter>> = Vec::with_capacity(n);
    for _ in 0..n.saturating_sub(1) {
        match std::io::pipe() {
            Ok((r, w)) => {
                readers.push(Some(r));
                writers.push(Some(w));
            }
            Err(e) => return Err(ShellError::simple(format!("cannot create pipe: {}", e))),
        }
    }
    // Sentinel so index arithmetic is uniform.
    readers.push(None);
    writers.push(None);
    let mut handles = Vec::with_capacity(n);
    for i in 0..n {
        let mut stage_state = state.clone();
        stage_state.is_subshell = true;
        stage_state.traps.clear();
        if i > 0 {
            if let Some(reader) = readers[i - 1].take() {
                stage_state.io.stdin = InTarget::Pipe(reader);
            }
        }
        if i + 1 < n {
            if let Some(writer) = writers[i].take() {
                stage_state.io.stdout = OutTarget::Pipe(writer);
            }
        }
        let cmd = commands[i].clone();
        let stage_script = script.clone();
        handles.push(std::thread::spawn(move || -> i32 {
            let mut st = stage_state;
            match exec_command(&mut st, &cmd, false, &stage_script) {
                Ok(flow) => flow.status(),
                Err(e) => {
                    st.error(&e.message);
                    1
                }
            }
        }));
    }
    // Drop every parent-side pipe end now that stages own what they need.
    drop(readers);
    drop(writers);
    let mut statuses = Vec::with_capacity(n);
    for h in handles {
        statuses.push(h.join().unwrap_or(1));
    }
    Ok(statuses)
}

// ===========================================================================
// Commands
// ===========================================================================

fn exec_command(state: &mut ShellState, cmd: &Command, conditional: bool, script: &Script) -> ExecResult {
    match cmd {
        Command::Simple(simple) => exec_simple(state, simple, conditional, script),
        Command::FunctionDef { name, body, redirects, .. } => {
            state.functions.insert(
                name.clone(),
                FunctionDef {
                    body: body.clone(),
                    redirects: redirects.clone(),
                },
            );
            Ok(Flow::Normal(0))
        }
        Command::Compound { kind, redirects, .. } => {
            let saved_io = state.io.clone();
            let mut io = state.io.clone();
            if let Err((msg, code)) = apply_redirects(state, &mut io, redirects, script) {
                state.error(&msg);
                return Ok(Flow::Normal(code));
            }
            state.io = io;
            let result = exec_compound(state, kind, conditional, script);
            state.io = saved_io;
            result
        }
    }
}

fn exec_compound(state: &mut ShellState, kind: &CompoundCommand, conditional: bool, script: &Script) -> ExecResult {
    match kind {
        CompoundCommand::BraceGroup(list) => exec_list(state, list, conditional, script),
        CompoundCommand::Subshell(list) => {
            let mut child = state.clone();
            child.is_subshell = true;
            child.traps.clear();
            // Subshell body errors do not abort the parent shell.
            let flow = match exec_list(&mut child, list, false, script) {
                Ok(f) => f,
                Err(e) => {
                    child.error(&e.message);
                    Flow::Normal(1)
                }
            };
            let mut status = match flow {
                Flow::Normal(s) | Flow::Exit(s) | Flow::Return(s) => s,
                Flow::Break(_) | Flow::Continue(_) => 0,
            };
            if let Ok(Some(code)) = run_exit_trap_now(&mut child, status) {
                status = code;
            }
            state.last_status = status;
            Ok(Flow::Normal(status))
        }
        CompoundCommand::If { branches, else_body } => {
            for (cond, body) in branches {
                let flow = exec_list(state, cond, true, script)?;
                match flow {
                    Flow::Normal(0) => {
                        return exec_list(state, body, conditional, script);
                    }
                    Flow::Normal(_) => continue,
                    other => return Ok(other),
                }
            }
            match else_body {
                Some(body) => exec_list(state, body, conditional, script),
                None => Ok(Flow::Normal(0)),
            }
        }
        CompoundCommand::While { until, cond, body } => exec_while(state, *until, cond, body, script),
        CompoundCommand::For { var, words, body } => exec_for(state, var, words.as_deref(), body, script, false),
        CompoundCommand::Select { var, words, body } => exec_for(state, var, words.as_deref(), body, script, true),
        CompoundCommand::CFor { init, cond, step, body } => exec_cfor(state, init, cond, step, body, script),
        CompoundCommand::Case { word, arms } => exec_case(state, word, arms, script),
        CompoundCommand::Arithmetic(raw) => {
            let expanded = expand::expand_text(state, raw, 0, 0)?;
            match expand::eval_arith(state, &expanded) {
                Ok(v) => Ok(Flow::Normal(if v != 0 { 0 } else { 1 })),
                Err(e) => {
                    state.error(&format!("((: {}: {}", raw.trim(), e.message));
                    Ok(Flow::Normal(1))
                }
            }
        }
        CompoundCommand::Cond(expr) => {
            let status = eval_cond(state, expr, script)?;
            Ok(Flow::Normal(status))
        }
    }
}

fn exec_while(state: &mut ShellState, until: bool, cond: &List, body: &List, script: &Script) -> ExecResult {
    let mut last = 0;
    loop {
        let cond_flow = exec_list(state, cond, true, script)?;
        let cond_status = match cond_flow {
            Flow::Normal(s) => s,
            other => return Ok(other),
        };
        let run = if until { cond_status != 0 } else { cond_status == 0 };
        if !run {
            break;
        }
        state.loop_depth += 1;
        let flow = exec_list(state, body, false, script)?;
        state.loop_depth -= 1;
        match flow {
            Flow::Normal(s) => last = s,
            Flow::Break(n) => {
                if n <= 1 {
                    last = 0;
                    break;
                }
                return Ok(Flow::Break(n - 1));
            }
            Flow::Continue(n) => {
                if n <= 1 {
                    last = 0;
                    continue;
                }
                return Ok(Flow::Continue(n - 1));
            }
            other => return Ok(other),
        }
    }
    Ok(Flow::Normal(last))
}

fn exec_for(
    state: &mut ShellState,
    var: &str,
    words: Option<&[Word]>,
    body: &List,
    script: &Script,
    select: bool,
) -> ExecResult {
    let items: Vec<String> = match words {
        Some(ws) => expand::expand_words(state, ws)?.into_iter().map(|a| a.value).collect(),
        None => state.positional.clone(),
    };
    let mut last = 0;
    if select {
        if items.is_empty() {
            return Ok(Flow::Normal(1));
        }
        loop {
            // Print menu and prompt.
            let mut menu = String::new();
            for (i, item) in items.iter().enumerate() {
                menu.push_str(&format!("{}) {}\n", i + 1, item));
            }
            state.write_stderr_str(&menu);
            let ps3 = state.get_var("PS3").unwrap_or_else(|| "#? ".to_string());
            state.write_stderr_str(&ps3);
            let line = match state.io.stdin.read_line() {
                Ok(Some(l)) => l,
                Ok(None) => break,
                Err(_) => break,
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(choice) = trimmed.parse::<usize>() else {
                continue;
            };
            if choice == 0 || choice > items.len() {
                continue;
            }
            let selected = items[choice - 1].clone();
            let _ = state.set_var(var, selected);
            let _ = state.set_var("REPLY", trimmed.to_string());
            state.loop_depth += 1;
            let flow = exec_list(state, body, false, script)?;
            state.loop_depth -= 1;
            match flow {
                Flow::Normal(s) => last = s,
                Flow::Break(n) => {
                    if n <= 1 {
                        last = 0;
                        break;
                    }
                    return Ok(Flow::Break(n - 1));
                }
                Flow::Continue(n) => {
                    if n <= 1 {
                        last = 0;
                        continue;
                    }
                    return Ok(Flow::Continue(n - 1));
                }
                other => return Ok(other),
            }
        }
        return Ok(Flow::Normal(last));
    }
    for item in items {
        if let Err(e) = state.set_var(var, item) {
            state.error(&e);
            return Ok(Flow::Normal(1));
        }
        state.loop_depth += 1;
        let flow = exec_list(state, body, false, script)?;
        state.loop_depth -= 1;
        match flow {
            Flow::Normal(s) => last = s,
            Flow::Break(n) => {
                if n <= 1 {
                    last = 0;
                    break;
                }
                return Ok(Flow::Break(n - 1));
            }
            Flow::Continue(n) => {
                if n <= 1 {
                    last = 0;
                    continue;
                }
                return Ok(Flow::Continue(n - 1));
            }
            other => return Ok(other),
        }
    }
    Ok(Flow::Normal(last))
}

fn exec_cfor(state: &mut ShellState, init: &str, cond: &str, step: &str, body: &List, script: &Script) -> ExecResult {
    let eval_expr = |state: &mut ShellState, raw: &str| -> Result<i64, ShellError> {
        let expanded = expand::expand_text(state, raw, 0, 0)?;
        expand::eval_arith(state, &expanded)
    };
    if !init.trim().is_empty() {
        if let Err(e) = eval_expr(state, init) {
            state.error(&format!("((: {}: {}", init.trim(), e.message));
            return Ok(Flow::Normal(1));
        }
    }
    let mut last = 0;
    loop {
        if !cond.trim().is_empty() {
            match eval_expr(state, cond) {
                Ok(v) => {
                    if v == 0 {
                        break;
                    }
                }
                Err(e) => {
                    state.error(&format!("((: {}: {}", cond.trim(), e.message));
                    return Ok(Flow::Normal(1));
                }
            }
        }
        state.loop_depth += 1;
        let flow = exec_list(state, body, false, script)?;
        state.loop_depth -= 1;
        match flow {
            Flow::Normal(s) => last = s,
            Flow::Break(n) => {
                if n <= 1 {
                    last = 0;
                    break;
                }
                return Ok(Flow::Break(n - 1));
            }
            Flow::Continue(n) => {
                if n <= 1 {
                    last = 0;
                } else {
                    return Ok(Flow::Continue(n - 1));
                }
            }
            other => return Ok(other),
        }
        if !step.trim().is_empty() {
            if let Err(e) = eval_expr(state, step) {
                state.error(&format!("((: {}: {}", step.trim(), e.message));
                return Ok(Flow::Normal(1));
            }
        }
    }
    Ok(Flow::Normal(last))
}

fn exec_case(state: &mut ShellState, word: &Word, arms: &[CaseArm], script: &Script) -> ExecResult {
    let value = expand::expand_single(state, word)?;
    let mut last = 0;
    let mut matched_once = false;
    let mut i = 0;
    let mut fallthrough = false;
    while i < arms.len() {
        let arm = &arms[i];
        let matched = if fallthrough {
            true
        } else {
            let mut m = false;
            for pat_word in &arm.patterns {
                let pat = expand::expand_pattern_word(state, pat_word)?;
                if fnmatch(&pat, &value, false) {
                    m = true;
                    break;
                }
            }
            m
        };
        if matched {
            matched_once = true;
            fallthrough = false;
            let flow = exec_list(state, &arm.body, false, script)?;
            match flow {
                Flow::Normal(s) => last = s,
                Flow::Break(n) => {
                    if n <= 1 {
                        break;
                    }
                    return Ok(Flow::Break(n - 1));
                }
                Flow::Continue(n) => {
                    if n <= 1 {
                        return Ok(Flow::Continue(n - 1));
                    }
                    return Ok(Flow::Continue(n - 1));
                }
                other => return Ok(other),
            }
            match arm.terminator {
                CaseTerminator::Break => break,
                CaseTerminator::FallThrough => {
                    fallthrough = true;
                }
                CaseTerminator::ContinueMatch => {}
            }
        }
        i += 1;
    }
    let _ = matched_once;
    Ok(Flow::Normal(last))
}

// ===========================================================================
// Conditional expressions `[[ ... ]]`
// ===========================================================================

fn eval_cond(state: &mut ShellState, expr: &CondExpr, _script: &Script) -> Result<i32, ShellError> {
    match expr {
        CondExpr::Word(w) => {
            let v = expand::expand_single(state, w)?;
            Ok(if v.is_empty() { 1 } else { 0 })
        }
        CondExpr::Not(inner) => {
            let s = eval_cond(state, inner, _script)?;
            Ok(match s {
                0 => 1,
                1 => 0,
                other => other,
            })
        }
        CondExpr::And(l, r) => {
            let ls = eval_cond(state, l, _script)?;
            if ls != 0 {
                return Ok(ls);
            }
            eval_cond(state, r, _script)
        }
        CondExpr::Or(l, r) => {
            let ls = eval_cond(state, l, _script)?;
            if ls == 0 || ls == 2 {
                return Ok(ls);
            }
            eval_cond(state, r, _script)
        }
        CondExpr::Unary { op, operand } => {
            let arg = expand::expand_single(state, operand)?;
            cond_unary(state, op, &arg)
        }
        CondExpr::Binary { left, op, right } => {
            let lval = expand::expand_single(state, left)?;
            match op.as_str() {
                "==" | "=" | "!=" => {
                    let pat = expand::expand_pattern_word(state, right)?;
                    let m = fnmatch(&pat, &lval, state.shopt_enabled("nocasematch"));
                    let res = if op == "!=" { !m } else { m };
                    Ok(if res { 0 } else { 1 })
                }
                "=~" => {
                    let pat = expand::expand_single(state, right)?;
                    let case_insensitive = state.shopt_enabled("nocasematch");
                    let re = match regex::RegexBuilder::new(&pat).case_insensitive(case_insensitive).build() {
                        Ok(r) => r,
                        Err(e) => {
                            state.error(&format!("[[[: invalid regular expression: {}", e));
                            return Ok(2);
                        }
                    };
                    if let Some(caps) = re.captures(&lval) {
                        // Populate BASH_REMATCH.
                        for i in 0..=caps.len().saturating_sub(1) {
                            let text = caps.get(i).map(|m| m.as_str().to_string()).unwrap_or_default();
                            let _ = state.set_indexed("BASH_REMATCH", i as i64, &text, false);
                        }
                        Ok(0)
                    } else {
                        Ok(1)
                    }
                }
                "<" => Ok(if lval < expand::expand_single(state, right)? { 0 } else { 1 }),
                ">" => Ok(if lval > expand::expand_single(state, right)? { 0 } else { 1 }),
                "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
                    let rval = expand::expand_single(state, right)?;
                    let lnum = match expand::eval_arith(state, lval.trim()) {
                        Ok(v) => v,
                        Err(e) => {
                            state.error(&format!("[[[: {}: {}", lval, e.message));
                            return Ok(2);
                        }
                    };
                    let rnum = match expand::eval_arith(state, rval.trim()) {
                        Ok(v) => v,
                        Err(e) => {
                            state.error(&format!("[[[: {}: {}", rval, e.message));
                            return Ok(2);
                        }
                    };
                    let r = match op.as_str() {
                        "-eq" => lnum == rnum,
                        "-ne" => lnum != rnum,
                        "-lt" => lnum < rnum,
                        "-le" => lnum <= rnum,
                        "-gt" => lnum > rnum,
                        "-ge" => lnum >= rnum,
                        _ => false,
                    };
                    Ok(if r { 0 } else { 1 })
                }
                "-nt" | "-ot" | "-ef" => {
                    let rval = expand::expand_single(state, right)?;
                    let lp = resolve_shell_path(state, &lval);
                    let rp = resolve_shell_path(state, &rval);
                    let lm = std::fs::metadata(&lp);
                    let rm = std::fs::metadata(&rp);
                    let res = match op.as_str() {
                        "-nt" => match (lm.as_ref().ok().and_then(|m| m.modified().ok()), rm.as_ref().ok().and_then(|m| m.modified().ok())) {
                            (Some(a), Some(b)) => a > b,
                            (Some(_), None) => true,
                            _ => false,
                        },
                        "-ot" => match (lm.as_ref().ok().and_then(|m| m.modified().ok()), rm.as_ref().ok().and_then(|m| m.modified().ok())) {
                            (Some(a), Some(b)) => a < b,
                            (None, Some(_)) => true,
                            _ => false,
                        },
                        "-ef" => match (lm, rm) {
                            (Ok(a), Ok(b)) => same_file(&a, &b),
                            _ => false,
                        },
                        _ => false,
                    };
                    Ok(if res { 0 } else { 1 })
                }
                other => {
                    state.error(&format!("[[[: unknown binary operator `{}`", other));
                    Ok(2)
                }
            }
        }
    }
}

fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

fn resolve_shell_path(state: &ShellState, p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        state.cwd.join(path)
    }
}

fn cond_unary(state: &mut ShellState, op: &str, arg: &str) -> Result<i32, ShellError> {
    if arg.is_empty() && matches!(op, "-e" | "-f" | "-d" | "-r" | "-w" | "-x" | "-s" | "-L" | "-h" | "-b" | "-c" | "-p" | "-S") {
        return Ok(1);
    }
    let path = resolve_shell_path(state, arg);
    let result = match op {
        "-z" => arg.is_empty(),
        "-n" => !arg.is_empty(),
        "-v" => {
            if let Some(open) = arg.find('[') {
                if arg.ends_with(']') && arg[open + 1..arg.len() - 1] == *"@" {
                    !state.array_keys(&arg[..open]).is_empty()
                } else {
                    state.vars.contains_key(&arg[..open]) || state.var_exists(arg)
                }
            } else {
                state.var_exists(arg) || state.vars.contains_key(arg)
            }
        }
        "-o" => state.options.get_named(arg).unwrap_or(false),
        "-e" | "-a" => std::fs::metadata(&path).is_ok(),
        "-f" => std::fs::metadata(&path).map(|m| m.is_file()).unwrap_or(false),
        "-d" => std::fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false),
        "-L" | "-h" => std::fs::symlink_metadata(&path).map(|m| m.file_type().is_symlink()).unwrap_or(false),
        "-s" => std::fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false),
        "-r" => access_file(&path, 4),
        "-w" => access_file(&path, 2),
        "-x" => access_file(&path, 1),
        "-t" => {
            let fd: i32 = arg.trim().parse().unwrap_or(-1);
            #[cfg(unix)]
            {
                fd >= 0 && unsafe { libc::isatty(fd) } == 1
            }
            #[cfg(not(unix))]
            {
                let _ = fd;
                false
            }
        }
        "-b" | "-c" | "-p" | "-S" => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                std::fs::symlink_metadata(&path)
                    .map(|m| {
                        let ft = m.file_type();
                        match op {
                            "-b" => ft.is_block_device(),
                            "-c" => ft.is_char_device(),
                            "-p" => ft.is_fifo(),
                            "-S" => ft.is_socket(),
                            _ => false,
                        }
                    })
                    .unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                let _ = &path;
                false
            }
        }
        "-g" | "-u" | "-k" | "-O" | "-G" | "-N" => {
            let md = std::fs::metadata(&path);
            match md {
                Ok(m) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        use std::os::unix::fs::PermissionsExt;
                        match op {
                            "-g" => m.permissions().mode() & 0o2000 != 0,
                            "-u" => m.permissions().mode() & 0o4000 != 0,
                            "-k" => m.permissions().mode() & 0o1000 != 0,
                            "-O" => m.uid() == unsafe { libc::getuid() },
                            "-G" => m.gid() == unsafe { libc::getgid() },
                            "-N" => m.modified().ok() > m.accessed().ok(),
                            _ => false,
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = &m;
                        false
                    }
                }
                Err(_) => false,
            }
        }
        _ => {
            state.error(&format!("[[[: unknown unary operator `{}`", op));
            return Ok(2);
        }
    };
    Ok(if result { 0 } else { 1 })
}

fn access_file(path: &Path, mode: i32) -> bool {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if let Ok(c) = CString::new(path.as_os_str().as_bytes()) {
            return unsafe { libc::access(c.as_ptr(), mode) } == 0;
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        std::fs::metadata(path).is_ok()
    }
}

// ===========================================================================
// Simple commands
// ===========================================================================

struct ExpandedAssign {
    name: String,
    index: Option<String>,
    append: bool,
    value: AssignValue,
}

enum AssignValue {
    Scalar(String),
    Array(Vec<String>),
}

fn exec_simple(state: &mut ShellState, cmd: &SimpleCommand, conditional: bool, script: &Script) -> ExecResult {
    // Alias expansion of the first word.
    if !cmd.words.is_empty()
        && cmd.assignments.is_empty()
        && state.shopt_enabled("expand_aliases")
        && state.aliases.contains_key(&cmd.words[0].raw)
    {
        let source = build_alias_source(state, cmd);
        state.current_line = cmd.span.line;
        let flow = exec_source_flow(state, &source, "<alias>")?;
        return Ok(flow);
    }

    // 1. Expand assignments.
    let mut assigns = Vec::with_capacity(cmd.assignments.len());
    let mut last_sub_status: Option<i32> = None;
    for a in &cmd.assignments {
        let value = match &a.value {
            AssignmentValue::Scalar(w) => {
                let s = expand::expand_assignment(state, w)?;
                AssignValue::Scalar(s)
            }
            AssignmentValue::Array(words) => AssignValue::Array(expand::expand_array_words(state, words)?),
        };
        if let Some(st) = state.last_cmdsub_status.take() {
            last_sub_status = Some(st);
        }
        assigns.push(ExpandedAssign {
            name: a.name.clone(),
            index: a.index.clone(),
            append: a.append,
            value,
        });
    }

    // 2. Expand command words.
    let args = expand::expand_words(state, &cmd.words)?;
    if let Some(st) = state.last_cmdsub_status.take() {
        last_sub_status = Some(st);
    }

    // 3. No command word: apply assignments and redirections, done.
    if args.is_empty() {
        // Redirections are still performed.
        let saved_io = state.io.clone();
        let mut io = state.io.clone();
        if let Err((msg, code)) = apply_redirects(state, &mut io, &cmd.redirects, script) {
            state.error(&msg);
            return Ok(Flow::Normal(code));
        }
        state.io = io;
        let mut err = false;
        for a in &assigns {
            if let Err(e) = apply_assignment(state, a, true) {
                state.error(&e);
                err = true;
                break;
            }
        }
        // Restore IO (redirections on assignment-only commands only exist
        // for their side effects, e.g. creating files).
        let _ = io;
        state.io = saved_io;
        if err {
            return Ok(Flow::Normal(1));
        }
        let status = if err { 1 } else { last_sub_status.unwrap_or(0) };
        state.last_status = status;
        return Ok(Flow::Normal(status));
    }

    let name = args[0].value.clone();
    let rest = &args[1..];

    // `exec` without a command applies redirections permanently.
    if name == "exec" && rest.is_empty() {
        let mut io = state.io.clone();
        if let Err((msg, code)) = apply_redirects(state, &mut io, &cmd.redirects, script) {
            state.error(&msg);
            return Ok(Flow::Normal(if state.options.interactive { code } else { code }));
        }
        state.io = io;
        // Apply (persistent) assignments if any.
        for a in &assigns {
            if let Err(e) = apply_assignment(state, a, true) {
                state.error(&e);
                return Ok(Flow::Normal(1));
            }
        }
        return Ok(Flow::Normal(0));
    }

    // 4. Apply redirections into a temporary IO set.
    let saved_io = state.io.clone();
    let mut io = state.io.clone();
    if let Err((msg, code)) = apply_redirects(state, &mut io, &cmd.redirects, script) {
        state.error(&msg);
        return Ok(Flow::Normal(code));
    }
    state.io = io;

    // 5. xtrace.
    if state.options.xtrace {
        let mut line = String::from("+ ");
        line.push_str(&name);
        for a in rest {
            line.push(' ');
            line.push_str(&a.value);
        }
        line.push('\n');
        state.write_stderr_str(&line);
    }

    // 6. Decide how prefix assignments apply.
    let is_special = builtins::is_special_builtin(&name);
    let is_function = state.functions.contains_key(&name);
    let is_builtin = builtins::is_builtin(&name);
    let dispatch_mode = DispatchMode::Normal;

    let mut saved_vars: Vec<(String, Option<Var>)> = Vec::new();
    let mut extra_env: Vec<(String, String)> = Vec::new();
    let mut persist_assignments = false;

    if !assigns.is_empty() {
        if is_special && !is_function {
            persist_assignments = true;
            for a in &assigns {
                if let Err(e) = apply_assignment(state, a, true) {
                    state.io = saved_io;
                    state.error(&e);
                    return Ok(Flow::Normal(1));
                }
                if let AssignValue::Scalar(v) = &a.value {
                    extra_env.push((a.name.clone(), v.clone()));
                }
            }
        } else if is_function || is_builtin {
            for a in &assigns {
                let prev = state.vars.get(&a.name).cloned();
                saved_vars.push((a.name.clone(), prev));
                if let Err(e) = apply_assignment(state, a, true) {
                    restore_vars(state, saved_vars);
                    state.io = saved_io;
                    state.error(&e);
                    return Ok(Flow::Normal(1));
                }
                if let AssignValue::Scalar(v) = &a.value {
                    extra_env.push((a.name.clone(), v.clone()));
                }
            }
        } else {
            for a in &assigns {
                if let AssignValue::Scalar(v) = &a.value {
                    extra_env.push((a.name.clone(), v.clone()));
                }
            }
        }
    }
    let _ = persist_assignments;

    // DEBUG trap before simple commands (avoid recursion in traps).
    if !state.trap_running && state.traps.contains_key("DEBUG") {
        state.trap_running = true;
        if let Some(t) = state.traps.get("DEBUG").cloned() {
            let _ = exec_source_flow(state, &t, "<trap>");
        }
        state.trap_running = false;
    }

    let result = dispatch_command(state, &name, rest, &extra_env, dispatch_mode, script, conditional);

    // Restore temporary assignments and IO.
    restore_vars(state, saved_vars);
    state.io = saved_io;

    match result {
        Ok(Flow::Normal(status)) => {
            state.last_status = status;
            if status != 0 && !conditional && state.options.errexit && !state.in_exit_trap {
                // errexit is enforced at the pipeline level; the simple
                // command path is always reached through exec_pipeline.
            }
            Ok(Flow::Normal(status))
        }
        other => other,
    }
}

fn restore_vars(state: &mut ShellState, saved: Vec<(String, Option<Var>)>) {
    for (name, prev) in saved.into_iter().rev() {
        match prev {
            Some(v) => {
                state.vars.insert(name, v);
            }
            None => {
                state.vars.remove(&name);
            }
        }
    }
}

fn apply_assignment(state: &mut ShellState, a: &ExpandedAssign, export_if_allexport: bool) -> Result<(), String> {
    let _ = export_if_allexport;
    match &a.value {
        AssignValue::Scalar(v) => {
            if let Some(idx_raw) = &a.index {
                if state.var_is_assoc(&a.name) {
                    let key = expand::expand_text(state, idx_raw, 0, 0).map_err(|e| e.message)?;
                    return state.set_assoc(&a.name, &key, v, a.append);
                }
                let expanded = expand::expand_text(state, idx_raw, 0, 0).map_err(|e| e.message)?;
                let idx = expand::eval_arith(state, &expanded).map_err(|e| e.message)?;
                state.set_indexed(&a.name, idx, v, a.append)
            } else if a.append {
                // Appending to an array variable appends element 0? Bash
                // `arr+=x` appends to element 0; `arr+=(...)` appends items.
                state.append_var(&a.name, v)
            } else {
                state.set_var(&a.name, v.clone())
            }
        }
        AssignValue::Array(items) => {
            if a.index.is_some() {
                return Err(format!("{}: cannot assign list to array member", a.name));
            }
            if !a.append {
                // Reset to a fresh array.
                state.vars.remove(&a.name);
            }
            if state.var_is_assoc(&a.name) {
                for item in items {
                    // key=value elements for associative arrays
                    if let Some((k, v)) = item.split_once('=') {
                        state.set_assoc(&a.name, k, v, false)?;
                    }
                }
                Ok(())
            } else {
                let mut start = if a.append {
                    let existing = state.vars.get(&a.name);
                    match existing.map(|v| &v.value) {
                        Some(crate::state::VarValue::Array(map)) => map.keys().next_back().map(|k| k + 1).unwrap_or(0),
                        _ => 0,
                    }
                } else {
                    0
                };
                // On append, if the existing array is sparse start after max.
                let _ = &mut start;
                for item in items {
                    state.set_indexed(&a.name, start, item, false)?;
                    start += 1;
                }
                Ok(())
            }
        }
    }
}

fn build_alias_source(state: &ShellState, cmd: &SimpleCommand) -> String {
    let mut text = String::new();
    let words = &cmd.words;
    let mut idx = 0;
    let mut guard = 0;
    let mut expand_next = true;
    while idx < words.len() && guard < 32 {
        guard += 1;
        let raw = &words[idx].raw;
        if expand_next {
            if let Some(val) = state.aliases.get(raw) {
                text.push_str(val);
                idx += 1;
                expand_next = val.ends_with(' ') || val.ends_with('\t');
                if expand_next {
                    text.push(' ');
                }
                if idx >= words.len() {
                    break;
                }
                if !expand_next {
                    text.push(' ');
                    break;
                }
                continue;
            }
        }
        text.push_str(raw);
        idx += 1;
        text.push(' ');
        break;
    }
    while idx < words.len() {
        text.push_str(&words[idx].raw);
        text.push(' ');
        idx += 1;
    }
    for r in &cmd.redirects {
        if let Some(fd) = r.fd {
            text.push_str(&fd.to_string());
        }
        text.push_str(match r.op {
            RedirOp::Less => "<",
            RedirOp::Great => ">",
            RedirOp::DGreat => ">>",
            RedirOp::LessGreat => "<>",
            RedirOp::Clobber => ">|",
            RedirOp::GreatAnd => ">&",
            RedirOp::LessAnd => "<&",
            RedirOp::AndGreat => "&>",
            RedirOp::AndDGreat => "&>>",
            RedirOp::HereDoc | RedirOp::HereDocStrip | RedirOp::HereString => continue,
        });
        text.push_str(&r.target.raw);
        text.push(' ');
    }
    text
}

/// Dispatch an expanded command (after alias expansion and word expansion)
/// to a function, builtin or external process.
pub fn dispatch_command(
    state: &mut ShellState,
    name: &str,
    args: &[ExpandedArg],
    extra_env: &[(String, String)],
    mode: DispatchMode,
    script: &Script,
    conditional: bool,
) -> ExecResult {
    // Shell functions (bypassed by `command` and `builtin`).
    if mode == DispatchMode::Normal {
        if let Some(func) = state.functions.get(name).cloned() {
            return call_function(state, name, &func, args, script, conditional);
        }
    }
    // Builtins.
    if builtins::is_builtin(name) {
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push(name.to_string());
        for a in args {
            argv.push(a.value.clone());
        }
        let name_static = builtins::canonical_builtin_name(name);
        let _ = extra_env;
        return builtins::run_builtin(state, name_static, &argv);
    }
    if mode == DispatchMode::BuiltinOnly {
        state.error(&format!("{}: not a shell builtin", name));
        return Ok(Flow::Normal(1));
    }
    // Bundled wash tools are also shell builtins when the `inprocess-tools`
    // feature is enabled. Explicit paths (containing a separator) always run
    // the external binary, so both implementations remain reachable.
    #[cfg(feature = "inprocess-tools")]
    if !name.contains('/') && !name.contains('\\') {
        if let Some(result) = crate::bridge::run_inprocess_tool(state, name, args, extra_env) {
            return result;
        }
    }
    // External command.
    match spawn_external(state, name, args, extra_env, false)? {
        SpawnOutcome::Foreground(status) => Ok(Flow::Normal(status)),
        SpawnOutcome::Background(_) => Ok(Flow::Normal(0)),
    }
}

fn call_function(
    state: &mut ShellState,
    name: &str,
    func: &FunctionDef,
    args: &[ExpandedArg],
    script: &Script,
    conditional: bool,
) -> ExecResult {
    if state.func_depth >= 64 {
        state.error(&format!("{}: maximum function nesting level exceeded", name));
        return Ok(Flow::Normal(1));
    }
    let saved_positional = std::mem::replace(
        &mut state.positional,
        args.iter().map(|a| a.value.clone()).collect(),
    );
    state.push_scope();
    state.func_depth += 1;
    state.call_stack.push(name.to_string());
    let _ = state.declare_local("FUNCNAME");
    let _ = state.set_var("FUNCNAME", name.to_string());

    // Function-level redirects.
    let saved_io = state.io.clone();
    let mut redirect_failed = None;
    if !func.redirects.is_empty() {
        let mut io = state.io.clone();
        if let Err((msg, code)) = apply_redirects(state, &mut io, &func.redirects, script) {
            redirect_failed = Some((msg, code));
        } else {
            state.io = io;
        }
    }
    let result = if let Some((msg, _code)) = redirect_failed {
        state.error(&msg);
        Ok(Flow::Normal(1))
    } else {
        exec_command(state, &func.body, conditional, script)
    };
    state.io = saved_io;

    let mut flow = match result {
        Ok(Flow::Return(code)) => Flow::Normal(code),
        Ok(Flow::Break(_)) | Ok(Flow::Continue(_)) => Flow::Normal(0),
        other => other?,
    };

    // RETURN trap.
    if let Some(trap) = state.traps.get("RETURN").cloned() {
        state.last_status = flow.status();
        let tf = exec_source_flow(state, &trap, "<trap>");
        if let Ok(Flow::Return(c)) = tf {
            flow = Flow::Normal(c);
        }
    }

    state.func_depth -= 1;
    state.call_stack.pop();
    state.pop_scope();
    state.positional = saved_positional;
    Ok(flow)
}

// ===========================================================================
// External processes
// ===========================================================================

pub enum SpawnOutcome {
    Foreground(i32),
    Background(u32),
}

fn resolve_program(state: &ShellState, name: &str) -> Option<PathBuf> {
    let path_var = state
        .env_value("PATH")
        .or_else(|| state.get_var("PATH"))
        .map(std::ffi::OsString::from);
    let pathext = state.env_value("PATHEXT").map(std::ffi::OsString::from);
    let fs = RealFs::new();
    find_in_path(
        std::ffi::OsStr::new(name),
        path_var.as_deref(),
        pathext.as_deref(),
        &state.cwd,
        &fs as &dyn FileSystem,
    )
}

fn spawn_external(
    state: &mut ShellState,
    name: &str,
    args: &[ExpandedArg],
    extra_env: &[(String, String)],
    background: bool,
) -> Result<SpawnOutcome, ShellError> {
    let resolved = match resolve_program(state, name) {
        Some(p) => p,
        None => {
            // Distinguish "exists but not executable" from "not found".
            if name.contains('/') || name.contains('\\') {
                let p = resolve_shell_path(state, name);
                if let Ok(md) = std::fs::metadata(&p) {
                    if md.is_file() {
                        state.error(&format!("{}: Permission denied", name));
                        return Ok(SpawnOutcome::Foreground(126));
                    }
                }
            }
            state.error(&format!("{}: command not found", name));
            return Ok(SpawnOutcome::Foreground(127));
        }
    };

    let mut cmd = ProcessCommand::new(&resolved);
    #[cfg(windows)]
    {
        // Path dialect contract: translate unquoted POSIX path arguments for
        // native Win32 children; POSIX-layer children receive them verbatim.
        let dialect = wash_uucore::dialect_for_program(resolved.as_os_str());
        let pairs: Vec<(std::ffi::OsString, bool)> = args
            .iter()
            .map(|a| (std::ffi::OsString::from(&a.value), a.quoted))
            .collect();
        let translated = wash_uucore::translate_args(&pairs, dialect);
        for a in translated {
            cmd.arg(a);
        }
    }
    #[cfg(not(windows))]
    {
        for a in args {
            cmd.arg(&a.value);
        }
    }
    cmd.current_dir(&state.cwd);
    // Environment: exported shell variables plus temporary assignments.
    cmd.env_clear();
    for (k, v) in state.export_env() {
        cmd.env(k, v);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    // Convert IO targets into Stdio, spawning pump threads where necessary.
    let io = state.io.clone();
    let mut pump_handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let stdin = convert_stdin(io.stdin, &mut pump_handles)?;
    let stdout = convert_stdout(io.stdout, &mut pump_handles)?;
    let stderr = convert_stderr(io.stderr, &mut pump_handles)?;
    cmd.stdin(stdin);
    cmd.stdout(stdout);
    cmd.stderr(stderr);

    if background {
        let spawn_result = cmd.spawn();
        // Drop the Command so any parent copies of pipe ends configured as
        // Stdio are closed immediately (otherwise readers never see EOF).
        drop(cmd);
        match spawn_result {
            Ok(child) => {
                let pid = child.id();
                let job = Job {
                    id: state.alloc_job_id(),
                    pid,
                    command: std::iter::once(name.to_string())
                        .chain(args.iter().map(|a| a.value.clone()))
                        .collect::<Vec<_>>()
                        .join(" "),
                    proc: JobProc::Child(child),
                    status: None,
                    done: false,
                };
                if let Ok(mut jobs) = state.jobs.lock() {
                    jobs.push(job);
                }
                state.last_bg_pid = Some(pid);
                Ok(SpawnOutcome::Background(pid))
            }
            Err(e) => {
                state.error(&format!("{}: {}", name, e));
                let code = if e.kind() == std::io::ErrorKind::PermissionDenied { 126 } else { 127 };
                Ok(SpawnOutcome::Foreground(code))
            }
        }
    } else {
        let spawn_result = cmd.spawn();
        drop(cmd);
        let mut child = match spawn_result {
            Ok(c) => c,
            Err(e) => {
                for h in pump_handles {
                    let _ = h.join();
                }
                state.error(&format!("{}: {}", name, e));
                let code = if e.kind() == std::io::ErrorKind::PermissionDenied { 126 } else { 127 };
                return Ok(SpawnOutcome::Foreground(code));
            }
        };
        let status = match child.wait() {
            Ok(st) => exit_status_code(&st),
            Err(e) => {
                state.error(&format!("{}: {}", name, e));
                1
            }
        };
        for h in pump_handles {
            let _ = h.join();
        }
        Ok(SpawnOutcome::Foreground(status))
    }
}

fn exit_status_code(st: &std::process::ExitStatus) -> i32 {
    if let Some(code) = st.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = st.signal() {
            return 128 + sig;
        }
    }
    1
}

fn convert_stdin(target: InTarget, pumps: &mut Vec<std::thread::JoinHandle<()>>) -> Result<Stdio, ShellError> {
    Ok(match target {
        InTarget::Inherit => Stdio::inherit(),
        InTarget::Null => Stdio::null(),
        InTarget::File(f) => Stdio::from(f),
        InTarget::Pipe(r) => Stdio::from(r),
        InTarget::Data(shared) => {
            let remaining = {
                let d = shared.lock().unwrap();
                d.data[d.pos..].to_vec()
            };
            {
                let mut d = shared.lock().unwrap();
                d.pos = d.data.len();
            }
            let (reader, mut writer) = std::io::pipe().map_err(|e| ShellError::simple(format!("pipe: {}", e)))?;
            pumps.push(std::thread::spawn(move || {
                let _ = writer.write_all(&remaining);
                // writer dropped here, closing the pipe
            }));
            Stdio::from(reader)
        }
    })
}

fn convert_stdout(target: OutTarget, pumps: &mut Vec<std::thread::JoinHandle<()>>) -> Result<Stdio, ShellError> {
    Ok(match target {
        OutTarget::Stdout | OutTarget::Stderr => Stdio::inherit(),
        OutTarget::Null => Stdio::null(),
        OutTarget::File(f) => Stdio::from(f),
        OutTarget::Pipe(w) => Stdio::from(w),
        OutTarget::Capture(buf) => {
            let (reader, writer) = std::io::pipe().map_err(|e| ShellError::simple(format!("pipe: {}", e)))?;
            pumps.push(std::thread::spawn(move || {
                let mut reader = reader;
                let mut chunk = [0u8; 8192];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.lock().unwrap().extend_from_slice(&chunk[..n]);
                        }
                    }
                }
            }));
            Stdio::from(writer)
        }
    })
}

fn convert_stderr(target: OutTarget, pumps: &mut Vec<std::thread::JoinHandle<()>>) -> Result<Stdio, ShellError> {
    match target {
        OutTarget::Stderr | OutTarget::Stdout => Ok(Stdio::inherit()),
        other => convert_stdout(other, pumps),
    }
}

// ===========================================================================
// Redirections
// ===========================================================================

fn redirect_target_word(state: &mut ShellState, target: &Word) -> Result<String, String> {
    expand::expand_single(state, target).map_err(|e| e.message)
}

/// Apply `redirects` to `io` in order. On failure returns a diagnostic
/// message and an exit code.
pub fn apply_redirects(
    state: &mut ShellState,
    io: &mut IoSet,
    redirects: &[Redirect],
    script: &Script,
) -> Result<(), (String, i32)> {
    for r in redirects {
        apply_one_redirect(state, io, r, script).map_err(|msg| (msg, 1))?;
    }
    Ok(())
}

fn open_out_path(path: &Path, append: bool, noclobber: bool) -> Result<File, std::io::Error> {
    if append {
        return OpenOptions::new().create(true).append(true).open(path);
    }
    if noclobber {
        // Refuse to clobber existing regular files; use create_new for
        // regular files, fall back to truncate if create_new fails due to
        // existence and the path is not a regular file (e.g. /dev/null).
        match OpenOptions::new().write(true).create_new(true).open(path) {
            Ok(f) => return Ok(f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Ok(md) = std::fs::metadata(path) {
                    if md.is_file() {
                        return Err(e);
                    }
                }
                return OpenOptions::new().write(true).truncate(true).open(path);
            }
            Err(e) => return Err(e),
        }
    }
    OpenOptions::new().create(true).write(true).truncate(true).open(path)
}

fn apply_one_redirect(
    state: &mut ShellState,
    io: &mut IoSet,
    r: &Redirect,
    script: &Script,
) -> Result<(), String> {
    let target_str = |state: &mut ShellState| redirect_target_word(state, &r.target);
    match r.op {
        RedirOp::HereDoc | RedirOp::HereDocStrip => {
            let id = r.heredoc.ok_or_else(|| "internal error: heredoc id missing".to_string())?;
            let heredoc = script.heredocs.get(id).cloned().unwrap_or(Heredoc {
                body: String::new(),
                quoted: false,
                strip_tabs: false,
            });
            let body = if heredoc.quoted {
                heredoc.body
            } else {
                expand::expand_heredoc(state, &heredoc.body, r.span.line, r.span.column).map_err(|e| e.message)?
            };
            let fd = r.fd.unwrap_or(0);
            if fd != 0 {
                return Err(format!("{}: bad file descriptor", fd));
            }
            io.stdin = InTarget::data(body.into_bytes());
            Ok(())
        }
        RedirOp::HereString => {
            let text = target_str(state)?;
            let mut data = text.into_bytes();
            data.push(b'\n');
            let fd = r.fd.unwrap_or(0);
            if fd != 0 {
                return Err(format!("{}: bad file descriptor", fd));
            }
            io.stdin = InTarget::data(data);
            Ok(())
        }
        RedirOp::Less => {
            let t = target_str(state)?;
            let path = resolve_shell_path(state, &t);
            let fd = r.fd.unwrap_or(0);
            if fd != 0 {
                return Err(format!("{}: bad file descriptor", fd));
            }
            let file = File::open(&path).map_err(|e| format!("{}: {}", t, e))?;
            io.stdin = InTarget::File(file);
            Ok(())
        }
        RedirOp::Great | RedirOp::DGreat | RedirOp::Clobber => {
            let t = target_str(state)?;
            let path = resolve_shell_path(state, &t);
            let append = r.op == RedirOp::DGreat;
            let noclobber = r.op == RedirOp::Great && state.options.noclobber;
            let file = open_out_path(&path, append, noclobber).map_err(|e| {
                if noclobber && e.kind() == std::io::ErrorKind::AlreadyExists {
                    format!("{}: cannot overwrite existing file", t)
                } else {
                    format!("{}: {}", t, e)
                }
            })?;
            let fd = r.fd.unwrap_or(1);
            match fd {
                1 => io.stdout = OutTarget::File(file),
                2 => io.stderr = OutTarget::File(file),
                other => return Err(format!("{}: bad file descriptor", other)),
            }
            Ok(())
        }
        RedirOp::LessGreat => {
            let t = target_str(state)?;
            let path = resolve_shell_path(state, &t);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .map_err(|e| format!("{}: {}", t, e))?;
            let fd = r.fd.unwrap_or(0);
            match fd {
                0 => io.stdin = InTarget::File(file),
                1 => io.stdout = OutTarget::File(file),
                2 => io.stderr = OutTarget::File(file),
                other => return Err(format!("{}: bad file descriptor", other)),
            }
            Ok(())
        }
        RedirOp::AndGreat | RedirOp::AndDGreat => {
            let t = target_str(state)?;
            let path = resolve_shell_path(state, &t);
            let file = open_out_path(&path, r.op == RedirOp::AndDGreat, false).map_err(|e| format!("{}: {}", t, e))?;
            let clone = file.try_clone().map_err(|e| format!("{}: {}", t, e))?;
            io.stdout = OutTarget::File(file);
            io.stderr = OutTarget::File(clone);
            Ok(())
        }
        RedirOp::GreatAnd => {
            let t = target_str(state)?;
            let fd = r.fd.unwrap_or(1);
            if t == "-" {
                match fd {
                    1 => io.stdout = OutTarget::Null,
                    2 => io.stderr = OutTarget::Null,
                    0 => io.stdin = InTarget::Null,
                    other => return Err(format!("{}: bad file descriptor", other)),
                }
                return Ok(());
            }
            if let Ok(target_fd) = t.trim().parse::<i32>() {
                match fd {
                    1 => match target_fd {
                        1 => {}
                        2 => io.stdout = io.stderr.clone(),
                        _ => return Err(format!("{}: bad file descriptor", target_fd)),
                    },
                    2 => match target_fd {
                        2 => {}
                        1 => io.stderr = io.stdout.clone(),
                        _ => return Err(format!("{}: bad file descriptor", target_fd)),
                    },
                    other => return Err(format!("{}: bad file descriptor", other)),
                }
                return Ok(());
            }
            // `>&file` redirects stdout and stderr to file.
            let path = resolve_shell_path(state, &t);
            let file = open_out_path(&path, false, false).map_err(|e| format!("{}: {}", t, e))?;
            let clone = file.try_clone().map_err(|e| format!("{}: {}", t, e))?;
            match fd {
                1 => {
                    io.stdout = OutTarget::File(file);
                    io.stderr = OutTarget::File(clone);
                }
                2 => io.stderr = OutTarget::File(file),
                other => return Err(format!("{}: bad file descriptor", other)),
            }
            Ok(())
        }
        RedirOp::LessAnd => {
            let t = target_str(state)?;
            let fd = r.fd.unwrap_or(0);
            if fd != 0 {
                return Err(format!("{}: bad file descriptor", fd));
            }
            if t == "-" {
                io.stdin = InTarget::Null;
                return Ok(());
            }
            if let Ok(target_fd) = t.trim().parse::<i32>() {
                if target_fd == 0 {
                    return Ok(());
                }
                return Err(format!("{}: bad file descriptor", target_fd));
            }
            Err(format!("{}: ambiguous redirect", t))
        }
    }
}

// Used by `wait`/`jobs` builtins for synthetic command descriptions.
pub fn describe_job_command(cmd: &Command) -> String {
    describe_command(cmd)
}
