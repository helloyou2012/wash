//! `kill` — send a signal to a process.
//!
//! Usage forms:
//!
//! * `kill [-s SIG | -n SIG | -SIG] PID...` — send `SIG` (default `TERM`) to
//!   each PID. On Unix a negative PID targets the process group with that id
//!   and PID 0 targets the current process group; use `--` before a negative
//!   PID so it is not mistaken for a signal specification.
//! * `kill -l [SIG]` / `kill --list[=SIG]` — list signal names, or translate
//!   between a signal name and its number (`kill -l 9` prints `KILL`,
//!   `kill -l KILL` prints `9`). Values above 128 are treated as exit
//!   statuses from signal death (`kill -l 137` prints `KILL`).
//!
//! Signal names are case-insensitive and may carry a `SIG` prefix. The name
//! and number tables are platform specific (Linux and macOS numbering differ;
//! the Windows build supports `TERM`/`KILL` only).
//!
//! Exit status: 0 if every signal was delivered; 1 if any PID could not be
//! signalled or a signal specification was invalid; 2 for a usage error.

use std::ffi::OsString;
use std::io::Write;

use wash_uucore::{ToolContext, ToolError, ToolResult, EXIT_FAILURE, EXIT_USAGE};

/// Primary signal names (no aliases) for the host platform, in number order.
#[cfg(target_os = "linux")]
const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("ILL", 4),
    ("TRAP", 5),
    ("ABRT", 6),
    ("BUS", 7),
    ("FPE", 8),
    ("KILL", 9),
    ("USR1", 10),
    ("SEGV", 11),
    ("USR2", 12),
    ("PIPE", 13),
    ("ALRM", 14),
    ("TERM", 15),
    ("STKFLT", 16),
    ("CHLD", 17),
    ("CONT", 18),
    ("STOP", 19),
    ("TSTP", 20),
    ("TTIN", 21),
    ("TTOU", 22),
    ("URG", 23),
    ("XCPU", 24),
    ("XFSZ", 25),
    ("VTALRM", 26),
    ("PROF", 27),
    ("WINCH", 28),
    ("IO", 29),
    ("PWR", 30),
    ("SYS", 31),
];

#[cfg(target_os = "macos")]
const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("ILL", 4),
    ("TRAP", 5),
    ("ABRT", 6),
    ("EMT", 7),
    ("FPE", 8),
    ("KILL", 9),
    ("BUS", 10),
    ("SEGV", 11),
    ("SYS", 12),
    ("PIPE", 13),
    ("ALRM", 14),
    ("TERM", 15),
    ("URG", 16),
    ("STOP", 17),
    ("TSTP", 18),
    ("CONT", 19),
    ("CHLD", 20),
    ("TTIN", 21),
    ("TTOU", 22),
    ("IO", 23),
    ("XCPU", 24),
    ("XFSZ", 25),
    ("VTALRM", 26),
    ("PROF", 27),
    ("WINCH", 28),
    ("INFO", 29),
    ("USR1", 30),
    ("USR2", 31),
];

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("ILL", 4),
    ("TRAP", 5),
    ("ABRT", 6),
    ("BUS", 7),
    ("FPE", 8),
    ("KILL", 9),
    ("USR1", 10),
    ("SEGV", 11),
    ("USR2", 12),
    ("PIPE", 13),
    ("ALRM", 14),
    ("TERM", 15),
    ("CHLD", 20),
    ("CONT", 19),
    ("STOP", 17),
    ("TSTP", 18),
    ("TTIN", 21),
    ("TTOU", 22),
    ("URG", 16),
    ("XCPU", 24),
    ("XFSZ", 25),
    ("VTALRM", 26),
    ("PROF", 27),
    ("WINCH", 28),
];

#[cfg(not(unix))]
const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("ILL", 4),
    ("TRAP", 5),
    ("ABRT", 6),
    ("BUS", 7),
    ("FPE", 8),
    ("KILL", 9),
    ("SEGV", 11),
    ("ALRM", 14),
    ("TERM", 15),
    ("BREAK", 21),
];

/// Alias names accepted in addition to [`SIGNALS`].
#[cfg(target_os = "linux")]
const ALIASES: &[(&str, i32)] = &[("IOT", 6), ("CLD", 17), ("POLL", 29)];
#[cfg(target_os = "macos")]
const ALIASES: &[(&str, i32)] = &[("IOT", 6), ("CLD", 20), ("POLL", 23)];
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
const ALIASES: &[(&str, i32)] = &[("IOT", 6), ("POLL", 23)];
#[cfg(not(unix))]
const ALIASES: &[(&str, i32)] = &[];

