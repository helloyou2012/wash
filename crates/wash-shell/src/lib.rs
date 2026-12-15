//! `wash-shell` — a Bash-compatible shell language engine.
//!
//! Layers, bottom-up:
//!
//! * [`lexer`] — hand-written state machine producing tokens and verbatim
//!   words (quotes, expansions and here-documents preserved);
//! * [`ast`] / [`parser`] — recursive-descent parser with source spans;
//! * [`expand`] / [`arith`] / [`pattern`] / [`glob`] — expansion pipeline in
//!   bash order (brace, tilde, parameter/command/arithmetic, field splitting,
//!   pathname expansion, quote removal);
//! * [`executor`] — AST execution with in-process subshells (state cloning,
//!   no `fork`), real OS pipes for pipelines, redirections and traps;
//! * [`builtins`] — shell builtins;
//! * [`state`] — variables, arrays, options, functions, aliases, traps, jobs.
//!
//! The public entry point is [`Shell`]; [`run_cli`] implements a
//! bash-compatible command line driver.

pub mod arith;
pub mod ast;
#[cfg(feature = "inprocess-tools")]
mod bridge;
pub mod builtins;
pub mod error;
pub mod executor;
pub mod expand;
pub mod glob;
pub mod io;
pub mod lexer;
pub mod parser;
pub mod pattern;
pub mod state;
pub mod unparse;

pub use error::{ParseError, ShellError};

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use io::{InTarget, OutTarget};
use state::ShellState;

/// Version string reported by `--version` and `help`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A shell instance: parser + expansion + execution state.
pub struct Shell {
    state: ShellState,
}

impl Default for Shell {
    fn default() -> Self {
        Self::new()
    }
}

impl Shell {
    /// Create a shell named `wash` that inherits the process environment,
    /// working directory and starts with `$0 = wash`.
    pub fn new() -> Self {
        Self::with_program_name("wash")
    }

    /// Create a shell with a custom `$0` / shell name.
    pub fn with_program_name(name: &str) -> Self {
        let state = ShellState::new(name, name);
        Self { state }
    }

    /// Evaluate `source` as a script. Syntax and fatal expansion errors are
    /// returned as [`ShellError`]. Returns the script's exit status.
    pub fn eval(&mut self, source: &str) -> Result<i32, ShellError> {
        let name = self.state.shell_name.clone();
        self.eval_named(source, &name)
    }

    /// Like [`Shell::eval`], using `name` in diagnostics.
    pub fn eval_named(&mut self, source: &str, name: &str) -> Result<i32, ShellError> {
        self.state.exit_requested = None;
        executor::eval_source(&mut self.state, source, name, true)
    }

    /// Run a complete top-level script without running the EXIT trap (used
    /// by the interactive REPL, which runs the trap once when it exits).
    fn eval_repl(&mut self, source: &str, name: &str) -> Result<i32, ShellError> {
        executor::eval_source(&mut self.state, source, name, false)
    }

    /// Run an interactive read-eval-print loop on the shell's stdin. Returns
    /// the shell's exit status.
    pub fn run_interactive(&mut self) -> i32 {
        self.state.options.interactive = true;
        self.state.options.monitor = true;
        self.state.shopt.insert("expand_aliases".to_string(), true);
        let mut buffer = String::new();
        let script_name = self.state.script_name.clone();
        loop {
            let prompt_raw = if buffer.trim().is_empty() {
                self.state
                    .get_var("PS1")
                    .unwrap_or_else(|| default_ps1(&self.state.shell_name))
            } else {
                self.state.get_var("PS2").unwrap_or_else(|| "> ".to_string())
            };
            let prompt = expand_prompt(&mut self.state, &prompt_raw);
            self.state.write_stderr_str(&prompt);
            let line = match self.state.io.stdin.read_line() {
                Ok(Some(l)) => l,
                Ok(None) => break,
                Err(_) => break,
            };
            if buffer.is_empty() && line.trim().is_empty() {
                continue;
            }
            buffer.push_str(&line);
            if parser::is_incomplete(&buffer) {
                continue;
            }
            let source = std::mem::take(&mut buffer);
            if source.trim().is_empty() {
                continue;
            }
            self.state.history.push(source.trim_end_matches('\n').to_string());
            self.state.exit_requested = None;
            self.state.current_line = 0;
            match self.eval_repl(&source, &script_name) {
                Ok(status) => {
                    self.state.last_status = status;
                    if self.state.exit_requested.take().is_some() {
                        break;
                    }
                }
                Err(e) => {
                    let diag = e.diagnostic(&self.state.shell_name);
                    self.state.write_stderr_str(&format!("{}\n", diag));
                    self.state.last_status = 1;
                }
            }
        }
        let status = self.state.last_status;
        let code = match executor::run_exit_trap_now(&mut self.state, status) {
            Ok(Some(c)) => c,
            _ => status,
        };
        code & 0xff
    }

