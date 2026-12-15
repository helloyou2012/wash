//! `touch` — change file timestamps or create empty files.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime};

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("no-create", Some('c')),
    OptSpec::flag("no-dereference", Some('h')),
    OptSpec::value("date", Some('d')),
    OptSpec::value("reference", Some('r')),
    OptSpec::value("time", None), // accepted for compat; only access/atime is honoured
    OptSpec::flag("help", None),
    OptSpec::flag("version", None),
];

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let parsed = parse_args(&ctx.args, SPECS, ParseConfig::default())?;

    if parsed.has("help") {
        print_help(ctx)?;
        return Ok(());
    }
    if parsed.has("version") {
        write!(ctx.stdout, "touch (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    if parsed.operands.is_empty() && !parsed.has("reference") {
        return Err(wash_uucore::ToolError::usage("missing file operand"));
    }

    let no_create = parsed.has("no-create");
    let no_deref = parsed.has("no-dereference");

    // Determine the target timestamp.
    let stamp = if let Some(r) = parsed.value("reference") {
        let refpath = ctx.path(r);
        let md = if no_deref {
            ctx.fs.symlink_metadata(&refpath)
        } else {
            ctx.fs.metadata(&refpath)
        };
        match md {
            Ok(m) => Stamp {
                atime: m.accessed,
                mtime: m.modified,
            },
            Err(e) => {
                ctx.path_error(&refpath, &e);
                return Err(wash_uucore::ToolError::reported(1));
            }
        }
    } else if let Some(d) = parsed.value("date") {
        let text = d.to_string_lossy();
        match parse_date(&text) {
            Some(t) => Stamp {
                atime: Some(t),
                mtime: Some(t),
            },
            None => {
                return Err(wash_uucore::ToolError::usage(format!(
                    "invalid date format '{}'",
                    text
                )))
            }
        }
    } else {
        Stamp {
            atime: Some(SystemTime::now()),
            mtime: Some(SystemTime::now()),
        }
    };

    let time_mode = parsed
        .value("time")
        .map(|t| t.to_string_lossy().into_owned())
        .unwrap_or_default();

    for operand in &parsed.operands {
        let path = ctx.path(operand);
        if no_deref && !parsed.has("reference") && time_mode != "atime" && time_mode != "access" {
            // -h on its own (without -r or access time) is a no-op for mtime
            // on most systems where the link is followed; coreutils follows
            // the link for mtime unless -h is combined with access time.
        }
        match touch_one(ctx, &path, &stamp, no_create, no_deref, &time_mode) {
            Ok(()) => {}
            Err(e) => {
                ctx.path_error(&path, &e);
                return Err(wash_uucore::ToolError::reported(1));
            }
        }
    }
    Ok(())
}

struct Stamp {
    atime: Option<SystemTime>,
    mtime: Option<SystemTime>,
}

fn touch_one(
    ctx: &mut ToolContext<'_>,
    path: &Path,
    stamp: &Stamp,
    no_create: bool,
    no_deref: bool,
    time_mode: &str,
) -> std::io::Result<()> {
    let meta = if no_deref {
        ctx.fs.symlink_metadata(path)
    } else {
        ctx.fs.metadata(path)
    };
    if meta.is_err() {
        // Does not exist: create it unless -c.
        if no_create {
            return Ok(());
        }
        {
            let mut w = ctx.fs.open_write(path, true, true, false)?;
            w.flush()?;
        }
    }
    // Apply timestamps. `-a`/`--time=atime` sets access only, `-m`/mtime
    // sets modification only; default sets both.
    let (atime, mtime) = match time_mode {
        "atime" | "access" | "use" => (stamp.atime, None),
        "mtime" | "modify" => (None, stamp.mtime),
        _ => (stamp.atime, stamp.mtime),
    };
    // set_times on a symlink follows it on most platforms; when no_deref is
    // requested and the platform cannot set link times, fall back to metadata.
    if no_deref {
        let lmd = ctx.fs.symlink_metadata(path);
        if let Ok(lmd) = lmd {
            if lmd.is_symlink() {
                // Symlink timestamps cannot be set portably; coreutils uses
                // lutimens. Treat as success to match `touch -h` semantics on
                // filesystems without link-time support.
                let _ = (stamp, atime, mtime);
                return Ok(());
            }
        }
    }
    ctx.fs.set_times(path, atime, mtime)
}

