// Unix-specific integration tests (paths under /tmp, /bin/sh, symlinks).
#![cfg(unix)]

use wash_shell::Shell;

fn cap(script: &str) -> (i32, String, String) {
    let mut sh = Shell::new();
    let (st, out, err) = sh.capture(script).unwrap_or_else(|e| panic!("eval error for {:?}: {}", script, e));
    (st, String::from_utf8_lossy(&out).into_owned(), String::from_utf8_lossy(&err).into_owned())
}

fn out(script: &str) -> String {
    let (_, o, e) = cap(script);
    assert!(e.is_empty(), "unexpected stderr for {:?}: {:?}", script, e);
    o
}

#[test]
fn echo_basic() {
    assert_eq!(out("echo hello world"), "hello world\n");
    assert_eq!(out("echo -n hi; echo there"), "hithere\n");
    assert_eq!(out("echo 'a  b' \"c  d\""), "a  b c  d\n");
    assert_eq!(out("echo a\\ b"), "a b\n");
    assert_eq!(out("echo -e 'a\\tb\\nc'"), "a\tb\nc\n");
    assert_eq!(out("echo $'a\\x41\\102'"), "aAB\n");
    assert_eq!(out("echo a\\\nb"), "ab\n");
}

#[test]
fn variables_and_quotes() {
    assert_eq!(out("x=hello; echo $x"), "hello\n");
    assert_eq!(out("x=hello; echo \"$x world\""), "hello world\n");
    assert_eq!(out("x='a b'; printf '<%s>' $x"), "<a><b>");
    assert_eq!(out("x='a b'; printf '<%s>' \"$x\""), "<a b>");
    assert_eq!(out("x=; printf '<%s>' \"$x\""), "<>");
    assert_eq!(out("x=; printf '<%s>' $x"), "<>");
    assert_eq!(out("echo ${x:-default}"), "default\n");
    assert_eq!(out("x=val; echo ${x:-default}"), "val\n");
    assert_eq!(out("x=; echo ${x:-default}"), "default\n");
    assert_eq!(out("x=; echo ${x-default}"), "\n");
    assert_eq!(out("echo ${x:=assigned}; echo $x"), "assigned\nassigned\n");
    assert_eq!(out("x=hello; echo ${#x}"), "5\n");
    assert_eq!(out("x=hello; echo ${x#he} ${x%lo} ${x##*l} ${x%%l*}"), "llo hel o he\n");
    assert_eq!(out("x=banana; echo ${x/a/A} ${x//a/A}"), "bAnana bAnAnA\n");
    assert_eq!(out("x=abc; echo ${x^^}"), "ABC\n");
    assert_eq!(out("x=ABC; echo ${x,,}"), "abc\n");
    assert_eq!(out("x=abcdef; echo ${x:1:3}"), "bcd\n");
    assert_eq!(out("x=abcdef; echo ${x: -2}"), "ef\n");
}

#[test]
fn special_params() {
    assert_eq!(out("echo $((1+2)) $((2**10))"), "3 1024\n");
    assert_eq!(out("x=5; echo $((x+=2)) $x"), "7 7\n");
    assert_eq!(out("i=0; ((i++)); echo $i $?"), "1 1\n");
    assert_eq!(out("((1+1)); echo $?"), "0\n");
    assert_eq!(out("let 'a = 3 * 4'; echo $a"), "12\n");
    assert_eq!(out("echo $((0x10 + 010 + 2#101))"), "29\n");
    assert_eq!(out("echo $((1 ? 10 : 20))"), "10\n");
    assert_eq!(out("set -- a b c; echo $# $1 $2 $3 $@"), "3 a b c a b c\n");
    assert_eq!(out("true; echo $?"), "0\n");
    assert_eq!(out("false; echo $?"), "1\n");
}

#[test]
fn command_substitution() {
    assert_eq!(out("echo $(echo hi)"), "hi\n");
    assert_eq!(out("x=$(echo a; echo b); echo \"$x\""), "a\nb\n");
    assert_eq!(out("echo `echo backtick`"), "backtick\n");
    assert_eq!(out("echo $(echo $(echo nested))"), "nested\n");
    assert_eq!(out("echo pre$(echo mid)post"), "premidpost\n");
}

