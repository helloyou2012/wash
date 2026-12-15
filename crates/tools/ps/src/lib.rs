//! `ps` — report a snapshot of the current processes.
//!
//! Default output lists every visible process with the columns
//! `PID PPID USER STAT TIME COMMAND` (sorted by PID). Options:
//!
//! * `-e`, `-A`, `-x` — accepted; process selection always covers all
//!   visible processes.
//! * `-f` — full format: `USER PID PPID STIME TIME COMMAND`.
//! * `-l` — long format: `USER PID PPID PRI NI VSZ RSS STAT TIME COMMAND`.
//! * `-o FORMAT` — user-defined columns (`-o pid,ppid,comm` or space
//!   separated); `key=HEADER` overrides a column header, `key=` hides it.
//!   Supported keys: `pid ppid uid user gid stat state vsz rss pri ni time
//!   etime elapsed stime start tty comm ucmd args command cmd %cpu %mem`.
//! * `-p PID[,PID...]`, `--pid PID[,PID...]`, `--ppid PPID[,PPID...]` —
//!   select by PID/parent PID. If a selection filter matches nothing, `ps`
//!   prints nothing and exits 1.
//! * `-u USER`, `-U USER` — filter by user name or numeric uid.
//! * `-h`, `--no-headers`, `--no-heading` — suppress the header row.
//! * `--sort KEY` — sort by a column key (prefix `-` for descending).
//! * `-w`, `-ww` — accepted (output is never truncated).
//! * BSD-style `aux` / `ax` as the first argument — accepted; `aux` selects
//!   the user-oriented format with `%CPU`/`%MEM`.
//!
//! Platform backends:
//!
//! * Linux reads `/proc` directly (`/proc/<pid>/stat`, `status`, `cmdline`,
//!   `/proc/stat`, `/proc/meminfo`). No external process is spawned.
//! * macOS uses the ABI-stable system `/bin/ps` as the data source (two
//!   invocations: one for fixed columns + `comm`, one for `args`) and formats
//!   everything else in-process. `STIME` is reported as `-` there.
//! * Other Unix systems use a minimal `/bin/ps` fallback.
//! * Windows enumerates processes with `CreateToolhelp32Snapshot` /
//!   `Process32FirstW` / `Process32NextW` (PID, PPID, executable name).

use std::ffi::OsString;
use std::io::Write;

use wash_uucore::{ToolContext, ToolError, ToolResult, EXIT_FAILURE};

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct ProcessInfo {
    pid: i64,
    ppid: i64,
    uid: Option<u32>,
    gid: Option<u32>,
    user: String,
    stat: String,
    vsz_kb: u64,
    rss_kb: u64,
    pri: String,
    ni: String,
    cpu_time: String,
    cpu_secs: f64,
    etime: String,
    elapsed_secs: Option<u64>,
    start: String,
    tty: String,
    comm: String,
    args: String,
    cpu_pct: f64,
    mem_pct: f64,
}

impl ProcessInfo {
    fn command(&self) -> &str {
        if self.args.is_empty() {
            if self.comm.is_empty() {
                "?"
            } else {
                &self.comm
            }
        } else {
            &self.args
        }
    }
}

// ---------------------------------------------------------------------------
// Command-line options
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Opts {
    help: bool,
    version: bool,
    full: bool,
    long: bool,
    bsd_user: bool,
    no_headers: bool,
    formats: Vec<String>,
    pid_filter: Option<Vec<i64>>,
    ppid_filter: Option<Vec<i64>>,
    user_filter: Option<String>,
    sort: Option<String>,
}

const USAGE: &str = "Try 'ps --help' for more information.";

fn parse_opts(args: &[OsString]) -> Result<Opts, ToolError> {
    let mut opts = Opts::default();
    let mut i = 0;
    let mut end_of_options = false;
    let mut first = true;
    while i < args.len() {
        let arg = &args[i];
        let text = arg.to_string_lossy();
        if end_of_options {
            return Err(ToolError::usage(format!(
                "unexpected operand '{}'; {}",
                text, USAGE
            )));
        }
        if text == "--" {
            end_of_options = true;
            i += 1;
            continue;
        }
        if text.starts_with("--") {
            let body = &text[2..];
            let (name, inline) = match body.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (body, None),
            };
            let take_value = |i: &mut usize, name: &str| -> Result<String, ToolError> {
                if let Some(v) = inline.clone() {
                    return Ok(v);
                }
                *i += 1;
                args.get(*i)
                    .map(|v| v.to_string_lossy().into_owned())
                    .ok_or_else(|| {
                        ToolError::usage(format!("option '--{}' requires an argument; {}", name, USAGE))
                    })
            };
            match name {
                "help" => opts.help = true,
                "version" => opts.version = true,
                "no-headers" | "no-heading" => opts.no_headers = true,
                "pid" => {
                    let v = take_value(&mut i, "pid")?;
                    extend_pid_list(&mut opts.pid_filter, &v)?;
                }
                "ppid" => {
                    let v = take_value(&mut i, "ppid")?;
                    extend_pid_list(&mut opts.ppid_filter, &v)?;
                }
                "sort" => {
                    let v = take_value(&mut i, "sort")?;
                    opts.sort = Some(v);
                }
                "format" | "columns" => {
                    let v = take_value(&mut i, name)?;
                    opts.formats.push(v);
                }
                other => {
                    return Err(ToolError::usage(format!(
                        "unrecognized option '--{}'; {}",
                        other, USAGE
                    )));
                }
            }
            i += 1;
            continue;
        }
        if text.starts_with('-') && text.len() > 1 {
            let cluster: String = text[1..].to_string();
            let mut chars = cluster.char_indices();
            while let Some((idx, c)) = chars.next() {
                let rest = &cluster[idx + c.len_utf8()..];
                match c {
                    'e' | 'A' | 'x' | 'a' => {
                        // All processes are always listed; accepted for
                        // compatibility.
                    }
                    'f' => opts.full = true,
                    'l' => opts.long = true,
                    'h' => opts.no_headers = true,
                    'w' => {
                        // `-w` / `-ww`: output is never truncated.
                    }
                    'o' | 'p' | 'u' | 'U' => {
                        let value = if !rest.is_empty() {
                            rest.to_string()
                        } else {
                            i += 1;
                            args.get(i)
                                .map(|v| v.to_string_lossy().into_owned())
                                .ok_or_else(|| {
                                    ToolError::usage(format!(
                                        "option requires an argument -- '{}'; {}",
                                        c, USAGE
                                    ))
                                })?
                        };
                        match c {
                            'o' => opts.formats.push(value),
                            'p' => extend_pid_list(&mut opts.pid_filter, &value)?,
                            'u' | 'U' => opts.user_filter = Some(value),
                            _ => unreachable!(),
                        }
                        break;
                    }
                    other => {
                        return Err(ToolError::usage(format!(
                            "invalid option -- '{}'; {}",
                            other, USAGE
                        )));
                    }
                }
            }
            i += 1;
            first = false;
            continue;
        }
        // A bare word (no leading '-'): historically BSD-style flag clusters
        // such as `aux`. Only accepted as the first argument.
        if first && text.len() > 1 && text.chars().all(|c| "auxewflh".contains(c)) {
            for c in text.chars() {
                match c {
                    'a' | 'x' | 'e' => {}
                    'u' => opts.bsd_user = true,
                    'f' => opts.full = true,
                    'l' => opts.long = true,
                    'h' => opts.no_headers = true,
                    'w' => {}
                    _ => {}
                }
            }
            i += 1;
            first = false;
            continue;
        }
        return Err(ToolError::usage(format!(
            "unknown option '{}'; {}",
            text, USAGE
        )));
    }
    Ok(opts)
}

