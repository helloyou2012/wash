//! `uniq` — report or omit repeated lines.
//!
//! Implements POSIX `uniq` plus the GNU extensions `-D/--all-repeated`,
//! `--group`, `-i`, `-f`, `-s`, `-w` and `-z`.
//!
//! Only *adjacent* matching lines form a group; sort the input first if
//! identical lines may be scattered. Every emitted record is terminated with
//! the output delimiter (newline, or NUL with `-z`), even when the final
//! input record had no terminator, matching GNU coreutils.

use std::io::{Read, Write};
use std::path::PathBuf;

use wash_uucore::{
    parse_args, parse_usize, OptSpec, ParseConfig, ToolContext, ToolError, ToolResult,
};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("count", Some('c')),
    OptSpec::flag("repeated", Some('d')),
    OptSpec::flag("all-repeated-flag", Some('D')),
    OptSpec::optional("all-repeated", None),
    OptSpec::flag("unique", Some('u')),
    OptSpec::flag("ignore-case", Some('i')),
    OptSpec::value("skip-fields", Some('f')),
    OptSpec::value("skip-chars", Some('s')),
    OptSpec::value("check-chars", Some('w')),
    OptSpec::flag("zero-terminated", Some('z')),
    OptSpec::optional("group", None),
    OptSpec::flag("help", None),
    OptSpec::flag("version", None),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepeatMethod {
    None,
    Prepend,
    Separate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupMethod {
    Separate,
    Prepend,
    Append,
    Both,
    NoSeparator,
}

struct Options {
    count: bool,
    repeated: bool,
    all_repeated: Option<RepeatMethod>,
    unique: bool,
    ignore_case: bool,
    skip_fields: usize,
    skip_chars: usize,
    check_chars: Option<usize>,
    zero_terminated: bool,
    group: Option<GroupMethod>,
}

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let parsed = parse_args(&ctx.args, SPECS, ParseConfig::default())?;

    if parsed.has("help") {
        print_help(&mut *ctx.stdout)?;
        return Ok(());
    }
    if parsed.has("version") {
        writeln!(ctx.stdout, "uniq (wash) {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let skip_fields = match parsed.value("skip-fields") {
        Some(v) => parse_usize(v, "--skip-fields")?,
        None => 0,
    };
    let skip_chars = match parsed.value("skip-chars") {
        Some(v) => parse_usize(v, "--skip-chars")?,
        None => 0,
    };
    let check_chars = match parsed.value("check-chars") {
        Some(v) => Some(parse_usize(v, "--check-chars")?),
        None => None,
    };

    let all_repeated = if parsed.has("all-repeated-flag") || parsed.has("all-repeated") {
        let method = match parsed.value("all-repeated") {
            None => RepeatMethod::None,
            Some(v) => match v.to_string_lossy().as_ref() {
                "none" => RepeatMethod::None,
                "prepend" => RepeatMethod::Prepend,
                "separate" => RepeatMethod::Separate,
                other => {
                    return Err(ToolError::usage(format!(
                        "invalid argument '{}' for '--all-repeated'",
                        other
                    )))
                }
            },
        };
        Some(method)
    } else {
        None
    };

    let group = if parsed.has("group") {
        let method = match parsed.value("group") {
            None => GroupMethod::Separate,
            Some(v) => match v.to_string_lossy().as_ref() {
                "separate" => GroupMethod::Separate,
                "prepend" => GroupMethod::Prepend,
                "append" => GroupMethod::Append,
                "both" => GroupMethod::Both,
                "no-separator" | "none" => GroupMethod::NoSeparator,
                other => {
                    return Err(ToolError::usage(format!(
                        "invalid argument '{}' for '--group'",
                        other
                    )))
                }
            },
        };
        Some(method)
    } else {
        None
    };

    let count = parsed.has("count");
    let repeated = parsed.has("repeated");
    let unique = parsed.has("unique");

    if all_repeated.is_some() && (count || unique) {
        return Err(ToolError::usage(
            "printing all duplicated lines is incompatible with -c or -u",
        ));
    }
    if group.is_some() && (count || repeated || all_repeated.is_some() || unique) {
        return Err(ToolError::usage(
            "--group is incompatible with -c, -d, -D, or -u",
        ));
    }

    let opts = Options {
        count,
        repeated,
        all_repeated,
        unique,
        ignore_case: parsed.has("ignore-case"),
        skip_fields,
        skip_chars,
        check_chars,
        zero_terminated: parsed.has("zero-terminated"),
        group,
    };

    if parsed.operands.len() > 2 {
        return Err(ToolError::usage(format!(
            "extra operand '{}'",
            parsed.operands[2].to_string_lossy()
        )));
    }

    let input_operand = parsed
        .operands
        .first()
        .map(|o| o.to_string_lossy().into_owned())
        .unwrap_or_else(|| "-".to_string());
    let output_operand = parsed
        .operands
        .get(1)
        .map(|o| o.to_string_lossy().into_owned());
    let input_path: PathBuf = if input_operand == "-" {
        PathBuf::from("-")
    } else {
        ctx.path(parsed.operands.first().unwrap())
    };
    let output_path: Option<(String, PathBuf)> = match (parsed.operands.get(1), &output_operand) {
        (Some(raw), Some(display)) if display != "-" => Some((display.clone(), ctx.path(raw))),
        _ => None,
    };

    let delim = if opts.zero_terminated { 0u8 } else { b'\n' };

    let fs = ctx.fs;
    let stdin = &mut *ctx.stdin;
    let stderr = &mut *ctx.stderr;

    let data = if input_operand == "-" {
        let mut buf = Vec::new();
        if let Err(e) = stdin.read_to_end(&mut buf) {
            let _ = writeln!(stderr, "uniq: -: {}", e);
            return Err(ToolError::reported(1));
        }
        buf
    } else {
        let mut buf = Vec::new();
        match fs.open_read(&input_path) {
            Ok(mut f) => {
                if let Err(e) = f.read_to_end(&mut buf) {
                    let _ = writeln!(stderr, "uniq: {}: {}", input_operand, e);
                    return Err(ToolError::reported(1));
                }
                buf
            }
            Err(e) => {
                let _ = writeln!(stderr, "uniq: {}: {}", input_operand, e);
                return Err(ToolError::reported(1));
            }
        }
    };

    let records = split_records(&data, delim);
    let groups = build_groups(&records, &opts);
    let out = render(&groups, &opts, delim);

    match output_path {
        Some((display, path)) => match fs.open_write(&path, false, false, true) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(&out).and_then(|_| f.flush()) {
                    let _ = writeln!(stderr, "uniq: {}: {}", display, e);
                    return Err(ToolError::reported(1));
                }
            }
            Err(e) => {
                let _ = writeln!(stderr, "uniq: {}: {}", display, e);
                return Err(ToolError::reported(1));
            }
        },
        None => {
            let stdout = &mut *ctx.stdout;
            stdout.write_all(&out)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Split `data` on `delim`, returning each record without its terminator. A
/// trailing delimiter does not produce an extra empty record; an empty input
/// produces zero records.
fn split_records<'a>(data: &'a [u8], delim: u8) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &b) in data.iter().enumerate() {
        if b == delim {
            out.push(&data[start..i]);
            start = i + 1;
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

struct Group<'a> {
    key: Vec<u8>,
    lines: Vec<&'a [u8]>,
}

fn build_groups<'a>(records: &[&'a [u8]], opts: &Options) -> Vec<Group<'a>> {
    let mut groups: Vec<Group<'a>> = Vec::new();
    for &line in records {
        let key = key_of(line, opts);
        match groups.last_mut() {
            Some(last) if last.key == key => last.lines.push(line),
            _ => groups.push(Group {
                key,
                lines: vec![line],
            }),
        }
    }
    groups
}

