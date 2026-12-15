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

fn out(script: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    ok(dir.path(), script)
}

#[test]
fn printf_conversions() {
    assert_eq!(out("printf '%s|%s\\n' one two"), "one|two\n");
    assert_eq!(out("printf '%s\\n' a b c"), "a\nb\nc\n");
    assert_eq!(out("printf '%d %i %u %o %x %X\\n' 42 -7 9 8 255 255"), "42 -7 9 10 ff FF\n");
    assert_eq!(out("printf '%5d|%-5d|%05d|%+d|% d\\n' 42 42 42 42 42"), "   42|42   |00042|+42| 42\n");
    assert_eq!(out("printf '%.3s|%8.2s|\\n' abcdef abcdef"), "abc|      ab|\n");
    assert_eq!(out("printf '%#x %#o\\n' 255 8"), "0xff 010\n");
    assert_eq!(out("printf '%f %.2f %e %g\\n' 3.14159 3.14159 1234.5 0.00001234"), "3.141590 3.14 1.234500e3 1.234e-5\n");
    assert_eq!(out("printf '%c%c\\n' abc xyz"), "ax\n");
    assert_eq!(out("printf '100%%\\n'"), "100%\n");
    assert_eq!(out("printf '%b' 'a\\tb\\n'"), "a\tb\n");
    assert_eq!(out("printf '%b' 'stop\\chere'; echo end"), "stopend\n");
    assert_eq!(out("printf '%q\\n' 'a b'"), "'a b'\n");
    assert_eq!(out("printf '%s\\n' 1 2 3 4"), "1\n2\n3\n4\n");
    assert_eq!(out("printf '%s=%d ' x 1 y 2; echo"), "x=1 y=2 \n");
    assert_eq!(out("printf -v out '%s-%d' hi 7; echo $out"), "hi-7\n");
    assert_eq!(out("printf -v arr[2] '%d' 9; echo ${arr[2]}"), "9\n");
    assert_eq!(out("printf '%d ' 0x10 010 \"'A\"; echo"), "16 8 65 \n");
    assert_eq!(out("printf '%*d|\\n' 6 42"), "    42|\n");
    let (st, o, e) = cap_in(Path::new("/tmp"), "printf '%d\\n' notanumber; echo after");
    assert_eq!(o, "0\nafter\n");
    assert!(st != 0 || e.contains("invalid number"), "st={} err={:?}", st, e);
    assert_eq!(out("printf 'no newline'"), "no newline");
}

#[test]
fn echo_variants() {
    assert_eq!(out("echo a b   c"), "a b c\n");
    assert_eq!(out("echo 'a    b'"), "a    b\n");
    assert_eq!(out("echo -n a; echo -n b; echo"), "ab\n");
    assert_eq!(out("echo -e 'x\\ty'"), "x\ty\n");
    assert_eq!(out("echo -E 'x\\ty'"), "x\\ty\n");
    assert_eq!(out("echo -e 'abc\\cdef'"), "abc");
    assert_eq!(out("echo -en 'a\\nb'"), "a\nb");
    assert_eq!(out("echo -n -e 'a\\tb'"), "a\tb");
    assert_eq!(out("echo -- -n"), "-n\n");
    assert_eq!(out("echo -x"), "-x\n");
}

