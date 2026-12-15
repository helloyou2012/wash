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

fn in_dir(script: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let mut sh = Shell::new();
    sh.set_cwd(dir.path());
    let (_, o, e) = sh.capture(script).unwrap_or_else(|e| panic!("eval error: {}", e));
    assert!(e.is_empty(), "stderr: {:?}", e);
    String::from_utf8_lossy(&o).into_owned()
}

#[test]
fn quote_removal_and_literals() {
    assert_eq!(out(r#"echo 'single $x `cmd`'"#), "single $x `cmd`\n");
    assert_eq!(out(r#"echo "double $HOME""#), format!("double {}\n", std::env::var("HOME").unwrap_or_default()));
    assert_eq!(out(r#"echo "escaped \" \\ \$ \`""#), "escaped \" \\ $ `\n");
    assert_eq!(out(r#"echo "keep \n and \t""#), "keep \\n and \\t\n");
    assert_eq!(out(r#"echo a'b'c"d"e"#), "abcde\n");
    assert_eq!(out(r#"x=1; echo "$x"'$x'"#), "1$x\n");
    assert_eq!(out(r#"echo $'tab\tnew\nend'"#), "tab\tnew\nend\n");
    assert_eq!(out(r#"echo $'\101\x42\u0043'"#), "ABC\n");
    assert_eq!(out(r#"echo $'\e[1m'"#), "\x1b[1m\n");
    assert_eq!(out("echo \\$HOME"), "$HOME\n");
    assert_eq!(out("echo \"a\\\nb\""), "ab\n");
}

#[test]
fn tilde_expansion() {
    let home = std::env::var("HOME").unwrap_or_default();
    assert_eq!(out("echo ~"), format!("{}\n", home));
    assert_eq!(out("echo ~/x"), format!("{}/x\n", home));
    assert_eq!(out("echo '~'"), "~\n");
    assert_eq!(out("echo a~"), "a~\n");
    assert_eq!(out("HOME=/hh; echo ~/f"), "/hh/f\n");
    assert_eq!(out("HOME=/hh; x=~/f; echo $x"), "/hh/f\n");
    assert_eq!(out("HOME=/hh; x=a:~/f; echo $x"), "a:/hh/f\n");
    assert_eq!(out("cd /tmp; echo ~+"), "/tmp\n");
    assert_eq!(out("cd /tmp; cd /usr; echo ~-"), "/tmp\n");
}

#[test]
fn parameter_operators() {
    assert_eq!(out("echo ${undefined}."), ".\n");
    assert_eq!(out("x=; echo ${x:+alt}."), ".\n");
    assert_eq!(out("x=v; echo ${x:+alt}."), "alt.\n");
    assert_eq!(out("echo ${undefined-alt} ${undefined:-alt}"), "alt alt\n");
    assert_eq!(out("x=; printf '<%s>' ${x-alt} ${x:-alt}"), "<alt>");
    assert_eq!(out("echo ${u:=set} $u"), "set set\n");
    assert_eq!(out("f() { local x; echo ${x:=fromf}; }; f; echo ${x-unset}"), "fromf\nunset\n");
    {
        let mut sh = Shell::new();
        let err = sh.eval("echo ${missing:?oops}; echo after").unwrap_err();
        assert!(err.message.contains("oops"), "err={:?}", err);
    }
    {
        // Inside a subshell the error only fails the subshell.
        let (_, o, e) = cap("( echo ${missing:?oops}; echo unreachable ); echo after");
        assert_eq!(o, "after\n");
        assert!(e.contains("oops"), "stderr: {:?}", e);
    }
    assert_eq!(out("p=/usr/local/bin/file.txt; echo ${p##*/} ${p%/*}"), "file.txt /usr/local/bin\n");
    assert_eq!(out("p=aXbXc; echo ${p#*X} ${p##*X} ${p%X*} ${p%%X*}"), "bXc c aXb a\n");
    assert_eq!(out("x=hello; echo ${x/l/L} ${x//l/L}"), "heLlo heLLo\n");
    assert_eq!(out("x=a.b.c; echo ${x/#a/A} ${x/%.c/C}"), "A.b.c a.bC\n");
    assert_eq!(out("x=hello; echo ${x^} ${x^^}"), "Hello HELLO\n");
    assert_eq!(out("x=HELLO; echo ${x,} ${x,,}"), "hELLO hello\n");
    assert_eq!(out("x=abcdef; echo ${x:2} ${x:2:2} ${x: -2} ${x:0:-1}"), "cdef cd ef abcde\n");
    assert_eq!(out("x=abcdef; n=2; echo ${x:n:3}"), "cde\n");
    assert_eq!(out("x=abc; echo ${#x}"), "3\n");
    assert_eq!(out("x=abc; y=x; echo ${!y}"), "abc\n");
    assert_eq!(out("foo_a=1; foo_b=2; echo ${!foo_*}"), "foo_a foo_b\n");
    assert_eq!(out("x=hello; echo ${x%l*} ${x%%l*} ${x##h*e}"), "hel he llo\n");
    assert_eq!(out("unset x; printf '<%s>' ${x:-'c d'}"), "<c d>");
    assert_eq!(out("unset x; printf '<%s>' ${x:-a b}"), "<a><b>");
    assert_eq!(out("unset x; printf '<%s>' ${x:-\"a b\"}"), "<a b>");
    assert_eq!(out("unset x; printf '<%s>' ${x:-a b}"), "<a><b>");
}

#[test]
fn word_splitting_ifs() {
    assert_eq!(out("x='a b c'; printf '<%s>' $x"), "<a><b><c>");
    assert_eq!(out("x='  a   b  '; printf '<%s>' $x"), "<a><b>");
    assert_eq!(out("x='a:b:c'; IFS=:; printf '<%s>' $x"), "<a><b><c>");
    assert_eq!(out("x='a::b:'; IFS=:; printf '<%s>' $x"), "<a><><b>");
    assert_eq!(out("x=':a'; IFS=:; printf '<%s>' $x"), "<><a>");
    assert_eq!(out("x='a b:c'; IFS=': '; printf '<%s>' $x"), "<a><b><c>");
    assert_eq!(out("x='a b'; IFS=; printf '<%s>' $x"), "<a b>");
    assert_eq!(out("IFS=:; x='a:b'; printf '<%s>' $x"), "<a><b>");
    assert_eq!(out("x='a b'; printf '<%s>' pre$x"), "<prea><b>");
    assert_eq!(out("x='a b'; printf '<%s>' \"pre\"$x"), "<prea><b>");
    assert_eq!(out("x='a b'; printf '<%s>' $x\"post\""), "<a><bpost>");
    // Literal text is never split on IFS characters.
    assert_eq!(out("IFS=:; printf '<%s>' a:b c:d"), "<a:b><c:d>");
    // Empty expansions.
    assert_eq!(out("x=; printf '<%s>' pre$x"), "<pre>");
    assert_eq!(out("x=; printf '<%s>' \"$x\""), "<>");
    assert_eq!(out("printf '<%s>' \"\" ''"), "<><>");
    assert_eq!(out("printf '<%s>' a\"\"b"), "<ab>");
}

#[test]
fn at_star_semantics() {
    assert_eq!(out(r#"set -- "a b" c; printf '<%s>' "$@""#), "<a b><c>");
    assert_eq!(out(r#"set -- "a b" c; printf '<%s>' $@"#), "<a><b><c>");
    assert_eq!(out(r#"set -- "a b" c; printf '<%s>' "$*""#), "<a b c>");
    assert_eq!(out(r#"set -- "a b" c; IFS=:; printf '<%s>' "$*""#), "<a b:c>");
    assert_eq!(out(r#"set --; f() { echo $#; }; f "$@"; f a"#), "0\n1\n");
    assert_eq!(out(r#"set --; printf '<%s>' "$*""#), "<>");
    assert_eq!(out(r#"set -- "" ""; printf '<%s>' "$@""#), "<><>");
    assert_eq!(out(r#"set -- a b c; printf '<%s>' pre"$@"post"#), "<prea><b><cpost>");
    assert_eq!(out(r#"set --; printf '<%s>' pre"$@"post"#), "<prepost>");
    assert_eq!(out(r#"set -- "a b" c; printf '<%s>' x$@y"#), "<xa><b><cy>");
}

#[test]
fn arrays() {
    assert_eq!(out("a=(one two three); echo ${a[0]} ${a[2]} ${#a[@]}"), "one three 3\n");
    assert_eq!(out("a=(one two); a[5]=six; echo ${a[@]}"), "one two six\n");
    assert_eq!(out("a=(one two); a+=(three); echo ${a[@]}"), "one two three\n");
    assert_eq!(out("a[2]=x; echo ${!a[@]}"), "2\n");
    assert_eq!(out("a=(x y z); printf '<%s>' \"${a[@]}\""), "<x><y><z>");
    assert_eq!(out("a=(x y z); printf '<%s>' \"${a[*]}\""), "<x y z>");
    assert_eq!(out("a=(a b c d); echo ${a[@]:1:2}"), "b c\n");
    assert_eq!(out("a=(one two); echo ${a[@]#o} ${a[@]%o}"), "ne two one tw\n");
    assert_eq!(out("a=(hello world); echo ${a[@]^^}"), "HELLO WORLD\n");
    assert_eq!(out("a=(x y); echo ${#a[0]}"), "1\n");
    assert_eq!(out("a=(1 2 3); a[1]=two; echo ${a[@]}"), "1 two 3\n");
    assert_eq!(out("a=(a b); a+=(c d); echo ${#a[@]} ${a[3]}"), "4 d\n");
}

#[test]
fn assoc_arrays() {
    assert_eq!(out("declare -A m; m[foo]=bar; m[baz]=qux; echo ${m[foo]} ${m[baz]} ${#m[@]}"), "bar qux 2\n");
    assert_eq!(out("declare -A m; m[x]=1; m[y]=2; echo ${!m[@]}"), "x y\n");
    assert_eq!(out("declare -A m; m[k]+=a; m[k]+=b; echo ${m[k]}"), "ab\n");
}

#[test]
fn arithmetic_expansion() {
    assert_eq!(out("echo $((2+3*4)) $(((2+3)*4)) $((2**8))"), "14 20 256\n");
    assert_eq!(out("echo $((10/3)) $((10%3)) $((-7/2))"), "3 1 -3\n");
    assert_eq!(out("echo $((1<<10)) $((1024>>3)) $((5&3)) $((5|3)) $((5^3))"), "1024 128 1 7 6\n");
    assert_eq!(out("echo $((1<2)) $((2<=2)) $((3>4)) $((3!=3)) $((1&&0)) $((1||0))"), "1 1 0 0 0 1\n");
    assert_eq!(out("echo $((0 ? 1 : 2)) $((1 ? 3 : 4)) $((1,2,3))"), "2 3 3\n");
    assert_eq!(out("x=5; echo $((x++)) $x $((++x)) $x"), "5 6 7 7\n");
    assert_eq!(out("x=10; echo $((x-=3)) $((x*=2)) $((x/=7)) $((x%=3))"), "7 14 2 2\n");
    assert_eq!(out("echo $((0x1f)) $((0777)) $((2#1101)) $((16#ff)) $((36#z))"), "31 511 13 255 35\n");
    assert_eq!(out("x=3; y=x; echo $((y+1))"), "4\n");
    assert_eq!(out("a=(10 20); i=1; echo $((a[i]+5)) $((a[0]++)) ${a[0]}"), "25 10 11\n");
    assert_eq!(out("echo $((2147483647 + 1))"), "2147483648\n");
    assert_eq!(out("x=4; ((x > 3)) && echo big"), "big\n");
    assert_eq!(out("echo $(( $((2+1)) * 3 ))"), "9\n");
    assert_eq!(out("a=2; echo $((a ** 3 ** 2))"), "512\n");
}

#[test]
fn command_substitution_details() {
    assert_eq!(out("echo \"$(printf 'a\\n\\n\\n')\"x"), "ax\n");
    assert_eq!(out("x=$(false); echo $?"), "1\n");
    assert_eq!(out("x=$(true); echo $?"), "0\n");
    assert_eq!(out("(exit 7); echo $?"), "7\n");
    assert_eq!(out("echo \"$(echo \"quoted ) paren\")\""), "quoted ) paren\n");
    assert_eq!(out("echo $(case x in x) echo hi;; esac)"), "hi\n");
    // Large output crossing the OS pipe buffer must not deadlock.
    let big = out("x=$(for i in $(seq 1 20000); do echo 0123456789; done); echo ${#x}");
    assert_eq!(big.trim(), "219999");
    assert_eq!(out("echo $(cat <<EOF\nheredoc in subst\nEOF\n)"), "heredoc in subst\n");
    assert_eq!(out("echo $(( $(echo 3) + 4 ))"), "7\n");
}

#[test]
fn globbing() {
    let script = r#"
        touch a.txt b.txt c.md .hidden
        mkdir sub; touch sub/x.txt sub/y.md sub/.dot
        echo *.txt
        echo *.nomatch
        echo ?.txt
        echo [ab].txt
        echo [!a].txt
        echo .*
        echo sub/*.txt
        echo */*.md
        echo *.txt sub
    "#;
    let o = in_dir(script);
    let lines: Vec<&str> = o.lines().collect();
    assert_eq!(lines[0], "a.txt b.txt");
    assert_eq!(lines[1], "*.nomatch");
    assert_eq!(lines[2], "a.txt b.txt");
    assert_eq!(lines[3], "a.txt b.txt");
    assert_eq!(lines[4], "b.txt");
    assert_eq!(lines[5], ".hidden");
    assert_eq!(lines[6], "sub/x.txt");
    assert_eq!(lines[7], "sub/y.md");
    assert_eq!(lines[8], "a.txt b.txt sub");
}

#[test]
fn globstar_and_options() {
    let script = r#"
        mkdir -p a/b/c; touch top.txt a/one.txt a/b/two.txt a/b/c/three.txt a/b/c/.hid
        shopt -s globstar
        echo **/*.txt
        echo a/**/three.txt
        shopt -u globstar
        echo **/*.txt
    "#;
    let o = in_dir(script);
    let lines: Vec<&str> = o.lines().collect();
    assert_eq!(lines[0], "a/b/c/three.txt a/b/two.txt a/one.txt top.txt");
    assert_eq!(lines[1], "a/b/c/three.txt");
    assert_eq!(lines[2], "a/one.txt");
}

#[test]
fn glob_options() {
    let script = r#"
        touch a.txt b.txt .hidden
        shopt -s nullglob
        printf '<%s>' *.zzz; echo
        shopt -u nullglob
        shopt -s dotglob
        printf '<%s>' *; echo
        shopt -u dotglob
        shopt -s nocaseglob
        echo *.TXT
        shopt -u nocaseglob
        set -f
        echo *.txt
        set +f
        echo *.txt
    "#;
    let o = in_dir(script);
    let lines: Vec<&str> = o.lines().collect();
    assert_eq!(lines[0], "<>");
    assert_eq!(lines[1], "<.hidden><a.txt><b.txt>");
    assert_eq!(lines[2], "a.txt b.txt");
    assert_eq!(lines[3], "*.txt");
    assert_eq!(lines[4], "a.txt b.txt");
}

#[test]
fn glob_quoted_metachars() {
    let script = r#"
        touch 'a*b' ab
        echo a\*b
        echo "a*b"
        echo a*b
    "#;
    let o = in_dir(script);
    let lines: Vec<&str> = o.lines().collect();
    assert_eq!(lines[0], "a*b");
    assert_eq!(lines[1], "a*b");
    assert_eq!(lines[2], "a*b ab");
}

#[test]
fn failglob_and_redirect_glob() {
    let mut sh = Shell::new();
    let dir = tempfile::tempdir().unwrap();
    sh.set_cwd(dir.path());
    let res = sh.capture("shopt -s failglob; echo *.nope");
    assert!(res.is_err() || res.unwrap().0 != 0);
}

#[test]
fn heredoc_expansion_and_quoting() {
    let o = out("x=val\ncat <<EOF\nhello $x $(echo sub) $((1+2))\nEOF\n");
    assert_eq!(o, "hello val sub 3\n");
    let o = out("x=val\ncat <<'EOF'\nhello $x $(echo sub)\nEOF\n");
    assert_eq!(o, "hello $x $(echo sub)\n");
    let o = out("cat <<-EOF\n\tindented $((1+1))\n\t\tEOF\n");
    assert_eq!(o, "indented 2\n");
    let o = out("cat <<EOF1; cat <<EOF2\nfirst\nEOF1\nsecond\nEOF2\n");
    assert_eq!(o, "first\nsecond\n");
    let o = out("x='a b'\ncat <<EOF\n$x\nEOF\n");
    assert_eq!(o, "a b\n");
}

#[test]
fn assignment_values_not_split() {
    assert_eq!(out("x='a b'; y=$x; echo \"$y\""), "a b\n");
    assert_eq!(out("x='a  b  c'; y=$x; printf '<%s>' $y"), "<a><b><c>");
    assert_eq!(out("x='*.txt'; echo $x"), "*.txt\n");
    assert_eq!(out("p=q; x=$p=1; echo $x"), "q=1\n");
}

#[test]
fn ansi_c_and_nested_quotes() {
    assert_eq!(out(r#"echo $'it\'s'"#), "it's\n");
    assert_eq!(out(r#"echo "$(echo "inner $((1+1))")""#), "inner 2\n");
    assert_eq!(out(r#"echo "${x:-"a b"}" 2>/dev/null"#), "a b\n");
    // Backtick inside command substitution.
    assert_eq!(out("echo $(echo `echo deep`)"), "deep\n");
}

#[test]
fn nounset_errors() {
    let mut sh = Shell::new();
    let err = sh.eval("set -u; echo $nosuchvar").unwrap_err();
    assert!(err.message.contains("unbound variable"), "{:?}", err);
    assert_eq!(out("set -u; set -- a b; echo $@ $# $?"), "a b 2 0\n");
    assert_eq!(out("set -u; echo ${nosuch:-fallback}"), "fallback\n");
}