fn key_of(line: &[u8], opts: &Options) -> Vec<u8> {
    let mut pos = 0usize;
    for _ in 0..opts.skip_fields {
        while pos < line.len() && is_blank(line[pos]) {
            pos += 1;
        }
        if pos >= line.len() {
            break;
        }
        while pos < line.len() && !is_blank(line[pos]) {
            pos += 1;
        }
    }
    pos = advance_chars(line, pos, opts.skip_chars);
    let end = match opts.check_chars {
        Some(n) => advance_chars(line, pos, n),
        None => line.len(),
    };
    let key = &line[pos..end.min(line.len())];
    if opts.ignore_case {
        lowercase_bytes(key)
    } else {
        key.to_vec()
    }
}

fn is_blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

/// Length in bytes of the UTF-8 character starting at `b[0]`, or 1 for an
/// invalid sequence (so arbitrary bytes count as one position each).
fn utf8_char_len(b: &[u8]) -> usize {
    let Some(&first) = b.first() else { return 0 };
    let n = match first {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    if n <= b.len() && std::str::from_utf8(&b[..n]).is_ok() {
        n
    } else {
        1
    }
}

fn advance_chars(bytes: &[u8], mut pos: usize, count: usize) -> usize {
    for _ in 0..count {
        if pos >= bytes.len() {
            break;
        }
        pos += utf8_char_len(&bytes[pos..]);
    }
    pos.min(bytes.len())
}

fn lowercase_bytes(bytes: &[u8]) -> Vec<u8> {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_lowercase().into_bytes(),
        Err(_) => bytes.iter().map(|b| b.to_ascii_lowercase()).collect(),
    }
}