#[test]
fn test_builtin() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("file"), "data").unwrap();
    std::fs::create_dir(dir.path().join("dir")).unwrap();
    std::os::unix::fs::symlink("file", dir.path().join("link")).unwrap();
    let o = ok(dir.path(), r#"
        test -e file && echo e1
        test -f file && echo f1
        test -d dir && echo d1
        test -L link && echo L1
        test -h link && echo h1
        test -s file && echo s1
        test -r file && echo r1
        test -z "" && echo z1
        test -n "x" && echo n1
        test a = a && echo eq1
        test a != b && echo ne1
        test 3 -lt 5 && echo lt1
        test 5 -ge 5 && echo ge1
        test ! -z x && echo not1
        test -z "" -a -n x && echo and1
        test -z x -o -n x && echo or1
        [ -f file ] && echo bracket1
        [ \( -z "" -o -z x \) -a -n y ] && echo group1
        [ a = b ]; echo ne_status:$?
    "#);
    let lines: Vec<&str> = o.lines().collect();
    assert_eq!(
        lines,
        vec!["e1","f1","d1","L1","h1","s1","r1","z1","n1","eq1","ne1","lt1","ge1","not1","and1","or1","bracket1","group1","ne_status:1"]
    );
    let (_, o, e) = cap_in(dir.path(), "[ -f file; echo after");
    assert_eq!(o, "after\n");
    assert!(e.contains("missing `]'"), "stderr: {:?}", e);
    let (_, o, _) = cap_in(dir.path(), "test; echo $?; test x; echo $?; test ''; echo $?");
    assert_eq!(o, "1\n0\n1\n");
}

#[test]
fn read_builtin() {
    let mut sh = Shell::new();
    sh.set_stdin_data("first line\nsecond:part:more\n\nlast\n".as_bytes().to_vec());
    let (_, o, _) = sh.capture(r#"read a; read b; read c; read -r d; echo "[$a][$b][$c][$d]""# ).unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "[first line][second:part:more][][last]\n");

    let mut sh = Shell::new();
    sh.set_stdin_data("one two three four\n".as_bytes().to_vec());
    let (_, o, _) = sh.capture("read a b c; echo \"<$a><$b><$c>\"").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "<one><two><three four>\n");

    let mut sh = Shell::new();
    sh.set_stdin_data("a:b:c\n".as_bytes().to_vec());
    let (_, o, _) = sh.capture("IFS=: read x y z; echo \"$x|$y|$z\"").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "a|b|c\n");

    let mut sh = Shell::new();
    sh.set_stdin_data("x y z\n".as_bytes().to_vec());
    let (_, o, _) = sh.capture("read -a arr; echo \"${#arr[@]} ${arr[0]} ${arr[2]}\"").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "3 x z\n");

    let mut sh = Shell::new();
    sh.set_stdin_data("hello world\nnext\n".as_bytes().to_vec());
    let (_, o, _) = sh.capture("read -n 5 x; echo \"[$x]\"; read y; echo \"[$y]\"").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "[hello]\n[world]\n");

    let mut sh = Shell::new();
    sh.set_stdin_data("abc\\\ndef rest\n".as_bytes().to_vec());
    let (_, o, _) = sh.capture("read x; echo \"[$x]\"").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "[abcdef rest]\n");

    let mut sh = Shell::new();
    sh.set_stdin_data("abc\\\ndef\n".as_bytes().to_vec());
    let (_, o, _) = sh.capture("read -r x; echo \"[$x]\"").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "[abc\\]\n");

    let mut sh = Shell::new();
    sh.set_stdin_data("no newline".as_bytes().to_vec());
    let (_, o, _) = sh.capture("read x; echo \"$?:[$x]\"; read y; echo $?").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "0:[no newline]\n1\n");

    let mut sh = Shell::new();
    sh.set_stdin_data("prompted\n".as_bytes().to_vec());
    let (_, o, e) = sh.capture("read -p 'PROMPT> ' x; echo $x").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "prompted\n");
    assert_eq!(String::from_utf8_lossy(&e), "PROMPT> ");

    let mut sh = Shell::new();
    sh.set_stdin_data("a;b;c;".as_bytes().to_vec());
    let (_, o, _) = sh.capture("read -d ';' x; echo \"[$x]\"; read -d ';' y; echo \"[$y]\"").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "[a]\n[b]\n");
}

#[test]
fn mapfile_builtin() {
    let mut sh = Shell::new();
    sh.set_stdin_data("l1\nl2\nl3\nl4\n".as_bytes().to_vec());
    let (_, o, _) = sh.capture("mapfile -t lines; echo \"${#lines[@]} ${lines[0]} ${lines[3]}\"").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "4 l1 l4\n");

    let mut sh = Shell::new();
    sh.set_stdin_data("a\nb\nc\n".as_bytes().to_vec());
    let (_, o, _) = sh.capture("readarray -t -n 2 -s 1 -O 5 arr; echo \"${!arr[@]} ${arr[@]}\"").unwrap();
    assert_eq!(String::from_utf8_lossy(&o), "5 6 b c\n");
}

