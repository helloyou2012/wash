// Unix-specific integration tests (paths under /tmp, /bin/sh, symlinks).
#![cfg(unix)]

use std::path::Path;
use wash_shell::Shell;

fn cap_in(dir: &Path, script: &str) -> (i32, String, String) {
    let mut sh = Shell::new();
    sh.set_cwd(dir);
    let (st, out, err) = sh.capture(script).unwrap_or_else(|e| panic!("eval error for {:?}: {}", script, e));
    (st, String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned())
}

fn ok(dir: &Path, script: &str) -> String {
    let (_, o, e) = cap_in(dir, script);
    assert!(e.is_empty(), "unexpected stderr for {:?}: {:?}", script, e);
    o
}

#[test]
fn basic_file_redirections() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(ok(dir.path(), "echo one > a.txt; echo two >> a.txt; cat a.txt"), "one\ntwo\n");
    assert_eq!(ok(dir.path(), "printf 'l1\\nl2\\nl3\\n' > f; head -n 2 < f"), "l1\nl2\n");
    assert_eq!(ok(dir.path(), "echo overwrite > a.txt; cat a.txt"), "overwrite\n");
    assert!(dir.path().join("a.txt").exists());
    assert_eq!(ok(dir.path(), "echo hi > empty.txt; cat empty.txt"), "hi\n");
    // A redirect-only command creates/truncates files.
    assert_eq!(ok(dir.path(), "echo x > r.txt; > r.txt; wc -c < r.txt").trim(), "0");
}

#[test]
fn fd_ordering() {
    let dir = tempfile::tempdir().unwrap();
    let script = "sh -c 'echo out; echo err >&2' > both.txt 2>&1";
    assert_eq!(ok(dir.path(), script), "");
    let content = std::fs::read_to_string(dir.path().join("both.txt")).unwrap();
    assert_eq!(content, "out\nerr\n");

    let script = "sh -c 'echo out; echo err >&2' 2>&1 > only.txt";
    let (_, o, _) = cap_in(dir.path(), script);
    assert_eq!(o, "err\n");
    assert_eq!(std::fs::read_to_string(dir.path().join("only.txt")).unwrap(), "out\n");

    // Builtin stderr redirection.
    let (_, o, e) = cap_in(dir.path(), "echo msg >&2");
    assert_eq!(o, "");
    assert_eq!(e, "msg\n");
    let (_, o, e) = cap_in(dir.path(), "sh -c 'echo out; echo err >&2' 2>&1 1>/dev/null");
    assert_eq!((o.as_str(), e.as_str()), ("err\n", ""));
    // Builtin following the same ordering rule.
    let (_, o, e) = cap_in(dir.path(), "echo msg 2>&1 1>/dev/null");
    assert_eq!((o.as_str(), e.as_str()), ("", ""));
}

#[test]
fn and_redirections() {
    let dir = tempfile::tempdir().unwrap();
    let script = "sh -c 'echo out; echo err >&2' &> all.txt";
    assert_eq!(ok(dir.path(), script), "");
    assert_eq!(std::fs::read_to_string(dir.path().join("all.txt")).unwrap(), "out\nerr\n");
    let script = "sh -c 'echo out2; echo err2 >&2' &>> all.txt";
    assert_eq!(ok(dir.path(), script), "");
    assert_eq!(std::fs::read_to_string(dir.path().join("all.txt")).unwrap(), "out\nerr\nout2\nerr2\n");
}

#[test]
fn noclobber_and_clobber_override() {
    let dir = tempfile::tempdir().unwrap();
    let (st, o, e) = cap_in(dir.path(), "set -C; echo one > f.txt; echo two > f.txt");
    assert_eq!(st, 1);
    assert_eq!(o, "");
    assert!(e.contains("cannot overwrite"), "stderr: {:?}", e);
    assert_eq!(std::fs::read_to_string(dir.path().join("f.txt")).unwrap(), "one\n");
    let o = ok(dir.path(), "set -C; echo three >| f.txt; echo after");
    assert_eq!(o, "after\n");
    assert_eq!(std::fs::read_to_string(dir.path().join("f.txt")).unwrap(), "three\n");
    // Appending is allowed with noclobber.
    let o = ok(dir.path(), "set -C; echo four >> f.txt; echo after");
    assert_eq!(o, "after\n");
    assert_eq!(std::fs::read_to_string(dir.path().join("f.txt")).unwrap(), "three\nfour\n");
    // /dev/null is not a regular file, so noclobber permits it.
    let o = ok(dir.path(), "set -C; echo hi > /dev/null; echo after");
    assert_eq!(o, "after\n");
}

#[test]
fn redirect_errors_prevent_execution() {
    let dir = tempfile::tempdir().unwrap();
    let (st, o, e) = cap_in(dir.path(), "echo ran > missing_dir/file.txt");
    assert_eq!(st, 1);
    assert_eq!(o, "");
    assert!(!e.is_empty());
    let (_, o, _) = cap_in(dir.path(), "echo ran > missing_dir/file.txt; echo after");
    assert_eq!(o, "after\n");
    let (_, o, e) = cap_in(dir.path(), "cat < no_such_file; echo status=$?");
    assert_eq!(o, "status=1\n");
    assert!(e.contains("no_such_file"));
}

