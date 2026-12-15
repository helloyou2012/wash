//! `env` — run a program in a modified environment, or print the environment.
//!
//! Supported options: `-i/--ignore-environment`, `-u NAME/--unset=NAME`
//! (repeatable), `-0/--null`, `-C DIR/--chdir=DIR`, `-v/--debug` (accepted,
//! ignored), `--`, `--help`, `--version`. `-S/--split-string` is rejected with
//! a clear diagnostic.
//!
//! Operands are parsed GNU-style: option processing stops at the first
//! operand; leading `NAME=VALUE` operands modify the environment; the first
//! operand that is not an assignment is the command to execute with the
//! remaining operands as its arguments.
//!
//! Exit status: the command's exit status (128+N when killed by signal N on
//! Unix); 125 for an `env` usage/environment error; 126 if the command was
//! found but could not be executed; 127 if it was not found; 0 when printing
//! the environment.
//!
//! Child stdio is connected through pipes whenever the caller supplied
//! non-terminal streams (the in-process builtin case), with the child's
//! stdout/stderr drained concurrently by helper threads. When standard input
//! of the process is a terminal (standalone interactive use) the child
//! inherits stdin directly so that interactive programs keep working and
//! `env command` never blocks waiting to pump a terminal.

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use wash_uucore::{find_in_path, resolve_cli_path, ToolContext, ToolError, ToolResult};

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let parsed = parse_cli(&ctx.args)?;

    if parsed.help {
        write_help(ctx.stdout)?;
        return Ok(());
    }
    if parsed.version {
        writeln!(ctx.stdout, "env (wash) {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let mut env: Vec<(OsString, OsString)> = if parsed.ignore_environment {
        Vec::new()
    } else {
        ctx.env.clone()
    };
    for name in &parsed.unset {
        if name.is_empty() {
            return Err(ToolError::new(
                125,
                "cannot unset '': Invalid argument",
            ));
        }
        env_remove(&mut env, name);
    }
    for (name, value) in &parsed.assignments {
        env_set(&mut env, name, value);
    }

    // Determine the effective working directory.
    let effective_dir = match &parsed.chdir {
        Some(dir) => {
            let joined = ctx.path(dir);
            match ctx.fs.metadata(&joined) {
                Ok(md) if md.is_dir() => joined,
                Ok(_) => {
                    let _ = writeln!(
                        ctx.stderr,
                        "env: cannot change directory to '{}': Not a directory",
                        dir.to_string_lossy()
                    );
                    return Err(ToolError::reported(125));
                }
                Err(e) => {
                    let _ = writeln!(
                        ctx.stderr,
                        "env: cannot change directory to '{}': {}",
                        dir.to_string_lossy(),
                        clean_io_error(&e)
                    );
                    return Err(ToolError::reported(125));
                }
            }
        }
        None => ctx.cwd.clone(),
    };

    let Some(command) = parsed.command.first() else {
        // Print the resulting environment.
        let mut sorted = env.clone();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let terminator: &[u8] = if parsed.null { b"\0" } else { b"\n" };
        let mut out = Vec::new();
        for (k, v) in &sorted {
            out.extend_from_slice(k.as_encoded_bytes());
            out.push(b'=');
            out.extend_from_slice(v.as_encoded_bytes());
            out.extend_from_slice(terminator);
        }
        ctx.stdout.write_all(&out)?;
        ctx.stdout.flush()?;
        return Ok(());
    };

    let program = command;
    let cmd_args: Vec<OsString> = parsed.command[1..].to_vec();

    // Resolve the program against the *new* environment and effective cwd.
    // With `-i` (or when PATH was removed) fall back to the platform's
    // default search path, mirroring execvp(3)'s behaviour for an empty
    // environment.
    let default_path = if cfg!(windows) {
        OsString::from(r"C:\Windows\System32;C:\Windows")
    } else {
        OsString::from("/usr/bin:/bin")
    };
    let path_var_owned = env_get(&env, "PATH")
        .map(|p| p.to_os_string())
        .unwrap_or(default_path);
    let path_var = Some(path_var_owned.as_os_str());
    let pathext_var = env_get(&env, "PATHEXT");
    let resolved = match resolve_program(program, &effective_dir, path_var, pathext_var, ctx.fs) {
        Ok(p) => p,
        Err(ResolveError::NotFound(msg)) => {
            let _ = writeln!(
                ctx.stderr,
                "env: '{}': {}",
                program.to_string_lossy(),
                msg
            );
            return Err(ToolError::reported(127));
        }
        Err(ResolveError::NotExecutable(msg)) => {
            let _ = writeln!(
                ctx.stderr,
                "env: '{}': {}",
                program.to_string_lossy(),
                msg
            );
            return Err(ToolError::reported(126));
        }
    };

    // Apply the path dialect contract to arguments destined for native Win32
    // programs when running on Windows. POSIX-layer programs receive the
    // arguments verbatim.
    let spawn_args = args_for_child(&resolved, &cmd_args);

    let mut cmd = Command::new(&resolved);
    cmd.args(&spawn_args)
        .current_dir(&effective_dir)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())));

    // Connect the child's I/O. As a standalone process (real stdio) the child
    // inherits all three descriptors directly, exactly like execvp: this
    // keeps interactive programs and pipes working and never blocks on
    // pumping an open stdin that the child does not read. When invoked
    // in-process with virtual streams, stdin (if not a terminal) and the
    // output streams are piped and pumped through the context.
    let inherit_all = ctx.process_stdio;
    let inherit_stdin = inherit_all || stdin_is_terminal();
    if inherit_stdin {
        cmd.stdin(Stdio::inherit());
    } else {
        cmd.stdin(Stdio::piped());
    }
    if inherit_all {
        cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let code = match e.kind() {
                std::io::ErrorKind::NotFound => 127,
                _ => 126,
            };
            let _ = writeln!(
                ctx.stderr,
                "env: '{}': {}",
                program.to_string_lossy(),
                clean_io_error(&e)
            );
            return Err(ToolError::reported(code));
        }
    };

    // Drain stdout and stderr concurrently so a chatty child can never block
    // on a full pipe while we are pumping stdin or waiting for exit.
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    if !inherit_stdin {
        if let Some(mut child_stdin) = child.stdin.take() {
            // Pump stdin on the current thread. Stop on EOF or as soon as the
            // child closes its end (EPIPE), which is how an early-exiting
            // child unblocks us.
            let mut buf = [0u8; 16 * 1024];
            loop {
                match ctx.stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if child_stdin.write_all(&buf[..n]).is_err() {
                            break;
                        }
                        let _ = child_stdin.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            drop(child_stdin);
        }
    }

    let status = match child.wait() {
        Ok(s) => s,
        Err(e) => {
            let _ = stdout_thread.join();
            let _ = stderr_thread.join();
            let _ = writeln!(ctx.stderr, "env: '{}': {}", program.to_string_lossy(), clean_io_error(&e));
            return Err(ToolError::reported(125));
        }
    };

    let out = stdout_thread.join().unwrap_or_default();
    let err = stderr_thread.join().unwrap_or_default();
    ctx.stdout.write_all(&out)?;
    ctx.stderr.write_all(&err)?;
    ctx.stdout.flush()?;
    ctx.stderr.flush()?;

    let code = exit_code_of(&status);
    if code == 0 {
        Ok(())
    } else {
        Err(ToolError::reported(code))
    }
}