#[test]
fn brace_expansion_test() {
    assert_eq!(out("echo {a,b,c}"), "a b c\n");
    assert_eq!(out("echo x{a,b}y"), "xay xby\n");
    assert_eq!(out("echo {1..5}"), "1 2 3 4 5\n");
    assert_eq!(out("echo {5..1}"), "5 4 3 2 1\n");
    assert_eq!(out("echo {1..10..2}"), "1 3 5 7 9\n");
    assert_eq!(out("echo {a..e}"), "a b c d e\n");
    assert_eq!(out("echo {01..03}"), "01 02 03\n");
    assert_eq!(out("echo {a,b}{1,2}"), "a1 a2 b1 b2\n");
    assert_eq!(out("echo '{a,b}'"), "{a,b}\n");
    assert_eq!(out("echo {a}"), "{a}\n");
}

#[test]
fn control_flow() {
    assert_eq!(out("if true; then echo yes; else echo no; fi"), "yes\n");
    assert_eq!(out("if false; then echo a; elif true; then echo b; else echo c; fi"), "b\n");
    assert_eq!(out("for i in 1 2 3; do echo -n $i; done; echo"), "123\n");
    assert_eq!(out("for ((i=0;i<3;i++)); do echo -n $i; done; echo"), "012\n");
    assert_eq!(out("i=0; while [ $i -lt 3 ]; do i=$((i+1)); done; echo $i"), "3\n");
    assert_eq!(out("i=0; until [ $i -ge 3 ]; do i=$((i+1)); done; echo $i"), "3\n");
    assert_eq!(out("for i in 1 2 3 4 5; do if [ $i -eq 3 ]; then continue; fi; if [ $i -eq 5 ]; then break; fi; echo -n $i; done; echo"), "124\n");
    assert_eq!(out("case hello in h*) echo H;; *) echo other;; esac"), "H\n");
    assert_eq!(out("case x in a) echo a;; x) echo X;; esac"), "X\n");
}

#[test]
fn functions_and_locals() {
    assert_eq!(out("f() { echo \"hi $1\"; }; f bob"), "hi bob\n");
    assert_eq!(out("function g { echo g; }; g"), "g\n");
    assert_eq!(out("fact() { if [ $1 -le 1 ]; then echo 1; else echo $(( $1 * $(fact $(($1-1))) )); fi; }; fact 5"), "120\n");
    assert_eq!(out("x=global; f() { local x=local; echo $x; }; f; echo $x"), "local\nglobal\n");
    assert_eq!(out("f() { return 7; echo no; }; f; echo $?"), "7\n");
}

#[test]
fn pipelines_and_redirects() {
    assert_eq!(out("echo hello | tr a-z A-Z"), "HELLO\n");
    assert_eq!(out("printf 'b\\na\\n' | sort | head -n 1"), "a\n");
    assert_eq!(out("echo hi | grep -c hi"), "1\n");
    assert_eq!(out("false | true; echo $?"), "0\n");
    assert_eq!(out("set -o pipefail; false | true; echo $?"), "1\n");
    assert_eq!(out("! true; echo $?"), "1\n");
    assert_eq!(out("! false; echo $?"), "0\n");
}

#[test]
fn redirects_files() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("out.txt");
    let script = format!(
        "echo one > {f}; echo two >> {f}; cat {f}",
        f = f.display()
    );
    assert_eq!(out(&script), "one\ntwo\n");
}

#[test]
fn subshell_and_exit_status() {
    assert_eq!(out("x=1; (x=2; echo $x); echo $x"), "2\n1\n");
    let (st, o, _) = cap("echo a; exit 3; echo b");
    assert_eq!((st, o.as_str()), (3, "a\n"));
}

#[test]
fn syntax_error_has_position() {
    let mut sh = Shell::new();
    let err = sh.eval("echo a\nif true; then\n echo b\n").unwrap_err();
    assert!(err.line > 0, "line should be set: {:?}", err);
}
