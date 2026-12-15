//! `which` — locate a command in `PATH`.
//!
//! Searches the `PATH` from the tool's environment snapshot (never the
//! process environment, so the shell can invoke this in-process with its own
//! exported variables) and prints the matching executable path(s).
//!
//! Unlike `command -v`, `which` always prints an absolute path to a regular
//! executable file. With `-a` every match is printed in `PATH` order; without
//! it only the first match is printed. Names containing a path separator are
//! resolved directly instead of searching `PATH`.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolError, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("all", Some('a')),
    OptSpec::flag("silent", Some('s')),
    // Accepted for compatibility with other `which` implementations; has no
    // effect because aliases are a shell feature, not an executable on disk.
    OptSpec::flag("read-alias", Some('p')),
    OptSpec::flag("skip-aliases", Some('i')),
    OptSpec::flag("help", None),
    OptSpec::flag("version", None),
];

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let parsed = parse_args(&ctx.args, SPECS, ParseConfig::default())?;

    if parsed.has("help") {
        write_help(ctx.stdout)?;
        return Ok(());
    }
    if parsed.has("version") {
        writeln!(ctx.stdout, "which (wash) {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    if parsed.operands.is_empty() {
        return Err(ToolError::usage("missing operand"));
    }

    let all = parsed.has("all");
    let silent = parsed.has("silent");
    let path_var = ctx.getenv("PATH").map(OsStr::to_os_string);
    let pathext = ctx.getenv("PATHEXT").map(OsStr::to_os_string);
    let cwd = ctx.cwd.clone();
    let fs = ctx.fs;

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut missing_any = false;

    for operand in &parsed.operands {
        let name_display = operand.to_string_lossy();
        let matches = find_all(
            operand,
            path_var.as_deref(),
            pathext.as_deref(),
            &cwd,
            fs,
            all,
        );
        if matches.is_empty() {
            missing_any = true;
            if !silent {
                let path_text = path_var
                    .as_deref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let _ = writeln!(stderr, "which: no {} in ({})", name_display, path_text);
            }
        } else if !silent {
            for m in matches {
                let _ = writeln!(stdout, "{}", m.display());
            }
        }
    }

    ctx.stdout.write_all(&stdout)?;
    ctx.stderr.write_all(&stderr)?;
    ctx.stdout.flush()?;
    ctx.stderr.flush()?;

    if missing_any {
        return Err(ToolError::reported(1));
    }
    Ok(())
}

/// Find all executable matches for `name` along `path_var` (or just the first
/// when `all` is false). Returned paths are absolute when the search directory
/// was absolute or relative to `cwd`, in `PATH` order.
fn find_all(
    name: &OsStr,
    path_var: Option<&OsStr>,
    pathext: Option<&OsStr>,
    cwd: &Path,
    fs: &dyn wash_uucore::FileSystem,
    all: bool,
) -> Vec<PathBuf> {
    let Some(prog) = name.to_str() else {
        // Non-UTF-8 names cannot be validated reliably across platforms; try
        // the raw name directly against the filesystem.
        return find_direct_path(name, cwd, pathext, fs, all);
    };
    if prog.is_empty() {
        return Vec::new();
    }
    let has_sep = prog.contains('/') || (cfg!(windows) && prog.contains('\\'));
    if has_sep {
        return find_direct_path(name, cwd, pathext, fs, all);
    }
    let Some(path_var) = path_var else {
        return Vec::new();
    };
    let sep = if cfg!(windows) { ';' } else { ':' };
    let path_text = path_var.to_string_lossy();
    let mut results = Vec::new();
    for dir in path_text.split(sep) {
        let base_dir = if dir.is_empty() {
            cwd.to_path_buf()
        } else {
            let p = PathBuf::from(wash_uucore::resolve_cli_path(Path::new(dir)));
            if p.is_absolute() {
                p
            } else {
                cwd.join(p)
            }
        };
        let base = base_dir.join(prog);
        for candidate in candidates_with_ext(base, pathext) {
            if is_executable_file(&candidate, fs) {
                results.push(candidate);
                if !all {
                    return results;
                }
            }
        }
    }
    // With -a, duplicate PATH entries can produce duplicate paths; GNU which
    // prints each as it walks PATH, so duplicates are preserved.
    results
}