#[derive(Debug, Default)]
struct ParsedCli {
    help: bool,
    version: bool,
    ignore_environment: bool,
    null: bool,
    debug: bool,
    unset: Vec<OsString>,
    chdir: Option<OsString>,
    assignments: Vec<(OsString, OsString)>,
    command: Vec<OsString>,
}

fn parse_cli(args: &[OsString]) -> Result<ParsedCli, ToolError> {
    let mut out = ParsedCli::default();
    let mut i = 0;
    // Phase 1: options, until `--` or the first non-option argument.
    while i < args.len() {
        let arg = &args[i];
        let Some(text) = arg.to_str() else {
            break; // non-UTF-8 operand: treat as first assignment/command
        };
        if text == "--" {
            i += 1;
            break;
        }
        if text == "-" {
            // GNU compatibility: a lone `-` implies `-i`.
            out.ignore_environment = true;
            i += 1;
            continue;
        }
        if !text.starts_with('-') {
            break;
        }
        if let Some(long) = text.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((n, v)) => (n, Some(OsString::from(v))),
                None => (long, None),
            };
            match name {
                "ignore-environment" => out.ignore_environment = true,
                "null" => out.null = true,
                "debug" => out.debug = true,
                "help" => out.help = true,
                "version" => out.version = true,
                "unset" => {
                    let value = match inline {
                        Some(v) => v,
                        None => {
                            i += 1;
                            args.get(i)
                                .cloned()
                                .ok_or_else(|| ToolError::usage("option '--unset' requires an argument"))?
                        }
                    };
                    out.unset.push(value);
                }
                "chdir" => {
                    let value = match inline {
                        Some(v) => v,
                        None => {
                            i += 1;
                            args.get(i)
                                .cloned()
                                .ok_or_else(|| ToolError::usage("option '--chdir' requires an argument"))?
                        }
                    };
                    out.chdir = Some(value);
                }
                "split-string" => {
                    return Err(ToolError::usage("option '-S'/'--split-string' is not supported"));
                }
                other => {
                    return Err(ToolError::usage(format!("unrecognized option '--{}'", other)));
                }
            }
            i += 1;
            continue;
        }
        // Short option cluster.
        let cluster = &text[1..];
        let mut chars = cluster.char_indices();
        while let Some((idx, c)) = chars.next() {
            let rest = &cluster[idx + c.len_utf8()..];
            match c {
                'i' => out.ignore_environment = true,
                '0' => out.null = true,
                'v' => out.debug = true,
                'u' | 'C' => {
                    let value = if !rest.is_empty() {
                        OsString::from(rest)
                    } else {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or_else(|| ToolError::usage(format!("option requires an argument -- '{}'", c)))?
                    };
                    if c == 'u' {
                        out.unset.push(value);
                    } else {
                        out.chdir = Some(value);
                    }
                    break;
                }
                'S' => {
                    return Err(ToolError::usage("option '-S' is not supported"));
                }
                other => {
                    return Err(ToolError::usage(format!("invalid option -- '{}'", other)));
                }
            }
        }
        i += 1;
    }

    // Phase 2: NAME=VALUE assignments, then the command and its arguments.
    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_encoded_bytes();
        if let Some(eq) = bytes.iter().position(|&b| b == b'=') {
            // Everything with an '=' before the command is an assignment;
            // an empty name is invalid.
            #[cfg(unix)]
            let name = OsString::from_vec(bytes[..eq].to_vec());
            #[cfg(not(unix))]
            let name = {
                let s = arg.to_string_lossy();
                OsString::from(&s[..s.find('=').unwrap_or(0)])
            };
            if name.is_empty() {
                return Err(ToolError::new(
                    125,
                    format!("invalid environment variable name in '{}'", arg.to_string_lossy()),
                ));
            }
            let value = assignment_value(arg, eq + 1)?;
            out.assignments.push((name, value));
            i += 1;
            continue;
        }
        break;
    }
    out.command = args[i..].to_vec();
    Ok(out)
}

