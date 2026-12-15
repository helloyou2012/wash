//! Mutable shell state shared by the expansion engine, the executor and the
//! builtins. `ShellState::clone` implements the in-process subshell model.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::ast::Command;
use crate::io::IoSet;

/// A shell variable value.
#[derive(Debug, Clone)]
pub enum VarValue {
    Scalar(String),
    /// Indexed array (sparse).
    Array(BTreeMap<i64, String>),
    /// Associative array.
    Assoc(BTreeMap<String, String>),
}

/// A variable with attributes.
#[derive(Debug, Clone)]
pub struct Var {
    pub value: VarValue,
    pub exported: bool,
    pub readonly: bool,
    pub integer: bool,
    /// Set when declared with `declare -a`/`-A` so we know intent even if empty.
    pub declared_array: bool,
}

impl Var {
    pub fn scalar(value: impl Into<String>) -> Self {
        Self {
            value: VarValue::Scalar(value.into()),
            exported: false,
            readonly: false,
            integer: false,
            declared_array: false,
        }
    }

    pub fn array() -> Self {
        Self {
            value: VarValue::Array(BTreeMap::new()),
            exported: false,
            readonly: false,
            integer: false,
            declared_array: true,
        }
    }

    pub fn assoc() -> Self {
        Self {
            value: VarValue::Assoc(BTreeMap::new()),
            exported: false,
            readonly: false,
            integer: false,
            declared_array: true,
        }
    }

    pub fn is_array(&self) -> bool {
        matches!(self.value, VarValue::Array(_))
    }

    pub fn is_assoc(&self) -> bool {
        matches!(self.value, VarValue::Assoc(_))
    }

    /// Scalar view: scalar itself, element 0 of an indexed array, or None for
    /// associative arrays.
    pub fn scalar_value(&self) -> Option<&str> {
        match &self.value {
            VarValue::Scalar(s) => Some(s.as_str()),
            VarValue::Array(map) => map.get(&0).map(|s| s.as_str()),
            VarValue::Assoc(_) => None,
        }
    }
}

/// Shell options controlled by `set -o` / `set -x` style flags.
#[derive(Debug, Clone)]
pub struct Options {
    pub errexit: bool,
    pub nounset: bool,
    pub xtrace: bool,
    pub verbose: bool,
    pub noglob: bool,
    pub allexport: bool,
    pub noclobber: bool,
    pub noexec: bool,
    pub pipefail: bool,
    pub braceexpand: bool,
    pub monitor: bool,
    pub interactive: bool,
    pub physical: bool,
    pub posix: bool,
    pub onecmd: bool,
    pub keyword: bool,
    pub notify: bool,
    pub ignoreeof: bool,
    pub nolog: bool,
    pub histexpand: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            errexit: false,
            nounset: false,
            xtrace: false,
            verbose: false,
            noglob: false,
            allexport: false,
            noclobber: false,
            noexec: false,
            pipefail: false,
            braceexpand: true,
            monitor: false,
            interactive: false,
            physical: false,
            posix: false,
            onecmd: false,
            keyword: false,
            notify: false,
            ignoreeof: false,
            nolog: false,
            histexpand: false,
        }
    }
}

impl Options {
    /// Set an option by its `-o` name. Returns false if the name is unknown.
    pub fn set_named(&mut self, name: &str, on: bool) -> bool {
        let slot = match name {
            "errexit" => &mut self.errexit,
            "nounset" => &mut self.nounset,
            "xtrace" => &mut self.xtrace,
            "verbose" => &mut self.verbose,
            "noglob" => &mut self.noglob,
            "allexport" => &mut self.allexport,
            "noclobber" => &mut self.noclobber,
            "noexec" => &mut self.noexec,
            "pipefail" => &mut self.pipefail,
            "braceexpand" => &mut self.braceexpand,
            "monitor" => &mut self.monitor,
            "interactive" => &mut self.interactive,
            "physical" => &mut self.physical,
            "posix" => &mut self.posix,
            "onecmd" => &mut self.onecmd,
            "keyword" => &mut self.keyword,
            "notify" => &mut self.notify,
            "ignoreeof" => &mut self.ignoreeof,
            "nolog" => &mut self.nolog,
            "histexpand" => &mut self.histexpand,
            "noclobber_off" => return false,
            _ => return false,
        };
        *slot = on;
        true
    }

