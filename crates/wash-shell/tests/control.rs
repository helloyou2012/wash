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
fn if_elif_else_status() {
    assert_eq!(out("if true; then echo T; fi"), "T\n");
    assert_eq!(out("if false; then echo T; fi; echo $?"), "0\n");
    assert_eq!(out("if false; then echo a; elif false; then echo b; elif true; then echo c; else echo d; fi"), "c\n");
    assert_eq!(out("if false; then echo a; else echo e; fi"), "e\n");
    assert_eq!(out("if echo cond; then echo body; fi"), "cond\nbody\n");
    assert_eq!(out("if true\nthen\n  echo multi\nfi"), "multi\n");
    assert_eq!(out("x=0; if [ $x -eq 0 ] && [ -n ok ]; then echo both; fi"), "both\n");
    assert_eq!(out("if ! false; then echo neg; fi"), "neg\n");
}

#[test]
fn for_loops() {
    assert_eq!(out("for x in a b c; do echo $x; done"), "a\nb\nc\n");
    assert_eq!(out("for x; do echo $x; done"), "");
    assert_eq!(out("set -- p q; for x; do echo $x; done"), "p\nq\n");
    assert_eq!(out("for x in; do echo no; done; echo done"), "done\n");
    assert_eq!(out("for x in 'a b' c; do echo \"<$x>\"; done"), "<a b>\n<c>\n");
    assert_eq!(out("for x in $(echo 1 2 3); do echo -n $x; done; echo"), "123\n");
    assert_eq!(out("for x in {1..3}; do echo -n $x; done; echo"), "123\n");
    assert_eq!(out("for x in a b; do for y in 1 2; do echo $x$y; done; done"), "a1\na2\nb1\nb2\n");
    assert_eq!(out("for x in a b; do for y in 1 2; do if [ $y = 2 ]; then break 2; fi; echo $x$y; done; done; echo end"), "a1\nend\n");
    assert_eq!(out("for x in a b; do for y in 1 2; do if [ $y = 1 ]; then continue 2; fi; echo never; done; echo no; done; echo end"), "end\n");
    assert_eq!(out("for i in 1 2 3; do echo -n $i; done; echo \" $i\""), "123 3\n");
}

#[test]
fn c_style_for() {
    assert_eq!(out("for ((i=0; i<5; i++)); do echo -n $i; done; echo"), "01234\n");
    assert_eq!(out("for ((i=10; i>0; i-=3)); do echo -n \"$i,\"; done; echo"), "10,7,4,1,\n");
    assert_eq!(out("for ((i=0; i<5; i++)); do if [ $i -eq 2 ]; then continue; fi; echo -n $i; done; echo"), "0134\n");
    assert_eq!(out("n=0; for ((;;)); do n=$((n+1)); if [ $n -ge 3 ]; then break; fi; done; echo $n"), "3\n");
    assert_eq!(out("for ((i=0,j=10; i<3; i++,j--)); do echo $i $j; done"), "0 10\n1 9\n2 8\n");
}

#[test]
fn while_until() {
    assert_eq!(out("i=0; while [ $i -lt 3 ]; do echo -n $i; i=$((i+1)); done; echo"), "012\n");
    assert_eq!(out("i=0; until [ $i -ge 3 ]; do echo -n $i; i=$((i+1)); done; echo"), "012\n");
    assert_eq!(out("i=0; while true; do i=$((i+1)); if [ $i -eq 4 ]; then break; fi; done; echo $i"), "4\n");
    assert_eq!(out("i=0; while [ $i -lt 5 ]; do i=$((i+1)); if [ $i -eq 2 ]; then continue; fi; echo -n $i; done; echo"), "1345\n");
    assert_eq!(out("while false; do echo no; done; echo $?"), "0\n");
}

#[test]
fn case_terminators() {
    let script = r#"
        f() { case "$1" in
            a*) echo matched-a;;
            *) echo default;;
        esac; }
        f abc
        f zzz
        case x in
            a|b|x) echo alt;;
        esac
        case foo in
            f*) echo one;&
            bar) echo two;;
            *) echo three;;
        esac
        case foo in
            f*) echo A;;&
            fo*) echo B;;&
            *o) echo C;;
            *) echo D;;
        esac
        case "." in
            ".") echo quoted-dot;;
        esac
    "#;
    let o = out(script);
    assert_eq!(o, "matched-a\ndefault\nalt\none\ntwo\nA\nB\nC\nquoted-dot\n");
}