/// Extract the value part of `NAME=VALUE` as an `OsString` containing the
/// raw bytes after the first `=`.
fn assignment_value(arg: &OsStr, value_start: usize) -> Result<OsString, ToolError> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = arg.as_bytes();
        Ok(OsString::from_vec(bytes[value_start..].to_vec()))
    }
    #[cfg(not(unix))]
    {
        // On Windows, `as_encoded_bytes` is WTF-8; reconstruct losslessly via
        // to_string_lossy for the rare non-UTF-8 case.
        let s = arg.to_string_lossy();
        let prefix_len = s
            .as_bytes()
            .iter()
            .take_while(|&&b| b != b'=')
            .count()
            + 1;
        let _ = value_start;
        Ok(OsString::from(&s[prefix_len..]))
    }
}

#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;

fn env_names_equal(a: &OsStr, b: &OsStr) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn env_remove(env: &mut Vec<(OsString, OsString)>, name: &OsStr) {
    env.retain(|(k, _)| !env_names_equal(k, name));
}

fn env_set(env: &mut Vec<(OsString, OsString)>, name: &OsStr, value: &OsStr) {
    env.retain(|(k, _)| !env_names_equal(k, name));
    env.push((name.to_os_string(), value.to_os_string()));
}

fn env_get<'a>(env: &'a [(OsString, OsString)], key: &str) -> Option<&'a OsStr> {
    env.iter()
        .rev()
        .find(|(k, _)| env_names_equal(k, OsStr::new(key)))
        .map(|(_, v)| v.as_os_str())
}

