// Unix-specific integration tests (paths under /tmp, /bin/sh, symlinks).
#![cfg(unix)]

use std::ffi::OsString;
use std::path::Path;

use wash_shell::io::{InTarget, OutTarget};
use wash_shell::{parser, run_cli, Shell};

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn eval_basic_api() {
    let mut sh = Shell::new();
    assert_eq!(sh.get_var("PWD").is_some(), true);
    assert_eq!(sh.eval("x=42").unwrap(), 0);
    assert_eq!(sh.get_var("x").as_deref(), Some("42"));
    assert_eq!(sh.last_status(), 0);
    assert_eq!(sh.eval("false").unwrap(), 1);
    assert_eq!(sh.last_status(), 1);
    assert_eq!(sh.exit_code(), 1);
    assert_eq!(sh.eval("true").unwrap(), 0);
    assert_eq!(sh.exit_code(), 0);
    let err = sh.eval("if true; then echo x").unwrap_err();
    assert!(err.line >= 1 && err.column >= 1, "{:?}", err);
    let err = sh.eval_named("echo 'unterminated", "myscript.sh").unwrap_err();
    assert!(err.message.contains("matching"), "{:?}", err);
    let diag = err.diagnostic("myscript.sh");
    assert!(diag.contains("myscript.sh") && diag.contains("line"), "{}", diag);
}

#[test]
fn capture_isolated_and_io_restored() {
    let mut sh = Shell::new();
    let (st, o, e) = sh.capture("echo out; echo err >&2; exit 3").unwrap();
    assert_eq!(st, 3);
    assert_eq!(String::from_utf8_lossy(&o), "out\n");
    assert_eq!(String::from_utf8_lossy(&e), "err\n");
    let (_, o, _) = sh.capture("echo again").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "again\n");
}

#[test]
fn cli_c_mode_stdout_and_exit() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.txt");
    let script = format!("echo hello \"$0\" \"$1\" \"$2\" > {}", out.display());
    let code = run_cli(&os(&["-c", &script, "myname", "a", "b c"]));
    assert_eq!(code, 0);
    assert_eq!(read(&out), "hello myname a b c\n");

    assert_eq!(run_cli(&os(&["-c", "exit 7"])), 7);
    assert_eq!(run_cli(&os(&["-c", "exit 300"])), 44);
    assert_eq!(run_cli(&os(&["-c", "false"])), 1);
    assert_eq!(run_cli(&os(&["-c", "x=5; echo $x > /dev/null; test $x = 5"])), 0);
}

#[test]
fn cli_script_file_mode() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("test.sh");
    let out = dir.path().join("out.txt");
    std::fs::write(
        &script,
        format!("echo \"args:$#:$0:$1:$2\" > {}\nexit 4\n", out.display()),
    )
    .unwrap();
    let args: Vec<OsString> = vec![script.clone().into_os_string(), OsString::from("one"), OsString::from("two")];
    let code = run_cli(&args);
    assert_eq!(code, 4);
    let content = read(&out);
    assert!(content.starts_with("args:2:"), "{}", content);
    assert!(content.ends_with(":one:two\n"), "{}", content);
}

#[test]
fn cli_missing_script_and_syntax_error() {
    assert_eq!(run_cli(&os(&["/definitely/not/here.sh"])), 127);
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.sh");
    std::fs::write(&bad, "if true; then\n").unwrap();
    let code = run_cli(&[bad.into_os_string()]);
    assert_eq!(code, 2);
    assert_eq!(run_cli(&os(&["-Z"])), 2);
}