fn find_direct_path(
    name: &OsStr,
    cwd: &Path,
    pathext: Option<&OsStr>,
    fs: &dyn wash_uucore::FileSystem,
    all: bool,
) -> Vec<PathBuf> {
    let path = Path::new(name);
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut results = Vec::new();
    for candidate in candidates_with_ext(base, pathext) {
        if is_executable_file(&candidate, fs) {
            results.push(candidate);
            if !all {
                break;
            }
        }
    }
    results
}

/// On Windows, append each `PATHEXT` extension to an extension-less name.
/// On Unix this is just the base candidate.
fn candidates_with_ext(base: PathBuf, pathext: Option<&OsStr>) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        if base.extension().is_none() {
            let exts = pathext
                .and_then(|v| v.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(".COM;.EXE;.BAT;.CMD");
            let mut out = Vec::new();
            for ext in exts.split(';').filter(|e| !e.is_empty()) {
                let mut s = base.as_os_str().to_os_string();
                s.push(ext);
                out.push(PathBuf::from(s));
            }
            if !out.is_empty() {
                return out;
            }
        }
        let _ = pathext;
        vec![base]
    }
    #[cfg(not(windows))]
    {
        let _ = pathext;
        vec![base]
    }
}

fn is_executable_file(path: &Path, fs: &dyn wash_uucore::FileSystem) -> bool {
    let Ok(md) = fs.metadata(path) else {
        return false;
    };
    if !md.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        md.mode.map(|m| m & 0o111 != 0).unwrap_or(true)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn write_help(w: &mut dyn Write) -> std::io::Result<()> {
    write!(
        w,
        "Usage: which [OPTION]... NAME...\n\
Locate a command in PATH and print its full path.\n\n\
  -a, --all           print all matching executables in PATH, not just the first\n\
  -s, --silent        no output, just return the exit status\n\
  -p, --read-alias    accepted for compatibility (ignored)\n\
  -i, --skip-aliases  accepted for compatibility (ignored)\n\
      --help          display this help and exit\n\
      --version       output version information and exit\n\n\
Exit status is 0 if all NAMEs were found, 1 otherwise.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::io::Cursor;
    use wash_uucore::RealFs;

    struct Outcome {
        code: i32,
        stdout: String,
        stderr: String,
    }

    fn run_which(args: &[&str], env: &[(&str, &str)], cwd: &Path) -> Outcome {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let env: Vec<(OsString, OsString)> = env
            .iter()
            .map(|(k, v)| (OsString::from(*k), OsString::from(*v)))
            .collect();
        let mut stdin = Cursor::new(Vec::new());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let fs = RealFs::new();
        let mut ctx = ToolContext {
            process_stdio: false,
            name: "which",
            args,
            stdin: &mut stdin,
            stdout: &mut stdout,
            stderr: &mut stderr,
            fs: &fs,
            cwd: cwd.to_path_buf(),
            env,
        };
        let code = match run(&mut ctx) {
            Ok(()) => 0,
            Err(ToolError { code, message }) => {
                if !message.is_empty() {
                    let _ = writeln!(ctx.stderr, "which: {}", message);
                }
                code
            }
        };
        let _ = ctx.stdout.flush();
        let _ = ctx.stderr.flush();
        Outcome {
            code,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }
    }

    #[cfg(unix)]
    fn make_exec(dir: &Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    fn make_file(dir: &Path, name: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, b"x").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn finds_first_and_all_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let d1 = tmp.path().join("bin1");
        let d2 = tmp.path().join("bin2");
        make_exec(&d1, "mytool");
        make_exec(&d2, "mytool");
        let path = format!("{}:{}", d1.display(), d2.display());
        let env = [("PATH", path.as_str())];

        let out = run_which(&["mytool"], &env, tmp.path());
        assert_eq!(out.code, 0, "stderr: {}", out.stderr);
        assert_eq!(out.stdout, format!("{}\n", d1.join("mytool").display()));
        assert!(out.stderr.is_empty());

        let out = run_which(&["-a", "mytool"], &env, tmp.path());
        assert_eq!(out.code, 0);
        assert_eq!(
            out.stdout,
            format!(
                "{}\n{}\n",
                d1.join("mytool").display(),
                d2.join("mytool").display()
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn missing_command_reports_and_exits_one() {
        let tmp = tempfile::tempdir().unwrap();
        let d1 = tmp.path().join("bin1");
        make_exec(&d1, "present");
        let path = d1.display().to_string();
        let env = [("PATH", path.as_str())];

        let out = run_which(&["absent"], &env, tmp.path());
        assert_eq!(out.code, 1);
        assert!(out.stdout.is_empty());
        assert!(out.stderr.contains("which: no absent in ("), "stderr: {}", out.stderr);
        assert!(out.stderr.contains(&path), "stderr: {}", out.stderr);

        // One found, one missing: the found one is still printed, exit 1.
        let out = run_which(&["present", "absent"], &env, tmp.path());
        assert_eq!(out.code, 1);
        assert_eq!(out.stdout, format!("{}\n", d1.join("present").display()));
    }

    #[cfg(unix)]
    #[test]
    fn silent_suppresses_output_and_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        let d1 = tmp.path().join("bin");
        make_exec(&d1, "here");
        let path = d1.display().to_string();
        let env = [("PATH", path.as_str())];

        let out = run_which(&["-s", "here"], &env, tmp.path());
        assert_eq!(out.code, 0);
        assert!(out.stdout.is_empty());
        assert!(out.stderr.is_empty());

        let out = run_which(&["-s", "gone"], &env, tmp.path());
        assert_eq!(out.code, 1);
        assert!(out.stdout.is_empty());
        assert!(out.stderr.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn skips_directories_and_non_executables() {
        let tmp = tempfile::tempdir().unwrap();
        let d1 = tmp.path().join("bin1");
        let d2 = tmp.path().join("bin2");
        std::fs::create_dir_all(d1.join("weird")).unwrap(); // a directory with the name
        make_file(&d2, "weird", 0o644); // not executable
        let d3 = tmp.path().join("bin3");
        make_exec(&d3, "weird");
        let path = format!("{}:{}:{}", d1.display(), d2.display(), d3.display());
        let env = [("PATH", path.as_str())];

        let out = run_which(&["weird"], &env, tmp.path());
        assert_eq!(out.code, 0, "stderr: {}", out.stderr);
        assert_eq!(out.stdout, format!("{}\n", d3.join("weird").display()));
    }

    #[cfg(unix)]
    #[test]
    fn empty_path_entry_means_cwd_and_relative_dirs_resolve_against_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        make_exec(tmp.path(), "localcmd");
        make_exec(&tmp.path().join("sub"), "relcmd");
        let env = [("PATH", ":sub")];

        let out = run_which(&["localcmd"], &env, tmp.path());
        assert_eq!(out.code, 0, "stderr: {}", out.stderr);
        assert_eq!(out.stdout, format!("{}\n", tmp.path().join("localcmd").display()));

        let out = run_which(&["relcmd"], &env, tmp.path());
        assert_eq!(out.code, 0, "stderr: {}", out.stderr);
        assert_eq!(
            out.stdout,
            format!("{}\n", tmp.path().join("sub").join("relcmd").display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn direct_path_operand() {
        let tmp = tempfile::tempdir().unwrap();
        let d1 = tmp.path().join("bin");
        make_exec(&d1, "tool");
        let env: [(&str, &str); 0] = [];

        // Relative path operand resolves against cwd, not PATH.
        let out = run_which(&["bin/tool"], &env, tmp.path());
        assert_eq!(out.code, 0, "stderr: {}", out.stderr);
        assert_eq!(out.stdout, format!("{}\n", d1.join("tool").display()));

        // Absolute path operand.
        let abs = d1.join("tool").display().to_string();
        let out = run_which(&[abs.as_str()], &env, tmp.path());
        assert_eq!(out.code, 0, "stderr: {}", out.stderr);
        assert_eq!(out.stdout, format!("{}\n", abs));

        // Direct path that does not exist.
        let out = run_which(&["bin/nope"], &env, tmp.path());
        assert_eq!(out.code, 1);
        assert!(out.stdout.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unset_path_finds_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let out = run_which(&["sh"], &[], tmp.path());
        assert_eq!(out.code, 1);
        assert!(out.stdout.is_empty());
        assert!(out.stderr.contains("which: no sh in ()"), "stderr: {}", out.stderr);
    }

    #[cfg(unix)]
    #[test]
    fn help_version_and_missing_operand() {
        let tmp = tempfile::tempdir().unwrap();
        let out = run_which(&["--help"], &[], tmp.path());
        assert_eq!(out.code, 0);
        assert!(out.stdout.contains("Usage: which"));
        let out = run_which(&["--version"], &[], tmp.path());
        assert_eq!(out.code, 0);
        assert!(out.stdout.contains("which (wash)"));
        let out = run_which(&[], &[], tmp.path());
        assert_eq!(out.code, 2);
        assert!(out.stderr.contains("missing operand"), "stderr: {}", out.stderr);
    }
}