fn render(groups: &[Group<'_>], opts: &Options, delim: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let push_line = |out: &mut Vec<u8>, line: &[u8]| {
        out.extend_from_slice(line);
        out.push(delim);
    };
    let push_sep = |out: &mut Vec<u8>| out.push(delim);

    if let Some(method) = opts.group {
        for (i, group) in groups.iter().enumerate() {
            match method {
                GroupMethod::Separate if i > 0 => push_sep(&mut out),
                GroupMethod::Prepend | GroupMethod::Both => push_sep(&mut out),
                _ => {}
            }
            for &line in &group.lines {
                push_line(&mut out, line);
            }
            if matches!(method, GroupMethod::Append | GroupMethod::Both) {
                push_sep(&mut out);
            }
        }
        return out;
    }

    if let Some(method) = opts.all_repeated {
        let mut emitted_any = false;
        for group in groups {
            if group.lines.len() < 2 {
                continue;
            }
            match method {
                RepeatMethod::Prepend => push_sep(&mut out),
                RepeatMethod::Separate if emitted_any => push_sep(&mut out),
                _ => {}
            }
            for &line in &group.lines {
                push_line(&mut out, line);
            }
            emitted_any = true;
        }
        return out;
    }

    for group in groups {
        let n = group.lines.len();
        if opts.repeated && opts.unique {
            continue;
        }
        if opts.repeated && n < 2 {
            continue;
        }
        if opts.unique && n != 1 {
            continue;
        }
        if opts.count {
            let prefix = format!("{:>7} ", n);
            out.extend_from_slice(prefix.as_bytes());
        }
        push_line(&mut out, group.lines[0]);
    }
    out
}