#[test]
fn export_unset_and_env() {
    let dir = tempfile::tempdir().unwrap();
    let o = ok(dir.path(), "export FOO=bar; sh -c 'echo $FOO'");
    assert_eq!(o, "bar\n");
    let o = ok(dir.path(), "FOO=temp sh -c 'echo $FOO'; echo \"[${FOO-unset}]\"");
    assert_eq!(o, "temp\n[unset]\n");
    let o = ok(dir.path(), "FOO=outer; FOO=temp sh -c 'echo $FOO'; echo $FOO");
    assert_eq!(o, "temp\nouter\n");
    let o = ok(dir.path(), "FOO=local; export FOO; unset FOO; sh -c 'echo \"[${FOO-unset}]\"'");
    assert_eq!(o, "[unset]\n");
    let o = ok(dir.path(), "export -n FOO=bar; echo $FOO; sh -c 'echo \"[${FOO-unset}]\"'");
    assert_eq!(o, "bar\n[unset]\n");
    let o = ok(dir.path(), "export A=1 B=2; sh -c 'echo $A$B'");
    assert_eq!(o, "12\n");
    let (_, o, e) = cap_in(dir.path(), "readonly RO=1; RO=2; echo after");
    assert_eq!(o, "after\n");
    assert!(e.contains("readonly"), "stderr: {:?}", e);
    let o = ok(dir.path(), "readonly RO=1; echo $RO");
    assert_eq!(o, "1\n");
    let (_, _, e) = cap_in(dir.path(), "readonly RO=1; unset RO; echo after");
    assert!(e.contains("readonly"), "stderr: {:?}", e);
}

#[test]
fn declare_and_arrays() {
    assert_eq!(out("declare x=5; echo $x; declare -p x"), "5\ndeclare -- x=\"5\"\n");
    assert_eq!(out("declare -i n=7; echo $n"), "7\n");
    assert_eq!(out("declare -a a; a[1]=b; a[3]=d; declare -p a"), "declare -a a=([1]=\"b\" [3]=\"d\")\n");
    assert_eq!(out("declare -A m; m[k]=v; declare -p m"), "declare -A m=([k]=\"v\")\n");
    assert_eq!(out("declare -x E=exported; declare -p E"), "declare -x E=\"exported\"\n");
    assert_eq!(out("declare -r R=const; declare -p R"), "declare -r R=\"const\"\n");
    assert_eq!(out("declare -x -r X=1; declare -p X"), "declare -x -r X=\"1\"\n");
    assert_eq!(out("f() { declare l=local; echo $l; }; f; echo \"${l-unset}\""), "local\nunset\n");
    assert_eq!(out("f() { local a=1 b=2; echo $a$b; }; f"), "12\n");
    assert_eq!(out("x=1; f() { declare -g x=2; }; f; echo $x"), "2\n");
    assert_eq!(out("declare -a arr; arr+=(x y); declare -p arr"), "declare -a arr=([0]=\"x\" [1]=\"y\")\n");
    assert_eq!(out("declare -i x; x=3+4; echo $x"), "7\n");
    assert_eq!(out("a=(p q r); echo \"${a[@]} ${#a[@]}\"; unset 'a[1]'; echo \"${a[@]} ${#a[@]}\""), "p q r 3\np r 2\n");
    assert_eq!(out("declare -A m; m[a]=1; m[b]=2; unset 'm[a]'; echo \"${!m[@]}\""), "b\n");
}