    pub fn get_named(&self, name: &str) -> Option<bool> {
        Some(match name {
            "errexit" => self.errexit,
            "nounset" => self.nounset,
            "xtrace" => self.xtrace,
            "verbose" => self.verbose,
            "noglob" => self.noglob,
            "allexport" => self.allexport,
            "noclobber" => self.noclobber,
            "noexec" => self.noexec,
            "pipefail" => self.pipefail,
            "braceexpand" => self.braceexpand,
            "monitor" => self.monitor,
            "interactive" => self.interactive,
            "physical" => self.physical,
            "posix" => self.posix,
            "onecmd" => self.onecmd,
            "keyword" => self.keyword,
            "notify" => self.notify,
            "ignoreeof" => self.ignoreeof,
            "nolog" => self.nolog,
            "histexpand" => self.histexpand,
            _ => return None,
        })
    }

    /// Names in the order printed by `set -o`.
    pub const NAMES: &'static [&'static str] = &[
        "allexport",
        "braceexpand",
        "errexit",
        "histexpand",
        "ignoreeof",
        "interactive",
        "keyword",
        "monitor",
        "noclobber",
        "noexec",
        "noglob",
        "nolog",
        "notify",
        "nounset",
        "onecmd",
        "physical",
        "pipefail",
        "posix",
        "verbose",
        "xtrace",
    ];

    /// The value of `$-` (option letters).
    pub fn flags_string(&self) -> String {
        let mut s = String::new();
        if self.allexport {
            s.push('a');
        }
        if self.errexit {
            s.push('e');
        }
        if self.noglob {
            s.push('f');
        }
        if self.interactive {
            s.push('i');
        }
        if self.monitor {
            s.push('m');
        }
        if self.noexec {
            s.push('n');
        }
        if self.nounset {
            s.push('u');
        }
        if self.verbose {
            s.push('v');
        }
        if self.xtrace {
            s.push('x');
        }
        if self.braceexpand {
            s.push('B');
        }
        if self.noclobber {
            s.push('C');
        }
        if self.physical {
            s.push('P');
        }
        s
    }
}

/// Default `shopt` options.
pub fn default_shopt() -> BTreeMap<String, bool> {
    let mut m = BTreeMap::new();
    for name in [
        "autocd",
        "cdable_vars",
        "cdspell",
        "checkhash",
        "checkjobs",
        "checkwinsize",
        "cmdhist",
        "compat31",
        "complete_fullquote",
        "direxpand",
        "dirspell",
        "dotglob",
        "execfail",
        "expand_aliases",
        "extdebug",
        "extglob",
        "extquote",
        "failglob",
        "facet",
        "force_fignore",
        "globasciiranges",
        "globstar",
        "gnu_errfmt",
        "histappend",
        "histreedit",
        "histverify",
        "hostcomplete",
        "huponexit",
        "inherit_errexit",
        "interactive_comments",
        "lastpipe",
        "lithist",
        "localvar_inherit",
        "localvar_unset",
        "login_shell",
        "mailwarn",
        "no_empty_cmd_completion",
        "nocaseglob",
        "nocasematch",
        "nullglob",
        "progcomp",
        "progcomp_alias",
        "promptvars",
        "restricted_shell",
        "shift_verbose",
        "sourcepath",
        "xpg_echo",
    ] {
        m.insert(name.to_string(), false);
    }
    for (name, on) in [
        ("checkwinsize", true),
        ("cmdhist", true),
        ("complete_fullquote", true),
        ("extquote", true),
        ("force_fignore", true),
        ("globasciiranges", true),
        ("hostcomplete", true),
        ("interactive_comments", true),
        ("progcomp", true),
        ("promptvars", true),
        ("sourcepath", true),
    ] {
        m.insert(name.to_string(), on);
    }
    m
}

/// A registered function.
#[derive(Debug, Clone)]
pub struct FunctionDef {
    pub body: Box<Command>,
    pub redirects: Vec<crate::ast::Redirect>,
}

/// Background job bookkeeping.
pub enum JobProc {
    Child(Child),
    Threads(Vec<JoinHandle<i32>>),
}

pub struct Job {
    pub id: u32,
    pub pid: u32,
    pub command: String,
    pub proc: JobProc,
    pub status: Option<i32>,
    pub done: bool,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job")
            .field("id", &self.id)
            .field("pid", &self.pid)
            .field("command", &self.command)
            .field("status", &self.status)
            .finish()
    }
}