enum ResolveError {
    NotFound(String),
    NotExecutable(String),
}

fn is_executable_md(md: &wash_uucore::Metadata) -> bool {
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

fn resolve_program(
    program: &OsStr,
    effective_dir: &Path,
    path_var: Option<&OsStr>,
    pathext: Option<&OsStr>,
    fs: &dyn wash_uucore::FileSystem,
) -> Result<PathBuf, ResolveError> {
    let text = program.to_string_lossy();
    let has_sep = text.contains('/') || (cfg!(windows) && text.contains('\\'));
    if has_sep {
        let raw = Path::new(program);
        let base = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            effective_dir.join(raw)
        };
        let candidate = if cfg!(windows) {
            resolve_cli_path(&base)
        } else {
            base
        };
        return match fs.metadata(&candidate) {
            Ok(md) if md.is_dir() => Err(ResolveError::NotExecutable(format!(
                "{}: Is a directory",
                candidate.display()
            ))),
            Ok(md) if is_executable_md(&md) => Ok(candidate),
            Ok(_) => Err(ResolveError::NotExecutable(format!(
                "{}: Permission denied",
                candidate.display()
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(ResolveError::NotFound("No such file or directory".to_string()))
            }
            Err(e) => Err(ResolveError::NotExecutable(format!(
                "{}: {}",
                candidate.display(),
                clean_io_error(&e)
            ))),
        };
    }

    if let Some(found) = find_in_path(program, path_var, pathext, effective_dir, fs) {
        return Ok(found);
    }

    // Distinguish "found but not executable" (126) from "not found" (127).
    if let Some(path_var) = path_var {
        let sep = if cfg!(windows) { ';' } else { ':' };
        for dir in path_var.to_string_lossy().split(sep) {
            let base_dir = if dir.is_empty() {
                effective_dir.to_path_buf()
            } else {
                let p = PathBuf::from(resolve_cli_path(Path::new(dir)));
                if p.is_absolute() {
                    p
                } else {
                    effective_dir.join(p)
                }
            };
            let candidate = base_dir.join(program);
            if let Ok(md) = fs.metadata(&candidate) {
                if md.is_file() {
                    return Err(ResolveError::NotExecutable("Permission denied".to_string()));
                }
                if md.is_dir() {
                    return Err(ResolveError::NotExecutable("Is a directory".to_string()));
                }
            }
        }
    }
    Err(ResolveError::NotFound("No such file or directory".to_string()))
}

/// Prepare arguments for the child: on Windows, translate POSIX paths for
/// native Win32 programs (never for arguments that contain no path or are
/// already Windows paths); POSIX-layer programs get the raw arguments.
fn args_for_child(resolved_program: &Path, args: &[OsString]) -> Vec<OsString> {
    #[cfg(windows)]
    {
        use wash_uucore::{dialect_for_program, translate_args, PathDialect};
        let dialect = dialect_for_program(resolved_program.as_os_str());
        if dialect == PathDialect::Win32 {
            let pairs: Vec<(OsString, bool)> = args.iter().map(|a| (a.clone(), false)).collect();
            return translate_args(&pairs, dialect);
        }
        args.to_vec()
    }
    #[cfg(not(windows))]
    {
        let _ = resolved_program;
        args.to_vec()
    }
}

#[cfg(unix)]
fn stdin_is_terminal() -> bool {
    unsafe { libc::isatty(0) == 1 }
}

#[cfg(not(unix))]
fn stdin_is_terminal() -> bool {
    false
}

/// Strip Rust's ` (os error N)` suffix from an `io::Error` message so
/// diagnostics read like the C library's `strerror` output.
fn clean_io_error(e: &std::io::Error) -> String {
    let s = e.to_string();
    match s.find(" (os error ") {
        Some(idx) => s[..idx].to_string(),
        None => s,
    }
}

fn exit_code_of(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code.clamp(0, 255);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return (128 + sig).clamp(0, 255);
        }
    }
    1
}