const DEFAULT_SIGNAL: i32 = 15; // TERM

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let args = ctx.args.clone();
    let parsed = match parse_cli(&args) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(ctx.stderr, "kill: {}", e);
            return Err(ToolError::reported(e_code(&e)));
        }
    };

    if parsed.help {
        write_help(ctx.stdout)?;
        return Ok(());
    }
    if parsed.version {
        writeln!(ctx.stdout, "kill (wash) {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    if parsed.list {
        return run_list(ctx, &parsed.list_queries);
    }

    let signal = parsed.signal.unwrap_or(DEFAULT_SIGNAL);
    if parsed.pids.is_empty() {
        return Err(ToolError::usage("not enough arguments"));
    }

    let mut failed = false;
    let mut stderr_buf = String::new();
    for pid_arg in &parsed.pids {
        let Some(pid) = parse_pid(pid_arg) else {
            stderr_buf.push_str(&format!(
                "kill: {}: arguments must be process or job IDs\n",
                pid_arg.to_string_lossy()
            ));
            failed = true;
            continue;
        };
        if let Err(msg) = send_signal(pid, signal) {
            stderr_buf.push_str(&format!("kill: ({}) - {}\n", pid, msg));
            failed = true;
        }
    }
    ctx.stderr.write_all(stderr_buf.as_bytes())?;
    ctx.stderr.flush()?;
    if failed {
        return Err(ToolError::reported(EXIT_FAILURE));
    }
    Ok(())
}

fn e_code(e: &ToolError) -> i32 {
    e.code
}

#[derive(Debug, Default)]
struct Parsed {
    help: bool,
    version: bool,
    list: bool,
    list_queries: Vec<String>,
    signal: Option<i32>,
    pids: Vec<OsString>,
}

/// Parse the `kill` command line, which does not follow ordinary getopt rules
/// because `-9`, `-TERM` and `-l` are all options while `-1` may be a PID
/// (after `--`).
fn parse_cli(args: &[OsString]) -> Result<Parsed, ToolError> {
    let mut out = Parsed::default();
    let mut end_of_options = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if end_of_options {
            out.pids.push(arg.clone());
            i += 1;
            continue;
        }
        let text = arg.to_string_lossy();
        if text == "--" {
            end_of_options = true;
            i += 1;
            continue;
        }
        if text == "-l" || text == "--list" {
            out.list = true;
            i += 1;
            if i < args.len() {
                out.list_queries.push(args[i].to_string_lossy().into_owned());
                i += 1;
            }
            continue;
        }
        if let Some(rest) = text.strip_prefix("--list=") {
            out.list = true;
            out.list_queries.push(rest.to_string());
            i += 1;
            continue;
        }
        if text == "-s" || text == "--signal" || text == "-n" {
            i += 1;
            let Some(value) = args.get(i) else {
                return Err(ToolError::new(
                    EXIT_USAGE,
                    format!("option requires an argument -- '{}'", &text[1..]),
                ));
            };
            let value = value.to_string_lossy();
            out.signal = Some(parse_signal(&value)?);
            i += 1;
            continue;
        }
        if let Some(rest) = text.strip_prefix("--signal=") {
            out.signal = Some(parse_signal(rest)?);
            i += 1;
            continue;
        }
        // Attached short forms: `-sKILL`, `-n9`.
        if let Some(rest) = text.strip_prefix("-s").or_else(|| text.strip_prefix("-n")) {
            if !rest.is_empty() {
                out.signal = Some(parse_signal(rest)?);
                i += 1;
                continue;
            }
        }
        if text == "--help" {
            out.help = true;
            i += 1;
            continue;
        }
        if text == "--version" {
            out.version = true;
            i += 1;
            continue;
        }
        if text.starts_with("--") {
            return Err(ToolError::new(
                EXIT_USAGE,
                format!("unrecognized option '{}'", text),
            ));
        }
        if text.starts_with('-') && text.len() > 1 {
            let rest = &text[1..];
            match parse_signal(rest) {
                Ok(sig) => {
                    out.signal = Some(sig);
                    i += 1;
                    continue;
                }
                Err(_) => {
                    // `-l` followed by more characters is not supported; report
                    // unknown option.
                    return Err(ToolError::new(
                        EXIT_USAGE,
                        format!("invalid option -- '{}'", rest.chars().next().unwrap_or('-')),
                    ));
                }
            }
        }
        out.pids.push(arg.clone());
        i += 1;
    }
    Ok(out)
}