/// The complete mutable state of a shell instance.
pub struct ShellState {
    pub vars: BTreeMap<String, Var>,
    /// Function-local variable scopes; each frame maps name → previous var.
    pub scopes: Vec<BTreeMap<String, Option<Var>>>,
    pub functions: BTreeMap<String, FunctionDef>,
    pub aliases: BTreeMap<String, String>,
    pub options: Options,
    pub shopt: BTreeMap<String, bool>,
    pub positional: Vec<String>,
    pub arg0: String,
    pub last_status: i32,
    pub pid: u32,
    pub last_bg_pid: Option<u32>,
    pub jobs: Arc<Mutex<Vec<Job>>>,
    next_job_id: u32,
    next_synthetic_pid: u32,
    pub cwd: PathBuf,
    pub oldpwd: Option<PathBuf>,
    pub dir_stack: Vec<PathBuf>,
    /// Traps keyed by upper-case signal/condition name (`EXIT`, `ERR`, ...).
    pub traps: BTreeMap<String, String>,
    /// Traps explicitly ignored with `trap '' SIG`.
    pub ignored_signals: BTreeMap<String, bool>,
    pub io: IoSet,
    pub shell_name: String,
    pub is_subshell: bool,
    pub last_arg: String,
    pub history: Vec<String>,
    pub func_depth: usize,
    pub call_stack: Vec<String>,
    pub start_time: Instant,
    pub rng_state: u64,
    pub next_pid_placeholder: bool,
    /// getopts state: index into the current option cluster.
    pub getopts_char: usize,
    pub trap_running: bool,
    pub in_exit_trap: bool,
    pub source_depth: usize,
    pub loop_depth: usize,
    pub script_name: String,
    pub current_line: usize,
    /// Used by the `wait` builtin to cache statuses.
    pub last_bg_status: Option<i32>,
    /// Exit status of the most recent command substitution during expansion.
    pub last_cmdsub_status: Option<i32>,
    /// Set when `exit` was executed at the top level of the current eval.
    pub exit_requested: Option<i32>,
}

impl Clone for ShellState {
    fn clone(&self) -> Self {
        let mut c = Self {
            vars: self.vars.clone(),
            scopes: self.scopes.clone(),
            functions: self.functions.clone(),
            aliases: self.aliases.clone(),
            options: self.options.clone(),
            shopt: self.shopt.clone(),
            positional: self.positional.clone(),
            arg0: self.arg0.clone(),
            last_status: self.last_status,
            pid: self.pid,
            last_bg_pid: self.last_bg_pid,
            jobs: Arc::clone(&self.jobs),
            next_job_id: self.next_job_id,
            next_synthetic_pid: self.next_synthetic_pid,
            cwd: self.cwd.clone(),
            oldpwd: self.oldpwd.clone(),
            dir_stack: self.dir_stack.clone(),
            traps: BTreeMap::new(),
            ignored_signals: self.ignored_signals.clone(),
            io: self.io.clone(),
            shell_name: self.shell_name.clone(),
            is_subshell: true,
            last_arg: self.last_arg.clone(),
            history: Vec::new(),
            func_depth: self.func_depth,
            call_stack: self.call_stack.clone(),
            start_time: self.start_time,
            rng_state: self.rng_state,
            next_pid_placeholder: self.next_pid_placeholder,
            getopts_char: self.getopts_char,
            trap_running: self.trap_running,
            in_exit_trap: self.in_exit_trap,
            source_depth: self.source_depth,
            loop_depth: self.loop_depth,
            script_name: self.script_name.clone(),
            current_line: self.current_line,
            last_bg_status: None,
            last_cmdsub_status: None,
            exit_requested: None,
        };
        // Subshells do not inherit traps, except that ignored signals stay
        // ignored (POSIX).
        c.traps.clear();
        c
    }
}

