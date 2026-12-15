//! `sleep` — delay for a specified amount of time.
//!
//! Each operand is a floating-point number of seconds with an optional
//! single-letter unit suffix:
//!
//! * `s` — seconds (the default)
//! * `m` — minutes (60 s)
//! * `h` — hours (3600 s)
//! * `d` — days (86400 s)
//!
//! Multiple operands are summed, matching GNU `sleep`. The sleep itself is
//! deadline-based: interrupted waits (`EINTR` on Unix) resume until the full
//! interval has elapsed, and the process never sleeps longer than requested
//! because of scheduling drift from previous iterations.

use std::io::Write;
use std::time::{Duration, Instant};

use wash_uucore::{ToolContext, ToolError, ToolResult};

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    // Only `--help`, `--version` and `--` are options. Negative durations
    // such as `-5` are treated as (invalid) operands, matching GNU sleep,
    // rather than as unknown options.
    let mut operands: Vec<&std::ffi::OsString> = Vec::new();
    let mut end_of_options = false;
    for arg in &ctx.args {
        let text = arg.to_string_lossy();
        if !end_of_options {
            match text.as_ref() {
                "--" => {
                    end_of_options = true;
                    continue;
                }
                "--help" => {
                    write_help(ctx.stdout)?;
                    return Ok(());
                }
                "--version" => {
                    writeln!(ctx.stdout, "sleep (wash) {}", env!("CARGO_PKG_VERSION"))?;
                    return Ok(());
                }
                _ => {}
            }
        }
        operands.push(arg);
    }

    if operands.is_empty() {
        return Err(ToolError::usage("missing operand"));
    }

    let mut total = Duration::ZERO;
    for operand in operands {
        let text = operand.to_string_lossy();
        let d = parse_duration(&text)
            .map_err(|_| ToolError::failure(format!("invalid time interval '{}'", text)))?;
        total = total
            .checked_add(d)
            .ok_or_else(|| ToolError::failure(format!("time interval '{}' is too large", text)))?;
    }

    sleep_for(total);
    ctx.stdout.flush()?;
    Ok(())
}

/// Parse a single duration operand into a [`Duration`].
///
/// Returns `Err(())` for empty strings, negative values, non-finite numbers
/// (`inf`, `nan`), unknown suffixes and values that overflow `Duration`.
fn parse_duration(text: &str) -> Result<Duration, ()> {
    if text.is_empty() {
        return Err(());
    }
    let bytes = text.as_bytes();
    let (number, multiplier) = match bytes.last() {
        Some(b's') => (&text[..text.len() - 1], 1.0),
        Some(b'm') => (&text[..text.len() - 1], 60.0),
        Some(b'h') => (&text[..text.len() - 1], 60.0 * 60.0),
        Some(b'd') => (&text[..text.len() - 1], 60.0 * 60.0 * 24.0),
        _ => (text, 1.0),
    };
    if number.is_empty() {
        return Err(());
    }
    // Reject things `f64::from_str` accepts but `sleep` must not: surrounding
    // whitespace, `NaN`, and infinities.
    if number.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(());
    }
    let value: f64 = number.parse().map_err(|_| ())?;
    if !value.is_finite() || value < 0.0 {
        return Err(());
    }
    let seconds = value * multiplier;
    if !seconds.is_finite() {
        return Err(());
    }
    Duration::try_from_secs_f64(seconds).map_err(|_| ())
}

/// Sleep until `duration` has elapsed since this call, resuming after signals.
fn sleep_for(duration: Duration) {
    if duration.is_zero() {
        return;
    }
    let deadline = Instant::now() + duration;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline - now;
        #[cfg(unix)]
        {
            let ts = duration_to_timespec(remaining);
            let rc = unsafe { libc::nanosleep(&ts, std::ptr::null_mut()) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    // Unexpected failure (cannot happen for valid timespecs);
                    // fall back to a standard sleep so we do not spin.
                    std::thread::sleep(remaining);
                }
            }
        }
        #[cfg(not(unix))]
        {
            std::thread::sleep(remaining);
        }
    }
}