fn extend_pid_list(slot: &mut Option<Vec<i64>>, text: &str) -> Result<(), ToolError> {
    let list = slot.get_or_insert_with(Vec::new);
    for part in text.split(|c: char| c == ',' || c.is_whitespace()) {
        if part.is_empty() {
            continue;
        }
        let n: i64 = part
            .parse()
            .map_err(|_| ToolError::failure("error: process ID list syntax error"))?;
        if n < 0 {
            return Err(ToolError::failure("error: process ID list syntax error"));
        }
        list.push(n);
    }
    if list.is_empty() {
        return Err(ToolError::failure("error: process ID list syntax error"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Columns
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Column {
    /// Canonical value key used by [`cell_value`].
    key: &'static str,
    header: String,
    right: bool,
}

/// Resolve a user-supplied column name to `(canonical_key, default_header)`.
fn resolve_column_name(alias: &str) -> Option<(&'static str, &'static str)> {
    let lower = alias.to_ascii_lowercase();
    let info = match lower.as_str() {
        "pid" => ("pid", "PID"),
        "ppid" => ("ppid", "PPID"),
        "uid" => ("uid", "UID"),
        "user" => ("user", "USER"),
        "gid" => ("gid", "GID"),
        "stat" => ("stat", "STAT"),
        "state" => ("state", "S"),
        "vsz" => ("vsz", "VSZ"),
        "rss" => ("rss", "RSS"),
        "pri" => ("pri", "PRI"),
        "ni" => ("ni", "NI"),
        "time" => ("time", "TIME"),
        "etime" => ("etime", "ELAPSED"),
        "elapsed" => ("etime", "ELAPSED"),
        "stime" => ("start", "STIME"),
        "start" => ("start", "STARTED"),
        "tty" => ("tty", "TTY"),
        "comm" => ("comm", "COMMAND"),
        "ucmd" => ("comm", "CMD"),
        "args" => ("args", "COMMAND"),
        "command" => ("args", "COMMAND"),
        "cmd" => ("args", "CMD"),
        "%cpu" => ("cpu", "%CPU"),
        "%mem" => ("mem", "%MEM"),
        _ => return None,
    };
    Some(info)
}

fn column_is_right_aligned(key: &str) -> bool {
    matches!(key, "pid" | "ppid" | "uid" | "gid" | "vsz" | "rss" | "pri" | "ni" | "cpu" | "mem")
}

fn parse_format_list(formats: &[String]) -> Result<Vec<Column>, String> {
    let mut cols = Vec::new();
    for f in formats {
        for item in f.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()) {
            let (name, header_override) = match item.split_once('=') {
                Some((n, h)) => (n, Some(h)),
                None => (item, None),
            };
            let Some((key, default_header)) = resolve_column_name(name) else {
                return Err(format!("unknown user-defined format specifier \"{}\"", name));
            };
            let header = match header_override {
                Some(h) => h.to_string(),
                None => default_header.to_string(),
            };
            cols.push(Column {
                key,
                header,
                right: column_is_right_aligned(key),
            });
        }
    }
    if cols.is_empty() {
        return Err("empty format specification".to_string());
    }
    Ok(cols)
}

fn build_columns(opts: &Opts) -> Result<Vec<Column>, String> {
    if !opts.formats.is_empty() {
        return parse_format_list(&opts.formats);
    }
    let names: &[&str] = if opts.bsd_user {
        &["user", "pid", "%cpu", "%mem", "vsz", "rss", "tty", "stat", "start", "time", "args"]
    } else if opts.full {
        &["user", "pid", "ppid", "stime", "time", "args"]
    } else if opts.long {
        &["user", "pid", "ppid", "pri", "ni", "vsz", "rss", "stat", "time", "args"]
    } else {
        &["pid", "ppid", "user", "stat", "time", "args"]
    };
    let mut cols = Vec::new();
    for name in names {
        let (key, default_header) = resolve_column_name(name).expect("built-in column names are valid");
        cols.push(Column {
            key,
            header: default_header.to_string(),
            right: column_is_right_aligned(key),
        });
    }
    Ok(cols)
}

fn cell_value(p: &ProcessInfo, key: &str) -> String {
    match key {
        "pid" => p.pid.to_string(),
        "ppid" => p.ppid.to_string(),
        "uid" => p.uid.map(|u| u.to_string()).unwrap_or_else(|| "-".to_string()),
        "user" => {
            if p.user.is_empty() {
                p.uid.map(|u| u.to_string()).unwrap_or_else(|| "?".to_string())
            } else {
                p.user.clone()
            }
        }
        "gid" => p.gid.map(|g| g.to_string()).unwrap_or_else(|| "-".to_string()),
        "stat" => p.stat.clone(),
        "state" => p.stat.chars().take(1).collect(),
        "vsz" => p.vsz_kb.to_string(),
        "rss" => p.rss_kb.to_string(),
        "pri" => p.pri.clone(),
        "ni" => p.ni.clone(),
        "time" => p.cpu_time.clone(),
        "etime" => p.etime.clone(),
        "start" => p.start.clone(),
        "tty" => p.tty.clone(),
        "comm" => p.comm.clone(),
        "args" => p.command().to_string(),
        "cpu" => format!("{:.1}", p.cpu_pct),
        "mem" => format!("{:.1}", p.mem_pct),
        _ => "-".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let args = ctx.args.clone();
    let opts = parse_opts(&args)?;

    if opts.help {
        write_help(ctx.stdout)?;
        return Ok(());
    }
    if opts.version {
        writeln!(ctx.stdout, "ps (wash) {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let columns = match build_columns(&opts) {
        Ok(c) => c,
        Err(msg) => {
            let _ = writeln!(ctx.stderr, "ps: {}", msg);
            return Err(ToolError::reported(EXIT_FAILURE));
        }
    };

    // Resolve the -u/-U user filter to a uid before collecting processes.
    let uid_filter: Option<u32> = match &opts.user_filter {
        Some(spec) => match resolve_user_filter(spec) {
            Some(uid) => Some(uid),
            None => {
                let _ = writeln!(ctx.stderr, "ps: user '{}' does not exist", spec);
                return Err(ToolError::reported(EXIT_FAILURE));
            }
        },
        None => None,
    };

    // Validate the sort key early so an unknown key is reported even when
    // there are no rows.
    let sort_spec = match &opts.sort {
        Some(raw) => match parse_sort_key(raw) {
            Some(k) => Some(k),
            None => {
                let _ = writeln!(ctx.stderr, "ps: unknown sort specifier \"{}\"", raw);
                return Err(ToolError::reported(EXIT_FAILURE));
            }
        },
        None => None,
    };

    let mut rows = match collect_processes(ctx.fs) {
        Ok(rows) => rows,
        Err(msg) => {
            let _ = writeln!(ctx.stderr, "ps: {}", msg);
            return Err(ToolError::reported(EXIT_FAILURE));
        }
    };

    let mut had_selection = false;
    if let Some(pids) = &opts.pid_filter {
        had_selection = true;
        rows.retain(|p| pids.contains(&p.pid));
    }
    if let Some(ppids) = &opts.ppid_filter {
        had_selection = true;
        rows.retain(|p| ppids.contains(&p.ppid));
    }
    if let Some(uid) = uid_filter {
        had_selection = true;
        rows.retain(|p| p.uid == Some(uid));
    }

    // Default order is PID ascending.
    rows.sort_by_key(|p| p.pid);
    if let Some((key, descending)) = &sort_spec {
        sort_rows(&mut rows, key, *descending);
    }

    if rows.is_empty() && had_selection {
        // Selection matched nothing: report nothing and exit 1.
        return Err(ToolError::reported(EXIT_FAILURE));
    }

    let show_header = !opts.no_headers && columns.iter().any(|c| !c.header.is_empty());
    let table_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|p| columns.iter().map(|c| cell_value(p, c.key)).collect())
        .collect();

    // Compute column widths over the header and every cell.
    let mut widths: Vec<usize> = columns
        .iter()
        .map(|c| if show_header { c.header.chars().count() } else { 0 })
        .collect();
    for row in &table_rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }

    let mut out = String::new();
    if show_header {
        append_row(&mut out, &columns, &widths, &|c| c.header.clone());
    }
    for row in &table_rows {
        append_values(&mut out, &columns, &widths, row);
    }

    // A closed stdout (e.g. `ps | head`) is not an error worth reporting.
    if let Err(e) = ctx.stdout.write_all(out.as_bytes()).and_then(|()| ctx.stdout.flush()) {
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(e.into());
        }
    }
    Ok(())
}

fn append_row(
    out: &mut String,
    columns: &[Column],
    widths: &[usize],
    header: &dyn Fn(&Column) -> String,
) {
    let cells: Vec<String> = columns.iter().map(|c| header(c)).collect();
    append_values(out, columns, widths, &cells);
}

fn append_values(out: &mut String, columns: &[Column], widths: &[usize], cells: &[String]) {
    let last = columns.len().saturating_sub(1);
    for (i, col) in columns.iter().enumerate() {
        let cell = cells.get(i).map(String::as_str).unwrap_or("");
        if i == last {
            out.push_str(cell);
        } else {
            let width = widths[i];
            let pad = width.saturating_sub(cell.chars().count());
            if col.right {
                for _ in 0..pad {
                    out.push(' ');
                }
                out.push_str(cell);
            } else {
                out.push_str(cell);
                for _ in 0..pad {
                    out.push(' ');
                }
            }
            out.push(' ');
        }
    }
    out.push('\n');
}

fn parse_sort_key(raw: &str) -> Option<(String, bool)> {
    let (descending, name) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    let (key, _) = resolve_column_name(name)?;
    Some((key.to_string(), descending))
}

fn sort_rows(rows: &mut [ProcessInfo], key: &str, descending: bool) {
    use std::cmp::Ordering;
    let cmp = |a: &ProcessInfo, b: &ProcessInfo| -> Ordering {
        let order = match key {
            "pid" => a.pid.cmp(&b.pid),
            "ppid" => a.ppid.cmp(&b.ppid),
            "uid" => a.uid.cmp(&b.uid),
            "gid" => a.gid.cmp(&b.gid),
            "vsz" => a.vsz_kb.cmp(&b.vsz_kb),
            "rss" => a.rss_kb.cmp(&b.rss_kb),
            "cpu" => a.cpu_pct.partial_cmp(&b.cpu_pct).unwrap_or(Ordering::Equal),
            "mem" => a.mem_pct.partial_cmp(&b.mem_pct).unwrap_or(Ordering::Equal),
            "user" => cell_value(a, "user").cmp(&cell_value(b, "user")),
            "comm" => a.comm.cmp(&b.comm),
            "args" => a.command().cmp(b.command()),
            "stat" | "state" => a.stat.cmp(&b.stat),
            "time" => a.cpu_secs.partial_cmp(&b.cpu_secs).unwrap_or(Ordering::Equal),
            "etime" => a.elapsed_secs.cmp(&b.elapsed_secs),
            "start" => cell_value(a, "start").cmp(&cell_value(b, "start")),
            _ => Ordering::Equal,
        };
        if descending {
            order.reverse()
        } else {
            order
        }
    };
    rows.sort_by(cmp);
}

// ---------------------------------------------------------------------------
// Formatting helpers
// ---------------------------------------------------------------------------

fn format_cpu_time(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 {
        seconds as u64
    } else {
        0
    };
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

#[allow(dead_code)]
fn format_etime(seconds: u64) -> String {
    let days = seconds / 86_400;
    let rem = seconds % 86_400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    if days > 0 {
        format!("{}-{:02}:{:02}:{:02}", days, h, m, s)
    } else if h > 0 {
        format!("{:02}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

#[allow(dead_code)]
fn month_name(mon_zero_based: i32) -> &'static str {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    MONTHS
        .get(mon_zero_based.clamp(0, 11) as usize)
        .copied()
        .unwrap_or("???")
}

/// Format a Unix timestamp as `MonDD` (e.g. `Dec15`) in local time.
#[cfg(unix)]
#[allow(dead_code)]
fn format_start_time(epoch_secs: i64) -> String {
    unsafe {
        let t = epoch_secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return "-".to_string();
        }
        format!("{}{:02}", month_name(tm.tm_mon), tm.tm_mday)
    }
}

#[cfg(not(unix))]
fn format_start_time(_epoch_secs: i64) -> String {
    "-".to_string()
}

#[cfg(unix)]
#[allow(dead_code)]
fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// User lookup (Unix)
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn user_name_for_uid(uid: u32) -> Option<String> {
    let mut buf = vec![0i8; 1024];
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if result.is_null() {
                return None;
            }
            let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) };
            return Some(name.to_string_lossy().into_owned());
        }
        if rc == libc::ERANGE && buf.len() < (1 << 20) {
            let new_len = buf.len() * 2;
            buf.resize(new_len, 0);
            continue;
        }
        return None;
    }
}

