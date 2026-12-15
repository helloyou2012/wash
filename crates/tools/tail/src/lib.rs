//! `tail` — output the last part of files.

use std::io::{BufRead, Read, Write};

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::value("lines", Some('n')),
    OptSpec::value("bytes", Some('c')),
    OptSpec::flag("follow", Some('f')),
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
        write!(ctx.stdout, "tail (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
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
    let follow = parsed.has("follow");

    let mut failed = false;
    if operands.is_empty() {
        write_tail(stdout, stdin, &parsed)?;
    } else {
        for path in &operands {
            let label = verbose || (multiple && !quiet);
            if label {
                writeln!(stdout, "==> {} <==", path.display())?;
            }
            match fs.open_read(path) {
                Ok(mut f) => {
                    if let Err(e) = write_tail(stdout, &mut f, &parsed) {
                        let _ = writeln!(stderr, "tail: {}: {}", path.display(), e);
                        failed = true;
                    }
                }
                Err(e) => {
                    writeln!(stderr, "tail: {}: {}", path.display(), e)?;
                    failed = true;
                }
            }
            if label {
                writeln!(stdout)?;
            }
        }
    }

    // -f: keep polling for appended data (limited to regular files).
    if follow && !operands.is_empty() {
        let path = &operands[0];
        let mut pos = fs.metadata(path).map(|m| m.len).unwrap_or(0);
        loop {
            std::thread::sleep(std::time::Duration::from_millis(200));
            match fs.metadata(path) {
                Ok(m) if m.len >= pos => {
                    if let Ok(mut f) = fs.open_read(path) {
                        let _ = std::io::copy(&mut (&mut f).take(m.len - pos), stdout);
                    }
                    pos = m.len;
                }
                Ok(m) => pos = m.len.min(pos),
                Err(_) => {
                    // File may have been rotated; reopen is out of scope.
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
            }
        }
    }

    if failed {
        return Err(wash_uucore::ToolError::reported(1));
    }
    Ok(())
}

fn write_tail(
    w: &mut dyn Write,
    r: &mut dyn Read,
    parsed: &wash_uucore::ParsedArgs,
) -> std::io::Result<()> {
    if let Some(bytes) = parsed.value("bytes") {
        let text = bytes.to_string_lossy();
        let (count, from_start) = parse_count(&text);
        let mut all = Vec::new();
        r.read_to_end(&mut all)?;
        let n = count as usize;
        let out = if from_start {
            // `-c +N` means "starting with byte N" (1-based).
            let skip = n.saturating_sub(1);
            &all[skip.min(all.len())..]
        } else {
            &all[all.len().saturating_sub(n)..]
        };
        w.write_all(out)?;
        return Ok(());
    }
    let (count, from_start) = parsed
        .value("lines")
        .map(|v| parse_count(&v.to_string_lossy()))
        .unwrap_or((10, false));
    let mut reader = std::io::BufReader::new(r);
    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        lines.push(line.clone());
    }
    let n = count as usize;
    if from_start {
        // `-n +N` means "starting with line N" (1-based).
        let skip = n.saturating_sub(1);
        for l in lines.iter().skip(skip) {
            w.write_all(l.as_bytes())?;
        }
    } else {
        for l in lines.iter().skip(lines.len().saturating_sub(n)) {
            w.write_all(l.as_bytes())?;
        }
    }
    Ok(())
}

/// Returns (count, from_start). `+N` means "start at N"; `-N` or `N` means
/// "last N".
fn parse_count(s: &str) -> (i64, bool) {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('+') {
        (rest.parse().unwrap_or(0), true)
    } else {
        (s.trim_start_matches('-').parse().unwrap_or(0), false)
    }
}

fn print_help(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: tail [OPTION]... [FILE]...\n\
Print the last 10 lines of each FILE to standard output.\n\n\
  -c, --bytes=[+]NUM   output the last NUM bytes; or use -c +NUM to output\n\
                       starting with byte NUM of each file\n\
  -f, --follow         output appended data as the file grows\n\
  -n, --lines=[+]NUM   output the last NUM lines, instead of the last 10;\n\
                       or use -n +NUM to output starting with line NUM\n\
  -q, --quiet          never output headers giving file names\n\
  -v, --verbose        always output headers giving file names\n\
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
        let code = run_tool_code("tail", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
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
    fn default_last_ten_lines() {
        let input: String = (1..=15).map(|i| format!("line{}\n", i)).collect();
        let o = out_in(&[], input.as_bytes());
        assert_eq!(o.lines().count(), 10);
        assert!(o.starts_with("line6\n"));
        assert!(o.ends_with("line15\n"));
    }

    #[test]
    fn lines_from_start_and_end() {
        assert_eq!(out_in(&["-n", "2"], b"a\nb\nc\n"), "b\nc\n");
        assert_eq!(out_in(&["-n", "+2"], b"a\nb\nc\n"), "b\nc\n");
        assert_eq!(out_in(&["-n", "0"], b"a\nb\n"), "");
    }

    #[test]
    fn bytes() {
        assert_eq!(out_in(&["-c", "3"], b"abcdef\n"), "ef\n");
        assert_eq!(out_in(&["-c", "+2"], b"abcdef\n"), "bcdef\n");
    }

    #[test]
    fn unterminated_last_line() {
        assert_eq!(out_in(&["-n", "2"], b"a\nb\nc"), "b\nc");
    }

    #[test]
    fn multiple_files_with_headers() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, "A1\nA2\n").unwrap();
        std::fs::write(&b, "B1\nB2\n").unwrap();
        let (code, o, _) = run(&["-n", "1", a.to_str().unwrap(), b.to_str().unwrap()], b"");
        assert_eq!(code, 0);
        let s = String::from_utf8(o).unwrap();
        assert!(s.contains(&format!("==> {} <==", a.display())));
        assert_eq!(s.matches("B2").count(), 1);
    }

    #[test]
    fn missing_file_exit_one() {
        let (code, _, err) = run(&["/definitely/not/here"], b"");
        assert_eq!(code, 1);
        assert!(!err.is_empty());
    }
}