#[cfg(unix)]
fn duration_to_timespec(d: Duration) -> libc::timespec {
    libc::timespec {
        tv_sec: d.as_secs().min(libc::time_t::MAX as u64) as libc::time_t,
        tv_nsec: d.subsec_nanos() as libc::c_long,
    }
}

fn write_help(w: &mut dyn Write) -> std::io::Result<()> {
    write!(
        w,
        "Usage: sleep NUMBER[SUFFIX]...\n\
Pause for NUMBER seconds. SUFFIX may be 's' for seconds (the default),\n\
'm' for minutes, 'h' for hours or 'd' for days. NUMBER may be a floating\n\
point number. Given two or more arguments, pause for the amount of time\n\
specified by the sum of their values.\n\n\
      --help       display this help and exit\n\
      --version    output version information and exit\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::io::Cursor;
    use std::path::PathBuf;
    use wash_uucore::RealFs;

    fn run_sleep(args: &[&str]) -> (i32, String, String) {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut stdin = Cursor::new(Vec::new());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let fs = RealFs::new();
        let cwd: PathBuf = std::env::current_dir().unwrap();
        let mut ctx = ToolContext {
            process_stdio: false,
            name: "sleep",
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
            Err(ToolError { code, .. }) => code,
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
    fn parses_plain_and_suffixed_durations() {
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("1").unwrap(), Duration::from_secs(1));
        assert_eq!(parse_duration("1.5").unwrap(), Duration::from_millis(1500));
        assert_eq!(parse_duration(".25").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("2s").unwrap(), Duration::from_secs(2));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_duration("1d").unwrap(), Duration::from_secs(86400));
        assert_eq!(parse_duration("0.5m").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("1e-3").unwrap(), Duration::from_millis(1));
    }

    #[test]
    fn rejects_invalid_durations() {
        for bad in [
            "", "s", "m", "-1", "-1s", "+inf", "inf", "infinity", "nan", "NaN", "1x", "1ss",
            "1 s", " 1", "1 ", "abc", "1.2.3", "--1", "1e999",
        ] {
            assert!(parse_duration(bad).is_err(), "expected {:?} to be rejected", bad);
        }
    }

    #[test]
    fn zero_duration_succeeds_without_sleeping() {
        let (code, out, _err) = run_sleep(&["0"]);
        assert_eq!(code, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn sums_multiple_operands() {
        let start = Instant::now();
        let (code, _out, _err) = run_sleep(&["0.01", "0.01"]);
        let elapsed = start.elapsed();
        assert_eq!(code, 0);
        assert!(elapsed >= Duration::from_millis(18), "elapsed = {:?}", elapsed);
        assert!(elapsed < Duration::from_secs(5), "elapsed = {:?}", elapsed);
    }

    #[test]
    fn fractional_sleep_waits_at_least_requested() {
        let start = Instant::now();
        let (code, _out, _err) = run_sleep(&["0.02s"]);
        let elapsed = start.elapsed();
        assert_eq!(code, 0);
        assert!(elapsed >= Duration::from_millis(19), "elapsed = {:?}", elapsed);
    }

    #[test]
    fn missing_operand_is_usage_error() {
        let (code, _out, _err) = run_sleep(&[]);
        assert_eq!(code, 2);
    }

    #[test]
    fn invalid_interval_is_exit_one() {
        let (code, _out, _err) = run_sleep(&["tomorrow"]);
        assert_eq!(code, 1);
        let (code, _out, _err) = run_sleep(&["-5"]);
        assert_eq!(code, 1);
    }

    #[test]
    fn help_and_version() {
        let (code, out, _) = run_sleep(&["--help"]);
        assert_eq!(code, 0);
        assert!(out.contains("Usage: sleep"));
        let (code, out, _) = run_sleep(&["--version"]);
        assert_eq!(code, 0);
        assert!(out.contains("sleep (wash)"));
    }
}