#[test]
fn select_menu() {
    let mut sh = Shell::new();
    sh.set_stdin_data("2\nfoo\n1\n".as_bytes().to_vec());
    let (st, o, e) = sh.capture("select x in alpha beta; do echo \"picked=$x reply=$REPLY\"; [ \"$x\" = alpha ] && break; done").unwrap();
    assert_eq!(st, 0);
    assert_eq!(String::from_utf8_lossy(&o), "picked=beta reply=2\npicked=alpha reply=1\n");
    let e = String::from_utf8_lossy(&e);
    assert!(e.contains("1) alpha") && e.contains("2) beta") && e.contains("#? "), "stderr: {:?}", e);
    assert!(!e.contains("3) alpha"), "unexpected menu entry: {:?}", e);
}

#[test]
fn functions_recursion_and_locals() {
    assert_eq!(out("greet() { echo \"hello $1 and $#\"; }; greet a b"), "hello a and 2\n");
    assert_eq!(out("function add { echo $(( $1 + $2 )); }; add 2 3"), "5\n");
    assert_eq!(
        out("fact() { if [ $1 -le 1 ]; then echo 1; else local n=$1; local r=$(fact $((n-1))); echo $(( n * r )); fi; }; fact 6"),
        "720\n"
    );
    assert_eq!(out("f() { local x=inner; g; echo $x; }; g() { x=changed; echo $x; }; x=outer; f; echo $x"), "changed\nchanged\nouter\n");
    assert_eq!(out("f() { local y; y=1; echo $y; }; f; echo \"${y-unset}\""), "1\nunset\n");
    assert_eq!(out("f() { echo $1 $2; }; set -- outer1 outer2; f inner; echo $1 $2"), "inner\nouter1 outer2\n");
    assert_eq!(out("f() { shift; echo \"$@ $#\"; }; f a b c"), "b c 2\n");
    assert_eq!(out("f() { return; }; f; echo $?"), "0\n");
    assert_eq!(out("f() { false; return 3; }; f; echo $?"), "3\n");
    assert_eq!(out("f() { echo $FUNCNAME; }; f"), "f\n");
    assert_eq!(out("f() { echo a; } > /tmp/wash_fn_redir.txt; f; cat /tmp/wash_fn_redir.txt"), "a\n");
}

#[test]
fn local_only_in_function() {
    let (_, _, e) = cap("local x=1");
    assert!(e.contains("local"), "stderr: {:?}", e);
}

#[test]
fn traps() {
    assert_eq!(out("trap 'echo bye' EXIT; echo hi"), "hi\nbye\n");
    assert_eq!(out("trap 'echo exiting:$?' EXIT; false"), "exiting:1\n");
    assert_eq!(out("trap 'echo cleanup' EXIT; exit 4; echo no"), "cleanup\n");
    assert_eq!(out("( trap 'echo sub-exit' EXIT; echo in ); echo out"), "in\nsub-exit\nout\n");
    assert_eq!(out("f() { trap 'echo ret' RETURN; echo body; }; f"), "body\nret\n");
    assert_eq!(out("trap 'echo err' ERR; false; echo after"), "err\nafter\n");
    assert_eq!(out("trap 'echo err' ERR; if false; then :; fi; echo after"), "after\n");
    assert_eq!(out("trap 'echo cleaned' EXIT; trap - EXIT; echo hi"), "hi\n");
    assert_eq!(out("trap '' EXIT; echo hi"), "hi\n");
    assert_eq!(out("trap 'echo INT' INT; trap -p INT"), "trap -- 'echo INT' INT\n");
    assert_eq!(out("trap 'echo dbg' DEBUG; echo one"), "dbg\none\n");
}

#[test]
fn errexit_behaviour() {
    let (st, o, _) = cap("set -e; echo a; false; echo b");
    assert_eq!((st, o.as_str()), (1, "a\n"));
    assert_eq!(out("set -e; false || echo recovered; echo after"), "recovered\nafter\n");
    assert_eq!(out("set -e; false && echo no; echo after"), "after\n");
    assert_eq!(out("set -e; if false; then echo no; fi; echo after"), "after\n");
    assert_eq!(out("set -e; while false; do :; done; echo after"), "after\n");
    assert_eq!(out("set -e; ! true; echo after"), "after\n");
    let (st, o, _) = cap("set -e; true && false; echo no");
    assert_eq!((st, o.as_str()), (1, ""));
    let (st, o, _) = cap("set -e; f() { false; echo no; }; f; echo out");
    assert_eq!((st, o.as_str()), (1, ""));
    let (st, o, _) = cap("set -e; ( false; echo no ); echo after");
    assert_eq!((st, o.as_str()), (1, ""));
    let (_, o, _) = cap("( false; echo no ); echo after");
    assert_eq!(o, "no\nafter\n");
    assert_eq!(out("set -e; trap 'echo trap:$?' EXIT; false"), "trap:1\n");
}

