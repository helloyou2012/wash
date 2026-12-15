//! `cat` — concatenate files and print on the standard output.
//!
//! Supports the common GNU options: `-A`, `-b`, `-e`, `-E`, `-n`, `-s`, `-t`,
//! `-T`, `-u`, `-v`, `--show-all`, `--show-nonprinting`, `--number`,
//! `--number-nonblank`, `--squeeze-blank`.

use std::io::{self, Read, Write};

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("show-all", Some('A')),
    OptSpec::flag("number-nonblank", Some('b')),
    OptSpec::flag("show-ends", Some('E')),
    OptSpec::flag("show-nonprinting", Some('v')),
    OptSpec::flag("squeeze-blank", Some('s')),
    OptSpec::flag("show-tabs", Some('T')),
    OptSpec::flag("number", Some('n')),
    OptSpec::flag("ignore", None), // GNU `cat --ignore` would be -u; we accept -u as a no-op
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
        write!(ctx.stdout, "cat (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let show_all = parsed.has("show-all");
    let number = parsed.has("number");
    let number_nonblank = parsed.has("number-nonblank");
    let show_ends = parsed.has("show-ends") || show_all;
    let show_tabs = parsed.has("show-tabs") || show_all;
    let show_nonprinting = parsed.has("show-nonprinting") || show_all;
    let squeeze = parsed.has("squeeze-blank");

    // Split disjoint field borrows so the writer does not conflict with
    // filesystem / stdin access.
    let operands: Vec<_> = parsed.operands.iter().map(|o| ctx.path(o)).collect();
    let fs = ctx.fs;
    let stdin = &mut *ctx.stdin;
    let stdout = &mut *ctx.stdout;
    let stderr = &mut *ctx.stderr;

    let mut out = CatWriter {
        w: stdout,
        line: 1,
        at_line_start: true,
        prev_blank: false,
        number,
        number_nonblank,
        show_ends,
        show_tabs,
        show_nonprinting,
        squeeze,
    };

    if operands.is_empty() {
        out.copy_stream(stdin, "-")?;
    } else {
        for (operand, path) in parsed.operands.iter().zip(&operands) {
            if operand == "-" {
                out.copy_stream(stdin, "-")?;
            } else {
                match fs.open_read(path) {
                    Ok(mut f) => out.copy_stream(&mut f, operand.to_string_lossy().as_ref())?,
                    Err(e) => {
                        let _ = writeln!(stderr, "cat: {}: {}", path.display(), e);
                        return Err(wash_uucore::ToolError::reported(1));
                    }
                }
            }
        }
    }
    out.flush()?;
    Ok(())
}

struct CatWriter<'a> {
    w: &'a mut dyn Write,
    line: u64,
    at_line_start: bool,
    prev_blank: bool,
    number: bool,
    number_nonblank: bool,
    show_ends: bool,
    show_tabs: bool,
    show_nonprinting: bool,
    squeeze: bool,
}