    pub fn last_status(&self) -> i32 {
        self.state.last_status
    }

    pub fn exit_code(&self) -> i32 {
        self.state.last_status & 0xff
    }

    pub fn cwd(&self) -> &Path {
        &self.state.cwd
    }

    /// Look up a shell variable (scalar or array element 0).
    pub fn get_var(&self, name: &str) -> Option<String> {
        if let Some(v) = self.state.vars.get(name) {
            return v.scalar_value().map(|s| s.to_string());
        }
        None
    }

    /// Set a shell variable.
    pub fn set_var(&mut self, name: &str, value: &str) {
        let _ = self.state.set_var(name, value.to_string());
    }

    /// Change the shell's working directory (updates PWD).
    pub fn set_cwd(&mut self, dir: impl Into<PathBuf>) {
        let dir = dir.into();
        self.state.change_dir(dir);
    }

    /// Feed data on the shell's stdin (useful for tests and embedding).
    pub fn set_stdin_data(&mut self, data: impl Into<Vec<u8>>) {
        self.state.io.stdin = InTarget::data(data);
    }

    pub fn state(&self) -> &ShellState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut ShellState {
        &mut self.state
    }

    /// Evaluate `source` with stdout and stderr captured into byte buffers.
    /// Returns `(exit_status, stdout, stderr)`.
    pub fn capture(&mut self, source: &str) -> Result<(i32, Vec<u8>, Vec<u8>), ShellError> {
        let saved_io = self.state.io.clone();
        let (out_t, out_buf) = OutTarget::capture();
        let (err_t, err_buf) = OutTarget::capture();
        self.state.io.stdout = out_t;
        self.state.io.stderr = err_t;
        let name = self.state.shell_name.clone();
        let result = self.eval_named(source, &name);
        let out = out_buf.lock().map(|b| b.clone()).unwrap_or_default();
        let err = err_buf.lock().map(|b| b.clone()).unwrap_or_default();
        self.state.io = saved_io;
        result.map(|status| (status, out, err))
    }
}

fn default_ps1(shell_name: &str) -> String {
    #[cfg(unix)]
    let root = unsafe { libc::geteuid() } == 0;
    #[cfg(not(unix))]
    let root = false;
    format!("{}{} ", shell_name, if root { '#' } else { '$' })
}