fn print_help(w: &mut dyn Write) -> std::io::Result<()> {
    write!(
        w,
        "Usage: uniq [OPTION]... [INPUT [OUTPUT]]\n\
Filter adjacent matching lines from INPUT (or standard input),\n\
writing to OUTPUT (or standard output).\n\n\
With no options, matching lines are merged to the first occurrence.\n\n\
  -c, --count           prefix lines by the number of occurrences\n\
  -d, --repeated        only print duplicate lines, one for each group\n\
  -D, --all-repeated[=METHOD]  print all duplicate lines\n\
                          METHOD={{none(default),prepend,separate}}\n\
      --group[=METHOD]  show all items, separating groups with an empty line;\n\
                          METHOD={{separate(default),prepend,append,both}}\n\
  -f, --skip-fields=N   avoid comparing the first N fields\n\
  -i, --ignore-case     ignore differences in case when comparing\n\
  -s, --skip-chars=N    avoid comparing the first N characters\n\
  -u, --unique          only print unique lines\n\
  -w, --check-chars=N   compare no more than N characters in lines\n\
  -z, --zero-terminated line delimiter is NUL, not newline\n\
      --help            display this help and exit\n\
      --version         output version information and exit\n\n\
A field is a run of blanks (usually spaces and/or TABs), then non-blank\n\
characters. Fields are skipped before chars.\n"
    )
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use wash_uucore::{run_tool, RealFs, EXIT_USAGE};

    fn invoke(args: &[&str], stdin: &[u8]) -> (i32, Vec<u8>, Vec<u8>) {
        let osargs: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut sin: &[u8] = stdin;
        let mut sout = Vec::new();
        let mut serr = Vec::new();
        let fs = RealFs;
        let cwd = std::env::current_dir().unwrap();
        let code = run_tool(
            "uniq",
            &osargs,
            &mut sin,
            &mut sout,
            &mut serr,
            &fs,
            &cwd,
            crate::run,
        );
        let dbg = format!("{:?}", code);
        let n = dbg
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .next()
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        (n, sout, serr)
    }

    #[test]
    fn collapses_adjacent_duplicates() {
        let (c, out, _) = invoke(&[], b"a\na\nb\nc\nc\nc\na\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"a\nb\nc\na\n");
    }

    #[test]
    fn count_option() {
        let (_, out, _) = invoke(&["-c"], b"a\na\nb\nc\nc\nc\n");
        assert_eq!(out, b"      2 a\n      1 b\n      3 c\n");
    }

    #[test]
    fn repeated_and_unique() {
        let (_, out, _) = invoke(&["-d"], b"a\na\nb\nc\nc\n");
        assert_eq!(out, b"a\nc\n");
        let (_, out, _) = invoke(&["-u"], b"a\na\nb\nc\nc\n");
        assert_eq!(out, b"b\n");
        let (_, out, _) = invoke(&["-c", "-d"], b"a\na\nb\nc\nc\nc\n");
        assert_eq!(out, b"      2 a\n      3 c\n");
        let (_, out, _) = invoke(&["-c", "-u"], b"a\na\nb\n");
        assert_eq!(out, b"      1 b\n");
        let (_, out, _) = invoke(&["-d", "-u"], b"a\na\nb\n");
        assert_eq!(out, b"");
    }

    #[test]
    fn all_repeated_methods() {
        let input = b"x\na\na\nb\na\na\ny\n";
        let (_, out, _) = invoke(&["-D"], input);
        assert_eq!(out, b"a\na\na\na\n");
        let (_, out, _) = invoke(&["--all-repeated=separate"], input);
        assert_eq!(out, b"a\na\n\na\na\n");
        let (_, out, _) = invoke(&["--all-repeated=prepend"], input);
        assert_eq!(out, b"\na\na\n\na\na\n");
        let (_, out, _) = invoke(&["-D", "-d"], input);
        assert_eq!(out, b"a\na\na\na\n");
    }

    #[test]
    fn all_repeated_conflicts() {
        let (c, _, _) = invoke(&["-D", "-c"], b"a\n");
        assert_eq!(c, EXIT_USAGE);
        let (c, _, _) = invoke(&["-D", "-u"], b"a\n");
        assert_eq!(c, EXIT_USAGE);
        let (c, _, err) = invoke(&["--all-repeated=bogus"], b"a\n");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("--all-repeated"));
    }

    #[test]
    fn group_options() {
        let input = b"a\na\nb\nc\nc\n";
        let (_, out, _) = invoke(&["--group"], input);
        assert_eq!(out, b"a\na\n\nb\n\nc\nc\n");
        let (_, out, _) = invoke(&["--group=prepend"], input);
        assert_eq!(out, b"\na\na\n\nb\n\nc\nc\n");
        let (_, out, _) = invoke(&["--group=append"], input);
        assert_eq!(out, b"a\na\n\nb\n\nc\nc\n\n");
        let (_, out, _) = invoke(&["--group=both"], input);
        assert_eq!(out, b"\na\na\n\n\nb\n\n\nc\nc\n\n");
        let (_, out, _) = invoke(&["--group=no-separator"], input);
        assert_eq!(out, b"a\na\nb\nc\nc\n");
    }

    #[test]
    fn group_conflicts() {
        for flag in ["-c", "-d", "-D", "-u"] {
            let (c, _, _) = invoke(&["--group", flag], b"a\n");
            assert_eq!(c, EXIT_USAGE, "--group with {}", flag);
        }
    }

    #[test]
    fn ignore_case() {
        let (_, out, _) = invoke(&["-i"], b"Apple\napple\nAPPLE\nbanana\n");
        assert_eq!(out, b"Apple\nbanana\n");
        // Unicode case folding too.
        let (_, out, _) = invoke(&["-i"], "É\né\n".as_bytes());
        assert_eq!(out, "É\n".as_bytes());
    }

    #[test]
    fn skip_fields_and_chars() {
        // Skip the first field, compare the rest.
        let (_, out, _) = invoke(&["-f", "1"], b"1 apple\n2 apple\n3 banana\n");
        assert_eq!(out, b"1 apple\n3 banana\n");
        // Multiple fields with leading whitespace.
        let (_, out, _) = invoke(&["-f", "2"], b"  a  b  x\n  c  b  x\n  d  e  y\n");
        assert_eq!(out, b"  a  b  x\n  d  e  y\n");
        // Skip chars.
        let (_, out, _) = invoke(&["-s", "2"], b"01abc\n02abc\n03xyz\n");
        assert_eq!(out, b"01abc\n03xyz\n");
        // -f and -s combine.
        let (_, out, _) = invoke(&["-f", "1", "-s", "1"], b"x abc\ny abc\nz qrs\n");
        assert_eq!(out, b"x abc\nz qrs\n");
        // Check chars.
        let (_, out, _) = invoke(&["-w", "3"], b"abcdef\nabcxyz\nabqxyz\n");
        assert_eq!(out, b"abcdef\nabqxyz\n");
        let (_, out, _) = invoke(&["-s", "2", "-w", "2"], b"xxabzz\nxxabyy\nxxcdzz\n");
        assert_eq!(out, b"xxabzz\nxxcdzz\n");
    }

    #[test]
    fn zero_terminated() {
        let (_, out, _) = invoke(&["-z"], b"a\0a\0b\0");
        assert_eq!(out, b"a\0b\0");
        let (_, out, _) = invoke(&["-z", "-c"], b"a\0a\0b\0");
        assert_eq!(out, b"      2 a\0      1 b\0");
    }

    #[test]
    fn always_terminates_output_records() {
        let (_, out, _) = invoke(&[], b"a\na\nb");
        assert_eq!(out, b"a\nb\n");
        let (_, out, _) = invoke(&[], b"");
        assert_eq!(out, b"");
    }

    #[test]
    fn empty_lines_are_records() {
        let (_, out, _) = invoke(&["-c"], b"\n\na\n");
        assert_eq!(out, b"      2 \n      1 a\n");
    }

    #[test]
    fn files_input_output() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("in.txt");
        let output = dir.path().join("out.txt");
        std::fs::write(&input, b"a\na\nb\n").unwrap();
        let (c, out, _) = invoke(&[input.to_str().unwrap(), output.to_str().unwrap()], b"ignored");
        assert_eq!(c, 0);
        assert_eq!(out, b"");
        assert_eq!(std::fs::read(&output).unwrap(), b"a\nb\n");
        // Output "-" writes to stdout.
        let (c, out, _) = invoke(&[input.to_str().unwrap(), "-"], b"");
        assert_eq!(c, 0);
        assert_eq!(out, b"a\nb\n");
        // Missing input.
        let missing = dir.path().join("missing.txt");
        let (c, _, err) = invoke(&[missing.to_str().unwrap()], b"");
        assert_eq!(c, 1);
        assert!(String::from_utf8_lossy(&err).contains("missing.txt"));
    }

    #[test]
    fn usage_errors() {
        let (c, _, err) = invoke(&["-f", "abc"], b"");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("invalid number"));
        let (c, _, err) = invoke(&["--group=bogus"], b"");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("invalid argument"));
        let (c, _, err) = invoke(&["a", "b", "c"], b"");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("extra operand"));
    }

    #[test]
    fn invalid_utf8_does_not_panic() {
        let (c, out, _) = invoke(&[], b"\xff\xfe\n\xff\xfe\n\x80\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"\xff\xfe\n\x80\n");
        let (_, out, _) = invoke(&["-i"], b"\xffA\n\xffa\n");
        assert_eq!(out, b"\xffA\n");
    }

    #[test]
    fn help_and_version() {
        let (c, out, _) = invoke(&["--help"], b"");
        assert_eq!(c, 0);
        assert!(String::from_utf8_lossy(&out).contains("Usage: uniq"));
        let (c, out, _) = invoke(&["--version"], b"");
        assert_eq!(c, 0);
        assert!(String::from_utf8_lossy(&out).contains("uniq (wash)"));
    }
}