#[test]
fn cd_pwd_and_cdpath() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    std::fs::create_dir(dir.path().join("other")).unwrap();
    let o = ok(dir.path(), "cd sub; pwd; echo $PWD; cd -; pwd; echo $OLDPWD");
    let lines: Vec<&str> = o.lines().collect();
    assert_eq!(lines.len(), 5);
    assert!(lines[0].ends_with("/sub"));
    assert_eq!(lines[0], lines[1]);
    assert_eq!(lines[2], dir.path().to_string_lossy());
    assert_eq!(lines[3], lines[2]);
    assert!(lines[4].ends_with("/sub"));
    let (_, o, e) = cap_in(dir.path(), "cd nonexistent; echo status=$?");
    assert_eq!(o, "status=1\n");
    assert!(e.contains("No such file or directory"), "stderr: {:?}", e);
    let (_, o, e) = cap_in(dir.path(), "cd sub; cd sub; echo status=$?");
    // `sub/sub` does not exist.
    assert_eq!(o, "status=1\n");
    assert!(e.contains("No such file or directory"));
    let o = ok(dir.path(), "HOME=/tmp; cd; pwd");
    assert_eq!(o, "/tmp\n");
    let o = ok(dir.path(), "mkdir -p base/target; cd base; CDPATH=:; cd target; pwd");
    assert!(o.trim().ends_with("/base/target"));
    let o = ok(dir.path(), "mkdir -p real; ln -s real sym; cd sym; pwd; cd -P .; pwd");
    let lines: Vec<&str> = o.lines().collect();
    assert!(lines[0].ends_with("/sym"), "{}", lines[0]);
    assert!(lines[1].ends_with("/real"), "{}", lines[1]);
}

#[test]
fn dirs_stack() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("a")).unwrap();
    std::fs::create_dir(dir.path().join("b")).unwrap();
    let o = ok(dir.path(), "pushd a > /dev/null; pushd ../b > /dev/null; dirs -v | wc -l; popd > /dev/null; pwd");
    let lines: Vec<&str> = o.lines().collect();
    assert_eq!(lines[0].trim(), "3");
    assert!(lines[1].ends_with("/a"), "{}", lines[1]);
    let o = ok(dir.path(), "pushd a > /dev/null; pushd > /dev/null; pwd; popd > /dev/null; dirs");
    assert!(o.starts_with(dir.path().to_string_lossy().as_ref()), "{}", o);
    let (_, _, e) = cap_in(dir.path(), "popd");
    assert!(e.contains("directory stack empty"), "stderr: {:?}", e);
}

#[test]
fn conditional_expressions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f1"), "hello").unwrap();
    std::fs::write(dir.path().join("f2"), "world").unwrap();
    let script = r#"
        x=abc
        [[ $x == a* ]] && echo glob
        [[ $x == "a*" ]] || echo quoted-literal
        [[ $x != xyz ]] && echo neq
        [[ -n $x && $x =~ ^a.c$ ]] && echo regex
        [[ abc < abd ]] && echo lt
        [[ 10 -gt 9 ]] && echo num
        [[ ! -f missing ]] && echo notfile
        [[ ( $x == abc || $x == def ) && -f f1 ]] && echo grouped
        [[ $x =~ ^(a)(b)c$ ]] && echo "groups:${BASH_REMATCH[1]}:${BASH_REMATCH[2]}"
        [[ 5 -eq 5 && 2 -lt 3 ]] && echo both
        [[ -v x ]] && echo var_set
        [[ -f f1 && f1 -nt missing_file ]] && echo newer
    "#;
    let o = ok(dir.path(), script);
    let lines: Vec<&str> = o.lines().collect();
    assert_eq!(lines, vec!["glob","quoted-literal","neq","regex","lt","num","notfile","grouped","groups:a:b","both","var_set","newer"]);
    // Missing operand errors set status 2 and print a diagnostic.
    let (_, _, e) = cap_in(dir.path(), "[[ 1 -eq 1+ ]]");
    assert!(!e.is_empty());
    let (st, _, e) = cap_in(dir.path(), "[[ x =~ ( ]]");
    assert_eq!(st, 2);
    assert!(e.contains("invalid regular expression") || e.contains("regex"), "stderr: {:?}", e);
}