fn parse_pid(arg: &OsString) -> Option<i64> {
    let text = arg.to_str()?;
    let trimmed = text.strip_prefix('+').unwrap_or(text);
    if trimmed.is_empty() {
        return None;
    }
    trimmed.parse::<i64>().ok()
}

/// Resolve a signal specification (name or number) to its number.
fn parse_signal(spec: &str) -> Result<i32, ToolError> {
    let invalid = || ToolError::new(EXIT_FAILURE, format!("invalid signal specification '{}'", spec));
    if spec.is_empty() {
        return Err(invalid());
    }
    if spec.bytes().all(|b| b.is_ascii_digit()) {
        let n: i32 = spec.parse().map_err(|_| invalid())?;
        if n <= 64 {
            return Ok(n);
        }
        // Large numbers may be exit statuses (128 + signal), as with `kill -l`.
        if n > 128 {
            let inner = n - 128;
            if SIGNALS.iter().any(|(_, num)| *num == inner) {
                return Ok(inner);
            }
        }
        return Err(invalid());
    }
    let upper = spec.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    if let Some((_, n)) = SIGNALS.iter().find(|(n, _)| *n == name) {
        return Ok(*n);
    }
    if let Some((_, n)) = ALIASES.iter().find(|(n, _)| *n == name) {
        return Ok(*n);
    }
    Err(invalid())
}

fn signal_name(number: i32) -> Option<&'static str> {
    SIGNALS
        .iter()
        .find(|(_, n)| *n == number)
        .map(|(name, _)| *name)
}