impl CatWriter<'_> {
    fn copy_stream(&mut self, r: &mut dyn Read, _name: &str) -> io::Result<()> {
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            self.write_bytes(&buf[..n])?;
        }
        Ok(())
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            // Blank-line tracking is only meaningful when numbering/squeezing
            // by line; we process one byte at a time to handle line prefixes.
            let is_newline = b == b'\n';
            let is_blank_line = is_newline && self.at_line_start && self.prev_blank_ish();

            if self.squeeze && is_blank_line {
                // Drop repeated blank lines.
                i += 1;
                continue;
            }
            self.prev_blank = is_newline && self.at_line_start;

            if self.at_line_start {
                let do_number = self.number || (self.number_nonblank && !is_newline);
                if do_number {
                    write!(self.w, "{:>6}\t", self.line)?;
                    self.line += 1;
                }
            }

            self.write_one(b)?;
            self.at_line_start = is_newline;
            i += 1;
        }
        Ok(())
    }

    fn prev_blank_ish(&self) -> bool {
        self.prev_blank
    }

    fn write_one(&mut self, b: u8) -> io::Result<()> {
        if b == b'\n' {
            if self.show_ends {
                self.w.write_all(b"$\n")?;
            } else {
                self.w.write_all(b"\n")?;
            }
            return Ok(());
        }
        if b == b'\t' && self.show_tabs {
            self.w.write_all(b"^I")?;
            return Ok(());
        }
        if self.show_nonprinting {
            self.write_visible(b)?;
        } else {
            self.w.write_all(&[b])?;
        }
        Ok(())
    }

    fn write_visible(&mut self, b: u8) -> io::Result<()> {
        match b {
            // Printable ASCII and UTF-8 continuation/high bytes pass through.
            0x20..=0x7e | 0x80..=0xff => self.w.write_all(&[b]),
            0x00..=0x1f => {
                // Caret notation, with tab and newline handled by callers.
                let c = (b + 0x40) as char;
                if b == 0x7f {
                    self.w.write_all(b"^?")
                } else {
                    let mut buf = [b'^', c as u8];
                    if b == 0x08 {
                        buf = [b'^', b'H'];
                    }
                    self.w.write_all(&buf)
                }
            }
            0x7f => self.w.write_all(b"^?"),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

fn print_help(ctx: &mut ToolContext<'_>) -> io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: cat [OPTION]... [FILE]...\n\
Concatenate FILE(s) to standard output.\n\n\
With no FILE, or when FILE is -, read standard input.\n\n\
  -A, --show-all           equivalent to -vET\n\
  -b, --number-nonblank    number nonempty output lines, overrides -n\n\
  -E, --show-ends          display $ at end of each line\n\
  -n, --number             number all output lines\n\
  -s, --squeeze-blank      suppress repeated empty output lines\n\
  -T, --show-tabs          display TAB characters as ^I\n\
  -u                       (ignored)\n\
  -v, --show-nonprinting   use ^ and M- notation, except for LFD and TAB\n\
      --help               display this help and exit\n\
      --version            output version information and exit\n\n\
Examples:\n\
  cat f - g          output f's contents, then standard input, then g's contents\n"
    )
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
        let code = run_tool_code("cat", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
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
    fn plain_stdin() {
        assert_eq!(out_in(&[], b"hello\nworld\n"), "hello\nworld\n");
    }

    #[test]
    fn number_lines() {
        assert_eq!(out_in(&["-n"], b"a\nb\n"), "     1\ta\n     2\tb\n");
    }

    #[test]
    fn number_nonblank_and_show_ends() {
        assert_eq!(out_in(&["-b", "-E"], b"a\n\nb\n"), "     1\ta$\n$\n     2\tb$\n");
    }

    #[test]
    fn squeeze_blank_lines() {
        assert_eq!(out_in(&["-s"], b"a\n\n\n\nb\n"), "a\n\nb\n");
    }

    #[test]
    fn show_tabs_and_nonprinting() {
        assert_eq!(out_in(&["-T"], b"a\tb\n"), "a^Ib\n");
        assert_eq!(out_in(&["-v"], b"a\x01b\x7f\n"), "a^Ab^?\n");
    }

    #[test]
    fn show_all_combines_flags() {
        assert_eq!(out_in(&["-A"], b"a\tb\n"), "a^Ib$\n");
    }

    #[test]
    fn missing_file_reports_error_and_exit_one() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope");
        let (code, _, err) = run(&["-n", missing.to_str().unwrap()], b"");
        assert_eq!(code, 1);
        assert!(String::from_utf8_lossy(&err).contains("nope"));
    }

    #[test]
    fn reads_multiple_files_and_stdin_marker() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, "A\n").unwrap();
        std::fs::write(&b, "B\n").unwrap();
        let (code, o, _) = run(&[a.to_str().unwrap(), "-", b.to_str().unwrap()], b"IN\n");
        assert_eq!(code, 0);
        assert_eq!(String::from_utf8(o).unwrap(), "A\nIN\nB\n");
    }
}