impl std::fmt::Debug for ShellState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellState")
            .field("cwd", &self.cwd)
            .field("last_status", &self.last_status)
            .field("positional", &self.positional)
            .field("vars", &self.vars.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl ShellState {
    pub fn new(shell_name: &str, arg0: &str) -> Self {
        #[cfg(windows)]
        crate::io::enable_virtual_terminal_processing();
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut vars = BTreeMap::new();
        let mut options = Options::default();
        let mut shopt = default_shopt();
        for (k, v) in std::env::vars() {
            let mut var = Var::scalar(v);
            var.exported = true;
            vars.insert(k, var);
        }
        // Normalize PWD to the real cwd.
        let pwd = cwd.to_string_lossy().into_owned();
        let mut pwd_var = Var::scalar(pwd.clone());
        pwd_var.exported = true;
        vars.insert("PWD".to_string(), pwd_var);
        if !vars.contains_key("IFS") {
            vars.insert(
                "IFS".to_string(),
                Var::scalar(" \t\n"),
            );
        }
        if !vars.contains_key("PATH") {
            let default_path = if cfg!(windows) {
                "C:\\Windows\\System32;C:\\Windows".to_string()
            } else {
                "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".to_string()
            };
            let mut v = Var::scalar(default_path);
            v.exported = true;
            vars.insert("PATH".to_string(), v);
        }
        if !vars.contains_key("HOME") {
            #[cfg(unix)]
            {
                if let Some(home) = home_dir_from_passwd() {
                    let mut v = Var::scalar(home);
                    v.exported = true;
                    vars.insert("HOME".to_string(), v);
                }
            }
        }
        // OPTIND default.
        vars.entry("OPTIND".to_string()).or_insert_with(|| Var::scalar("1"));
        // SHLVL increment.
        let shlvl = vars
            .get("SHLVL")
            .and_then(|v| v.scalar_value().and_then(|s| s.parse::<i64>().ok()))
            .unwrap_or(0)
            + 1;
        let mut shlvl_var = Var::scalar(shlvl.to_string());
        shlvl_var.exported = true;
        vars.insert("SHLVL".to_string(), shlvl_var);
        // IFS should not be exported by default.
        if let Some(ifs) = vars.get_mut("IFS") {
            if std::env::var_os("IFS").is_none() {
                ifs.exported = false;
            }
        }
        let pid = std::process::id();
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E3779B97F4A7C15)
            ^ ((pid as u64) << 32);
        // Interactive shells expand aliases by default (matching bash).
        // The caller flips this when starting an interactive session.
        let _ = (&mut options, &mut shopt);
        Self {
            vars,
            scopes: Vec::new(),
            functions: BTreeMap::new(),
            aliases: BTreeMap::new(),
            options,
            shopt,
            positional: Vec::new(),
            arg0: arg0.to_string(),
            last_status: 0,
            pid,
            last_bg_pid: None,
            jobs: Arc::new(Mutex::new(Vec::new())),
            next_job_id: 1,
            next_synthetic_pid: 100_000,
            cwd,
            oldpwd: None,
            dir_stack: Vec::new(),
            traps: BTreeMap::new(),
            ignored_signals: BTreeMap::new(),
            io: IoSet::default(),
            shell_name: shell_name.to_string(),
            is_subshell: false,
            last_arg: String::new(),
            history: Vec::new(),
            func_depth: 0,
            call_stack: Vec::new(),
            start_time: Instant::now(),
            rng_state: if seed == 0 { 0x2545F4914F6CDD1D } else { seed },
            next_pid_placeholder: false,
            getopts_char: 0,
            trap_running: false,
            in_exit_trap: false,
            source_depth: 0,
            loop_depth: 0,
            script_name: shell_name.to_string(),
            current_line: 0,
            last_bg_status: None,
            last_cmdsub_status: None,
            exit_requested: None,
        }
    }

    // ------------------------------------------------------------------
    // Output helpers
    // ------------------------------------------------------------------

    pub fn write_stdout(&mut self, data: &[u8]) {
        let _ = self.io.stdout.write_bytes(data);
    }

    pub fn write_stdout_str(&mut self, s: &str) {
        self.write_stdout(s.as_bytes());
    }

    pub fn write_stderr(&mut self, data: &[u8]) {
        let _ = self.io.stderr.write_bytes(data);
    }

    pub fn write_stderr_str(&mut self, s: &str) {
        self.write_stderr(s.as_bytes());
    }

    /// Print `<shell>: <msg>` to stderr.
    pub fn error(&mut self, msg: &str) {
        self.write_stderr_str(&format!("{}: {}\n", self.shell_name, msg));
    }

    // ------------------------------------------------------------------
    // Variable access
    // ------------------------------------------------------------------

    pub fn get_var(&self, name: &str) -> Option<String> {
        if let Some(v) = self.vars.get(name) {
            return v.scalar_value().map(|s| s.to_string());
        }
        None
    }

    /// Special (dynamic) variables that are not stored in the map.
    pub fn special_var(&mut self, name: &str) -> Option<String> {
        match name {
            "?" => Some(self.last_status.to_string()),
            "$" => Some(self.pid.to_string()),
            "!" => Some(self.last_bg_pid.map(|p| p.to_string()).unwrap_or_default()),
            "#" => Some(self.positional.len().to_string()),
            "-" => Some(self.options.flags_string()),
            "0" => Some(self.arg0.clone()),
            "_" => Some(self.last_arg.clone()),
            "RANDOM" => {
                // xorshift64*
                let mut x = self.rng_state;
                x ^= x >> 12;
                x ^= x << 25;
                x ^= x >> 27;
                self.rng_state = x;
                let v = x.wrapping_mul(0x2545F4914F6CDD1D) >> 32;
                Some((v % 32768).to_string())
            }
            "SECONDS" => Some(self.start_time.elapsed().as_secs().to_string()),
            "BASHPID" => Some(self.pid.to_string()),
            "PPID" => {
                #[cfg(unix)]
                {
                    Some(unsafe { libc::getppid() }.to_string())
                }
                #[cfg(not(unix))]
                {
                    Some("0".to_string())
                }
            }
            "PWD" => Some(self.cwd.to_string_lossy().into_owned()),
            "OLDPWD" => self
                .oldpwd
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            "LINENO" => Some(self.current_line.to_string()),
            "EPOCHSECONDS" => Some(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
                    .to_string(),
            ),
            _ => None,
        }
    }

    /// Resolve any variable name (special, positional or stored) to a scalar.
    pub fn resolve_scalar(&mut self, name: &str) -> Option<String> {
        match name {
            "@" | "*" => Some(self.positional.join(" ")),
            _ => {
                if name.chars().all(|c| c.is_ascii_digit()) && !name.is_empty() {
                    let idx: usize = name.parse().ok()?;
                    if idx == 0 {
                        return Some(self.arg0.clone());
                    }
                    return Some(self.positional.get(idx - 1).cloned().unwrap_or_default());
                }
                if let Some(s) = self.special_var(name) {
                    return Some(s);
                }
                match self.vars.get(name) {
                    Some(v) => v.scalar_value().map(|s| s.to_string()),
                    None => None,
                }
            }
        }
    }

    pub fn var_exists(&self, name: &str) -> bool {
        self.vars.contains_key(name)
            || matches!(
                name,
                "?" | "$" | "!" | "#" | "-" | "0" | "_" | "@" | "*"
            )
            || name.chars().all(|c| c.is_ascii_digit())
    }

    pub fn get_indexed_element(&mut self, name: &str, idx: i64) -> Option<String> {
        match self.vars.get(name) {
            Some(v) => match &v.value {
                VarValue::Array(map) => map.get(&idx).cloned(),
                VarValue::Scalar(s) => {
                    if idx == 0 {
                        Some(s.clone())
                    } else {
                        None
                    }
                }
                VarValue::Assoc(map) => map.get(&idx.to_string()).cloned(),
            },
            None => None,
        }
    }

    pub fn get_assoc_element(&self, name: &str, key: &str) -> Option<String> {
        match self.vars.get(name) {
            Some(v) => match &v.value {
                VarValue::Assoc(map) => map.get(key).cloned(),
                _ => None,
            },
            None => None,
        }
    }

    /// Values of an array-like variable for `${arr[@]}`/`${arr[*]}`.
    pub fn array_values(&self, name: &str) -> Vec<String> {
        match self.vars.get(name) {
            Some(v) => match &v.value {
                VarValue::Array(map) => map.values().cloned().collect(),
                VarValue::Assoc(map) => map.values().cloned().collect(),
                VarValue::Scalar(s) => {
                    if s.is_empty() && !self.var_exists(name) {
                        vec![]
                    } else {
                        vec![s.clone()]
                    }
                }
            },
            None => vec![],
        }
    }

    /// Keys of an array (`${!arr[@]}`).
    pub fn array_keys(&self, name: &str) -> Vec<String> {
        match self.vars.get(name) {
            Some(v) => match &v.value {
                VarValue::Array(map) => map.keys().map(|k| k.to_string()).collect(),
                VarValue::Assoc(map) => map.keys().cloned().collect(),
                VarValue::Scalar(_) => vec!["0".to_string()],
            },
            None => vec![],
        }
    }

    pub fn var_is_array(&self, name: &str) -> bool {
        self.vars
            .get(name)
            .map(|v| matches!(v.value, VarValue::Array(_) | VarValue::Assoc(_)))
            .unwrap_or(false)
    }

    pub fn var_is_assoc(&self, name: &str) -> bool {
        self.vars.get(name).map(|v| v.is_assoc()).unwrap_or(false)
    }

    pub fn var_readonly(&self, name: &str) -> bool {
        self.vars.get(name).map(|v| v.readonly).unwrap_or(false)
    }

    fn check_writable(&self, name: &str) -> Result<(), String> {
        if let Some(v) = self.vars.get(name) {
            if v.readonly {
                return Err(format!("{}: readonly variable", name));
            }
        }
        Ok(())
    }

    /// Assign a scalar variable. Returns an error message for readonly vars.
    pub fn set_var(&mut self, name: &str, value: impl Into<String>) -> Result<(), String> {
        let mut value = value.into();
        if !is_valid_var_name(name) {
            return Err(format!("`{}': not a valid identifier", name));
        }
        self.check_writable(name)?;
        // Integer attribute (`declare -i` / `typeset -i`): assignments are
        // evaluated as arithmetic expressions.
        if self.vars.get(name).map(|v| v.integer).unwrap_or(false) && !value.trim().is_empty() {
            if let Ok(n) = crate::expand::eval_arith(self, &value) {
                value = n.to_string();
            }
        }
        let allexport = self.options.allexport;
        match self.vars.get_mut(name) {
            Some(var) => {
                match &mut var.value {
                    VarValue::Scalar(s) => *s = value,
                    VarValue::Array(map) => {
                        map.insert(0, value);
                    }
                    VarValue::Assoc(map) => {
                        map.insert("0".to_string(), value);
                    }
                }
                if allexport {
                    var.exported = true;
                }
            }
            None => {
                let mut var = Var::scalar(value);
                var.exported = allexport;
                self.vars.insert(name.to_string(), var);
            }
        }
        Ok(())
    }

    pub fn set_var_exported(&mut self, name: &str, value: impl Into<String>, exported: bool) -> Result<(), String> {
        self.set_var(name, value)?;
        if exported {
            if let Some(v) = self.vars.get_mut(name) {
                v.exported = true;
            }
        }
        Ok(())
    }

    /// Ensure a variable exists without changing its value.
    pub fn ensure_var(&mut self, name: &str) {
        if !self.vars.contains_key(name) {
            let exported = self.options.allexport;
            let mut v = Var::scalar("");
            v.exported = exported;
            self.vars.insert(name.to_string(), v);
        }
    }

    pub fn append_var(&mut self, name: &str, suffix: &str) -> Result<(), String> {
        self.check_writable(name)?;
        let current = self.get_var(name).unwrap_or_default();
        let new_val = format!("{}{}", current, suffix);
        self.set_var(name, new_val)
    }

    pub fn set_indexed(
        &mut self,
        name: &str,
        idx: i64,
        value: &str,
        append: bool,
    ) -> Result<(), String> {
        if !is_valid_var_name(name) {
            return Err(format!("`{}': not a valid identifier", name));
        }
        self.check_writable(name)?;
        let exported = self.options.allexport;
        match self.vars.get_mut(name) {
            Some(var) => {
                if let VarValue::Assoc(_) = &var.value {
                    return Err(format!("{}: cannot assign to associative array element with numeric index", name));
                }
                if let VarValue::Scalar(s) = &var.value {
                    let old = s.clone();
                    let mut map = BTreeMap::new();
                    map.insert(0, old);
                    var.value = VarValue::Array(map);
                    var.declared_array = true;
                }
                if let VarValue::Array(map) = &mut var.value {
                    if append {
                        let e = map.entry(idx).or_default();
                        e.push_str(value);
                    } else {
                        map.insert(idx, value.to_string());
                    }
                }
                if exported {
                    var.exported = true;
                }
            }
            None => {
                let mut var = Var::array();
                var.exported = exported;
                if let VarValue::Array(map) = &mut var.value {
                    map.insert(idx, value.to_string());
                }
                self.vars.insert(name.to_string(), var);
            }
        }
        Ok(())
    }

    pub fn set_assoc(
        &mut self,
        name: &str,
        key: &str,
        value: &str,
        append: bool,
    ) -> Result<(), String> {
        if !is_valid_var_name(name) {
            return Err(format!("`{}': not a valid identifier", name));
        }
        self.check_writable(name)?;
        let exported = self.options.allexport;
        match self.vars.get_mut(name) {
            Some(var) => {
                if let VarValue::Scalar(_) = &var.value {
                    if var.declared_array {
                        // Declared -A but empty.
                        var.value = VarValue::Assoc(BTreeMap::new());
                    } else {
                        return Err(format!("{}: not an associative array", name));
                    }
                }
                if let VarValue::Assoc(map) = &mut var.value {
                    if append {
                        let e = map.entry(key.to_string()).or_default();
                        e.push_str(value);
                    } else {
                        map.insert(key.to_string(), value.to_string());
                    }
                } else {
                    return Err(format!("{}: not an associative array", name));
                }
                if exported {
                    var.exported = true;
                }
            }
            None => {
                let mut var = Var::assoc();
                var.exported = exported;
                if let VarValue::Assoc(map) = &mut var.value {
                    map.insert(key.to_string(), value.to_string());
                }
                self.vars.insert(name.to_string(), var);
            }
        }
        Ok(())
    }

    pub fn unset_var(&mut self, name: &str) -> Result<(), String> {
        if let Some(v) = self.vars.get(name) {
            if v.readonly {
                return Err(format!("{}: cannot unset: readonly variable", name));
            }
        }
        self.vars.remove(name);
        Ok(())
    }

    /// Declare a local variable in the innermost function scope.
    pub fn declare_local(&mut self, name: &str) -> Result<(), String> {
        if !is_valid_var_name(name) {
            return Err(format!("`{}': not a valid identifier", name));
        }
        let Some(frame) = self.scopes.last_mut() else {
            return Err("can only be used in a function".to_string());
        };
        if !frame.contains_key(name) {
            let prev = self.vars.get(name).cloned();
            frame.insert(name.to_string(), prev);
        }
        let exported = self.options.allexport;
        match self.vars.get(name) {
            Some(v) if v.readonly => {
                return Err(format!("{}: readonly variable", name));
            }
            Some(_) => {}
            None => {
                let mut v = Var::scalar("");
                v.exported = exported;
                self.vars.insert(name.to_string(), v);
            }
        }
        Ok(())
    }

    pub fn push_scope(&mut self) {
        self.scopes.push(BTreeMap::new());
    }

    pub fn pop_scope(&mut self) {
        if let Some(frame) = self.scopes.pop() {
            for (name, prev) in frame {
                match prev {
                    Some(v) => {
                        self.vars.insert(name, v);
                    }
                    None => {
                        self.vars.remove(&name);
                    }
                }
            }
        }
    }

    pub fn export_var(&mut self, name: &str, on: bool) -> Result<(), String> {
        if !is_valid_var_name(name) {
            return Err(format!("`{}': not a valid identifier", name));
        }
        match self.vars.get_mut(name) {
            Some(v) => v.exported = on,
            None => {
                let mut v = Var::scalar("");
                v.exported = on;
                self.vars.insert(name.to_string(), v);
            }
        }
        Ok(())
    }

    pub fn mark_readonly(&mut self, name: &str) -> Result<(), String> {
        if !is_valid_var_name(name) {
            return Err(format!("`{}': not a valid identifier", name));
        }
        match self.vars.get_mut(name) {
            Some(v) => v.readonly = true,
            None => {
                let mut v = Var::scalar("");
                v.readonly = true;
                self.vars.insert(name.to_string(), v);
            }
        }
        Ok(())
    }

    /// Environment for external commands: exported variables only.
    pub fn export_env(&mut self) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        // Keep PWD/OLDPWD in sync before exporting.
        let pwd = self.cwd.to_string_lossy().into_owned();
        if let Some(v) = self.vars.get_mut("PWD") {
            v.value = VarValue::Scalar(pwd);
        }
        let mut env = Vec::new();
        for (name, var) in &self.vars {
            if !var.exported {
                continue;
            }
            let value = match &var.value {
                VarValue::Scalar(s) => s.clone(),
                VarValue::Array(map) => map.get(&0).cloned().unwrap_or_default(),
                VarValue::Assoc(_) => continue,
            };
            env.push((
                std::ffi::OsString::from(name),
                std::ffi::OsString::from(value),
            ));
        }
        env
    }

    /// Look up an exported/scalar variable value by name for child processes.
    pub fn env_value(&self, name: &str) -> Option<String> {
        self.vars.get(name).and_then(|v| v.scalar_value().map(|s| s.to_string()))
    }

    // ------------------------------------------------------------------
    // Options / shopt
    // ------------------------------------------------------------------

    pub fn shopt_enabled(&self, name: &str) -> bool {
        self.shopt.get(name).copied().unwrap_or(false)
    }

    pub fn set_shopt(&mut self, name: &str, on: bool) -> bool {
        if let Some(slot) = self.shopt.get_mut(name) {
            *slot = on;
            true
        } else {
            false
        }
    }

    pub fn set_options(&mut self, on: bool) {
        self.options.errexit = on;
    }

    // ------------------------------------------------------------------
    // PWD helpers
    // ------------------------------------------------------------------

    /// Update cwd and PWD/OLDPWD variables.
    pub fn change_dir(&mut self, new_dir: PathBuf) {
        let old = self.cwd.clone();
        self.oldpwd = Some(old.clone());
        self.cwd = new_dir;
        let new_s = self.cwd.to_string_lossy().into_owned();
        let old_s = old.to_string_lossy().into_owned();
        let new_is_ro = self.var_readonly("PWD");
        let old_is_ro = self.var_readonly("OLDPWD");
        if !new_is_ro {
            let mut v = Var::scalar(new_s);
            v.exported = true;
            self.vars.insert("PWD".to_string(), v);
        }
        if !old_is_ro && self.oldpwd.is_some() {
            let mut v = Var::scalar(old_s);
            v.exported = true;
            self.vars.insert("OLDPWD".to_string(), v);
        }
    }

    /// Allocate a synthetic pid for in-process background jobs.
    pub fn alloc_synthetic_pid(&mut self) -> u32 {
        self.next_synthetic_pid += 1;
        self.next_synthetic_pid
    }

    pub fn alloc_job_id(&mut self) -> u32 {
        let id = self.next_job_id;
        self.next_job_id += 1;
        id
    }

    /// Current IFS value (default space/tab/newline).
    pub fn ifs(&self) -> String {
        self.get_var("IFS").unwrap_or_else(|| " \t\n".to_string())
    }

    pub fn nounset(&self) -> bool {
        self.options.nounset
    }

    pub fn loop_iteration_hook(&mut self) {}

    /// Drain finished jobs' statuses (non-blocking poll).
    pub fn poll_jobs(&mut self) {
        let mut jobs = match self.jobs.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        for job in jobs.iter_mut() {
            if job.done {
                continue;
            }
            match &mut job.proc {
                JobProc::Child(child) => match child.try_wait() {
                    Ok(Some(st)) => {
                        job.done = true;
                        job.status = Some(exit_status_from(&st));
                    }
                    Ok(None) => {}
                    Err(_) => {
                        job.done = true;
                        job.status = Some(1);
                    }
                },
                JobProc::Threads(handles) => {
                    if handles.iter().all(|h| h.is_finished()) {
                        // Status cannot be read without joining; join now.
                        let handles = std::mem::take(handles);
                        let mut last = 0;
                        for h in handles {
                            if let Ok(s) = h.join() {
                                last = s;
                            }
                        }
                        job.done = true;
                        job.status = Some(last);
                    }
                }
            }
        }
    }
}