#[test]
fn type_command_help() {
    assert_eq!(out("alias ll='echo hi'; shopt -s expand_aliases; type ll"), "ll is aliased to `echo hi'\n");
    assert_eq!(out("f() { :; }; type f"), "f is a function\n");
    assert_eq!(out("type printf"), "printf is a shell builtin\n");
    let ls_type = out("type ls");
    assert!(ls_type.starts_with("ls is /") && ls_type.trim_end().ends_with("/ls"), "{}", ls_type);
    assert_eq!(out("type -p ls"), out("command -v ls"));
    assert_eq!(out("type -a echo"), "echo is a shell builtin\necho is /bin/echo\n");
    assert_eq!(out("type -t ls"), "file\n");
    assert_eq!(out("command -v printf"), "printf\n");
    assert_eq!(out("command -V printf"), "printf is a shell builtin\n");
    assert_eq!(out("help echo | head -n 1"), "echo: write arguments to the standard output\n");
    let o = out("help");
    assert!(o.contains("printf") && o.contains("trap"));
}

#[test]
fn umask_and_kill_list() {
    let o = out("umask");
    assert_eq!(o.trim().len(), 4);
    assert!(o.trim().chars().all(|c| ('0'..='7').contains(&c)));
    let o = out("umask 077; umask; umask 022");
    assert_eq!(o.trim(), "0077");
    let o = out("kill -l");
    assert!(o.contains("INT") && o.contains("TERM") && o.contains("KILL"));
    assert_eq!(out("kill -l 9"), "KILL\n");
    assert_eq!(out("kill -l 15"), "TERM\n");
    assert_eq!(out("kill -l KILL"), "9\n");
    assert_eq!(out("kill -l SIGTERM"), "15\n");
}

#[test]
fn history_builtin() {
    let o = out("history -s 'echo one'; history -s 'echo two'; history");
    assert!(o.contains("echo one") && o.contains("echo two"), "{}", o);
    let o = out("history -s one; history -s two; history -s three; history 2");
    assert!(o.contains("three") && !o.contains("one"), "{}", o);
    let o = out("history -c; history | wc -l");
    assert_eq!(o.trim(), "0");
}

#[test]
fn trap_listing_and_reset() {
    assert_eq!(out("trap 'echo a' INT; trap -p"), "trap -- 'echo a' INT\n");
    assert_eq!(out("trap 'echo a' EXIT; trap -p; trap - EXIT"), "trap -- 'echo a' EXIT\n");
    assert_eq!(out("trap 'echo a' INT; trap - INT; trap -p"), "");
    assert_eq!(out("trap '' INT; trap -p INT"), "");
}

#[test]
fn special_builtin_assignments() {
    assert_eq!(out("X=1 :; echo $X"), "1\n");
    assert_eq!(out("X=1 true; echo \"[${X-unset}]\""), "[unset]\n");
    assert_eq!(out("X=1; f() { echo $X; }; X=2 f; echo $X"), "2\n1\n");
    assert_eq!(out("X=1; X=2 eval 'echo $X'; echo $X"), "2\n2\n");
}

#[test]
fn shift_and_positional() {
    assert_eq!(out("set -- a b c d; shift; echo $@; shift 2; echo $@; echo $#"), "b c d\nd\n1\n");
    let (_, o, e) = cap_in(Path::new("/tmp"), "set -- a; shift 5; echo after");
    assert_eq!(o, "after\n");
    assert!(e.contains("shift count out of range"), "stderr: {:?}", e);
    assert_eq!(out("set -- a b; set --; echo $#"), "0\n");
    assert_eq!(out("set -- -x -y; for a in \"$@\"; do echo $a; done"), "-x\n-y\n");
}

#[test]
fn times_hash_caller_ulimit() {
    let o = out("times");
    assert!(o.contains("0m0.000s"), "{}", o);
    assert_eq!(out("hash ls >/dev/null; echo $?"), "0\n");
    assert_eq!(out("caller; echo $?"), "1\n");
    let o = out("ulimit -n");
    assert!(!o.trim().is_empty());
}
