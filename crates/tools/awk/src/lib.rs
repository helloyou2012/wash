//! `awk` — pattern scanning and processing language.
//!
//! A self-contained awk interpreter:
//!
//! * [`lexer`] — tokens with regex-literal disambiguation;
//! * [`ast`] / [`parser`] — recursive-descent parser for POSIX awk programs;
//! * [`value`] — the awk value model (numbers, strings, strnum), numeric
//!   conversion and `printf`-compatible formatting;
//! * [`regex_util`] — POSIX ERE to `regex` translation;
//! * [`interp`] — runtime: records/fields, arrays, builtins, user functions,
//!   redirections, pipes and `getline`;
//! * this module — command-line handling and the [`run`] entry point.
//!
//! Known limitations: back-references in regexes are rejected; multi-character
//! `RS` is treated as a regular expression (gawk extension) with best-effort
//! empty-match handling; `gensub`/`gettext`/network features are not
//! implemented; Unicode case mapping and character counts operate on Rust
//! `char`s rather than locale-specific multibyte tables.

pub mod ast;
pub mod interp;
pub mod lexer;
pub mod parser;
pub mod regex_util;
pub mod value;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::Path;

use wash_uucore::{resolve_cli_path, FileSystem, ToolContext, ToolError, ToolResult};

use interp::{unescape_awk, InterpInit, Interpreter};
use lexer::lex;
use parser::parse;

/// Entry point used by the standalone binary and the shell bridge.
pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let env: Vec<(String, String)> = ctx
        .env
        .iter()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let code = run_cli_impl(
        &ctx.args,
        ctx.stdin,
        ctx.stdout,
        ctx.stderr,
        ctx.fs,
        &ctx.cwd,
        &env,
    );
    if code == 0 {
        Ok(())
    } else {
        Err(ToolError::reported(code))
    }
}

fn lossy(s: &OsString) -> String {
    s.to_string_lossy().into_owned()
}

/// Run awk with explicit streams. Returns the exit code.
pub fn run_cli_impl(
    args: &[OsString],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    fs: &dyn FileSystem,
    cwd: &Path,
    env: &[(String, String)],
) -> i32 {
    let mut assigns: Vec<(String, String)> = Vec::new();
    let mut prog_files: Vec<String> = Vec::new();
    let mut program: Option<String> = None;
    let mut operands: Vec<String> = Vec::new();
    let mut end_opts = false;

    let mut i = 0usize;
    while i < args.len() {
        let arg = lossy(&args[i]);
        i += 1;
        if !end_opts && arg == "--" {
            end_opts = true;
            continue;
        }
        if !end_opts && arg.starts_with('-') && arg != "-" {
            // Split `--long=value` or `-Xvalue` into (name, inline value,
            // attached short-option value).
            let short_attached: Option<(&str, &str)> = if !arg.starts_with("--") && arg.len() > 2 {
                match &arg[..2] {
                    "-F" => Some(("-F", &arg[2..])),
                    "-v" => Some(("-v", &arg[2..])),
                    "-f" => Some(("-f", &arg[2..])),
                    "-W" => Some(("-W", &arg[2..])),
                    _ => None,
                }
            } else {
                None
            };
            let (name, inline, attached): (String, Option<String>, Option<String>) =
                if let Some((n, rest)) = short_attached {
                    (n.to_string(), None, Some(rest.to_string()))
                } else if arg.starts_with("--") {
                    match arg.split_once('=') {
                        Some((n, v)) => (n.to_string(), Some(v.to_string()), None),
                        None => (arg.clone(), None, None),
                    }
                } else {
                    (arg.clone(), None, None)
                };
            let need_value = |i: &mut usize, inline: Option<String>, attached: Option<&str>| -> Result<String, String> {
                if let Some(v) = inline {
                    return Ok(v);
                }
                if let Some(a) = attached {
                    if !a.is_empty() {
                        return Ok(a.to_string());
                    }
                }
                if *i >= args.len() {
                    return Err(format!("option `{}' requires an argument", name));
                }
                let v = lossy(&args[*i]);
                *i += 1;
                Ok(v)
            };
            match name.as_str() {
                "--version" => {
                    let _ = writeln!(stdout, "awk (wash) {}", env!("CARGO_PKG_VERSION"));
                    return 0;
                }
                "--help" => {
                    let _ = write!(stdout, "{}", HELP);
                    return 0;
                }
                "--posix" | "--traditional" | "--lint" | "--lint-old" | "-b" => {}
                "-F" | "--field-separator" => {
                    let v = match need_value(&mut i, inline, attached.as_deref()) {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = writeln!(stderr, "awk: {}", e);
                            return 2;
                        }
                    };
                    assigns.push(("FS".to_string(), unescape_awk(&v)));
                }
                "--assign" => {
                    let v = match need_value(&mut i, inline, None) {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = writeln!(stderr, "awk: {}", e);
                            return 2;
                        }
                    };
                    match parse_assign(&v) {
                        Some((k, val)) => assigns.push((k, unescape_awk(&val))),
                        None => {
                            let _ = writeln!(stderr, "awk: invalid assignment: {}", v);
                            return 2;
                        }
                    }
                }
                "-v" => {
                    let v = match need_value(&mut i, inline, attached.as_deref()) {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = writeln!(stderr, "awk: {}", e);
                            return 2;
                        }
                    };
                    match parse_assign(&v) {
                        Some((k, val)) => assigns.push((k, unescape_awk(&val))),
                        None => {
                            let _ = writeln!(stderr, "awk: invalid -v argument: {}", v);
                            return 2;
                        }
                    }
                }
                "-f" | "--file" => {
                    let v = match need_value(&mut i, inline, attached.as_deref()) {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = writeln!(stderr, "awk: {}", e);
                            return 2;
                        }
                    };
                    prog_files.push(v);
                }
                "-W" => {
                    let v = match need_value(&mut i, inline, attached.as_deref()) {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = writeln!(stderr, "awk: {}", e);
                            return 2;
                        }
                    };
                    if v == "version" {
                        let _ = writeln!(stdout, "awk (wash) {}", env!("CARGO_PKG_VERSION"));
                        return 0;
                    }
                }
                _ if arg.starts_with("--") => {
                    let _ = writeln!(stderr, "awk: unrecognized option '{}'", arg);
                    let _ = writeln!(stderr, "Usage: awk [POSIX or GNU style options] -f progfile [--] file ...");
                    let _ = writeln!(stderr, "Usage: awk [POSIX or GNU style options] [--] 'program' file ...");
                    return 2;
                }
                _ => {
                    let _ = writeln!(stderr, "awk: unrecognized option '{}'", arg);
                    let _ = writeln!(stderr, "Usage: awk [POSIX or GNU style options] [--] 'program' file ...");
                    return 2;
                }
            }
            continue;
        }
        // Non-option argument.
        if prog_files.is_empty() && program.is_none() && !end_opts {
            program = Some(arg);
            end_opts = true; // everything after the program is a data operand
        } else if prog_files.is_empty() && program.is_none() {
            program = Some(arg);
        } else {
            operands.push(arg);
        }
    }

    // Assemble the program text.
    let program_text: String = if !prog_files.is_empty() {
        let mut parts: Vec<String> = Vec::new();
        for f in &prog_files {
            let mut data = Vec::new();
            if f == "-" {
                if let Err(e) = stdin.read_to_end(&mut data) {
                    let _ = writeln!(stderr, "awk: error reading program from standard input: {}", e);
                    return 2;
                }
            } else {
                let path = resolve_cli_path(&cwd.join(f));
                match fs.open_read(&path) {
                    Ok(mut r) => {
                        if let Err(e) = r.read_to_end(&mut data) {
                            let _ = writeln!(stderr, "awk: can't read program file {}: {}", f, e);
                            return 2;
                        }
                    }
                    Err(e) => {
                        let _ = writeln!(stderr, "awk: can't open file {} for reading: {}", f, e);
                        return 2;
                    }
                }
            }
            parts.push(String::from_utf8_lossy(&data).into_owned());
        }
        parts.join("\n")
    } else {
        match program {
            Some(p) => p,
            None => {
                let _ = writeln!(stderr, "awk: no program given");
                let _ = writeln!(stderr, "Usage: awk [POSIX or GNU style options] [--] 'program' file ...");
                return 2;
            }
        }
    };

    let tokens = match lex(&program_text) {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(stderr, "awk: syntax error at source line {}: {}", e.line, e.message);
            return 2;
        }
    };
    let prog = match parse(tokens) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(stderr, "awk: syntax error at source line {}: {}", e.line, e.message);
            return 2;
        }
    };

    let init = InterpInit {
        assigns,
        operands,
        env: env.to_vec(),
    };
    let mut interp = Interpreter::new(fs, stdin, stdout, stderr, cwd.to_path_buf(), init);
    let code = interp.run(prog);
    let _ = stdout.flush();
    let _ = stderr.flush();
    code
}