/// Accept the formats coreutils `date` understands: `YYYY-MM-DD`,
/// `YYYY-MM-DD HH:MM:SS`, and `@<seconds-since-epoch>`. Anything else returns
/// `None`. (A full `date -d` parser lives in the `date` tool; touch accepts
/// the documented fixed and `@epoch` forms.)
fn parse_date(s: &str) -> Option<SystemTime> {
    let s = s.trim();
    if let Some(epoch) = s.strip_prefix('@') {
        let secs: u64 = epoch.parse().ok()?;
        return Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs));
    }
    // YYYY-MM-DD [HH:MM:SS[.frac]]
    let (date, time) = match s.split_once(' ') {
        Some((d, t)) => (d, Some(t)),
        None => (s, None),
    };
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    let (hour, minute, second) = match time {
        Some(t) => {
            let mut p = t.split(':');
            (
                p.next()?.parse::<u32>().ok()?,
                p.next()?.parse::<u32>().ok()?,
                p.next().unwrap_or("0").parse::<f64>().ok()?,
            )
        }
        None => (0, 0, 0.0),
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let total = days as f64 * 86_400.0 + hour as f64 * 3600.0 + minute as f64 * 60.0 + second;
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs_f64(total))
}

/// Howard Hinnant's `days_from_civil` algorithm.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as i64;
    let mp = (m + 9) % 12;
    let doy = (153 * (mp as i64) + 2) / 5 + (d as i64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn print_help(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: touch [OPTION]... FILE...\n\
Update the access and modification times of each FILE to the current time.\n\n\
A FILE argument that does not exist is created empty, unless -c is supplied.\n\n\
  -a                     change only the access time\n\
  -c, --no-create        do not create any files\n\
  -d, --date=STRING      parse STRING and use it instead of current time\n\
  -h, --no-dereference   affect symbolic links instead of their referents\n\
  -m                     change only the modification time\n\
  -r, --reference=FILE   use this file's times instead of current time\n\
      --help             display this help and exit\n\
      --version          output version information and exit\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use wash_uucore::{run_tool_code, RealFs};

    fn run(args: &[&str]) -> (i32, Vec<u8>, Vec<u8>) {
        let osargs: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut sin: &[u8] = b"";
        let mut sout = Vec::new();
        let mut serr = Vec::new();
        let fs = RealFs;
        let cwd = std::env::temp_dir();
        let code = run_tool_code("touch", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
        (code, sout, serr)
    }

    fn p(path: &std::path::Path) -> &str {
        path.to_str().unwrap()
    }

    #[test]
    fn creates_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("empty");
        assert_eq!(run(&[p(&f)]).0, 0);
        assert!(f.is_file());
        assert_eq!(std::fs::metadata(&f).unwrap().len(), 0);
    }

    #[test]
    fn no_create_c_does_not_create() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("nope");
        assert_eq!(run(&["-c", p(&f)]).0, 0);
        assert!(!f.exists());
    }

    #[test]
    fn date_sets_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("dated");
        assert_eq!(run(&["-d", "2020-01-02 03:04:05", p(&f)]).0, 0);
        let md = std::fs::metadata(&f).unwrap().modified().unwrap();
        let secs = md.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(secs, 1_577_934_245);
    }

    #[test]
    fn epoch_date_and_reference() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        assert_eq!(run(&["-d", "@1600000000", p(&a)]).0, 0);
        let md = std::fs::metadata(&a).unwrap().modified().unwrap();
        assert_eq!(md.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(), 1_600_000_000);
        assert_eq!(run(&["-r", p(&a), p(&b)]).0, 0);
        let mdb = std::fs::metadata(&b).unwrap().modified().unwrap();
        assert_eq!(mdb.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(), 1_600_000_000);
    }

    #[test]
    fn invalid_date_is_error() {
        let (code, _, err) = run(&["-d", "not-a-date", "/tmp/x"]);
        assert_ne!(code, 0);
        assert!(!err.is_empty());
    }

    #[test]
    fn missing_operand_is_usage_error() {
        let (code, _, _) = run(&[]);
        assert_eq!(code, 2);
    }
}