#[test]
fn nounset_behaviour() {
    let mut sh = Shell::new();
    let e = sh.eval("set -u; echo $nope").unwrap_err();
    assert!(e.message.contains("unbound variable"));
    let (_, o, _) = cap("set -u; x=; echo \"$x\"");
    assert_eq!(o, "\n");
    let (_, o, _) = cap("set -u; echo ${nope:-ok}");
    assert_eq!(o, "ok\n");
    let mut sh = Shell::new();
    let e = sh.eval("set -u; echo ${#nope}").unwrap_err();
    assert!(e.message.contains("unbound variable"), "{:?}", e);
}

#[test]
fn xtrace_and_verbose() {
    let (_, _, e) = cap("set -x; x=1; echo $x");
    assert!(e.contains("+ echo 1"), "stderr: {:?}", e);
    let (_, _, e) = cap("set -x; false; echo done");
    assert!(e.contains("+ false"));
    let (_, o, _) = cap("set +x; echo quiet");
    assert_eq!(o, "quiet\n");
}

#[test]
fn noglob_option() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "").unwrap();
    std::fs::write(dir.path().join("b.txt"), "").unwrap();
    let mut sh = Shell::new();
    sh.set_cwd(dir.path());
    let (_, o, _) = sh.capture("echo *.txt; set -f; echo *.txt; set +f; echo *.txt").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "a.txt b.txt\n*.txt\na.txt b.txt\n");
}

#[test]
fn subshell_isolation() {
    assert_eq!(out("x=1; (x=2; y=3); echo $x ${y-unset}"), "1 unset\n");
    assert_eq!(out("x=1; (x=2; echo $x); echo $x"), "2\n1\n");
    assert_eq!(out("cd /tmp; (cd /; pwd); pwd"), "/\n/tmp\n");
    assert_eq!(out("f() { echo fn; }; (f() { echo sub; }; f); f"), "sub\nfn\n");
    assert_eq!(out("x=1; (exit 5); echo $?"), "5\n");
    assert_eq!(out("set -- a b; (set -- x; echo $#); echo $#"), "1\n2\n");
}

#[test]
fn aliases() {
    let o = out("shopt -s expand_aliases\nalias hi='echo hello'\nhi world");
    assert_eq!(o, "hello world\n");
    let o = out("shopt -s expand_aliases\nalias ll='echo one '\nalias two='two'\nll two");
    assert_eq!(o, "one two\n");
    let o = out("shopt -s expand_aliases\nalias hi='echo hello'\nalias hi='echo bye'\nhi");
    assert_eq!(o, "bye\n");
    let o = out("shopt -s expand_aliases\nalias e='echo'\ne foo");
    assert_eq!(o, "foo\n");
    assert_eq!(out("alias a='echo A'; alias"), "alias a='echo A'\n");
    assert_eq!(out("alias a='x'; alias b='y'; unalias a; alias"), "alias b='y'\n");
}

#[test]
fn command_and_builtin_prefix() {
    assert_eq!(out("echo() { printf 'fn\\n'; }; echo hi"), "fn\n");
    assert_eq!(out("echo() { printf 'fn\\n'; }; command echo builtin"), "builtin\n");
    assert_eq!(out("printf() { echo fake; }; builtin printf '%s\\n' real"), "real\n");
    assert_eq!(out("type echo"), "echo is a shell builtin\n");
    assert_eq!(out("type -t echo; type -t nosuchcmd; echo $?"), "builtin\n1\n");
    assert_eq!(out("f() { :; }; type -t f"), "function\n");
    assert_eq!(out("command -v echo"), "echo\n");
    assert_eq!(out("command -v sh"), "/bin/sh\n");
    assert_eq!(out("echo() { :; }; command -v echo"), "echo\n");
}