fn exit_status_from(st: &std::process::ExitStatus) -> i32 {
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

pub fn is_valid_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Look up the current user's home directory on Windows (`USERPROFILE`, or
/// `HOMEDRIVE` + `HOMEPATH`).
#[cfg(not(unix))]
pub fn home_dir_from_passwd() -> Option<String> {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if !profile.is_empty() {
            return Some(profile);
        }
    }
    let drive = std::env::var("HOMEDRIVE").ok()?;
    let path = std::env::var("HOMEPATH").ok()?;
    if path.is_empty() {
        None
    } else {
        Some(format!("{}{}", drive, path))
    }
}

/// Look up a user's home directory by name. Windows has no passwd database:
/// only the current user (matched against `USERNAME`) can be resolved.
#[cfg(not(unix))]
pub fn home_dir_for_user(user: &str) -> Option<String> {
    let current = std::env::var("USERNAME").ok()?;
    if current.eq_ignore_ascii_case(user) {
        home_dir_from_passwd()
    } else {
        None
    }
}

/// Look up the current user's home directory from the password database.
#[cfg(unix)]
pub fn home_dir_from_passwd() -> Option<String> {
    unsafe {
        let uid = libc::getuid();
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0u8; 2048];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr() as *mut libc::c_char, buf.len(), &mut result);
        if rc == 0 && !result.is_null() && !pwd.pw_dir.is_null() {
            let cstr = std::ffi::CStr::from_ptr(pwd.pw_dir);
            return cstr.to_str().ok().map(|s| s.to_string());
        }
    }
    None
}

/// Look up a user's home directory by name.
#[cfg(unix)]
pub fn home_dir_for_user(user: &str) -> Option<String> {
    let c_user = std::ffi::CString::new(user).ok()?;
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0u8; 2048];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwnam_r(
            c_user.as_ptr(),
            &mut pwd,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut result,
        );
        if rc == 0 && !result.is_null() && !pwd.pw_dir.is_null() {
            let cstr = std::ffi::CStr::from_ptr(pwd.pw_dir);
            return cstr.to_str().ok().map(|s| s.to_string());
        }
    }
    None
}

/// Ignore unused import warning for VecDeque (reserved for future use).
#[allow(dead_code)]
fn _unused(_: VecDeque<u8>) {}