/// Expand prompt escapes (`\u \h \w \W \$ \n \t \\ \[ \]`) and basic `$?` /
/// `$VAR` / `${VAR}` references in PS1/PS2.
fn expand_prompt(state: &mut ShellState, ps: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = ps.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            let n = chars[i + 1];
            i += 2;
            match n {
                'u' => out.push_str(&state.get_var("USER").unwrap_or_else(|| "user".to_string())),
                'h' => {
                    let host = state.get_var("HOSTNAME").unwrap_or_else(|| "localhost".to_string());
                    out.push_str(host.split('.').next().unwrap_or(&host));
                }
                'H' => out.push_str(&state.get_var("HOSTNAME").unwrap_or_else(|| "localhost".to_string())),
                'w' => {
                    let home = state.get_var("HOME").unwrap_or_default();
                    let cwd = state.cwd.to_string_lossy().into_owned();
                    if !home.is_empty() && cwd == home {
                        out.push('~');
                    } else if !home.is_empty() && cwd.starts_with(&format!("{}/", home)) {
                        out.push('~');
                        out.push_str(&cwd[home.len()..]);
                    } else {
                        out.push_str(&cwd);
                    }
                }
                'W' => {
                    let cwd = state.cwd.clone();
                    if let Some(name) = cwd.file_name() {
                        out.push_str(&name.to_string_lossy());
                    } else {
                        out.push_str(&cwd.to_string_lossy());
                    }
                }
                '$' => {
                    #[cfg(unix)]
                    let root = unsafe { libc::geteuid() } == 0;
                    #[cfg(not(unix))]
                    let root = false;
                    out.push(if root { '#' } else { '$' });
                }
                'n' => out.push('\n'),
                't' => out.push_str(&current_time_hms()),
                'd' => out.push_str(&current_date()),
                '\\' => out.push('\\'),
                '[' | ']' => {}
                's' => out.push_str(&state.shell_name),
                '#' => out.push_str(&state.positional.len().to_string()),
                'j' => {
                    let n = state.jobs.lock().map(|j| j.len()).unwrap_or(0);
                    out.push_str(&n.to_string());
                }
                '0' => out.push_str(&state.shell_name),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            continue;
        }
        if c == '$' {
            // $? or $VAR or ${VAR}
            if i + 1 < chars.len() {
                let n = chars[i + 1];
                if n == '?' {
                    out.push_str(&state.last_status.to_string());
                    i += 2;
                    continue;
                }
                if n == '{' {
                    if let Some(close) = chars[i + 2..].iter().position(|&x| x == '}') {
                        let name: String = chars[i + 2..i + 2 + close].iter().collect();
                        if let Some(v) = state.resolve_scalar(&name) {
                            out.push_str(&v);
                        }
                        i = i + 2 + close + 1;
                        continue;
                    }
                } else if n.is_ascii_alphabetic() || n == '_' {
                    let mut j = i + 1;
                    let mut name = String::new();
                    while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                        name.push(chars[j]);
                        j += 1;
                    }
                    if let Some(v) = state.resolve_scalar(&name) {
                        out.push_str(&v);
                    }
                    i = j;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

#[cfg(unix)]
fn current_time_hms() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return "00:00:00".to_string();
        }
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

#[cfg(not(unix))]
fn current_time_hms() -> String {
    "00:00:00".to_string()
}

#[cfg(unix)]
fn current_date() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return String::new();
        }
        const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let wd = DAYS.get(tm.tm_wday.clamp(0, 6) as usize).copied().unwrap_or("Sun");
        let mo = MONTHS.get(tm.tm_mon.clamp(0, 11) as usize).copied().unwrap_or("Jan");
        format!("{} {} {:02} {:02}:{:02}:{:02} {}", wd, mo, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_year + 1900)
    }
}

#[cfg(not(unix))]
fn current_date() -> String {
    String::new()
}

fn print_usage() {
    println!(
        "Usage: wash [OPTION]... [SCRIPT [ARG]...]\n\
         or:  wash [OPTION]... -c COMMAND [NAME [ARG]...]\n\
Bash-compatible shell engine.\n\n\
  -c COMMAND     execute COMMAND\n\
  -i             force interactive mode\n\
  -e -u -x -f    shell options (errexit, nounset, xtrace, noglob)\n\
  -o OPTION      set a `set -o' option (e.g. -o pipefail)\n\
  -O SHOPT       enable a `shopt' option (e.g. -O globstar)\n\
  -s             read commands from standard input\n\
  --version      print version information\n\
  --help         display this help"
    );
}

/// Result of option parsing in [`run_cli`].
struct CliOptions {
    command: Option<String>,
    interactive: bool,
    read_stdin: bool,
    flags: Vec<(char, bool)>,
    set_options: Vec<(String, bool)>,
    shopt_options: Vec<(String, bool)>,
    operands: Vec<String>,
}