#[test]
fn cli_options() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("marker");
    let out = dir.path().join("out");
    // -e: abort on failure.
    let script = format!("false; echo ran > {}", marker.display());
    assert_eq!(run_cli(&os(&["-e", "-c", &script])), 1);
    assert!(!marker.exists());
    // Without -e the second command runs.
    assert_eq!(run_cli(&os(&["-c", &script, "x"])), 0);
    assert!(marker.exists());

    // -o pipefail.
    assert_eq!(run_cli(&os(&["-c", "false | true"])), 0);
    assert_eq!(run_cli(&os(&["-o", "pipefail", "-c", "false | true"])), 1);
    assert_eq!(run_cli(&os(&["-c", "set -o pipefail; false | true"])), 1);

    // -u.
    assert_ne!(run_cli(&os(&["-u", "-c", "echo $definitely_unset_var"])), 0);
    assert_eq!(run_cli(&os(&["-c", "echo ${definitely_unset_var:-ok} > /dev/null"])), 0);

    // Combined short flags and -O.
    let script = format!("echo {{a,b}} > {}", out.display());
    assert_eq!(run_cli(&os(&["-eu", "-c", &script])), 0);
    assert_eq!(read(&out), "a b\n");
    let script = format!("shopt -q globstar && echo on > {}", out.display());
    assert_eq!(run_cli(&os(&["-O", "globstar", "-c", &script])), 0);
    assert_eq!(read(&out), "on\n");
    let script = format!("echo \"$-\" > {}", out.display());
    assert_eq!(run_cli(&os(&["-euf", "-c", &script])), 0);
    let flags = read(&out);
    assert!(flags.contains('e') && flags.contains('u') && flags.contains('f'), "{}", flags);
}

#[test]
fn cli_version_and_help() {
    assert_eq!(run_cli(&os(&["--version"])), 0);
    assert_eq!(run_cli(&os(&["--help"])), 0);
}

#[test]
fn toplevel_exit_trap_and_exit_status() {
    let mut sh = Shell::new();
    let (st, o, _) = sh.capture("trap 'echo bye' EXIT; exit 5").unwrap();
    assert_eq!(st, 5);
    assert_eq!(String::from_utf8_lossy(&o), "bye\n");
    let (st, o, _) = sh.capture("trap 'echo bye' EXIT; echo hi").unwrap();
    assert_eq!(st, 0);
    assert_eq!(String::from_utf8_lossy(&o), "hi\nbye\n");
    // Trap was consumed; a second eval must not re-run it.
    let (_, o, _) = sh.capture("echo again").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "again\n");
}

fn run_repl(input: &str) -> (i32, String, String) {
    let mut sh = Shell::new();
    let (out_t, out_buf) = OutTarget::capture();
    let (err_t, err_buf) = OutTarget::capture();
    sh.state_mut().io.stdin = InTarget::data(input.as_bytes().to_vec());
    sh.state_mut().io.stdout = out_t;
    sh.state_mut().io.stderr = err_t;
    let code = sh.run_interactive();
    let o = out_buf.lock().unwrap().clone();
    let e = err_buf.lock().unwrap().clone();
    (code, String::from_utf8_lossy(&o).into_owned(), String::from_utf8_lossy(&e).into_owned())
}

#[test]
fn repl_basic_prompts_and_multiline() {
    let (code, o, e) = run_repl("echo hello\nx=5\necho $x\n");
    assert_eq!(code, 0);
    assert_eq!(o, "hello\n5\n");
    assert!(e.contains("wash$ "), "stderr: {:?}", e);
    // Three prompts for three commands plus one for EOF.
    assert_eq!(e.matches("wash$ ").count(), 4, "stderr: {:?}", e);

    let (code, o, e) = run_repl("if true; then\necho multi\nfi\n");
    assert_eq!(code, 0);
    assert_eq!(o, "multi\n");
    assert!(e.contains("> "), "stderr: {:?}", e);

    let (code, o, _) = run_repl("echo 'unclosed\nthen closed'\n");
    assert_eq!(code, 0);
    assert_eq!(o, "unclosed\nthen closed\n");
}

#[test]
fn repl_exit_trap_and_syntax_errors() {
    let (code, o, e) = run_repl("trap 'echo bye' EXIT\nexit 3\n");
    assert_eq!(code, 3);
    assert_eq!(o, "bye\n");
    assert!(e.contains("wash$ "));

    let (code, o, e) = run_repl(")\necho still-alive\n");
    assert_eq!(code, 0);
    assert!(o.contains("still-alive\n"), "out: {:?}", o);
    assert!(e.contains("syntax error"), "stderr: {:?}", e);

    let (code, o, _) = run_repl("false\n");
    assert_eq!(code, 1);
    assert_eq!(o, "");
}