#[cfg(unix)]
fn uid_for_user_name(name: &str) -> Option<u32> {
    let c_name = std::ffi::CString::new(name).ok()?;
    let mut buf = vec![0i8; 1024];
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwnam_r(
                c_name.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr() as *mut libc::c_char,
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if result.is_null() {
                return None;
            }
            return Some(pwd.pw_uid);
        }
        if rc == libc::ERANGE && buf.len() < (1 << 20) {
            let new_len = buf.len() * 2;
            buf.resize(new_len, 0);
            continue;
        }
        return None;
    }
}

#[cfg(not(unix))]
fn user_name_for_uid(_uid: u32) -> Option<String> {
    None
}

#[cfg(not(unix))]
fn uid_for_user_name(_name: &str) -> Option<u32> {
    None
}

fn resolve_user_filter(spec: &str) -> Option<u32> {
    if !spec.is_empty() && spec.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(uid) = spec.parse::<u32>() {
            return Some(uid);
        }
    }
    uid_for_user_name(spec)
}

// ---------------------------------------------------------------------------
// Linux backend: /proc
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod backend {
    use super::*;
    use std::io::Read;

    #[derive(Debug, Default, Clone)]
    pub(super) struct ProcStat {
        pub comm: String,
        pub state: char,
        pub ppid: i64,
        pub pgrp: i64,
        pub session: i64,
        pub tty_nr: i64,
        pub utime: u64,
        pub stime: u64,
        pub priority: i64,
        pub nice: i64,
        pub num_threads: i64,
        pub starttime: u64,
        pub vsize: u64,
        pub rss_pages: i64,
    }

    /// Parse the contents of `/proc/<pid>/stat`.
    ///
    /// The `comm` field is enclosed in parentheses and may itself contain
    /// spaces and parentheses, so it is located by the first `(` and the last
    /// `)`. Everything after `)` is numeric.
    pub(super) fn parse_proc_stat(content: &str) -> Option<ProcStat> {
        let open = content.find('(')?;
        let close = content.rfind(')')?;
        if close < open {
            return None;
        }
        let comm = content[open + 1..close].to_string();
        let rest = content[close + 1..].trim_start();
        let f: Vec<&str> = rest.split_whitespace().collect();
        // f[0] is field 3 (state); we need through field 24 (rss) => index 21.
        if f.len() < 22 {
            return None;
        }
        let num = |i: usize| -> Option<i64> { f.get(i)?.parse::<i64>().ok() };
        let unum = |i: usize| -> Option<u64> { f.get(i)?.parse::<u64>().ok() };
        Some(ProcStat {
            comm,
            state: f[0].chars().next().unwrap_or('?'),
            ppid: num(1)?,
            pgrp: num(2)?,
            session: num(3)?,
            tty_nr: num(4)?,
            utime: unum(11)?,
            stime: unum(12)?,
            priority: num(15)?,
            nice: num(16)?,
            num_threads: num(17)?,
            starttime: unum(19)?,
            vsize: unum(20)?,
            rss_pages: num(21)?,
        })
    }

    fn read_file_to_string(fs: &dyn wash_uucore::FileSystem, path: &str) -> Option<String> {
        let mut f = fs.open_read(std::path::Path::new(path)).ok()?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).ok()?;
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    fn clock_ticks() -> u64 {
        let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if v > 0 {
            v as u64
        } else {
            100
        }
    }

    fn page_size() -> u64 {
        let v = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if v > 0 {
            v as u64
        } else {
            4096
        }
    }

    fn boot_time(fs: &dyn wash_uucore::FileSystem) -> Option<i64> {
        let stat = read_file_to_string(fs, "/proc/stat")?;
        for line in stat.lines() {
            if let Some(rest) = line.strip_prefix("btime ") {
                if let Ok(v) = rest.trim().parse::<i64>() {
                    return Some(v);
                }
            }
        }
        None
    }

    fn mem_total_kb(fs: &dyn wash_uucore::FileSystem) -> Option<u64> {
        let meminfo = read_file_to_string(fs, "/proc/meminfo")?;
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let num = rest.trim().split_whitespace().next()?;
                return num.parse::<u64>().ok();
            }
        }
        None
    }

    /// `/proc/<pid>/cmdline` uses NUL separators and ends with one or more
    /// NUL bytes. Convert to a space-separated command line, preserving empty
    /// arguments as extra spaces, without a trailing space.
    fn cmdline_to_string(bytes: &[u8]) -> String {
        let end = match bytes.iter().rposition(|&b| b != 0) {
            Some(e) => e + 1,
            None => return String::new(),
        };
        let mut out = Vec::with_capacity(end);
        for &b in &bytes[..end] {
            out.push(if b == 0 { b' ' } else { b });
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn ids_from_status(fs: &dyn wash_uucore::FileSystem, pid: i64) -> (Option<u32>, Option<u32>) {
        let mut uid = None;
        let mut gid = None;
        if let Some(status) = read_file_to_string(fs, &format!("/proc/{}/status", pid)) {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("Uid:") {
                    let parts: Vec<&str> = rest.split_whitespace().collect();
                    // real, effective, saved, filesystem
                    uid = parts
                        .get(1)
                        .or_else(|| parts.first())
                        .and_then(|v| v.parse::<u32>().ok());
                } else if let Some(rest) = line.strip_prefix("Gid:") {
                    let parts: Vec<&str> = rest.split_whitespace().collect();
                    gid = parts
                        .get(1)
                        .or_else(|| parts.first())
                        .and_then(|v| v.parse::<u32>().ok());
                }
            }
        }
        (uid, gid)
    }

    fn format_tty(tty_nr: i64) -> String {
        if tty_nr == 0 {
            return "?".to_string();
        }
        // Linux dev_t encoding for tty_nr: major = bits 8..19, minor = bits
        // 0..7 plus bits 20..31.
        let dev = tty_nr as u64;
        let major = (dev >> 8) & 0xfff;
        let minor = (dev & 0xff) | ((dev >> 12) & 0xfff00);
        match major {
            136..=143 => format!("pts/{}", minor),
            4 => {
                if minor < 64 {
                    format!("tty{}", minor)
                } else {
                    format!("ttyS{}", minor - 64)
                }
            }
            _ => format!("{}:{}", major, minor),
        }
    }

    pub(super) fn collect(fs: &dyn wash_uucore::FileSystem) -> Result<Vec<ProcessInfo>, String> {
        let ticks = clock_ticks() as f64;
        let page = page_size();
        let btime = boot_time(fs);
        let now = now_unix_secs();
        let mem_total = mem_total_kb(fs);

        let entries = fs
            .read_dir(std::path::Path::new("/proc"))
            .map_err(|e| format!("cannot read /proc: {}", e))?;

        let mut out = Vec::new();
        for entry in entries {
            let name = entry.name.to_string_lossy();
            let Ok(pid) = name.parse::<i64>() else {
                continue;
            };
            let stat_text = match read_file_to_string(fs, &format!("/proc/{}/stat", pid)) {
                Some(s) => s,
                None => continue, // process vanished or unreadable
            };
            let Some(st) = parse_proc_stat(&stat_text) else {
                continue;
            };
            let (mut uid, mut gid) = ids_from_status(fs, pid);
            if uid.is_none() || gid.is_none() {
                if let Ok(md) = fs.metadata(std::path::Path::new(&format!("/proc/{}", pid))) {
                    if uid.is_none() {
                        uid = md.uid;
                    }
                    if gid.is_none() {
                        gid = md.gid;
                    }
                }
            }
            let cmdline = {
                let mut bytes = Vec::new();
                if let Ok(mut f) = fs.open_read(std::path::Path::new(&format!("/proc/{}/cmdline", pid))) {
                    let _ = f.read_to_end(&mut bytes);
                }
                cmdline_to_string(&bytes)
            };
            let args = if cmdline.is_empty() {
                format!("[{}]", st.comm)
            } else {
                cmdline
            };

            let cpu_secs = (st.utime + st.stime) as f64 / ticks;
            let elapsed = match btime {
                Some(bt) => {
                    let start_epoch = bt + (st.starttime as f64 / ticks) as i64;
                    let e = (now - start_epoch).max(0);
                    (Some(e as u64), Some(start_epoch))
                }
                None => (None, None),
            };
            let (etime, start) = match elapsed {
                (Some(e), Some(se)) => (format_etime(e), format_start_time(se)),
                _ => ("-".to_string(), "-".to_string()),
            };
            let cpu_pct = match elapsed {
                (Some(e), _) if e > 0 => cpu_secs / e as f64 * 100.0,
                _ => 0.0,
            };
            let rss_kb = if st.rss_pages > 0 {
                st.rss_pages as u64 * page / 1024
            } else {
                0
            };
            let mem_pct = match mem_total {
                Some(total) if total > 0 => rss_kb as f64 / total as f64 * 100.0,
                _ => 0.0,
            };
            let mut stat = st.state.to_string();
            if st.session == pid && pid > 0 {
                stat.push('s');
            }
            if st.num_threads > 1 {
                stat.push('l');
            }
            let user = match uid {
                Some(u) => user_name_for_uid(u).unwrap_or_else(|| u.to_string()),
                None => "?".to_string(),
            };
            out.push(ProcessInfo {
                pid,
                ppid: st.ppid,
                uid,
                gid,
                user,
                stat,
                vsz_kb: st.vsize / 1024,
                rss_kb,
                pri: st.priority.to_string(),
                ni: st.nice.to_string(),
                cpu_time: format_cpu_time(cpu_secs),
                cpu_secs,
                etime,
                elapsed_secs: elapsed.0,
                start,
                tty: format_tty(st.tty_nr),
                comm: st.comm,
                args,
                cpu_pct,
                mem_pct,
            });
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// macOS backend: system /bin/ps as the ABI-stable data source
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod backend {
    use super::*;
    use std::collections::HashMap;
    use std::process::Command;

    /// Run `/bin/ps` with the given arguments and return its stdout.
    fn run_ps(args: &[&str]) -> Result<String, String> {
        let output = Command::new("/bin/ps")
            .args(args)
            .output()
            .map_err(|e| format!("cannot execute /bin/ps: {}", e))?;
        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr);
            return Err(format!("/bin/ps failed: {}", err.trim()));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Normalize a `ps` TIME value (`M:SS.ss`, `H:MM:SS`) to `HH:MM:SS` and
    /// return the seconds too.
    pub(super) fn parse_cpu_field(text: &str) -> (String, f64) {
        let parts: Vec<&str> = text.trim().split(':').collect();
        let mut secs = 0.0;
        if parts.len() == 3 {
            let h: f64 = parts[0].parse().unwrap_or(0.0);
            let m: f64 = parts[1].parse().unwrap_or(0.0);
            let s: f64 = parts[2].parse().unwrap_or(0.0);
            secs = h * 3600.0 + m * 60.0 + s;
        } else if parts.len() == 2 {
            let m: f64 = parts[0].parse().unwrap_or(0.0);
            let s: f64 = parts[1].parse().unwrap_or(0.0);
            secs = m * 60.0 + s;
        } else if let Ok(s) = text.trim().parse::<f64>() {
            secs = s;
        }
        (format_cpu_time(secs), secs)
    }

    /// Parse an etime string (`MM:SS`, `HH:MM:SS`, `DD-HH:MM:SS`) to seconds.
    pub(super) fn parse_etime_field(text: &str) -> Option<u64> {
        let (days, rest) = match text.split_once('-') {
            Some((d, r)) => (d.parse::<u64>().ok()?, r),
            None => (0, text),
        };
        let parts: Vec<&str> = rest.split(':').collect();
        let nums: Vec<u64> = parts.iter().filter_map(|p| p.parse::<u64>().ok()).collect();
        if nums.len() != parts.len() {
            return None;
        }
        let secs = match nums.as_slice() {
            [m, s] => m * 60 + s,
            [h, m, s] => h * 3600 + m * 60 + s,
            _ => return None,
        };
        Some(days * 86_400 + secs)
    }

    /// Split a line into `n` whitespace-delimited leading fields plus the
    /// remainder (used for the final `comm` field, which may contain spaces).
    pub(super) fn split_leading_fields(line: &str, n: usize) -> Option<(Vec<&str>, &str)> {
        let mut fields = Vec::with_capacity(n);
        let mut rest = line.trim_start();
        for _ in 0..n {
            let end = rest.find(char::is_whitespace)?;
            fields.push(&rest[..end]);
            rest = rest[end..].trim_start();
        }
        Some((fields, rest))
    }

    pub(super) fn collect(_fs: &dyn wash_uucore::FileSystem) -> Result<Vec<ProcessInfo>, String> {
        // Invocation 1: fixed-width columns, with `comm` last so paths with
        // spaces remain intact.
        let table = run_ps(&[
            "-axww",
            "-o",
            "pid=,ppid=,uid=,gid=,stat=,vsz=,rss=,etime=,time=,tty=,comm=",
        ])?;
        // Invocation 2: arguments per pid. Failure here is non-fatal; we fall
        // back to `comm` as the command.
        let mut cmdlines: HashMap<i64, String> = HashMap::new();
        if let Ok(args_table) = run_ps(&["-axww", "-o", "pid=,args="]) {
            for line in args_table.lines() {
                let trimmed = line.trim_start();
                if let Some((pid_s, args)) = trimmed.split_once(char::is_whitespace) {
                    if let Ok(pid) = pid_s.parse::<i64>() {
                        cmdlines.insert(pid, args.trim().to_string());
                    }
                }
            }
        }

        let mut out = Vec::new();
        for line in table.lines() {
            let Some((f, comm)) = split_leading_fields(line, 10) else {
                continue;
            };
            let Ok(pid) = f[0].parse::<i64>() else {
                continue;
            };
            let ppid: i64 = f[1].parse().unwrap_or(0);
            let uid: Option<u32> = f[2].parse().ok();
            let gid: Option<u32> = f[3].parse().ok();
            let stat = f[4].to_string();
            let vsz_kb: u64 = f[5].parse().unwrap_or(0);
            let rss_kb: u64 = f[6].parse().unwrap_or(0);
            let etime_raw = f[7].to_string();
            let (cpu_time, cpu_secs) = parse_cpu_field(f[8]);
            let tty = match f[9] {
                "??" | "-" => "?".to_string(),
                other => other.to_string(),
            };
            let comm = comm.trim().to_string();
            let elapsed = parse_etime_field(&etime_raw);
            let cpu_pct = match elapsed {
                Some(e) if e > 0 => cpu_secs / e as f64 * 100.0,
                _ => 0.0,
            };
            let args = cmdlines
                .get(&pid)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| format!("[{}]", comm));
            let user = match uid {
                Some(u) => user_name_for_uid(u).unwrap_or_else(|| u.to_string()),
                None => "?".to_string(),
            };
            out.push(ProcessInfo {
                pid,
                ppid,
                uid,
                gid,
                user,
                stat,
                vsz_kb,
                rss_kb,
                pri: "-".to_string(),
                ni: "-".to_string(),
                cpu_time,
                cpu_secs,
                etime: etime_raw,
                elapsed_secs: elapsed,
                start: "-".to_string(), // not exposed by the /bin/ps invocation above
                tty,
                comm,
                args,
                cpu_pct,
                mem_pct: 0.0,
            });
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Other Unix fallback
// ---------------------------------------------------------------------------

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
mod backend {
    use super::*;
    use std::process::Command;

    pub(super) fn collect(_fs: &dyn wash_uucore::FileSystem) -> Result<Vec<ProcessInfo>, String> {
        let output = Command::new("/bin/ps")
            .args(["-e", "-o", "pid=,ppid=,uid=,stat=,comm="])
            .output()
            .map_err(|e| format!("cannot execute /bin/ps: {}", e))?;
        if !output.status.success() {
            return Err("/bin/ps failed".to_string());
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut out = Vec::new();
        for line in text.lines() {
            let mut parts = line.trim_start().splitn(5, char::is_whitespace);
            let (Some(pid), Some(ppid), Some(uid), Some(stat), Some(comm)) =
                (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Ok(pid) = pid.parse::<i64>() else {
                continue;
            };
            let uid: Option<u32> = uid.parse().ok();
            let comm = comm.trim().to_string();
            out.push(ProcessInfo {
                pid,
                ppid: ppid.parse().unwrap_or(0),
                uid,
                gid: None,
                user: uid
                    .map(|u| user_name_for_uid(u).unwrap_or_else(|| u.to_string()))
                    .unwrap_or_else(|| "?".to_string()),
                stat: stat.to_string(),
                vsz_kb: 0,
                rss_kb: 0,
                pri: "-".to_string(),
                ni: "-".to_string(),
                cpu_time: format_cpu_time(0.0),
                cpu_secs: 0.0,
                etime: "-".to_string(),
                elapsed_secs: None,
                start: "-".to_string(),
                tty: "?".to_string(),
                args: format!("[{}]", comm),
                comm,
                cpu_pct: 0.0,
                mem_pct: 0.0,
            });
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Windows backend
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod backend {
    use super::*;

    pub(super) fn collect(_fs: &dyn wash_uucore::FileSystem) -> Result<Vec<ProcessInfo>, String> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };

        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
            return Err(format!(
                "cannot create process snapshot: {}",
                std::io::Error::last_os_error()
            ));
        }
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut out = Vec::new();
        let mut ok = unsafe { Process32FirstW(snapshot, &mut entry) };
        while ok != 0 {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            out.push(ProcessInfo {
                pid: entry.th32ProcessID as i64,
                ppid: entry.th32ParentProcessID as i64,
                uid: None,
                gid: None,
                user: String::new(),
                stat: "?".to_string(),
                vsz_kb: 0,
                rss_kb: 0,
                pri: "-".to_string(),
                ni: "-".to_string(),
                cpu_time: format_cpu_time(0.0),
                cpu_secs: 0.0,
                etime: "-".to_string(),
                elapsed_secs: None,
                start: "-".to_string(),
                tty: "?".to_string(),
                args: name.clone(),
                comm: name,
                cpu_pct: 0.0,
                mem_pct: 0.0,
            });
            ok = unsafe { Process32NextW(snapshot, &mut entry) };
        }
        unsafe { CloseHandle(snapshot) };
        Ok(out)
    }
}

fn collect_processes(fs: &dyn wash_uucore::FileSystem) -> Result<Vec<ProcessInfo>, String> {
    backend::collect(fs)
}

// ---------------------------------------------------------------------------
// Help
// ---------------------------------------------------------------------------

fn write_help(w: &mut dyn Write) -> std::io::Result<()> {
    write!(
        w,
        "Usage: ps [OPTION]...\n\
Report a snapshot of the current processes.\n\n\
  -e, -A, -x           list all processes (default)\n\
  -f                   full-format listing (USER PID PPID STIME TIME COMMAND)\n\
  -l                   long format (includes PRI NI VSZ RSS)\n\
  -h, --no-headers     do not print a header row\n\
  -o FORMAT            user-defined format; comma or space separated list of\n\
                       keys, each optionally followed by =HEADER (empty HEADER\n\
                       suppresses that column's heading)\n\
  -p PIDLIST           select by PID (comma/space separated, repeatable)\n\
      --ppid PPIDLIST  select by parent PID\n\
  -u USER, -U USER     select by effective user name or uid\n\
  --sort KEY           sort by KEY (prefix - for descending)\n\
  -w, -ww              wide output (accepted; output is never truncated)\n\
      --help           display this help and exit\n\
      --version        output version information and exit\n\n\
Supported FORMAT keys:\n\
  pid ppid uid user gid stat state vsz rss pri ni time etime elapsed\n\
  stime start tty comm ucmd args command cmd %cpu %mem\n\n\
Exit status is 0 on success and 1 if a PID selection found no processes or\n\
an option/format was invalid.\n"
    )
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use wash_uucore::RealFs;

    fn run_ps(args: &[&str]) -> (i32, String, String) {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut stdin = Cursor::new(Vec::new());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let fs = RealFs::new();
        let cwd = std::env::current_dir().unwrap();
        let mut ctx = ToolContext {
            process_stdio: false,
            name: "ps",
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
                    let _ = writeln!(ctx.stderr, "ps: {}", message);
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
    fn formatters() {
        assert_eq!(format_cpu_time(0.0), "00:00:00");
        assert_eq!(format_cpu_time(5.7), "00:00:05");
        assert_eq!(format_cpu_time(65.0), "00:01:05");
        assert_eq!(format_cpu_time(3661.0), "01:01:01");
        assert_eq!(format_cpu_time(360000.0), "100:00:00");
        assert_eq!(format_cpu_time(-3.0), "00:00:00");

        assert_eq!(format_etime(0), "00:00");
        assert_eq!(format_etime(59), "00:59");
        assert_eq!(format_etime(60), "01:00");
        assert_eq!(format_etime(3599), "59:59");
        assert_eq!(format_etime(3600), "01:00:00");
        assert_eq!(format_etime(86_399), "23:59:59");
        assert_eq!(format_etime(86_400), "1-00:00:00");
        assert_eq!(format_etime(90_061), "1-01:01:01");
    }

    #[test]
    fn column_resolution_and_format_parsing() {
        assert_eq!(resolve_column_name("pid"), Some(("pid", "PID")));
        assert_eq!(resolve_column_name("COMMAND"), Some(("args", "COMMAND")));
        assert_eq!(resolve_column_name("ucmd"), Some(("comm", "CMD")));
        assert_eq!(resolve_column_name("elapsed"), Some(("etime", "ELAPSED")));
        assert_eq!(resolve_column_name("bogus"), None);

        let cols = parse_format_list(&["pid=,comm=,args".to_string()]).unwrap();
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0].key, "pid");
        assert_eq!(cols[0].header, "");
        assert!(cols[0].right);
        assert_eq!(cols[1].key, "comm");
        assert_eq!(cols[1].header, "");
        assert!(!cols[1].right);
        assert_eq!(cols[2].key, "args");
        assert_eq!(cols[2].header, "COMMAND");

        let cols = parse_format_list(&["pid=Process, args=CMD".to_string()]).unwrap();
        assert_eq!(cols[0].header, "Process");
        assert_eq!(cols[1].header, "CMD");

        let err = parse_format_list(&["pid,nope".to_string()]).unwrap_err();
        assert!(err.contains("unknown user-defined format specifier \"nope\""));

        let cols = parse_format_list(&["pid comm".to_string()]).unwrap();
        assert_eq!(cols.len(), 2);
    }

    #[test]
    fn default_and_short_format_columns() {
        let mk_names = |cols: &[Column]| -> Vec<String> {
            cols.iter().map(|c| c.header.clone()).collect()
        };
        let opts = Opts::default();
        assert_eq!(
            mk_names(&build_columns(&opts).unwrap()),
            vec!["PID", "PPID", "USER", "STAT", "TIME", "COMMAND"]
        );
        let opts = Opts {
            full: true,
            ..Opts::default()
        };
        assert_eq!(
            mk_names(&build_columns(&opts).unwrap()),
            vec!["USER", "PID", "PPID", "STIME", "TIME", "COMMAND"]
        );
        let opts = Opts {
            long: true,
            ..Opts::default()
        };
        assert_eq!(
            mk_names(&build_columns(&opts).unwrap()),
            vec!["USER", "PID", "PPID", "PRI", "NI", "VSZ", "RSS", "STAT", "TIME", "COMMAND"]
        );
        let opts = Opts {
            bsd_user: true,
            ..Opts::default()
        };
        assert_eq!(
            mk_names(&build_columns(&opts).unwrap()),
            vec!["USER", "PID", "%CPU", "%MEM", "VSZ", "RSS", "TTY", "STAT", "STARTED", "TIME", "COMMAND"]
        );
    }

    #[test]
    fn option_parsing() {
        let mk = |v: &[&str]| -> Vec<OsString> { v.iter().map(OsString::from).collect() };
        let o = parse_opts(&mk(&["-ef"])).unwrap();
        assert!(o.full);
        let o = parse_opts(&mk(&["-e", "-o", "pid,comm"])).unwrap();
        assert_eq!(o.formats, vec!["pid,comm"]);
        let o = parse_opts(&mk(&["-opid=", "--pid", "1,2", "--ppid=3", "-p4", "-u", "root", "--sort=-pid", "-ww", "--no-headers"])).unwrap();
        assert_eq!(o.formats, vec!["pid="]);
        assert_eq!(o.pid_filter, Some(vec![1, 2, 4]));
        assert_eq!(o.ppid_filter, Some(vec![3]));
        assert_eq!(o.user_filter.as_deref(), Some("root"));
        assert_eq!(o.sort.as_deref(), Some("-pid"));
        assert!(o.no_headers);
        assert!(o.formats.len() == 1);

        let o = parse_opts(&mk(&["aux"])).unwrap();
        assert!(o.bsd_user);

        assert_eq!(parse_opts(&mk(&["--bogus"])).unwrap_err().code, 2);
        assert_eq!(parse_opts(&mk(&["-Z"])).unwrap_err().code, 2);
        assert_eq!(parse_opts(&mk(&["-o"])).unwrap_err().code, 2);
        assert_eq!(parse_opts(&mk(&["-p", "1,x"])).unwrap_err().code, 1);
        assert_eq!(parse_opts(&mk(&["--pid=5"])).unwrap().pid_filter, Some(vec![5]));
    }

    #[test]
    fn own_process_appears_with_header() {
        let pid = std::process::id().to_string();
        let (code, out, err) = run_ps(&["-p", &pid]);
        assert_eq!(code, 0, "stderr: {}", err);
        let mut lines = out.lines();
        let header = lines.next().expect("header line");
        assert_eq!(
            header.split_whitespace().collect::<Vec<_>>(),
            vec!["PID", "PPID", "USER", "STAT", "TIME", "COMMAND"]
        );
        let row = lines.next().expect("process row");
        assert_eq!(row.split_whitespace().next(), Some(pid.as_str()), "row: {}", row);
        assert!(out.lines().count() == 2, "expected exactly header+row, got: {}", out);
    }

    #[test]
    fn no_headers_option() {
        let pid = std::process::id().to_string();
        let (code, out, err) = run_ps(&["-p", &pid, "--no-headers"]);
        assert_eq!(code, 0, "stderr: {}", err);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1, "output: {}", out);
        assert_eq!(lines[0].split_whitespace().next(), Some(pid.as_str()));
        assert!(!out.contains("PID"));

        let (code, out, _) = run_ps(&["-p", &pid, "-h"]);
        assert_eq!(code, 0);
        assert_eq!(out.lines().count(), 1);
    }

    #[test]
    fn custom_format_with_empty_headers_has_no_header_row() {
        let pid = std::process::id().to_string();
        let (code, out, err) = run_ps(&["-p", &pid, "-o", "pid=,ppid="]);
        assert_eq!(code, 0, "stderr: {}", err);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 1, "output: {}", out);
        let fields: Vec<&str> = lines[0].split_whitespace().collect();
        assert_eq!(fields.len(), 2, "row: {}", lines[0]);
        assert_eq!(fields[0], pid);
        assert!(fields[1].parse::<u64>().is_ok());
        assert!(!out.contains("PID"));

        // Mixed: one explicit header, one default.
        let (code, out, _) = run_ps(&["-p", &pid, "-o", "pid=N,comm"]);
        assert_eq!(code, 0);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2, "output: {}", out);
        assert_eq!(lines[0].split_whitespace().take(2).collect::<Vec<_>>(), vec!["N", "COMMAND"]);
        assert_eq!(lines[1].split_whitespace().next(), Some(pid.as_str()));
    }

    #[test]
    fn unknown_format_is_exit_one() {
        let (code, out, err) = run_ps(&["-o", "pid,bogus"]);
        assert_eq!(code, 1);
        assert!(out.is_empty());
        assert!(
            err.contains("unknown user-defined format specifier \"bogus\""),
            "stderr: {}",
            err
        );
    }

    #[test]
    fn nonexistent_pid_selection_exits_one_without_output() {
        // A pid that is not in use and is outside typical pid ranges.
        let (code, out, err) = run_ps(&["-p", "4194303"]);
        assert_eq!(code, 1, "stderr: {}", err);
        assert!(out.is_empty(), "stdout: {}", out);
    }

    #[test]
    fn unknown_sort_key_and_user_errors() {
        let (code, _, err) = run_ps(&["--sort=nonsense"]);
        assert_eq!(code, 1);
        assert!(err.contains("unknown sort specifier \"nonsense\""), "stderr: {}", err);
        let (code, _, err) = run_ps(&["-u", "no-such-user-wash-xyz"]);
        assert_eq!(code, 1);
        assert!(err.contains("user 'no-such-user-wash-xyz' does not exist"), "stderr: {}", err);
    }

    #[test]
    fn default_listing_is_sorted_by_pid() {
        let (code, out, err) = run_ps(&[]);
        assert_eq!(code, 0, "stderr: {}", err);
        let mut lines = out.lines();
        let header = lines.next().unwrap();
        assert_eq!(
            header.split_whitespace().collect::<Vec<_>>(),
            vec!["PID", "PPID", "USER", "STAT", "TIME", "COMMAND"]
        );
        let pids: Vec<i64> = lines
            .map(|l| {
                l.split_whitespace()
                    .next()
                    .and_then(|p| p.parse::<i64>().ok())
                    .expect("ps row must start with a numeric PID")
            })
            .collect();
        assert!(!pids.is_empty());
        let mut sorted = pids.clone();
        sorted.sort();
        assert_eq!(pids, sorted);
        assert!(pids.contains(&(std::process::id() as i64)));
    }

    #[test]
    fn full_long_and_bsd_formats() {
        let pid = std::process::id().to_string();
        let (code, out, err) = run_ps(&["-f", "-p", &pid]);
        assert_eq!(code, 0, "stderr: {}", err);
        let header = out.lines().next().unwrap();
        assert_eq!(
            header.split_whitespace().collect::<Vec<_>>(),
            vec!["USER", "PID", "PPID", "STIME", "TIME", "COMMAND"]
        );
        let (code, out, err) = run_ps(&["-l", "-p", &pid]);
        assert_eq!(code, 0, "stderr: {}", err);
        let header = out.lines().next().unwrap();
        assert_eq!(
            header.split_whitespace().collect::<Vec<_>>(),
            vec!["USER", "PID", "PPID", "PRI", "NI", "VSZ", "RSS", "STAT", "TIME", "COMMAND"]
        );
        let (code, out, err) = run_ps(&["aux"]);
        assert_eq!(code, 0, "stderr: {}", err);
        let header = out.lines().next().unwrap();
        assert_eq!(
            header.split_whitespace().collect::<Vec<_>>(),
            vec!["USER", "PID", "%CPU", "%MEM", "VSZ", "RSS", "TTY", "STAT", "STARTED", "TIME", "COMMAND"]
        );
    }

    #[test]
    fn args_and_command_columns_include_program() {
        let pid = std::process::id().to_string();
        let (code, out, err) = run_ps(&["-p", &pid, "-o", "pid=,args="]);
        assert_eq!(code, 0, "stderr: {}", err);
        assert!(out.contains(&pid));
        assert!(out.contains("ps"), "output: {}", out);
    }

    #[test]
    fn sort_descending_and_help_version() {
        let pid = std::process::id().to_string();
        let (code, out, err) = run_ps(&["-p", &pid, "--sort=-pid", "-o", "pid="]);
        assert_eq!(code, 0, "stderr: {}", err);
        assert_eq!(out.trim(), pid);

        let (code, out, _) = run_ps(&["--help"]);
        assert_eq!(code, 0);
        assert!(out.contains("Usage: ps"));
        let (code, out, _) = run_ps(&["--version"]);
        assert_eq!(code, 0);
        assert!(out.contains("ps (wash)"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_stat_parser_handles_tricky_comm() {
        // comm contains both a space and parentheses.
        let sample = "1234 (my (odd) proc) S 1 1234 1234 34816 1234 4194304 100 0 0 0 \
                      11 22 0 0 20 0 3 0 12345 104857600 512 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0";
        let st = backend::parse_proc_stat(sample).unwrap();
        assert_eq!(st.comm, "my (odd) proc");
        assert_eq!(st.state, 'S');
        assert_eq!(st.ppid, 1);
        assert_eq!(st.pgrp, 1234);
        assert_eq!(st.session, 1234);
        assert_eq!(st.tty_nr, 34816);
        assert_eq!(st.utime, 11);
        assert_eq!(st.stime, 22);
        assert_eq!(st.priority, 20);
        assert_eq!(st.nice, 0);
        assert_eq!(st.num_threads, 3);
        assert_eq!(st.starttime, 12345);
        assert_eq!(st.vsize, 104_857_600);
        assert_eq!(st.rss_pages, 512);
        assert!(backend::parse_proc_stat("garbage").is_none());
        assert!(backend::parse_proc_stat("1 (x) R 1 2").is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_cmdline_conversion() {
        assert_eq!(backend::cmdline_to_string(b"ls\0-l\0/tmp\0\0\0"), "ls -l /tmp");
        assert_eq!(backend::cmdline_to_string(b"\0\0"), "");
        assert_eq!(backend::cmdline_to_string(b"a\0\0b\0"), "a  b");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_field_parsers() {
        assert_eq!(backend::parse_cpu_field("0:00.01").0, "00:00:00");
        assert_eq!(backend::parse_cpu_field("1:05.50").0, "00:01:05");
        assert_eq!(backend::parse_cpu_field("2:03:04").0, "02:03:04");
        assert_eq!(backend::parse_etime_field("05:09"), Some(309));
        assert_eq!(backend::parse_etime_field("01:05:09"), Some(3909));
        assert_eq!(backend::parse_etime_field("2-01:00:00"), Some(2 * 86_400 + 3600));
        assert_eq!(backend::parse_etime_field("garbage"), None);
        let (fields, rest) =
            backend::split_leading_fields("  1 0 501 20 Ss 123 456 01:02 0:00.01 ttys000 /Applications/My App", 10)
                .unwrap();
        assert_eq!(fields.len(), 10);
        assert_eq!(fields[0], "1");
        assert_eq!(fields[9], "ttys000");
        assert_eq!(rest, "/Applications/My App");
    }
}