#[test]
fn getopts_builtin() {
    let script = r#"
        while getopts "ab:c" opt; do
            echo "opt=$opt arg=${OPTARG-} ind=$OPTIND"
        done
        shift $((OPTIND - 1))
        echo "rest=$*"
    "#;
    let mut sh = Shell::new();
    sh.state_mut().positional = vec!["-a".into(), "-b".into(), "val".into(), "-c".into(), "x".into(), "y".into()];
    let (_, o, e) = sh.capture(script).unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "opt=a arg= ind=2\nopt=b arg=val ind=4\nopt=c arg= ind=5\nrest=x y\n");
    assert!(e.is_empty(), "stderr: {:?}", String::from_utf8_lossy(&e));

    let mut sh = Shell::new();
    sh.state_mut().positional = vec!["-abval".into(), "-c".into()];
    let (_, o, _) = sh.capture("while getopts 'ab:c' o; do echo $o:${OPTARG-}; done").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "a:\nb:val\nc:\n");
}

#[test]
fn set_options_and_positional() {
    assert_eq!(out("set -o pipefail; set +o | grep pipefail"), "set -o pipefail\n");
    assert_eq!(out("set -- a 'b c' d; echo $# $2"), "3 b c\n");
    assert_eq!(out("set -o | grep '^errexit'"), "errexit         off\n");
    assert_eq!(out("set -e; set -o | grep '^errexit'"), "errexit         on\n");
    assert_eq!(out("set -o nounset; set +o nounset; echo ${nope-ok}"), "ok\n");
    assert_eq!(out("set -euf; echo $-"), "efuB\n");
    assert_eq!(out("set -o errexit; echo $-; set +e; echo $-"), "eB\nB\n");
}

#[test]
fn compound_redirect_and_group() {
    assert_eq!(out("{ echo one; echo two; } | tr a-z A-Z"), "ONE\nTWO\n");
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("grp.txt");
    let script = format!("{{ echo a; echo b; }} > {}", f.display());
    assert_eq!(out(&script), "");
    assert_eq!(std::fs::read_to_string(&f).unwrap(), "a\nb\n");
    assert_eq!(out("(echo sub) | tr a-z A-Z"), "SUB\n");
}

#[test]
fn functions_and_pipeline_subshell() {
    assert_eq!(out("x=outer; echo hi | read line; echo \"$x\""), "outer\n");
    assert_eq!(out("f() { echo fn; }; f | tr a-z A-Z"), "FN\n");
    assert_eq!(out("x=1; f() { x=2; }; f | cat; echo $x"), "1\n");
}

#[test]
fn time_prefix() {
    let (_, o, e) = cap("time echo hi");
    assert_eq!(o, "hi\n");
    assert!(e.contains("real"), "stderr: {:?}", e);
    let (_, o, e) = cap("time -p true");
    assert_eq!(o, "");
    assert!(e.contains("real 0m"), "stderr: {:?}", e);
}

#[test]
fn source_and_eval() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("lib.sh");
    std::fs::write(&f, "x=fromlib\nadd() { echo $(( $1 + $2 )); }\nreturn 0\necho unreachable\n").unwrap();
    let o = out(&format!("x=orig; source {}; echo $x; add 2 3", f.display()));
    assert_eq!(o, "fromlib\n5\n");
    let o = out("eval 'x=5; echo $x'; echo $x");
    assert_eq!(o, "5\n5\n");
    let o = out("f() { eval 'local y=3; echo $y; return 9'; echo after; }; f; echo $?");
    assert_eq!(o, "3\n9\n");
    assert_eq!(out("eval 'echo one; echo two' | tr a-z A-Z"), "ONE\nTWO\n");
    assert_eq!(out("eval"), "");
    let f2 = dir.path().join("args.sh");
    std::fs::write(&f2, "echo \"args:$1:$#\"\n").unwrap();
    let o = out(&format!("set -- outer; source {} a b; echo \"$1:$(($#))\"", f2.display()));
    assert_eq!(o, "args:a:2\nouter:1\n");
}

#[test]
fn multiline_and_comments() {
    assert_eq!(out("# comment\necho a # trailing\necho b"), "a\nb\n");
    assert_eq!(out("echo a &&\n echo b ||\n echo c"), "a\nb\n");
    assert_eq!(out("echo a |\n tr a-z A-Z"), "A\n");
    assert_eq!(out("if true; then\n echo yes; fi"), "yes\n");
}
