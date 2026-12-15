//! `wc` — print newline, word, and byte counts for each file.

use std::io::{Read, Write};

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("bytes", Some('c')),
    OptSpec::flag("lines", Some('l')),
    OptSpec::flag("words", Some('w')),
    OptSpec::flag("chars", Some('m')),
    OptSpec::flag("max-line-length", Some('L')),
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
        write!(ctx.stdout, "wc (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let show_bytes = parsed.has("bytes");
    let show_lines = parsed.has("lines");
    let show_words = parsed.has("words");
    let show_chars = parsed.has("chars");
    let show_max = parsed.has("max-line-length");
    // Default: lines, words, bytes.
    let any = show_bytes || show_lines || show_words || show_chars || show_max;
    let (b, l, w, m, x) = if any {
        (show_bytes, show_lines, show_words, show_chars, show_max)
    } else {
        (true, true, true, false, false)
    };

    let fs = ctx.fs;
    let operands: Vec<_> = parsed.operands.iter().map(|o| ctx.path(o)).collect();
    let stdout = &mut *ctx.stdout;
    let stderr = &mut *ctx.stderr;
    let stdin = &mut *ctx.stdin;

    let mut total = Counts::default();
    let mut failed = false;

    if operands.is_empty() {
        let c = count_stream(stdin, l, w, m, x)?;
        print_counts(stdout, &c, b, l, w, m, x, None)?;
        total += c;
    } else {
        for path in &operands {
            match fs.open_read(path) {
                Ok(mut f) => {
                    let c = count_stream(&mut f, l, w, m, x)?;
                    print_counts(stdout, &c, b, l, w, m, x, Some(path))?;
                    total += c;
                }
                Err(e) => {
                    writeln!(stderr, "wc: {}: {}", path.display(), e)?;
                    failed = true;
                }
            }
        }
        if operands.len() > 1 {
            print_counts(stdout, &total, b, l, w, m, x, Some(std::path::Path::new("total")))?;
        }
    }

    if failed {
        return Err(wash_uucore::ToolError::reported(1));
    }
    Ok(())
}

#[derive(Default, Clone)]
struct Counts {
    bytes: u64,
    lines: u64,
    words: u64,
    chars: u64,
    max_len: u64,
}

impl std::ops::AddAssign for Counts {
    fn add_assign(&mut self, other: Counts) {
        self.bytes += other.bytes;
        self.lines += other.lines;
        self.words += other.words;
        self.chars += other.chars;
        self.max_len = self.max_len.max(other.max_len);
    }
}

fn count_stream(
    r: &mut dyn Read,
    _do_lines: bool,
    do_words: bool,
    do_chars: bool,
    do_max: bool,
) -> std::io::Result<Counts> {
    let mut c = Counts::default();
    let mut reader = std::io::BufReader::new(r);
    let mut buf = Vec::new();
    // Read entire input to support char counts and max line length.
    reader.read_to_end(&mut buf)?;
    c.bytes = buf.len() as u64;

    if do_chars {
        c.chars = String::from_utf8_lossy(&buf).chars().count() as u64;
    }

    let mut line_len = 0u64;
    let mut in_word = false;
    for &byte in &buf {
        if byte == b'\n' {
            c.lines += 1;
            if do_max {
                c.max_len = c.max_len.max(line_len);
            }
            line_len = 0;
            if do_words && in_word {
                c.words += 1;
                in_word = false;
            }
            continue;
        }
        line_len += 1;
        if do_words {
            if byte.is_ascii_whitespace() {
                if in_word {
                    c.words += 1;
                    in_word = false;
                }
            } else {
                in_word = true;
            }
        }
    }
    // Trailing line without newline.
    if do_max {
        c.max_len = c.max_len.max(line_len);
    }
    if do_words && in_word {
        c.words += 1;
    }
    if do_chars && !buf.is_empty() && buf[buf.len() - 1] != b'\n' {
        // chars count already includes everything.
    }
    Ok(c)
}

fn print_counts(
    w: &mut dyn Write,
    c: &Counts,
    b: bool,
    l: bool,
    wd: bool,
    m: bool,
    x: bool,
    name: Option<&std::path::Path>,
) -> std::io::Result<()> {
    let mut parts: Vec<String> = Vec::new();
    if l {
        parts.push(c.lines.to_string());
    }
    if wd {
        parts.push(c.words.to_string());
    }
    if b {
        parts.push(c.bytes.to_string());
    }
    if m {
        parts.push(c.chars.to_string());
    }
    if x {
        parts.push(c.max_len.to_string());
    }
    let line = if let Some(n) = name {
        format!("{:>8} {}", parts.join(" "), n.display())
    } else {
        parts.join(" ")
    };
    writeln!(w, "{}", line)
}

fn print_help(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: wc [OPTION]... [FILE]...\n\
         or:  wc [OPTION]... --files0-from=F\n\
Print newline, word, and byte counts for each FILE, and a total line if\n\
more than one FILE is specified.\n\n\
  -c, --bytes            print the byte counts\n\
  -m, --chars            print the character counts\n\
  -l, --lines            print the newline counts\n\
  -L, --max-line-length  print the maximum display width\n\
  -w, --words            print the word counts\n\
      --help             display this help and exit\n\
      --version          output version information and exit\n"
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
        let code = run_tool_code("wc", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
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
    fn default_counts() {
        // 2 lines, 3 words, 12 bytes
        assert_eq!(out_in(&[], b"hello world\nfoo\n"), "2 3 16\n");
        assert_eq!(out_in(&[], b"one two three\nfour five\n\nsix\n"), "4 6 29\n");
    }

    #[test]
    fn individual_flags() {
        assert_eq!(out_in(&["-l"], b"a\nb\nc"), "2\n");
        assert_eq!(out_in(&["-w"], b"  a   b  c \n"), "3\n");
        assert_eq!(out_in(&["-c"], b"abc"), "3\n");
        assert_eq!(out_in(&["-m"], "héllo\n".as_bytes()), "6\n");
        assert_eq!(out_in(&["-L"], b"ab\nlonger\nx\n"), "6\n");
    }

    #[test]
    fn no_trailing_newline_last_word_counted() {
        assert_eq!(out_in(&["-l", "-w"], b"a b"), "0 2\n");
    }

    #[test]
    fn file_and_total_line() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, "one\n").unwrap();
        std::fs::write(&b, "two three\n").unwrap();
        let (code, o, _) = run(&["-l", a.to_str().unwrap(), b.to_str().unwrap()], b"");
        assert_eq!(code, 0);
        let s = String::from_utf8(o).unwrap();
        assert!(s.contains("1 ") && s.contains("total"), "{}", s);
        assert_eq!(s.lines().count(), 3);
    }

    #[test]
    fn missing_file_exit_one() {
        let (code, _, err) = run(&["/definitely/not/here"], b"");
        assert_eq!(code, 1);
        assert!(!err.is_empty());
    }
}