fn run_list(ctx: &mut ToolContext<'_>, queries: &[String]) -> ToolResult {
    let mut out = String::new();
    let mut err = String::new();
    let mut failed = false;
    if queries.is_empty() {
        for (name, _) in SIGNALS {
            out.push_str(name);
            out.push('\n');
        }
    } else {
        for q in queries {
            // Numeric query (possibly an exit status > 128) → name.
            let numeric = q
                .strip_prefix('-')
                .map(|_| q[1..].bytes().all(|b| b.is_ascii_digit()))
                .unwrap_or_else(|| q.bytes().all(|b| b.is_ascii_digit()))
                && !q.is_empty();
            if numeric {
                if let Ok(n) = q.parse::<i32>() {
                    let adjusted = if n > 128 && signal_name(n).is_none() {
                        n - 128
                    } else {
                        n
                    };
                    match signal_name(adjusted) {
                        Some(name) => {
                            out.push_str(name);
                            out.push('\n');
                        }
                        None => {
                            err.push_str(&format!("kill: {}: invalid signal specification\n", q));
                            failed = true;
                        }
                    }
                } else {
                    err.push_str(&format!("kill: {}: invalid signal specification\n", q));
                    failed = true;
                }
            } else {
                match parse_signal(q) {
                    Ok(n) => {
                        out.push_str(&n.to_string());
                        out.push('\n');
                    }
                    Err(_) => {
                        err.push_str(&format!("kill: {}: invalid signal specification\n", q));
                        failed = true;
                    }
                }
            }
        }
    }
    ctx.stdout.write_all(out.as_bytes())?;
    ctx.stderr.write_all(err.as_bytes())?;
    ctx.stdout.flush()?;
    ctx.stderr.flush()?;
    if failed {
        Err(ToolError::reported(EXIT_FAILURE))
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn send_signal(pid: i64, signal: i32) -> Result<(), String> {
    let pid_t = pid as libc::pid_t;
    if pid_t as i64 != pid {
        return Err("No such process".to_string());
    }
    let rc = unsafe { libc::kill(pid_t, signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(clean_io_error(&std::io::Error::last_os_error()))
    }
}

#[cfg(windows)]
fn send_signal(pid: i64, signal: i32) -> Result<(), String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };
    if pid <= 0 || pid > u32::MAX as i64 {
        return Err("No such process".to_string());
    }
    let pid = pid as u32;
    match signal {
        0 => {
            // Signal 0 probes for existence.
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if handle.is_null() {
                Err(clean_io_error(&std::io::Error::last_os_error()))
            } else {
                unsafe { CloseHandle(handle) };
                Ok(())
            }
        }
        9 | 15 => {
            let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
            if handle.is_null() {
                return Err(clean_io_error(&std::io::Error::last_os_error()));
            }
            let ok = unsafe { TerminateProcess(handle, 1) };
            let err = std::io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            if ok != 0 {
                Ok(())
            } else {
                Err(clean_io_error(&err))
            }
        }
        _ => Err("Invalid argument".to_string()),
    }
}

fn clean_io_error(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.find(" (os error ") {
        Some(idx) => s[..idx].to_string(),
        None => s,
    }
}

fn write_help(w: &mut dyn Write) -> std::io::Result<()> {
    write!(
        w,
        "Usage: kill [-s sigspec | -n signum | -sigspec] pid | jobspec ...\n\
       kill -l [sigspec]\n\
Send a signal to a process.\n\n\
  -s sigspec   send signal sigspec (name or number)\n\
  -n signum    send signal with the given number\n\
  -l, --list   list signal names, or convert a signal name/number\n\
      --help   display this help and exit\n\
      --version  output version information and exit\n\n\
SIGSPEC is a signal name (with or without the SIG prefix, case-insensitive)\n\
or a signal number. The default signal is TERM.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use wash_uucore::RealFs;

    fn run_kill(args: &[&str]) -> (i32, String, String) {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut stdin = Cursor::new(Vec::new());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let fs = RealFs::new();
        let cwd = std::env::current_dir().unwrap();
        let mut ctx = ToolContext {
            process_stdio: false,
            name: "kill",
            args,
            stdin: &mut stdin,
            stdout: &mut stdout,
            stderr: &mut stderr,
            fs: &fs,
            cwd,
            env: Vec::new(),
        };
        let code = match run(&mut ctx) {
            Ok(()) => 0,
            Err(ToolError { code, message }) => {
                if !message.is_empty() {
                    let _ = writeln!(ctx.stderr, "kill: {}", message);
                }
                code
            }
        };
        let _ = ctx.stdout.flush();
        let _ = ctx.stderr.flush();
        (
            code,
            String::from_utf8_lossy(&stdout).into_owned(),
            String::from_utf8_lossy(&stderr).into_owned(),
        )
    }

    #[test]
    fn list_all_signals_contains_core_names() {
        let (code, out, err) = run_kill(&["-l"]);
        assert_eq!(code, 0, "stderr: {}", err);
        for name in ["HUP", "INT", "KILL", "TERM", "SEGV"] {
            assert!(
                out.lines().any(|l| l == name),
                "missing {} in {}",
                name,
                out
            );
        }
    }

    #[test]
    fn translates_between_numbers_and_names() {
        let (code, out, _) = run_kill(&["-l", "9"]);
        assert_eq!(code, 0);
        assert_eq!(out.trim(), "KILL");
        let (code, out, _) = run_kill(&["-l", "KILL"]);
        assert_eq!(code, 0);
        assert_eq!(out.trim(), "9");
        let (code, out, _) = run_kill(&["-l", "sigterm"]);
        assert_eq!(code, 0);
        assert_eq!(out.trim(), "15");
        let (code, out, _) = run_kill(&["-l", "SIGTERM"]);
        assert_eq!(code, 0);
        assert_eq!(out.trim(), "15");
        let (code, out, _) = run_kill(&["--list=15"]);
        assert_eq!(code, 0);
        assert_eq!(out.trim(), "TERM");
        // Exit statuses above 128 map back to the signal.
        let (code, out, _) = run_kill(&["-l", "137"]);
        assert_eq!(code, 0);
        assert_eq!(out.trim(), "KILL");
        // Unknown names/numbers fail with exit 1.
        let (code, _, err) = run_kill(&["-l", "BOGUS"]);
        assert_eq!(code, 1);
        assert!(err.contains("invalid signal specification"), "stderr: {}", err);
        let (code, _, err) = run_kill(&["-l", "999"]);
        assert_eq!(code, 1);
        assert!(err.contains("invalid signal specification"), "stderr: {}", err);
    }

    #[test]
    fn signal_spec_parsing() {
        assert_eq!(parse_signal("TERM").unwrap(), 15);
        assert_eq!(parse_signal("SIGTERM").unwrap(), 15);
        assert_eq!(parse_signal("term").unwrap(), 15);
        assert_eq!(parse_signal("9").unwrap(), 9);
        assert_eq!(parse_signal("0").unwrap(), 0);
        assert_eq!(parse_signal("SIGKILL").unwrap(), 9);
        assert!(parse_signal("NOPE").is_err());
        assert!(parse_signal("999").is_err());
        assert!(parse_signal("").is_err());
        assert_eq!(parse_signal("137").unwrap(), 9);
    }

    #[test]
    fn missing_pid_is_usage_error() {
        let (code, _, err) = run_kill(&["-s", "TERM"]);
        assert_eq!(code, 2);
        assert!(err.contains("not enough arguments"), "stderr: {}", err);
        let (code, _, _) = run_kill(&[]);
        assert_eq!(code, 2);
    }

    #[test]
    fn option_errors() {
        let (code, _, err) = run_kill(&["-s", "BOGUS", "1"]);
        assert_eq!(code, 1);
        assert!(err.contains("invalid signal specification 'BOGUS'"), "stderr: {}", err);
        let (code, _, err) = run_kill(&["-s"]);
        assert_eq!(code, 2);
        assert!(err.contains("option requires an argument"), "stderr: {}", err);
        let (code, _, err) = run_kill(&["--nope", "1"]);
        assert_eq!(code, 2);
        assert!(err.contains("unrecognized option"), "stderr: {}", err);
        let (code, _, err) = run_kill(&["-Z", "1"]);
        assert_eq!(code, 2);
        assert!(err.contains("invalid option"), "stderr: {}", err);
    }

    #[cfg(unix)]
    #[test]
    fn signal_zero_probes_current_process() {
        let pid = std::process::id().to_string();
        let (code, out, err) = run_kill(&["-0", &pid]);
        assert_eq!(code, 0, "stderr: {}", err);
        assert!(out.is_empty());
        assert!(err.is_empty());

        // Explicit signal spec forms, still signal 0 (harmless probe).
        let (code, _, err) = run_kill(&["-s", "0", &pid]);
        assert_eq!(code, 0, "stderr: {}", err);
        let (code, _, err) = run_kill(&["-n", "0", &pid]);
        assert_eq!(code, 0, "stderr: {}", err);
    }

    #[cfg(unix)]
    #[test]
    fn failing_pid_reports_and_continues() {
        let pid = std::process::id().to_string();
        // A pid that is almost certainly unused: very large but valid pid_t.
        let (code, _, err) = run_kill(&["-0", "4194303", &pid]);
        assert_eq!(code, 1);
        assert!(err.contains("kill: (4194303) - "), "stderr: {}", err);
        // The error for the bad pid should not stop the good one; the second
        // pid's success produces no diagnostic.
        assert_eq!(err.lines().count(), 1, "stderr: {}", err);

        // Non-numeric PIDs are rejected individually.
        let (code, _, err) = run_kill(&["-0", "notapid"]);
        assert_eq!(code, 1);
        assert!(err.contains("arguments must be process or job IDs"), "stderr: {}", err);
    }

    #[cfg(unix)]
    #[test]
    fn double_dash_allows_negative_pid_parse() {
        // Parsing only: we never actually signal a process group.
        let args: Vec<OsString> = ["-0", "--", "-1"].iter().map(OsString::from).collect();
        let parsed = parse_cli(&args).unwrap();
        assert_eq!(parsed.signal, Some(0));
        assert_eq!(parsed.pids, vec![OsString::from("-1")]);
        assert_eq!(parse_pid(&OsString::from("-1")), Some(-1));
        assert_eq!(parse_pid(&OsString::from("+42")), Some(42));
        assert_eq!(parse_pid(&OsString::from("abc")), None);
    }

    #[test]
    fn parses_signal_attached_forms() {
        let mk = |v: &[&str]| -> Vec<OsString> { v.iter().map(OsString::from).collect() };
        let p = parse_cli(&mk(&["-9", "123"])).unwrap();
        assert_eq!(p.signal, Some(9));
        assert_eq!(p.pids, vec![OsString::from("123")]);
        let p = parse_cli(&mk(&["-TERM", "1", "2"])).unwrap();
        assert_eq!(p.signal, Some(15));
        assert_eq!(p.pids.len(), 2);
        let p = parse_cli(&mk(&["-sKILL", "7"])).unwrap();
        assert_eq!(p.signal, Some(9));
        assert_eq!(p.pids, vec![OsString::from("7")]);
        let p = parse_cli(&mk(&["--signal=INT", "7"])).unwrap();
        assert_eq!(p.signal, Some(2));
    }

    #[test]
    fn help_and_version() {
        let (code, out, _) = run_kill(&["--help"]);
        assert_eq!(code, 0);
        assert!(out.contains("Usage: kill"));
        let (code, out, _) = run_kill(&["--version"]);
        assert_eq!(code, 0);
        assert!(out.contains("kill (wash)"));
    }
}