fn parse_cli_options(args: &[OsString]) -> Result<Option<CliOptions>, i32> {
    let mut opts = CliOptions {
        command: None,
        interactive: false,
        read_stdin: false,
        flags: Vec::new(),
        set_options: Vec::new(),
        shopt_options: Vec::new(),
        operands: Vec::new(),
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].to_string_lossy().into_owned();
        if a == "--" {
            i += 1;
            break;
        }
        if a == "--version" {
            println!("wash, version {}", VERSION);
            return Ok(None);
        }
        if a == "--help" {
            print_usage();
            return Ok(None);
        }
        if a == "--login" || a == "-l" {
            i += 1;
            continue;
        }
        if a == "--norc" || a == "--noprofile" {
            i += 1;
            continue;
        }
        if a == "--posix" {
            opts.set_options.push(("posix".to_string(), true));
            i += 1;
            continue;
        }
        if a == "-c" {
            if i + 1 >= args.len() {
                eprintln!("wash: -c: option requires an argument");
                return Err(2);
            }
            opts.command = Some(args[i + 1].to_string_lossy().into_owned());
            i += 2;
            opts.operands = args[i..].iter().map(|s| s.to_string_lossy().into_owned()).collect();
            return Ok(Some(opts));
        }
        if (a.starts_with('-') || a.starts_with('+')) && a.len() > 1 && !a.starts_with("--") {
            let on = a.starts_with('-');
            let chars: Vec<char> = a[1..].chars().collect();
            let mut j = 0;
            let mut consumed_command = false;
            while j < chars.len() {
                let c = chars[j];
                j += 1;
                match c {
                    'c' => {
                        // -c with attached command (-c'cmd') or next argument.
                        let rest: String = chars[j..].iter().collect();
                        if !rest.is_empty() {
                            opts.command = Some(rest);
                        } else if i + 1 < args.len() {
                            i += 1;
                            opts.command = Some(args[i].to_string_lossy().into_owned());
                        } else {
                            eprintln!("wash: -c: option requires an argument");
                            return Err(2);
                        }
                        consumed_command = true;
                        j = chars.len();
                    }
                    'i' => opts.interactive = on,
                    's' => {
                        opts.read_stdin = true;
                        if j < chars.len() {
                            // Remaining operands are positional parameters.
                            let rest: String = chars[j..].iter().collect();
                            opts.operands.push(rest);
                            j = chars.len();
                        }
                    }
                    'e' | 'u' | 'x' | 'f' | 'a' | 'C' | 'n' | 'v' | 'P' | 'B' | 'b' | 'h'
                    | 'H' | 'm' | 'k' | 't' | 'p' => {
                        opts.flags.push((c, on));
                    }
                    'o' | 'O' => {
                        let rest: String = chars[j..].iter().collect();
                        let name = if !rest.is_empty() {
                            j = chars.len();
                            rest
                        } else if i + 1 < args.len() {
                            i += 1;
                            args[i].to_string_lossy().into_owned()
                        } else {
                            // `set -o` with no name prints; for CLI ignore.
                            String::new()
                        };
                        if name.is_empty() {
                            continue;
                        }
                        if c == 'o' {
                            opts.set_options.push((name, on));
                        } else {
                            opts.shopt_options.push((name, on));
                        }
                    }
                    other => {
                        eprintln!("wash: -{}: invalid option", other);
                        eprintln!("Usage: wash [OPTION]... [SCRIPT [ARG]...]");
                        return Err(2);
                    }
                }
            }
            i += 1;
            if consumed_command {
                opts.operands = args[i..].iter().map(|s| s.to_string_lossy().into_owned()).collect();
                return Ok(Some(opts));
            }
            continue;
        }
        // First non-option: script (or operand for -s).
        break;
    }
    let rest: Vec<String> = args[i..].iter().map(|s| s.to_string_lossy().into_owned()).collect();
    if opts.read_stdin {
        opts.operands = rest;
    } else {
        opts.operands = rest;
    }
    Ok(Some(opts))
}