fn write_help(w: &mut dyn Write) -> std::io::Result<()> {
    write!(
        w,
        "Usage: env [OPTION]... [-] [NAME=VALUE]... [COMMAND [ARG]...]\n\
Set each NAME to VALUE in the environment and run COMMAND.\n\n\
  -i, --ignore-environment  start with an empty environment\n\
  -0, --null                end each output line with NUL, not newline\n\
  -u, --unset=NAME          remove variable from the environment\n\
  -C, --chdir=DIR           change working directory to DIR\n\
  -v, --debug               print verbose information (accepted, ignored)\n\
      --help                display this help and exit\n\
      --version             output version information and exit\n\n\
A mere - implies -i. If no COMMAND is given, print the resulting environment.\n\
Exit status: 0 if no COMMAND and environment printed; 125 if env itself fails;\n\
126 if COMMAND is found but cannot be invoked; 127 if COMMAND cannot be found;\n\
otherwise the exit status of COMMAND.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use wash_uucore::RealFs;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    fn run_env(
        args: &[&str],
        env: &[(&str, &str)],
        cwd: &Path,
        stdin_bytes: &[u8],
    ) -> (i32, String, String) {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let env: Vec<(OsString, OsString)> = env
            .iter()
            .map(|(k, v)| (OsString::from(*k), OsString::from(*v)))
            .collect();
        let mut stdin = Cursor::new(stdin_bytes.to_vec());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let fs = RealFs::new();
        let mut ctx = ToolContext {
            process_stdio: false,
            name: "env",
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
                    let _ = writeln!(ctx.stderr, "env: {}", message);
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

    fn cwd() -> PathBuf {
        std::env::current_dir().unwrap()
    }

    #[test]
    fn prints_environment_sorted() {
        let (code, out, err) = run_env(&[], &[("B", "2"), ("A", "1"), ("C", "3")], &cwd(), b"");
        assert_eq!(code, 0, "stderr: {}", err);
        assert_eq!(out, "A=1\nB=2\nC=3\n");
        assert!(err.is_empty());
    }

    #[test]
    fn lone_dash_implies_ignore_environment() {
        let (code, out, _) = run_env(&["-", "A=1"], &[("HOME", "/x")], &cwd(), b"");
        assert_eq!(code, 0);
        assert_eq!(out, "A=1\n");
        let (code, out, _) = run_env(&["-"], &[("HOME", "/x")], &cwd(), b"");
        assert_eq!(code, 0);
        assert_eq!(out, "");
    }

    #[test]
    fn null_terminated_output() {
        let (code, out, _) = run_env(&["-0"], &[("B", "2"), ("A", "1")], &cwd(), b"");
        assert_eq!(code, 0);
        assert_eq!(out, "A=1\0B=2\0");
        let (code, out, _) = run_env(&["--null", "-i", "X=9"], &[("A", "1")], &cwd(), b"");
        assert_eq!(code, 0);
        assert_eq!(out, "X=9\0");
    }

    #[test]
    fn ignore_environment_and_assignments() {
        let (code, out, _) = run_env(&["-i", "FOO=bar"], &[("HOME", "/x")], &cwd(), b"");
        assert_eq!(code, 0);
        assert_eq!(out, "FOO=bar\n");

        let (code, out, _) = run_env(&["-i", "A=1", "A=2", "B=x=y"], &[], &cwd(), b"");
        assert_eq!(code, 0);
        assert_eq!(out, "A=2\nB=x=y\n");

        // Later assignment overrides an inherited variable.
        let (code, out, _) = run_env(&["A=new"], &[("A", "old"), ("B", "keep")], &cwd(), b"");
        assert_eq!(code, 0);
        assert_eq!(out, "A=new\nB=keep\n");
    }

    #[test]
    fn unset_removes_variables() {
        let (code, out, _) = run_env(&["-u", "A"], &[("A", "1"), ("B", "2")], &cwd(), b"");
        assert_eq!(code, 0);
        assert_eq!(out, "B=2\n");

        let (code, out, _) = run_env(&["-uA", "-u", "B", "-u", "MISSING"], &[("A", "1"), ("B", "2"), ("C", "3")], &cwd(), b"");
        assert_eq!(code, 0);
        assert_eq!(out, "C=3\n");
    }

    #[test]
    fn option_parsing_stops_at_first_operand() {
        // After FOO=1, `-u` is a command, not an option. It does not exist.
        let (code, out, err) = run_env(&["-i", "FOO=1", "-u"], &[], &cwd(), b"");
        assert_eq!(code, 127);
        assert!(out.is_empty());
        assert!(err.contains("'-u'"), "stderr: {}", err);
        assert!(err.contains("No such file or directory"), "stderr: {}", err);

        // `--` ends option parsing: `-i` after it is a command.
        let (code, _, err) = run_env(&["--", "-i"], &[], &cwd(), b"");
        assert_eq!(code, 127);
        assert!(err.contains("'-i'"), "stderr: {}", err);

        // Option error cases.
        assert_eq!(run_env(&["--bogus"], &[], &cwd(), b"").0, 2);
        assert_eq!(run_env(&["-Z"], &[], &cwd(), b"").0, 2);
        assert_eq!(run_env(&["-u"], &[], &cwd(), b"").0, 2);
        assert_eq!(run_env(&["-S", "a b"], &[], &cwd(), b"").0, 2);
    }

    #[test]
    fn invalid_assignment_name() {
        let (code, _, err) = run_env(&["=oops"], &[], &cwd(), b"");
        assert_eq!(code, 125);
        assert!(err.contains("invalid environment variable name"), "stderr: {}", err);
        let (code, _, err) = run_env(&["-u", ""], &[], &cwd(), b"");
        assert_eq!(code, 125);
        assert!(err.contains("cannot unset ''"), "stderr: {}", err);
    }

    #[cfg(unix)]
    #[test]
    fn runs_command_with_modified_environment() {
        let sh = "/bin/sh";
        if !Path::new(sh).exists() {
            return;
        }
        let (code, out, err) = run_env(
            &["-i", "WASH_TEST_VAR=hello", sh, "-c", "printf '%s' \"$WASH_TEST_VAR\""],
            &[("WASH_TEST_VAR", "from-parent"), ("OTHER", "x")],
            &cwd(),
            b"",
        );
        assert_eq!(code, 0, "stderr: {}", err);
        assert_eq!(out, "hello");
        assert!(err.is_empty());

        // Inherited variables are visible when not -i.
        let (code, out, _) = run_env(
            &[sh, "-c", "printf '%s' \"$INHERITED\""],
            &[("INHERITED", "yes")],
            &cwd(),
            b"",
        );
        assert_eq!(code, 0);
        assert_eq!(out, "yes");

        // `-i` hides inherited variables.
        let (code, out, _) = run_env(
            &["-i", sh, "-c", "printf '%s' \"${INHERITED-unset}\""],
            &[("INHERITED", "yes")],
            &cwd(),
            b"",
        );
        assert_eq!(code, 0);
        assert_eq!(out, "unset");

        // Unset variable is not visible to the child.
        let (code, out, _) = run_env(
            &["-u", "SECRET", sh, "-c", "printf '%s' \"${SECRET-unset}\""],
            &[("SECRET", "shh")],
            &cwd(),
            b"",
        );
        assert_eq!(code, 0);
        assert_eq!(out, "unset");
    }

    #[cfg(unix)]
    #[test]
    fn propagates_child_exit_code_output_and_errors() {
        let sh = "/bin/sh";
        if !Path::new(sh).exists() {
            return;
        }
        let (code, out, err) = run_env(&[sh, "-c", "printf out; printf err >&2; exit 3"], &[], &cwd(), b"");
        assert_eq!(code, 3);
        assert_eq!(out, "out");
        assert_eq!(err, "err");

        let (code, out, err) = run_env(&["wash-command-that-does-not-exist-xyz"], &[("PATH", "/nonexistent")], &cwd(), b"");
        assert_eq!(code, 127);
        assert!(out.is_empty());
        assert!(
            err.contains("'wash-command-that-does-not-exist-xyz': No such file or directory"),
            "stderr: {}",
            err
        );

        // Signal death maps to 128 + signal (SIGTERM = 15).
        let (code, _, _) = run_env(&[sh, "-c", "kill -TERM $$"], &[], &cwd(), b"");
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        assert_eq!(code, 143);
        let _ = code;
    }

    #[cfg(unix)]
    #[test]
    fn path_search_uses_new_environment() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let tool = bin.join("washtestcmd");
        std::fs::write(&tool, "#!/bin/sh\nprintf found-ok\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = bin.display().to_string();

        let (code, out, err) = run_env(
            &["-i", &format!("PATH={}", path), "washtestcmd"],
            &[("PATH", "/nonexistent")],
            tmp.path(),
            b"",
        );
        assert_eq!(code, 0, "stderr: {}", err);
        assert_eq!(out, "found-ok");

        // A non-executable file with the right name yields 126.
        let noexec = bin.join("nonexec");
        std::fs::write(&noexec, "x").unwrap();
        std::fs::set_permissions(&noexec, std::fs::Permissions::from_mode(0o644)).unwrap();
        let (code, _, err) = run_env(
            &["-i", &format!("PATH={}", path), "nonexec"],
            &[],
            tmp.path(),
            b"",
        );
        assert_eq!(code, 126, "stderr: {}", err);
        assert!(err.contains("Permission denied"), "stderr: {}", err);

        // Explicit relative path resolves against cwd/-C.
        let (code, out, err) = run_env(&["./bin/washtestcmd"], &[], tmp.path(), b"");
        assert_eq!(code, 0, "stderr: {}", err);
        assert_eq!(out, "found-ok");
    }

    #[cfg(unix)]
    #[test]
    fn chdir_option() {
        let sh = "/bin/sh";
        if !Path::new(sh).exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("subdir");
        std::fs::create_dir_all(&sub).unwrap();
        let sub = std::fs::canonicalize(&sub).unwrap();

        let (code, out, err) = run_env(&["-C", "subdir", sh, "-c", "pwd"], &[], tmp.path(), b"");
        assert_eq!(code, 0, "stderr: {}", err);
        assert_eq!(PathBuf::from(out.trim()), sub);

        let (code, _, err) = run_env(&["--chdir=nope", sh, "-c", "pwd"], &[], tmp.path(), b"");
        assert_eq!(code, 125);
        assert!(err.contains("cannot change directory to 'nope'"), "stderr: {}", err);

        let (code, _, err) = run_env(&["-C", "notadir"], &[], tmp.path(), b"");
        assert_eq!(code, 125);
        assert!(err.contains("cannot change directory to 'notadir'"), "stderr: {}", err);
    }

    #[test]
    fn help_version_and_ignored_debug() {
        let (code, out, _) = run_env(&["--help"], &[], &cwd(), b"");
        assert_eq!(code, 0);
        assert!(out.contains("Usage: env"));
        let (code, out, _) = run_env(&["--version"], &[], &cwd(), b"");
        assert_eq!(code, 0);
        assert!(out.contains("env (wash)"));
        let (code, out, _) = run_env(&["-v", "-i", "A=1"], &[], &cwd(), b"");
        assert_eq!(code, 0);
        assert_eq!(out, "A=1\n");
    }

    #[test]
    fn env_helpers() {
        let mut env = vec![(os("A"), os("1")), (os("B"), os("2")), (os("A"), os("3"))];
        assert_eq!(env_get(&env, "A"), Some(OsStr::new("3")));
        env_set(&mut env, OsStr::new("A"), OsStr::new("4"));
        assert_eq!(env.iter().filter(|(k, _)| k == "A").count(), 1);
        assert_eq!(env_get(&env, "A"), Some(OsStr::new("4")));
        env_remove(&mut env, OsStr::new("B"));
        assert_eq!(env_get(&env, "B"), None);
    }

    #[test]
    fn parse_cli_details() {
        let args: Vec<OsString> = ["-i", "-uFOO", "--unset", "BAR", "-C", "/tmp", "A=1", "cmd", "-i", "x"]
            .iter()
            .map(OsString::from)
            .collect();
        let p = parse_cli(&args).unwrap();
        assert!(p.ignore_environment);
        assert_eq!(p.unset, vec![os("FOO"), os("BAR")]);
        assert_eq!(p.chdir, Some(os("/tmp")));
        assert_eq!(p.assignments, vec![(os("A"), os("1"))]);
        assert_eq!(p.command, vec![os("cmd"), os("-i"), os("x")]);

        // `-u` with attached missing value.
        let args: Vec<OsString> = ["-u"].iter().map(OsString::from).collect();
        assert!(parse_cli(&args).is_err());
        // A lone "-" implies -i and ends option parsing; what follows is a command.
        let args: Vec<OsString> = ["-", "cmd"].iter().map(OsString::from).collect();
        let p = parse_cli(&args).unwrap();
        assert!(p.ignore_environment);
        assert_eq!(p.command, vec![os("cmd")]);
    }
}
