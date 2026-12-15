//! `head` — output the first part of files.

use std::io::{BufRead, Read, Write};

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::value("lines", Some('n')),
    OptSpec::value("bytes", Some('c')),
    OptSpec::flag("quiet", Some('q')),
    OptSpec::flag("verbose", Some('v')),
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
        write!(ctx.stdout, "head (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let fs = ctx.fs;
    let operands: Vec<_> = parsed.operands.iter().map(|o| ctx.path(o)).collect();
    let stdin = &mut *ctx.stdin;
    let stdout = &mut *ctx.stdout;
    let stderr = &mut *ctx.stderr;
    let verbose = parsed.has("verbose");
    let quiet = parsed.has("quiet");
    let multiple = operands.len() > 1;

    let mut failed = false;
    if operands.is_empty() {
        write_head(stdout, stdin, &parsed, None, false)?;
    } else {
        for path in &operands {
            let label = verbose || (multiple && !quiet);
            if label {
                writeln!(stdout, "==> {} <==", path.display())?;
            }
            match fs.open_read(path) {
                Ok(mut f) => {
                    if let Err(e) = write_head(stdout, &mut f, &parsed, None, false) {
                        let _ = writeln!(stderr, "head: {}: {}", path.display(), e);
                        failed = true;
                    }
                }
                Err(e) => {
                    writeln!(stderr, "head: {}: {}", path.display(), e)?;
                    failed = true;
                }
            }
            if label {
                writeln!(stdout)?;
            }
        }
    }
    if failed {
        return Err(wash_uucore::ToolError::reported(1));
    }
    Ok(())
}

fn write_head(
    w: &mut dyn Write,
    r: &mut dyn std::io::Read,
    parsed: &wash_uucore::ParsedArgs,
    _name: Option<&std::path::Path>,
    _quiet: bool,
) -> std::io::Result<()> {
    if let Some(bytes) = parsed.value("bytes") {
        // -c: byte count; support negative (all but last N) and `NUMb` suffixes.
        let text = bytes.to_string_lossy();
        let (count, from_end) = parse_signed_count(&text);
        let mut reader = std::io::BufReader::new(r);
        if from_end {
            let all = {
                let mut v = Vec::new();
                reader.read_to_end(&mut v)?;
                v
            };
            let n = all.len().saturating_sub(count as usize);
            w.write_all(&all[..n])?;
        } else {
            let mut remaining = count as u64;
            let mut buf = [0u8; 64 * 1024];
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                let n = reader.read(&mut buf[..want])?;
                if n == 0 {
                    break;
                }
                w.write_all(&buf[..n])?;
                remaining -= n as u64;
            }
        }
        return Ok(());
    }
    // -n lines (default 10).
    let count = parsed
        .value("lines")
        .map(|v| parse_signed_count(&v.to_string_lossy()))
        .unwrap_or((10, false));
    let mut reader = std::io::BufReader::new(r);
    let mut line = String::new();
    let mut emitted = 0i64;
    let target = count.0;
    if count.1 {
        // All but last N lines: buffer everything.
        let mut all_lines: Vec<String> = Vec::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            all_lines.push(line.clone());
        }
        let keep = all_lines.len().saturating_sub(target as usize);
        for l in &all_lines[..keep] {
            w.write_all(l.as_bytes())?;
        }
    } else {
        while emitted < target {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            w.write_all(line.as_bytes())?;
            emitted += 1;
        }
    }
    Ok(())
}

fn parse_signed_count(s: &str) -> (i64, bool) {
    let s = s.trim();
    // Strip common suffixes (b, k, m, K, M) with multipliers.
    let (num_part, mult) = match s.chars().last() {
        Some('b') => (&s[..s.len() - 1], 512i64),
        Some('k') | Some('K') => (&s[..s.len() - 1], 1024),
        Some('m') | Some('M') => (&s[..s.len() - 1], 1024 * 1024),
        _ => (s, 1),
    };
    let neg = num_part.starts_with('-');
    let n: i64 = num_part.trim_start_matches('-').parse().unwrap_or(0);
    (n * mult, neg)
}

fn print_help(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: head [OPTION]... [FILE]...\n\
Print the first 10 lines of each FILE to standard output.\n\n\
  -c, --bytes=[-]NUM   print the first NUM bytes of each file\n\
  -n, --lines=[-]NUM   print the first NUM lines instead of the first 10\n\
  -q, --quiet          never print headers giving file names\n\
  -v, --verbose        always print headers giving file names\n\
      --help           display this help and exit\n\
      --version        output version information and exit\n"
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
        let code = run_tool_code("head", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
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
    fn default_first_ten_lines() {
        let input: String = (1..=15).map(|i| format!("line{}\n", i)).collect();
        let o = out_in(&[], input.as_bytes());
        assert_eq!(o.lines().count(), 10);
        assert!(o.starts_with("line1\n"));
        assert!(o.ends_with("line10\n"));
    }

    #[test]
    fn lines_and_negative_lines() {
        assert_eq!(out_in(&["-n", "2"], b"a\nb\nc\n"), "a\nb\n");
        assert_eq!(out_in(&["-n", "0"], b"a\nb\n"), "");
        assert_eq!(out_in(&["-n", "-1"], b"a\nb\nc\n"), "a\nb\n");
    }

    #[test]
    fn bytes_and_negative_bytes() {
        assert_eq!(out_in(&["-c", "3"], b"abcdef\n"), "abc");
        assert_eq!(out_in(&["-c", "-2"], b"abcdef\n"), "abcde");
    }

    #[test]
    fn last_line_without_newline() {
        assert_eq!(out_in(&["-n", "5"], b"a\nb"), "a\nb");
    }

    #[test]
    fn multiple_files_with_headers_and_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, "A1\nA2\n").unwrap();
        std::fs::write(&b, "B1\nB2\n").unwrap();
        let (code, o, _) = run(&["-n", "1", a.to_str().unwrap(), b.to_str().unwrap()], b"");
        assert_eq!(code, 0);
        let s = String::from_utf8(o).unwrap();
        assert!(s.contains(&format!("==> {} <==", a.display())));
        assert!(s.contains("A1") && s.contains("B1"));
        let (code, o, _) = run(&["-q", "-n", "1", a.to_str().unwrap(), b.to_str().unwrap()], b"");
        assert_eq!(code, 0);
        let s = String::from_utf8(o).unwrap();
        assert!(!s.contains("==>"));
    }

    #[test]
    fn missing_file_exit_one() {
        let (code, _, err) = run(&["/definitely/not/here"], b"");
        assert_eq!(code, 1);
        assert!(!err.is_empty());
    }
}