#[test]
fn heredoc_and_herestring() {
    let dir = tempfile::tempdir().unwrap();
    let o = ok(dir.path(), "cat <<EOF\nline one\nline two\nEOF\n");
    assert_eq!(o, "line one\nline two\n");
    let o = ok(dir.path(), "read x <<< 'hello world'; echo \"got:$x\"");
    assert_eq!(o, "got:hello world\n");
    let o = ok(dir.path(), "cat <<EOF | tr a-z A-Z\nabc\ndef\nEOF\n");
    assert_eq!(o, "ABC\nDEF\n");
    let o = ok(dir.path(), "cat <<EOF > out.txt\nredirected heredoc\nEOF\ncat out.txt");
    assert_eq!(o, "redirected heredoc\n");
    let o = ok(dir.path(), "x=world\ncat <<EOF\nhello $x $((1+1))\nEOF\n");
    assert_eq!(o, "hello world 2\n");
    let o = ok(dir.path(), "cat <<'EOF'\n$notexpanded `nor` this\nEOF\n");
    assert_eq!(o, "$notexpanded `nor` this\n");
    let o = ok(dir.path(), "f() { cat; }; f <<EOF\nin function\nEOF\n");
    assert_eq!(o, "in function\n");
    let o = ok(dir.path(), "while read l; do echo \"[$l]\"; done <<EOF\na\nb\nEOF\n");
    assert_eq!(o, "[a]\n[b]\n");
}

#[test]
fn exec_persistent_redirection() {
    let dir = tempfile::tempdir().unwrap();
    let o = ok(dir.path(), "{ exec > out.txt; echo redirected; echo more; }; echo outside; cat out.txt");
    assert_eq!(o, "outside\nredirected\nmore\n");
    let (_, o, e) = cap_in(dir.path(), "(exec 2>&1; echo to-out; echo to-err >&2)");
    assert_eq!((o.as_str(), e.as_str()), ("to-out\nto-err\n", ""));
    // `exec` with a command replaces the flow of the subshell.
    let (_, o, _) = cap_in(dir.path(), "(exec echo replaced; echo not-reached); echo parent");
    assert_eq!(o, "replaced\nparent\n");
}

#[test]
fn builtin_pipelines() {
    let dir = tempfile::tempdir().unwrap();
    let o = ok(dir.path(), "echo hello | { read x; echo \"got:$x\"; }");
    assert_eq!(o, "got:hello\n");
    let o = ok(dir.path(), "printf 'a\\nb\\nc\\n' | while read l; do echo \"<$l>\"; done");
    assert_eq!(o, "<a>\n<b>\n<c>\n");
    let o = ok(dir.path(), "echo abc | cat | tr a-z A-Z");
    assert_eq!(o, "ABC\n");
    // Variable changes in a pipeline stage do not leak to the parent.
    let o = ok(dir.path(), "x=0; echo 1 | read x; echo $x");
    assert_eq!(o, "0\n");
}

#[test]
fn pipeline_exit_status() {
    let dir = tempfile::tempdir().unwrap();
    let (_, o, _) = cap_in(dir.path(), "sh -c 'exit 3' | sh -c 'exit 0'; echo $?");
    assert_eq!(o, "0\n");
    let (_, o, _) = cap_in(dir.path(), "set -o pipefail; sh -c 'exit 3' | sh -c 'exit 0' | sh -c 'exit 4'; echo $?");
    assert_eq!(o, "4\n");
    let (_, o, _) = cap_in(dir.path(), "set -o pipefail; sh -c 'exit 3' | sh -c 'exit 0'; echo $?");
    assert_eq!(o, "3\n");
    let (_, o, _) = cap_in(dir.path(), "! sh -c 'exit 3'; echo $?");
    assert_eq!(o, "0\n");
    let (_, o, _) = cap_in(dir.path(), "! echo ok; echo $?");
    assert_eq!(o, "ok\n1\n");
}

#[test]
fn background_jobs_and_wait() {
    let dir = tempfile::tempdir().unwrap();
    let o = ok(dir.path(), "sleep 0.05 & p=$!; echo started; wait $p; echo done:$?");
    assert_eq!(o, "started\ndone:0\n");
    let o = ok(dir.path(), "(exit 7) & p=$!; wait $p; echo $?");
    assert_eq!(o, "7\n");
    let o = ok(dir.path(), "sleep 0.1 & jobs | grep -c sleep; wait");
    assert_eq!(o, "1\n");
    let o = ok(dir.path(), "(sleep 0.05; echo bg-output) & wait; echo after");
    assert_eq!(o, "bg-output\nafter\n");
}

#[test]
fn large_pipeline_data() {
    let dir = tempfile::tempdir().unwrap();
    let o = ok(dir.path(), "for i in $(seq 1 5000); do echo line$i; done | wc -l");
    assert_eq!(o.trim(), "5000");
    let o = ok(dir.path(), "x=$(for i in $(seq 1 3000); do echo x; done | cat); echo ${#x}");
    assert_eq!(o.trim(), "5999");
}

#[test]
fn close_fds() {
    let dir = tempfile::tempdir().unwrap();
    let o = ok(dir.path(), "echo hidden >&-; echo after");
    assert_eq!(o, "after\n");
}