fn apply_cli_options(state: &mut ShellState, opts: &CliOptions) {
    for (c, on) in &opts.flags {
        match c {
            'e' => state.options.errexit = *on,
            'u' => state.options.nounset = *on,
            'x' => state.options.xtrace = *on,
            'f' => state.options.noglob = *on,
            'a' => state.options.allexport = *on,
            'C' => state.options.noclobber = *on,
            'n' => state.options.noexec = *on,
            'v' => state.options.verbose = *on,
            'P' => state.options.physical = *on,
            'B' => state.options.braceexpand = *on,
            'm' => state.options.monitor = *on,
            'k' => state.options.keyword = *on,
            't' => state.options.onecmd = *on,
            'i' => state.options.interactive = *on,
            _ => {}
        }
    }
    for (name, on) in &opts.set_options {
        state.options.set_named(name, *on);
    }
    for (name, on) in &opts.shopt_options {
        state.set_shopt(name, *on);
    }
    if opts.interactive {
        state.options.interactive = true;
        state.shopt.insert("expand_aliases".to_string(), true);
    }
}

/// Entry point for the `wash` command line shell driver.
pub fn run_cli(args: &[OsString]) -> i32 {
    let opts = match parse_cli_options(args) {
        Ok(Some(o)) => o,
        Ok(None) => return 0,
        Err(code) => return code,
    };

    // `-c COMMAND [NAME [ARGS...]]`
    if let Some(command) = &opts.command {
        let mut shell = Shell::with_program_name("wash");
        apply_cli_options(&mut shell.state, &opts);
        if let Some(name) = opts.operands.first() {
            shell.state.arg0 = name.clone();
            shell.state.positional = opts.operands[1..].to_vec();
        } else {
            shell.state.positional.clear();
        }
        let code = match shell.eval_named(command, "wash") {
            Ok(status) => status,
            Err(e) => {
                let diag = e.diagnostic(&shell.state.shell_name);
                shell.state.write_stderr_str(&format!("{}\n", diag));
                1
            }
        };
        return code & 0xff;
    }

    let interactive_requested = opts.interactive;
    let read_stdin = opts.read_stdin;

    if !read_stdin && !opts.operands.is_empty() {
        // Script file mode.
        let script = opts.operands[0].clone();
        let mut shell = Shell::with_program_name("wash");
        apply_cli_options(&mut shell.state, &opts);
        shell.state.arg0 = script.clone();
        shell.state.positional = opts.operands[1..].to_vec();
        let path = PathBuf::from(&script);
        let path = if path.is_absolute() {
            path
        } else {
            shell.state.cwd.join(path)
        };
        let content = match std::fs::read(&path) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) => {
                let msg = if e.kind() == std::io::ErrorKind::NotFound {
                    format!("wash: {}: No such file or directory\n", script)
                } else {
                    format!("wash: {}: {}\n", script, e)
                };
                shell.state.write_stderr_str(&msg);
                return 127;
            }
        };
        let code = match shell.eval_named(&content, &script) {
            Ok(status) => status,
            Err(e) => {
                let diag = e.diagnostic(&script);
                shell.state.write_stderr_str(&format!("{}\n", diag));
                2
            }
        };
        return code & 0xff;
    }

    // stdin mode (possibly interactive).
    let mut shell = Shell::with_program_name("wash");
    apply_cli_options(&mut shell.state, &opts);
    shell.state.positional = opts.operands.clone();
    let stdin_tty = shell.state.io.stdin.is_tty();
    if interactive_requested || (stdin_tty && !opts.interactive) {
        if interactive_requested || stdin_tty {
            return shell.run_interactive();
        }
    }
    let content = match shell.state.io.stdin.read_all_bytes() {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => {
            eprintln!("wash: error reading standard input: {}", e);
            return 1;
        }
    };
    let code = match shell.eval_named(&content, "wash") {
        Ok(status) => status,
        Err(e) => {
            let diag = e.diagnostic(&shell.state.shell_name);
            shell.state.write_stderr_str(&format!("{}\n", diag));
            2
        }
    };
    code & 0xff
}