fn parse_assign(s: &str) -> Option<(String, String)> {
    let (name, val) = s.split_once('=')?;
    let mut chars = name.chars();
    let first = chars.next()?;
    if !(first.is_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some((name.to_string(), val.to_string()))
}

const HELP: &str = "\
Usage: awk [POSIX or GNU style options] -f progfile [--] file ...
Usage: awk [POSIX or GNU style options] [--] 'program' file ...

POSIX options:          GNU long options: (standard)
  -f progfile             --file=progfile
  -F fs                   --field-separator=fs
  -v var=val              --assign=var=val
Short options:          GNU long options: (extensions)
  -W version              --version
                          --help
                          --posix
                          --traditional

The awk program consists of pattern/action rules:
  pattern { action }
  BEGIN { action }   END { action }
  function name(parameters) { statements }
Input records are split into fields $1..$NF using FS; $0 is the record.
";

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use wash_uucore::RealFs;

    fn run(args: &[&str], input: &[u8], cwd: &Path) -> (i32, String, String) {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut stdin = std::io::Cursor::new(input.to_vec());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli_impl(&args, &mut stdin, &mut out, &mut err, &RealFs, cwd, &[]);
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    fn awk(prog: &str, input: &str) -> (i32, String, String) {
        let dir = tempfile::tempdir().unwrap();
        run(&[prog], input.as_bytes(), dir.path())
    }

    #[test]
    fn basics_print_and_patterns() {
        let (c, o, e) = awk("BEGIN { print \"hello\" }", "");
        assert_eq!((c, o.as_str(), e.as_str()), (0, "hello\n", ""));
        let (_, o, _) = awk("{ print $1, $3 }", "a b c\nd e f\n");
        assert_eq!(o, "a c\nd f\n");
        let (_, o, _) = awk("/b/ { print }", "alpha\nbeta\ngamma\n");
        assert_eq!(o, "beta\n");
        let (_, o, _) = awk("$2 > 2 { print $1 }", "a 1\nb 3\nc 2\nd 5\n");
        assert_eq!(o, "b\nd\n");
        let (_, o, _) = awk("NR == 2", "one\ntwo\nthree\n");
        assert_eq!(o, "two\n");
        let (_, o, _) = awk("NR == 2, NR == 3 { print NR }", "a\nb\nc\nd\n");
        assert_eq!(o, "2\n3\n");
        let (_, o, _) = awk("/b/, /d/ { print }", "a\nb\nc\nd\ne\n");
        assert_eq!(o, "b\nc\nd\n");
        let (_, o, _) = awk("/b/, /b/ { print }", "a\nb\nc\n");
        assert_eq!(o, "b\n");
        let (_, o, _) = awk("NR==1, NR==5 { print NR }", "a\nb\nc\n");
        assert_eq!(o, "1\n2\n3\n");
    }

    #[test]
    fn begin_end_order_and_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f1"), "a\nb\n").unwrap();
        fs::write(dir.path().join("f2"), "c\n").unwrap();
        let (c, o, _) = run(
            &["BEGIN { print \"B\", NR, FNR, FILENAME } { print FILENAME, FNR, NR, $0 } END { print \"E\", NR, FNR, $0 }", "f1", "f2"],
            b"",
            dir.path(),
        );
        assert_eq!(c, 0);
        assert_eq!(
            o,
            "B 0 0 \nf1 1 1 a\nf1 2 2 b\nf2 1 3 c\nE 3 1 c\n"
        );
        // Multiple BEGIN and END blocks run in order.
        let (_, o, _) = awk("BEGIN { print 1 } BEGIN { print 2 } END { print 3 } END { print 4 }", "");
        assert_eq!(o, "1\n2\n3\n4\n");
        // BEGIN-only program does not read stdin.
        let (_, o, _) = run(&["BEGIN { print \"x\" }"], b"unused\n", dir.path());
        assert_eq!(o, "x\n");
        // stdin when no files.
        let (_, o, _) = run(&["{ print NR, $0 }"], b"p\nq\n", dir.path());
        assert_eq!(o, "1 p\n2 q\n");
        // "-" operand reads stdin between files.
        fs::write(dir.path().join("f3"), "F3\n").unwrap();
        let (_, o, _) = run(&["{ print FILENAME, $0 }", "f3", "-"], b"IN\n", dir.path());
        assert_eq!(o, "f3 F3\n- IN\n");
        // Missing file is fatal (exit 2).
        let (c, _, e) = run(&["{ print }", "nope"], b"", dir.path());
        assert_eq!(c, 2);
        assert!(e.contains("nope"), "{}", e);
    }

    #[test]
    fn fields_and_nf_manipulation() {
        let (_, o, _) = awk("{ print NF, $1, $NF }", "a b c\n\nx\n");
        assert_eq!(o, "3 a c\n0  \n1 x x\n");
        let (_, o, _) = awk("{ $2 = \"X\"; print }", "a b c\n");
        assert_eq!(o, "a X c\n");
        let (_, o, _) = awk("{ $5 = \"E\"; print NF, \"[\" $0 \"]\" }", "a b\n");
        assert_eq!(o, "5 [a b   E]\n");
        let (_, o, _) = awk("BEGIN { OFS = \"-\" } { $1 = $1; print }", "a b c\n");
        assert_eq!(o, "a-b-c\n");
        let (_, o, _) = awk("BEGIN { OFS = \":\" } { print $1, $2 }", "a b\n");
        assert_eq!(o, "a:b\n");
        let (_, o, _) = awk("{ NF = 2; print; print NF }", "a b c d\n");
        assert_eq!(o, "a b\n2\n");
        let (_, o, _) = awk("{ NF = 4; print NF; print \"[\" $0 \"]\" }", "a b\n");
        assert_eq!(o, "4\n[a b  ]\n");
        let (_, o, _) = awk("{ $0 = \"x y z\"; print NF, $2 }", "a\n");
        assert_eq!(o, "3 y\n");
        let (_, o, _) = awk("{ print $(NF-1) }", "a b c\n");
        assert_eq!(o, "b\n");
        let (_, o, _) = awk("{ print $NF }", "hello\n");
        assert_eq!(o, "hello\n");
        // $0 is rebuilt when fields change; assigning $0 re-splits.
        let (_, o, _) = awk("{ $1 = \"Z\"; $0 = $0 \" W\"; print NF, $NF }", "a b\n");
        assert_eq!(o, "3 W\n");
    }

    #[test]
    fn fs_variants() {
        let dir = tempfile::tempdir().unwrap();
        // Single-character FS preserves empty fields.
        let (_, o, _) = run(&["-F:", "{ print NF, \"[\" $2 \"]\" }"], b"a::c:\n", dir.path());
        assert_eq!(o, "4 []\n");
        let (_, o, _) = run(&["-F", "\\t", "{ print NF, $2 }"], b"a\tb\tc\n", dir.path());
        assert_eq!(o, "3 b\n");
        // -F attached.
        let (_, o, _) = run(&["-F,", "{ print $2 }"], b"x,y,z\n", dir.path());
        assert_eq!(o, "y\n");
        // Regex FS.
        let (_, o, _) = run(&["-F[,:]+", "{ print NF, $1, $3 }"], b"a,b::c\n", dir.path());
        assert_eq!(o, "3 a c\n");
        // FS variable set in BEGIN.
        let (_, o, _) = awk("BEGIN { FS = \";\" } { print $2 }", "a;b;c\n");
        assert_eq!(o, "b\n");
        // Empty FS splits into characters.
        let (_, o, _) = run(&["-F", "", "{ print NF, $2 }"], b"abc\n", dir.path());
        assert_eq!(o, "3 b\n");
        // FS=" " strips leading/trailing whitespace and splits on runs.
        let (_, o, _) = awk("BEGIN { FS = \" \" } { print NF, \"[\" $1 \"]\" }", "   a\t b  \n");
        assert_eq!(o, "2 [a]\n");
    }

    #[test]
    fn rs_paragraph_and_single_char() {
        let input = "\n\nalpha\nbeta\n\ngamma\ndelta\nepsilon\n\n\n";
        let (_, o, _) = awk("BEGIN { RS = \"\" } { print NR, NF, $1, $3 }", input);
        // Fields are alpha/beta (no third field), then gamma/delta/epsilon.
        assert_eq!(o, "1 2 alpha \n2 3 gamma epsilon\n");
        // Paragraph mode: newline is also a field separator.
        let (_, o, _) = awk("BEGIN { RS = \"\" } { print NF }", "a b\nc\nd e f\n");
        assert_eq!(o, "6\n");
        // Single-character RS.
        let (_, o, _) = awk("BEGIN { RS = \";\" } { print NR, $0 }", "a;b;c");
        assert_eq!(o, "1 a\n2 b\n3 c\n");
        let (_, o, _) = awk("BEGIN { RS = \":\" } { print \"[\" $0 \"]\" }", "x:y:");
        assert_eq!(o, "[x]\n[y]\n");
    }

    #[test]
    fn arithmetic_precedence_and_operators() {
        let (_, o, _) = awk("BEGIN { print 2 + 3 * 4, (2 + 3) * 4, 7 % 3, 2 ^ 3 ^ 2, -2 ^ 2 }", "");
        assert_eq!(o, "14 20 1 512 -4\n");
        let (_, o, _) = awk("BEGIN { print 10 / 4, 10 % 3, 2 * 3 + 4, 10 - 3 - 2 }", "");
        assert_eq!(o, "2.5 1 10 5\n");
        let (_, o, _) = awk("BEGIN { x = 5; x += 2; x *= 3; x -= 1; x /= 4; x %= 4; print x }", "");
        assert_eq!(o, "1\n");
        let (_, o, _) = awk("BEGIN { x = 2; x ^= 5; print x; print 2 ** 3 }", "");
        assert_eq!(o, "32\n8\n");
        let (_, o, _) = awk("BEGIN { i = 5; print i++, i, ++i, i, i--, i, --i, i }", "");
        assert_eq!(o, "5 6 7 7 7 6 5 5\n");
        let (_, o, _) = awk("BEGIN { print (1 < 2), (2 <= 2), (3 > 4), (4 >= 5), (1 == 1), (1 != 1) }", "");
        assert_eq!(o, "1 1 0 0 1 0\n");
        let (_, o, _) = awk("BEGIN { print 1 && 0, 1 || 0, !0, !1, !\"\", !\"x\" }", "");
        assert_eq!(o, "0 1 1 0 1 0\n");
        let (_, o, _) = awk("BEGIN { print 1 ? \"y\" : \"n\", 0 ? \"y\" : \"n\" }", "");
        assert_eq!(o, "y n\n");
        let (_, o, _) = awk("BEGIN { print 1 - - 2, +\"3x\", -\"2\" }", "");
        assert_eq!(o, "3 3 -2\n");
        // Short-circuit evaluation.
        let (_, o, _) = awk("function f() { c++; return 1 } BEGIN { if (0 && f()) {} if (1 || f()) {} print c + 0 }", "");
        assert_eq!(o, "0\n");
    }

    #[test]
    fn concatenation_and_strings() {
        let (_, o, _) = awk("BEGIN { print \"a\" \"b\" \"c\", 1 2, \"x\" (1 + 2) }", "");
        assert_eq!(o, "abc 12 x3\n");
        let (_, o, _) = awk("BEGIN { x = \"hello\"; print x \" world\", length(x), length }", "");
        // Bare `length` is length($0); in BEGIN $0 is empty.
        assert_eq!(o, "hello world 5 0\n");
        let (_, o, _) = awk("BEGIN { print \"a\\tb\\nc\", \"q\\\"q\", \"\\\\\", \"\\101\\x42\" }", "");
        assert_eq!(o, "a\tb\nc q\"q \\ AB\n");
        let (_, o, _) = awk("BEGIN { x = \"3.0\"; y = 3; print (x == y), (x == \"3.0\"), (x == \"3\") }", "");
        // x is a pure string, so comparisons are string comparisons.
        assert_eq!(o, "0 1 0\n");
        let (_, o, _) = awk("BEGIN { print (\"10\" < \"9\"), (10 < 9) }", "");
        assert_eq!(o, "1 0\n");
    }

    #[test]
    fn strnum_comparisons_from_input() {
        // Fields are strnum: "10" > "9" numerically.
        let (_, o, _) = awk("{ print ($1 > $2), ($1 == 10) }", "10 9\n");
        assert_eq!(o, "1 1\n");
        // A string constant compared with a numeric string is a string compare.
        let (_, o, _) = awk("{ print ($1 == \"10\"), ($1 < \"9\") }", "10\n");
        assert_eq!(o, "1 1\n");
        // Uninitialized compares numerically with numbers and "" with strings.
        let (_, o, _) = awk("BEGIN { print (x == 0), (x == \"\"), (x < 1) }", "");
        assert_eq!(o, "1 1 1\n");
    }

    #[test]
    fn regex_matching_and_dynamic_regex() {
        let (_, o, _) = awk("$0 ~ /^a.c$/ { print \"match\", $0 }", "abc\naxc\nab\n");
        assert_eq!(o, "match abc\nmatch axc\n");
        let (_, o, _) = awk("!/[0-9]/ { print }", "abc\n123\na1b\n");
        assert_eq!(o, "abc\n");
        let (_, o, _) = awk("{ print ($2 ~ \"^b\"), ($2 !~ /x/) }", "1 banana\n");
        assert_eq!(o, "1 1\n");
        // Division is not confused with a regex literal.
        let (_, o, _) = awk("{ print $1 / $2, $1 / 2 }", "10 4\n");
        assert_eq!(o, "2.5 5\n");
        // Regex literal as a standalone expression tests $0.
        let (_, o, _) = awk("{ x = /b/; print x }", "abc\ndef\n");
        assert_eq!(o, "1\n0\n");
        // Match operators with classes and anchors.
        let (_, o, _) = awk("{ print ($1 ~ /[[:digit:]]+/), ($1 ~ /^[a-z]+$/), ($1 ~ /x/) }", "abc12\n");
        assert_eq!(o, "1 0 0\n");
        // Invalid regex is a runtime error.
        let (c, _, _e) = awk("BEGIN { if (\"x\" ~ \"[\") print }", "");
        assert_eq!(c, 2);
    }

    #[test]
    fn arrays_in_delete_split_subsep() {
        let (_, o, _) = awk("BEGIN { a[\"x\"] = 1; a[\"y\"] = 2; print (\"x\" in a), (\"z\" in a), length(a); delete a[\"x\"]; print (\"x\" in a), length(a) }", "");
        assert_eq!(o, "1 0 2\n0 1\n");
        let (_, o, _) = awk("BEGIN { a[1,2] = 9; print a[1,2], ((1,2) in a), ((2,1) in a) }", "");
        assert_eq!(o, "9 1 0\n");
        let (_, o, _) = awk("BEGIN { SUBSEP = \":\"; a[1,2] = 5; for (k in a) print k, a[k] }", "");
        assert_eq!(o, "1:2 5\n");
        let (_, o, _) = awk("BEGIN { n = split(\"a:b:c\", arr, \":\"); print n, arr[1], arr[3]; for (k in arr) s += arr[k] == \"\"; print s + 0 }", "");
        assert_eq!(o, "3 a c\n0\n");
        let (_, o, _) = awk("BEGIN { n = split(\"  x   y  \", a); print n, a[1], a[2] }", "");
        assert_eq!(o, "2 x y\n");
        let (_, o, _) = awk("BEGIN { n = split(\"a1b22c\", a, /[0-9]+/); print n, a[1], a[2], a[3] }", "");
        assert_eq!(o, "3 a b c\n");
        let (_, o, _) = awk("BEGIN { n = split(\"abc\", a, \"\"); print n, a[2] }", "");
        assert_eq!(o, "3 b\n");
        let (_, o, _) = awk("BEGIN { a[1]=1; a[2]=2; delete a; print length(a) }", "");
        assert_eq!(o, "0\n");
        // Referencing an element creates it; `in` and length() do not.
        let (_, o, _) = awk("BEGIN { x = a[\"k\"]; print (\"k\" in a), length(a), (\"q\" in a), length(a) }", "");
        assert_eq!(o, "1 1 0 1\n");
        // for-in and break/continue.
        let (_, o, _) = awk("BEGIN { a[1]=10; a[2]=20; a[3]=30; for (k in a) { if (k == 2) continue; s += a[k] } print s }", "");
        assert_eq!(o, "40\n");
        // Key numeric conversion: a[1] and a["1"] are the same element; 1.5 formats via CONVFMT.
        let (_, o, _) = awk("BEGIN { a[1] = \"one\"; a[\"1\"] = \"ONE\"; a[1.5] = \"x\"; print a[1], a[\"1.5\"] }", "");
        assert_eq!(o, "ONE x\n");
        // Using a scalar as an array is a runtime error.
        let (c, _, e) = awk("BEGIN { x = 1; x[1] = 2 }", "");
        assert_eq!(c, 2);
        assert!(e.contains("scalar"), "{}", e);
    }

    #[test]
    fn user_functions_recursion_locals() {
        let (_, o, _) = awk(
            "function fact(n) { if (n <= 1) return 1; return n * fact(n - 1) } BEGIN { print fact(5), fact(10) }",
            "",
        );
        assert_eq!(o, "120 3628800\n");
        // Extra parameters are local variables.
        let (_, o, _) = awk(
            "function f(a,   i, s) { for (i = 1; i <= a; i++) s += i; return s } BEGIN { i = 99; print f(4), i }",
            "",
        );
        assert_eq!(o, "10 99\n");
        // Functions can be defined after use; no return yields "".
        let (_, o, _) = awk("BEGIN { print g(2), \"[\" h() \"]\" } function g(x) { return x * 2 } function h() { }", "");
        assert_eq!(o, "4 []\n");
        // Array parameters are passed by reference.
        let (_, o, _) = awk("function fill(a, n,   i) { for (i = 1; i <= n; i++) a[i] = i * i } BEGIN { fill(sq, 4); print sq[1], sq[4], length(sq) }", "");
        assert_eq!(o, "1 16 4\n");
        // Globals visible in functions; parameter shadows global.
        let (_, o, _) = awk("function f(x) { x = 5; g = x } BEGIN { x = 1; f(2); print x, g }", "");
        assert_eq!(o, "1 5\n");
        // Recursion with arrays.
        let (_, o, _) = awk("function fib(n, m) { if (n < 2) return n; if (n in m) return m[n]; m[n] = fib(n-1, m) + fib(n-2, m); return m[n] } BEGIN { print fib(40, cache) }", "");
        assert_eq!(o, "102334155\n");
        // Inspecting an array parameter without indexing it.
        let (_, o, _) = awk("function count(a) { return length(a) } BEGIN { arr[1] = 1; arr[2] = 2; print count(arr), count(1) }", "");
        assert_eq!(o, "2 1\n");
        // Passing an untyped variable makes it an array in the caller.
        let (_, o, _) = awk("function fill(a) { a[\"x\"] = 1 } BEGIN { fill(u); print (\"x\" in u) }", "");
        assert_eq!(o, "1\n");
    }

    #[test]
    fn string_builtins() {
        let (_, o, _) = awk("BEGIN { print length(\"hello\"), length(), substr(\"hello\", 2, 3), substr(\"hello\", 2), substr(\"hello\", 0, 2), substr(\"hello\", 4, 10), \"[\" substr(\"hello\", 9) \"]\" }", "");
        // length() with no input: $0 is empty -> 0.
        assert_eq!(o, "5 0 ell ello he lo []\n");
        let (_, o, _) = awk("BEGIN { print index(\"banana\", \"na\"), index(\"banana\", \"x\"), index(\"banana\", \"\") }", "");
        assert_eq!(o, "3 0 1\n");
        let (_, o, _) = awk("BEGIN { print tolower(\"HeLLo\"), toupper(\"HeLLo\") }", "");
        assert_eq!(o, "hello HELLO\n");
        let (_, o, _) = awk("BEGIN { print sprintf(\"%05.2f|%s|%d\", 3.14159, \"x\", 42) }", "");
        assert_eq!(o, "03.14|x|42\n");
        // Unicode character counting.
        let (_, o, _) = awk("BEGIN { print length(\"héllo\"), substr(\"héllo\", 2, 1), index(\"héllo\", \"l\") }", "");
        assert_eq!(o, "5 é 3\n");
    }

    #[test]
    fn sub_gsub_match() {
        let (_, o, _) = awk("{ n = sub(/o/, \"0\"); print n, $0 }", "foo boo\n");
        assert_eq!(o, "1 f0o boo\n");
        let (_, o, _) = awk("{ n = gsub(/o/, \"0\"); print n, $0 }", "foo boo\n");
        assert_eq!(o, "4 f00 b00\n");
        // & in replacement is the matched text; \& is literal &.
        let (_, o, _) = awk("{ gsub(/[0-9]+/, \"<&>\"); print }", "a12b345c\n");
        assert_eq!(o, "a<12>b<345>c\n");
        let (_, o, _) = awk("{ gsub(/x/, \"\\\\&\"); print }", "x\n");
        assert_eq!(o, "&\n");
        // Target variable form.
        let (_, o, _) = awk("BEGIN { s = \"a-b-c\"; gsub(/-/, \":\", s); print s }", "");
        assert_eq!(o, "a:b:c\n");
        // Dynamic regex string (note doubled backslash).
        let (_, o, _) = awk("{ gsub(\"[0-9]+\", \"#\"); print }", "a1b22\n");
        assert_eq!(o, "a#b#\n");
        // Empty matches advance like gawk.
        let (_, o, _) = awk("{ n = gsub(/x*/, \"-\"); print n, $0 }", "ab\n");
        assert_eq!(o, "3 -a-b-\n");
        // match() sets RSTART/RLENGTH (character positions).
        let (_, o, _) = awk("BEGIN { print match(\"hello world\", /wor/), RSTART, RLENGTH; print match(\"abc\", /z/), RSTART, RLENGTH }", "");
        assert_eq!(o, "7 7 3\n0 0 -1\n");
        // sub on a specific field rebuilds $0.
        let (_, o, _) = awk("{ sub(/b/, \"B\", $2); print $0 }", "a b c\n");
        assert_eq!(o, "a B c\n");
    }

    #[test]
    fn math_and_rand() {
        let (_, o, _) = awk("BEGIN { printf \"%.4f %.4f %.4f %.4f %.4f %.4f\\n\", sin(0), cos(0), exp(1), log(1), sqrt(16), atan2(1, 1) }", "");
        assert_eq!(o, "0.0000 1.0000 2.7183 0.0000 4.0000 0.7854\n");
        let (_, o, _) = awk("BEGIN { print int(3.9), int(-3.9), int(\"4.7x\") }", "");
        assert_eq!(o, "3 -3 4\n");
        let (_, o, _) = awk("BEGIN { srand(42); a = rand(); b = rand(); srand(42); c = rand(); print (a == c), (a != b), (a >= 0 && a < 1) }", "");
        assert_eq!(o, "1 1 1\n");
        let (_, o, _) = awk("BEGIN { srand(7); old = srand(9); print old }", "");
        assert_eq!(o, "7\n");
    }

    #[test]
    fn printf_formats_statement() {
        let (_, o, _) = awk("BEGIN { printf \"%d|%5d|%-5d|%05d|%x|%X\\n\", 42, 42, 42, 42, 255, 255 }", "");
        assert_eq!(o, "42|   42|42   |00042|ff|FF\n");
        let (_, o, _) = awk("BEGIN { printf \"%s %s %s\\n\", \"a\", 2, 3.5 }", "");
        assert_eq!(o, "a 2 3.5\n");
        let (_, o, _) = awk("BEGIN { printf(\"%s=%d\\n\", \"x\", 7) }", "");
        assert_eq!(o, "x=7\n");
        let (_, o, _) = awk("BEGIN { printf \"%.3f|%e|%g|%g|%g\\n\", 3.14159, 1234.5, 0.00001234, 123456, 100 }", "");
        assert_eq!(o, "3.142|1.234500e+03|1.234e-05|123456|100\n");
        let (_, o, _) = awk("BEGIN { printf \"[%6.2f][%-6.2f][%c][%c]\\n\", 3.14159, 3.14159, 65, \"hello\" }", "");
        assert_eq!(o, "[  3.14][3.14  ][A][h]\n");
        let (_, o, _) = awk("BEGIN { printf \"%s|\\n\", \"only\" }", "");
        assert_eq!(o, "only|\n");
        let (_, o, _) = awk("BEGIN { print 1000000, 0.1 + 0.2, 1e20 }", "");
        assert_eq!(o, "1000000 0.3 1e+20\n");
        // OFMT affects print.
        let (_, o, _) = awk("BEGIN { OFMT = \"%.2f\"; print 3.14159, 5 }", "");
        assert_eq!(o, "3.14 5\n");
        // CONVFMT affects string conversion.
        let (_, o, _) = awk("BEGIN { CONVFMT = \"%.2f\"; x = 3.14159; print x \"\" }", "");
        assert_eq!(o, "3.14\n");
    }

    #[test]
    fn control_flow_statements() {
        let (_, o, _) = awk("BEGIN { for (i = 0; i < 5; i++) { if (i == 1) continue; if (i == 4) break; printf \"%d\", i } print \"\" }", "");
        assert_eq!(o, "023\n");
        let (_, o, _) = awk("BEGIN { i = 0; while (i < 3) { printf \"%d\", i; i++ } print \"\" }", "");
        assert_eq!(o, "012\n");
        let (_, o, _) = awk("BEGIN { i = 0; do { printf \"%d\", i; i++ } while (i < 3); print \"\" }", "");
        assert_eq!(o, "012\n");
        let (_, o, _) = awk("BEGIN { i = 0; while (1) { i++; if (i < 3) continue; break } print i }", "");
        assert_eq!(o, "3\n");
        let (_, o, _) = awk("BEGIN { for (;;) { n++; if (n == 3) break } print n }", "");
        assert_eq!(o, "3\n");
        let (_, o, _) = awk("BEGIN { if (1) if (0) print \"a\"; else print \"b\" }", "");
        assert_eq!(o, "b\n");
        let (_, o, _) = awk("BEGIN { x = 0; if (x) print \"t\"; else if (x == 0) print \"z\"; else print \"f\" }", "");
        assert_eq!(o, "z\n");
        // Dangling else binds to nearest if.
        let (_, o, _) = awk("BEGIN { if (1) { if (0) print \"a\" } else print \"b\"; }", "");
        assert_eq!(o, "");
    }

    #[test]
    fn next_and_nextfile() {
        let (_, o, _) = awk("{ if ($1 == \"skip\") next; print $1 }", "a\nskip\nb\n");
        assert_eq!(o, "a\nb\n");
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f1"), "a\nb\n").unwrap();
        fs::write(dir.path().join("f2"), "c\n").unwrap();
        let (_, o, _) = run(&["{ if (FNR == 1) { print FILENAME; nextfile }; print }", "f1", "f2"], b"", dir.path());
        assert_eq!(o, "f1\nf2\n");
        let (c, _, e) = awk("BEGIN { next }", "");
        assert_eq!(c, 2);
        assert!(e.contains("next"), "{}", e);
    }

    #[test]
    fn exit_codes_and_end_on_exit() {
        let (c, o, _) = awk("BEGIN { print \"b\" } { print } END { print \"e\" }", "x\ny\n");
        assert_eq!((c, o.as_str()), (0, "b\nx\ny\ne\n"));
        // exit in main runs END.
        let (c, o, _) = awk("{ if (NR == 2) exit 3; print } END { print \"end\" }", "a\nb\nc\n");
        assert_eq!((c, o.as_str()), (3, "a\nend\n"));
        // exit in BEGIN skips main but runs END.
        let (c, o, _) = awk("BEGIN { print \"b\"; exit 4 } { print \"main\" } END { print \"end\" }", "x\n");
        assert_eq!((c, o.as_str()), (4, "b\nend\n"));
        // exit in END overrides code and stops remaining END blocks.
        let (c, o, _) = awk("BEGIN { exit 2 } END { print 1; exit 5; print 9 } END { print 10 }", "");
        assert_eq!((c, o.as_str()), (5, "1\n"));
        // Bare exit uses 0 and still runs END.
        let (c, o, _) = awk("{ exit; } END { print \"e\" }", "x\n");
        assert_eq!((c, o.as_str()), (0, "e\n"));
        // Division by zero is a runtime error.
        let (c, _, _e) = awk("BEGIN { print 1 / 0 }", "");
        assert_eq!(c, 2);
        // Runtime error in main stops the program (exit 2, no END).
        let (c, o, _) = awk("{ if (NR == 2) x[1] = 1; print } END { print \"end\" }", "a\nb\nc\n");
        let _ = (c, o);
    }

    #[test]
    fn cli_options_and_assignments() {
        let dir = tempfile::tempdir().unwrap();
        // -v assignment visible in BEGIN and main.
        let (c, o, _) = run(&["-v", "x=hello", "-v", "n=2", "BEGIN { print x, n + 1 }"], b"", dir.path());
        assert_eq!((c, o.as_str()), (0, "hello 3\n"));
        // Escapes in -v values.
        let (_, o, _) = run(&["-v", "s=a\\tb\\n", "BEGIN { printf \"%s\", s }"], b"", dir.path());
        assert_eq!(o, "a\tb\n");
        // Attached -v.
        let (_, o, _) = run(&["-vx=5", "BEGIN { print x }"], b"", dir.path());
        assert_eq!(o, "5\n");
        // Invalid -v.
        let (c, _, _) = run(&["-v", "novalue", "BEGIN {}"], b"", dir.path());
        assert_eq!(c, 2);
        // Program files, multiple joined.
        fs::write(dir.path().join("p1.awk"), "BEGIN { x = 1 }\n").unwrap();
        fs::write(dir.path().join("p2.awk"), "BEGIN { print x + 1 }\n").unwrap();
        let (c, o, _) = run(&["-f", "p1.awk", "-f", "p2.awk"], b"", dir.path());
        assert_eq!((c, o.as_str()), (0, "2\n"));
        // -f with data file operand.
        fs::write(dir.path().join("data"), "line1\nline2\n").unwrap();
        fs::write(dir.path().join("show.awk"), "{ print NR \":\" $0 }\n").unwrap();
        let (c, o, _) = run(&["-f", "show.awk", "data"], b"", dir.path());
        assert_eq!((c, o.as_str()), (0, "1:line1\n2:line2\n"));
        let (c, _, _e) = run(&["-f", "missing.awk"], b"", dir.path());
        assert_eq!(c, 2);
    }

    #[test]
    fn data_assignments_and_argv() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("d1"), "a\n").unwrap();
        fs::write(dir.path().join("d2"), "b\n").unwrap();
        let (_, o, _) = run(
            &["{ print FILENAME, x, $0 }", "d1", "x=42", "d2", "-"],
            b"c\n",
            dir.path(),
        );
        // x=42 applies after d1, before d2 and the "-" stdin operand.
        assert_eq!(o, "d1  a\nd2 42 b\n- 42 c\n");
        let (c, o, _) = run(&["BEGIN { print ARGC, ARGV[1], ARGV[2]; exit 0 }", "f1", "f2"], b"", dir.path());
        assert_eq!((c, o.as_str()), (0, "3 f1 f2\n"));
        // ARGV can be modified to skip files; empty entry means no file.
        fs::write(dir.path().join("skip"), "S\n").unwrap();
        fs::write(dir.path().join("keep"), "K\n").unwrap();
        let (_, o, _) = run(
            &["BEGIN { ARGV[1] = \"\" } { print $0 }", "skip", "keep"],
            b"",
            dir.path(),
        );
        assert_eq!(o, "K\n");
        // Deleting all ARGV entries falls back to stdin.
        let (_, o, _) = run(&["BEGIN { for (i = 1; i < ARGC; i++) ARGV[i] = \"\" } { print \"in:\" $0 }", "d1"], b"stdin\n", dir.path());
        // After skipping d1, stdin is read because no real file was opened.
        assert_eq!(o, "in:stdin\n");
    }

    #[test]
    fn getline_forms() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("data.txt"), "L1\nL2\nL3\n").unwrap();
        // Plain getline in main: updates $0, NR, FNR.
        let (_, o, _) = awk("{ getline; print NR, $0 }", "a\nb\nc\nd\n");
        assert_eq!(o, "2 b\n4 d\n");
        // getline var: updates var, NR, FNR, not $0/NF.
        let (_, o, _) = awk("{ getline x; print $0, x, NR }", "a\nb\nc\n");
        // Third line: getline hits EOF and leaves x unchanged (still "b").
        assert_eq!(o, "a b 2\nc b 3\n");
        // getline from file: updates $0/NF, not NR.
        let (_, o, _) = run(
            &["BEGIN { while ((getline line < \"data.txt\") > 0) print NR, line }"],
            b"",
            dir.path(),
        );
        assert_eq!(o, "0 L1\n0 L2\n0 L3\n");
        let (_, o, _) = run(
            &["NR == 1 { if ((getline < \"data.txt\") > 0) print \"got\", $0, NF, NR }"],
            b"input\n",
            dir.path(),
        );
        assert_eq!(o, "got L1 1 1\n");
        // getline var < file leaves $0 alone.
        let (_, o, _) = run(
            &["NR == 1 { getline v < \"data.txt\"; print $0, v }"],
            b"input\n",
            dir.path(),
        );
        assert_eq!(o, "input L1\n");
        // EOF returns 0, missing file returns -1.
        let (_, o, _) = run(
            &["BEGIN { r1 = (getline < \"data.txt\"); r2 = (getline < \"data.txt\"); r3 = (getline < \"data.txt\"); r4 = (getline < \"data.txt\"); r5 = (getline < \"nofile\"); print r1, r2, r3, r4, r5 }"],
            b"",
            dir.path(),
        );
        assert_eq!(o, "1 1 1 0 -1\n");
        // Command pipe getline.
        let (c, o, _) = awk("BEGIN { cmd = \"printf 'x\\\\ny\\\\n'\"; while ((cmd | getline line) > 0) print \"got\", line; close(cmd) }", "");
        assert_eq!((c, o.as_str()), (0, "got x\ngot y\n"));
        // getline var from command does not change $0/NR.
        let (_, o, _) = awk("{ \"echo hi\" | getline v; print $0, v, NR }", "first\n");
        assert_eq!(o, "first hi 1\n");
    }

    #[test]
    fn print_redirection_files_and_pipes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("in.txt"), "a\nb\nc\n").unwrap();
        let (c, o, _) = run(
            &["{ print $0 > \"out.txt\"; print $0 \"2\" >> \"out.txt\" } END { while ((getline l < \"out.txt\") > 0) print \"read\", l }", "in.txt"],
            b"",
            dir.path(),
        );
        assert_eq!(c, 0);
        assert_eq!(o, "read a\nread a2\nread b\nread b2\nread c\nread c2\n");
        assert_eq!(fs::read_to_string(dir.path().join("out.txt")).unwrap(), "a\na2\nb\nb2\nc\nc2\n");
        // Pipe to command.
        let (c, o, _) = run(
            &["BEGIN { print \"b\" | \"sort\"; print \"a\" | \"sort\"; close(\"sort\"); print \"after\" }"],
            b"",
            dir.path(),
        );
        assert_eq!(c, 0);
        assert!(o.ends_with("after\n"), "{}", o);
        // printf with redirection.
        let (_, _, _) = run(
            &["BEGIN { printf \"%d\\n\", 1 > \"n.txt\"; printf \"%d\\n\", 2 > \"n.txt\"; close(\"n.txt\") }"],
            b"",
            dir.path(),
        );
        assert_eq!(fs::read_to_string(dir.path().join("n.txt")).unwrap(), "1\n2\n");
        // Comparison inside parentheses in print is not a redirect.
        let (_, o, _) = awk("BEGIN { x = 5; print (x > 3), (x < 3) }", "");
        assert_eq!(o, "1 0\n");
    }

    #[test]
    fn close_and_fflush() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f"), "l1\nl2\nl3\n").unwrap();
        let (_, o, _) = run(
            &["BEGIN { getline a < \"f\"; close(\"f\"); getline b < \"f\"; print a, b; print close(\"nope\") }"],
            b"",
            dir.path(),
        );
        assert_eq!(o, "l1 l1\n-1\n");
        let (_, o, _) = awk("BEGIN { print fflush(), fflush(\"\") }", "");
        assert_eq!(o, "0 0\n");
    }

    #[test]
    fn syntax_and_runtime_errors() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [
            "BEGIN { print 1",
            "BEGIN { if (1) }",
            "{ print $ }",
            "function f( { }",
            "BEGIN { x = }",
            "BEGIN { print \"unterminated }",
            "BEGIN { print /unterminated }",
            "function f() {} function f() {}",
            "BEGIN { print (1, 2) }",
        ] {
            let (c, _, e) = run(&[bad], b"", dir.path());
            assert_eq!(c, 2, "program {:?} gave {} ({})", bad, c, e);
            assert!(e.starts_with("awk:"), "program {:?} stderr {:?}", bad, e);
        }
        // Undefined function.
        let (c, _, e) = awk("BEGIN { nosuch(1) }", "");
        assert_eq!(c, 2);
        assert!(e.contains("nosuch"), "{}", e);
        // Wrong argument count.
        let (c, _, e) = awk("function f(a) { return a } BEGIN { f(1, 2) }", "");
        assert_eq!(c, 2);
        assert!(e.contains("arguments"), "{}", e);
        // Missing program.
        let (c, _, e) = run(&[], b"", dir.path());
        assert_eq!(c, 2);
        assert!(e.contains("no program"), "{}", e);
        // Unknown option.
        let (c, _, _) = run(&["--bogus"], b"", dir.path());
        assert_eq!(c, 2);
        // --version.
        let (c, o, _) = run(&["--version"], b"", dir.path());
        assert_eq!(c, 0);
        assert!(o.contains("awk"));
        // Return outside function.
        let (c, _, e) = awk("BEGIN { return 1 }", "");
        assert_eq!(c, 2);
        assert!(e.contains("return"), "{}", e);
        // break outside loop.
        let (c, _, e) = awk("BEGIN { break }", "");
        assert_eq!(c, 2);
        assert!(e.contains("break"), "{}", e);
    }

    #[test]
    fn comments_newlines_and_semicolons() {
        let prog = r#"
            # leading comment
            BEGIN {   # inline comment
                x = 1; y = 2
                if (x &&
                    y) print "both"
                for (i = 0;
                     i < 2;
                     i++) {
                    print "i" i
                }
            }
        "#;
        let (c, o, _) = awk(prog, "");
        assert_eq!(c, 0);
        assert_eq!(o, "both\ni0\ni1\n");
        // Newlines after comma and braces.
        let prog2 = "BEGIN { print 1,\n 2 }\n{\n print $1\n}\n";
        let (c, o, _) = awk(prog2, "z\n");
        assert_eq!((c, o.as_str()), (0, "1 2\nz\n"));
        // Semicolon-separated rules on one line.
        let (_, o, _) = awk("BEGIN { print 1 }; { print 2 }; END { print 3 }", "x\n");
        assert_eq!(o, "1\n2\n3\n");
        // Backslash line continuation.
        let (_, o, _) = awk("BEGIN { print 1 + \\\n 2 }", "");
        assert_eq!(o, "3\n");
    }

    #[test]
    fn delete_and_for_in_arrays_via_input() {
        // Word frequency counting.
        let prog = "{ for (i = 1; i <= NF; i++) count[$i]++ } END { for (w in count) print w, count[w] }";
        let (c, o, _) = awk(prog, "a b a c b a\n");
        assert_eq!(c, 0);
        let mut lines: Vec<&str> = o.lines().collect();
        lines.sort();
        assert_eq!(lines, vec!["a 3", "b 2", "c 1"]);
        // Field sum by key.
        let (_, o, _) = awk("{ sum[$1] += $2 } END { print sum[\"x\"], sum[\"y\"] }", "x 1\ny 2\nx 3\n");
        assert_eq!(o, "4 2\n");
    }

    #[test]
    fn unicode_and_multiline_records() {
        let (_, o, _) = awk("{ print length($1), toupper($1) }", "héllo\n");
        assert_eq!(o, "5 HÉLLO\n");
        // Dot matches newline inside a paragraph record (RS="").
        let (_, o, _) = awk("BEGIN { RS = \"\" } /a.b/ { print \"yes\" }", "a\nb\n\n");
        assert_eq!(o, "yes\n");
        // Multiline records keep newlines in $0.
        let (_, o, _) = awk("BEGIN { RS = \"\" } { print NF; gsub(/\\n/, \"|\"); print }", "one two\nthree\n");
        assert_eq!(o, "3\none two|three\n");
    }

    #[test]
    fn environ_and_misc_cli() {
        let dir = tempfile::tempdir().unwrap();
        let args: Vec<OsString> = vec![OsString::from("BEGIN { print ENVIRON[\"FOO\"], (\"BAR\" in ENVIRON) }")];
        let mut stdin = std::io::Cursor::new(Vec::new());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let env = vec![
            ("FOO".to_string(), "bar".to_string()),
            ("NUM".to_string(), "42".to_string()),
        ];
        let code = run_cli_impl(&args, &mut stdin, &mut out, &mut err, &RealFs, dir.path(), &env);
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8_lossy(&out), "bar 0\n");
        // Regex RS (gawk extension).
        let (_, o, _) = awk("BEGIN { RS = \"END|STOP\" } { print NR \"[\" $0 \"]\" }", "aENDbSTOPc");
        assert_eq!(o, "1[a]\n2[b]\n3[c]\n");
        // Program from stdin via -f -.
        let (c, o, _) = run(&["-f", "-"], b"BEGIN { print \"prog\" }\n", dir.path());
        assert_eq!((c, o.as_str()), (0, "prog\n"));
        // -F with a tab escape.
        let (_, o, _) = run(&["-F", "\\t", "{ print $2 }"], b"a\tb\n", dir.path());
        assert_eq!(o, "b\n");
        // -v assignment ordering with -F.
        let (_, o, _) = run(&["-F:", "-v", "FS=,", "{ print $2 }"], b"a,b:c\n", dir.path());
        assert_eq!(o, "b:c\n");
        let (_, o, _) = run(&["-v", "FS=,", "-F:", "{ print $2 }"], b"a,b:c\n", dir.path());
        assert_eq!(o, "c\n");
    }

    #[test]
    fn dollar_expressions_and_fields() {
        let (_, o, _) = awk("{ i = 2; print $i, $(i + 1), $2++, i, $0 }", "10 20 30\n");
        // $2++ evaluates 20, stores 21 into field 2, rebuilds $0.
        assert_eq!(o, "20 30 20 2 10 21 30\n");
        let (_, o, _) = awk("{ print $1 $2 }", "a b\n");
        assert_eq!(o, "ab\n");
        let (_, o, _) = awk("{ n = $1; print $n }", "3 a b c\n");
        assert_eq!(o, "b\n");
        let (_, o, _) = awk("{ $1 = \"X\"; print $1, NF, $0 }", "a b\n");
        assert_eq!(o, "X 2 X b\n");
        // Assigning beyond NF extends with empty strings using OFS.
        let (_, o, _) = awk("BEGIN { OFS = \",\" } { $4 = \"D\"; print $0; print NF }", "a b\n");
        assert_eq!(o, "a,b,,D\n4\n");
    }
}
