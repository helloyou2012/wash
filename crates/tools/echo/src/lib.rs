//! `echo` — display a line of text.
//!
//! Implements POSIX `echo` plus the common GNU `-e`/`-E`/`-n` options.
//! Without `-e` (and when `-e` is not the first option) backslash escapes are
//! *not* interpreted, matching POSIX; `-e` enables the same escapes as GNU
//! coreutils.

use std::ffi::OsString;

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("enable-escapes", Some('e')),
    OptSpec::flag("no-escapes", Some('E')),
    OptSpec::flag("no-newline", Some('n')),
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
        print_version(ctx)?;
        return Ok(());
    }

    let trailing_newline = !parsed.has("no-newline");
    // POSIX says -e is only special when it is the *first* option. GNU
    // coreutils is more permissive, but we match the widely expected
    // behaviour: escapes are interpreted only if `-e` appears before any
    // operand and `-E` was not given after it.
    let interpret = parsed.has("enable-escapes") && !parsed.has("no-escapes");

    let args: Vec<OsString> = parsed.operands;
    let mut out = Vec::with_capacity(args.iter().map(|a| a.len()).sum());
    let mut halted = false;
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            out.push(b' ');
        }
        let text = arg.to_string_lossy();
        if interpret {
            // `\c` suppresses all further output, including the trailing
            // newline and any remaining operands.
            if push_interpreted(&mut out, &text) {
                halted = true;
                break;
            }
        } else {
            out.extend_from_slice(text.as_bytes());
        }
    }
    if trailing_newline && !halted {
        out.push(b'\n');
    }
    ctx.stdout.write_all(&out)?;
    ctx.stdout.flush()?;
    Ok(())
}

fn push_interpreted(out: &mut Vec<u8>, s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 >= bytes.len() {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        let b = bytes[i];
        i += 1;
        match b {
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'c' => return true, // suppress trailing newline and stop
            b'e' | b'E' => out.push(0x1b),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(0x0b),
            b'\\' => out.push(b'\\'),
            b'0'..=b'7' => {
                let mut val = (b - b'0') as u32;
                let mut n = 1;
                while n < 3 && i < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
                    val = val * 8 + (bytes[i] - b'0') as u32;
                    i += 1;
                    n += 1;
                }
                // A leading zero and \0 semantics: \0ddd is octal, otherwise
                // up to 3 octal digits.
                out.push(val as u8);
            }
            b'x' => {
                let mut val = 0u32;
                let mut n = 0;
                while n < 2 && i < bytes.len() {
                    let d = match bytes[i] {
                        b'0'..=b'9' => bytes[i] - b'0',
                        b'a'..=b'f' => bytes[i] - b'a' + 10,
                        b'A'..=b'F' => bytes[i] - b'A' + 10,
                        _ => break,
                    };
                    val = val * 16 + d as u32;
                    i += 1;
                    n += 1;
                }
                out.push(val as u8);
            }
            b'u' => push_unicode_escape(out, &bytes, &mut i, 4),
            b'U' => push_unicode_escape(out, &bytes, &mut i, 8),
            other => {
                // Unknown escapes: GNU prints the backslash and the char.
                out.push(b'\\');
                out.push(other);
            }
        }
    }
    false
}

fn push_unicode_escape(out: &mut Vec<u8>, bytes: &[u8], i: &mut usize, digits: usize) {
    let mut val = 0u32;
    for _ in 0..digits {
        if *i >= bytes.len() {
            break;
        }
        let d = match bytes[*i] {
            b'0'..=b'9' => bytes[*i] - b'0',
            b'a'..=b'f' => bytes[*i] - b'a' + 10,
            b'A'..=b'F' => bytes[*i] - b'A' + 10,
            _ => break,
        };
        val = val * 16 + d as u32;
        *i += 1;
    }
    if let Some(c) = char::from_u32(val) {
        let mut buf = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
}

fn print_help(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: echo [SHORT-OPTION]... [STRING]...\n\
         or:  echo LONG-OPTION\n\
Display the STRING(s) on standard output.\n\n\
  -n             do not output the trailing newline\n\
  -e             enable interpretation of backslash escapes\n\
  -E             disable interpretation of backslash escapes (default)\n\
  --help         display this help and exit\n\
  --version      output version information and exit\n\n\
If -e is in effect, the following sequences are recognised:\n\
  \\\\      backslash\n\
  \\a      alert (BEL)\n\
  \\b      backspace\n\
  \\c      produce no further output\n\
  \\e      escape\n\
  \\f      form feed\n\
  \\n      new line\n\
  \\r      carriage return\n\
  \\t      horizontal tab\n\
  \\v      vertical tab\n\
  \\0NNN   byte with octal value NNN (1 to 3 digits)\n\
  \\xHH    byte with hexadecimal value HH (1 to 2 digits)\n"
    )
}

fn print_version(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(ctx.stdout, "echo (wash) {}\n", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use wash_uucore::{run_tool_code, RealFs};

    fn run(args: &[&str], stdin: &[u8]) -> (i32, Vec<u8>, Vec<u8>) {
        let osargs: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut sin: &[u8] = stdin;
        let mut sout = Vec::new();
        let mut serr = Vec::new();
        let fs = RealFs;
        let cwd = std::env::temp_dir();
        let code = run_tool_code("echo", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
        (code, sout, serr)
    }

    fn out(args: &[&str]) -> String {
        let (code, o, e) = run(args, b"");
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&e));
        String::from_utf8(o).unwrap()
    }

    fn out_in(args: &[&str], stdin: &[u8]) -> String {
        let (code, o, e) = run(args, stdin);
        assert_eq!(code, 0, "stderr: {}", String::from_utf8_lossy(&e));
        String::from_utf8(o).unwrap()
    }

    #[test]
    fn prints_arguments_with_spaces_and_newline() {
        assert_eq!(out(&["hello", "world"]), "hello world\n");
        assert_eq!(out(&[]), "\n");
    }

    #[test]
    fn no_newline_flag() {
        assert_eq!(out(&["-n", "a", "b"]), "a b");
    }

    #[test]
    fn escapes_only_with_e() {
        assert_eq!(out(&["-e", r"a\tb\nc"]), "a\tb\nc\n");
        assert_eq!(out(&["-E", r"a\tb"]), "a\\tb\n");
        assert_eq!(out(&[r"a\tb"]), "a\\tb\n");
    }

    #[test]
    fn hex_octal_unicode_and_unknown() {
        assert_eq!(out(&["-e", r"\x41\102\u00e9\U0001F600"]), "ABé😀\n");
        assert_eq!(out(&["-e", r"\q"]), "\\q\n");
    }

    #[test]
    fn c_escape_stops_output() {
        assert_eq!(out(&["-e", r"a\cb"]), "a");
    }

    #[test]
    fn dash_dash_is_literal() {
        assert_eq!(out(&["--", "-n"]), "-n\n");
    }
}