#[test]
fn repl_aliases_and_ps1() {
    let mut sh = Shell::new();
    let (out_t, out_buf) = OutTarget::capture();
    let (err_t, _err_buf) = OutTarget::capture();
    sh.state_mut().io.stdin = InTarget::data(b"alias hi='echo aliased'\nhi\n".to_vec());
    sh.state_mut().io.stdout = out_t;
    sh.state_mut().io.stderr = err_t;
    let _ = sh.run_interactive();
    assert_eq!(String::from_utf8_lossy(&out_buf.lock().unwrap()), "aliased\n");

    let mut sh = Shell::new();
    let (out_t, out_buf) = OutTarget::capture();
    let (err_t, err_buf) = OutTarget::capture();
    sh.state_mut().io.stdin = InTarget::data(b"echo x\n".to_vec());
    sh.state_mut().io.stdout = out_t;
    sh.state_mut().io.stderr = err_t;
    sh.set_var("PS1", "custom\\$ ");
    let _ = sh.run_interactive();
    let err = String::from_utf8_lossy(&err_buf.lock().unwrap()).into_owned();
    assert!(err.starts_with("custom$ "), "stderr: {:?}", err);
    let _ = out_buf;
}

#[test]
fn parser_incomplete_detection() {
    assert!(!parser::is_incomplete("echo hi"));
    assert!(!parser::is_incomplete("echo hi\n"));
    assert!(!parser::is_incomplete("if true; then echo x; fi"));
    assert!(parser::is_incomplete("if true; then"));
    assert!(parser::is_incomplete("if true; then echo x"));
    assert!(parser::is_incomplete("while true; do"));
    assert!(parser::is_incomplete("{ echo x"));
    assert!(parser::is_incomplete("( echo x"));
    assert!(parser::is_incomplete("for i in 1 2; do echo $i"));
    assert!(parser::is_incomplete("case x in a) echo a;;"));
    assert!(parser::is_incomplete("echo 'abc"));
    assert!(parser::is_incomplete("echo \"abc"));
    assert!(parser::is_incomplete("f() {"));
    assert!(parser::is_incomplete("echo a |"));
    assert!(parser::is_incomplete("echo a &&"));
    assert!(parser::is_incomplete("[[ -f x"));
    assert!(!parser::is_incomplete("[[ -f x ]]"));
}

#[test]
fn parse_error_positions_and_messages() {
    let err = parser::parse("echo ok\nif true; then\n  echo x\n").unwrap_err();
    assert!(err.at_eof, "{:?}", err);
    assert!(err.line >= 1);
    let err = parser::parse("echo one\necho two )\n").unwrap_err();
    assert_eq!(err.line, 2, "{:?}", err);
    assert!(err.message.contains("syntax error"), "{}", err.message);
    let err = parser::parse("for ; do :; done").unwrap_err();
    assert!(err.message.contains("syntax error"), "{:?}", err);
    let err = parser::parse("echo 'abc").unwrap_err();
    assert!(err.at_eof && err.message.contains("EOF"), "{:?}", err);
}

#[test]
fn parser_ast_spans_and_structure() {
    let script = parser::parse("x=1 echo hi | cat && echo done").unwrap();
    assert_eq!(script.lists.len(), 1);
    let item = &script.lists[0].items[0];
    assert_eq!(item.and_or.rest.len(), 1);
    assert_eq!(item.and_or.first.commands.len(), 2);
    assert!(item.span.line == 1);
}

#[test]
fn unicode_and_binary_handling() {
    let mut sh = Shell::new();
    let (_, o, _) = sh.capture("echo 'héllo 世界'; x='αβγ'; echo ${#x}").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "héllo 世界\n3\n");
    let (_, o, _) = sh.capture("printf 'a\\tb\\n'").unwrap();
    assert_eq!(o, b"a\tb\n");
}

#[test]
fn shell_io_data_and_cwd_api() {
    let mut sh = Shell::new();
    let dir = tempfile::tempdir().unwrap();
    sh.set_cwd(dir.path());
    assert_eq!(sh.cwd(), dir.path());
    sh.set_stdin_data("line1\nline2\n".as_bytes().to_vec());
    let (_, o, _) = sh.capture("read a; read b; echo \"$a-$b\"").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "line1-line2\n");
}
