//! `cut` — remove sections from each line of files.
//!
//! Implements POSIX `cut` with the GNU extensions `--complement`,
//! `--output-delimiter`, `-z/--zero-terminated` and the historical `-n`.
//!
//! * `-b` works on bytes, `-c` on Unicode scalar values (invalid UTF-8 is
//!   treated as one position per byte so the operation stays lossless), and
//!   `-f` on delimiter-separated fields.
//! * Lists are comma-separated, 1-based selections: `N`, `N-`, `N-M`, `-M`.
//!   Ranges are normalised (sorted, overlapping and adjacent ranges merged)
//!   before selection so output is always in original input order.
//! * Selected positions are emitted in ascending order. When selected
//!   positions are not contiguous, `--output-delimiter` is written between
//!   them (for `-f` it defaults to the input delimiter, for `-b`/`-c` to the
//!   empty string).
//! * A final record without a terminator is emitted without adding one.

use std::io::{Read, Write};
use std::path::PathBuf;

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolError, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::value("bytes", Some('b')),
    OptSpec::value("characters", Some('c')),
    OptSpec::value("fields", Some('f')),
    OptSpec::value("delimiter", Some('d')),
    OptSpec::flag("only-delimited", Some('s')),
    OptSpec::flag("complement", None),
    OptSpec::value("output-delimiter", None),
    OptSpec::flag("no-split", Some('n')),
    OptSpec::flag("zero-terminated", Some('z')),
    OptSpec::flag("help", None),
    OptSpec::flag("version", None),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Bytes,
    Chars,
    Fields,
}

/// Normalised selection list: sorted, disjoint, non-adjacent inclusive
/// ranges. `None` as end means "through the end of the line".
#[derive(Debug, Clone, PartialEq, Eq)]
struct Selection {
    ranges: Vec<(usize, Option<usize>)>,
    complement: bool,
}

impl Selection {
    fn parse(list: &str, complement: bool) -> Result<Self, ()> {
        let mut ranges: Vec<(usize, Option<usize>)> = Vec::new();
        if list.is_empty() {
            return Err(());
        }
        for part in list.split(',') {
            if part.is_empty() {
                return Err(());
            }
            let range = if let Some((a, b)) = part.split_once('-') {
                let start = if a.is_empty() {
                    1
                } else {
                    parse_pos(a)?
                };
                let end = if b.is_empty() {
                    None
                } else {
                    let e = parse_pos(b)?;
                    if e < start {
                        return Err(());
                    }
                    Some(e)
                };
                (start, end)
            } else {
                let n = parse_pos(part)?;
                (n, Some(n))
            };
            ranges.push(range);
        }
        // Sort by start (infinite ranges last within equal starts) and merge.
        ranges.sort_by_key(|(s, e)| (*s, e.map(|v| v as u128).unwrap_or(u128::MAX)));
        let mut merged: Vec<(usize, Option<usize>)> = Vec::new();
        for (start, end) in ranges {
            if let Some(last) = merged.last_mut() {
                match last.1 {
                    None => continue, // already covers the rest
                    Some(last_end) => {
                        if start <= last_end.saturating_add(1) {
                            last.1 = match (last.1, end) {
                                (_, None) => None,
                                (Some(le), Some(e)) => Some(le.max(e)),
                                (le, _) => le,
                            };
                            continue;
                        }
                    }
                }
            }
            merged.push((start, end));
        }
        Ok(Self {
            ranges: merged,
            complement,
        })
    }

    /// Apply the complement to a selection over positions `1..=max`.
    fn complement_within(&self, max: usize) -> Vec<(usize, Option<usize>)> {
        // Build explicit list of ranges for the complement (finite).
        let mut out: Vec<(usize, Option<usize>)> = Vec::new();
        let mut cursor = 1usize;
        for &(start, end) in &self.ranges {
            let end_val = end.unwrap_or(max);
            if start > max {
                break;
            }
            if cursor < start {
                out.push((cursor, Some(start - 1)));
            }
            cursor = end_val.saturating_add(1).max(cursor);
            if end_val >= max || end.is_none() {
                cursor = max + 1;
                break;
            }
        }
        if cursor <= max {
            out.push((cursor, Some(max)));
        }
        out
    }

    /// Return whether positions selected from `1..=max` in ascending order.
    fn selected_positions(&self, max: usize) -> Vec<usize> {
        if max == 0 {
            return Vec::new();
        }
        let ranges: Vec<(usize, Option<usize>)> = if self.complement {
            self.complement_within(max)
        } else {
            self.ranges.clone()
        };
        let mut out = Vec::new();
        for (start, end) in ranges {
            if start > max {
                break;
            }
            let last = end.unwrap_or(max).min(max);
            out.extend(start..=last);
        }
        out
    }
}

fn parse_pos(s: &str) -> Result<usize, ()> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let n: usize = s.parse().map_err(|_| ())?;
    if n == 0 {
        return Err(());
    }
    Ok(n)
}

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let parsed = parse_args(&ctx.args, SPECS, ParseConfig::default())?;

    if parsed.has("help") {
        print_help(&mut *ctx.stdout)?;
        return Ok(());
    }
    if parsed.has("version") {
        writeln!(ctx.stdout, "cut (wash) {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let bytes_list = parsed.value("bytes");
    let chars_list = parsed.value("characters");
    let fields_list = parsed.value("fields");
    let kinds = [bytes_list.is_some(), chars_list.is_some(), fields_list.is_some()]
        .iter()
        .filter(|b| **b)
        .count();
    if kinds == 0 {
        return Err(ToolError::usage(
            "you must specify a list of bytes, characters, or fields",
        ));
    }
    if kinds > 1 {
        return Err(ToolError::usage("only one type of list may be specified"));
    }

    let (mode, list_text, label) = if let Some(v) = bytes_list {
        (Mode::Bytes, v, "byte")
    } else if let Some(v) = chars_list {
        (Mode::Chars, v, "character")
    } else {
        (Mode::Fields, fields_list.unwrap(), "field")
    };

    let complement = parsed.has("complement");

    let list_str = list_text.to_string_lossy();
    let selection = match Selection::parse(&list_str, complement) {
        Ok(sel) => sel,
        Err(()) => {
            let _ = writeln!(ctx.stderr, "cut: invalid {} list: '{}'", label, list_str);
            return Err(ToolError::reported(1));
        }
    };

    if parsed.has("only-delimited") && mode != Mode::Fields {
        return Err(ToolError::usage("-s is only allowed with -f"));
    }

    // Delimiter (for -f). Default TAB.
    let delim: Vec<u8> = match parsed.value("delimiter") {
        Some(d) => {
            let s = d.to_string_lossy();
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => {
                    let mut buf = [0u8; 4];
                    c.encode_utf8(&mut buf).as_bytes().to_vec()
                }
                _ => {
                    return Err(ToolError::usage(
                        "the delimiter must be a single character",
                    ))
                }
            }
        }
        None => vec![b'\t'],
    };

    let output_delim: Vec<u8> = match parsed.value("output-delimiter") {
        Some(d) => d.to_string_lossy().into_owned().into_bytes(),
        None => match mode {
            Mode::Fields => delim.clone(),
            Mode::Bytes | Mode::Chars => Vec::new(),
        },
    };

    let only_delimited = parsed.has("only-delimited");
    let zero_terminated = parsed.has("zero-terminated");
    let terminator = if zero_terminated { 0u8 } else { b'\n' };

    // Resolve operands before taking disjoint borrows of the context. An
    // empty operand list reads standard input.
    let operands: Vec<(String, PathBuf)> = if parsed.operands.is_empty() {
        vec![("-".to_string(), PathBuf::from("-"))]
    } else {
        parsed
            .operands
            .iter()
            .map(|o| {
                (
                    o.to_string_lossy().into_owned(),
                    ctx.path(o),
                )
            })
            .collect()
    };

    let fs = ctx.fs;
    let stdin = &mut *ctx.stdin;
    let stderr = &mut *ctx.stderr;

    let mut out: Vec<u8> = Vec::new();
    let mut failed = false;

    for (display, path) in &operands {
        let data = if display == "-" {
            let mut buf = Vec::new();
            if let Err(e) = stdin.read_to_end(&mut buf) {
                let _ = writeln!(stderr, "cut: -: {}", e);
                failed = true;
                continue;
            }
            buf
        } else {
            match fs.open_read(path) {
                Ok(mut f) => {
                    let mut buf = Vec::new();
                    if let Err(e) = f.read_to_end(&mut buf) {
                        let _ = writeln!(stderr, "cut: {}: {}", display, e);
                        failed = true;
                        continue;
                    }
                    buf
                }
                Err(e) => {
                    let _ = writeln!(stderr, "cut: {}: {}", display, e);
                    failed = true;
                    continue;
                }
            }
        };
        process_input(
            &data,
            terminator,
            mode,
            &selection,
            &delim,
            &output_delim,
            only_delimited,
            &mut out,
        );
    }

    let stdout = &mut *ctx.stdout;
    stdout.write_all(&out)?;
    stdout.flush()?;

    if failed {
        return Err(ToolError::reported(1));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn process_input(
    data: &[u8],
    terminator: u8,
    mode: Mode,
    selection: &Selection,
    delim: &[u8],
    output_delim: &[u8],
    only_delimited: bool,
    out: &mut Vec<u8>,
) {
    let mut start = 0usize;
    for (i, &b) in data.iter().enumerate() {
        if b == terminator {
            process_record(
                &data[start..i],
                true,
                terminator,
                mode,
                selection,
                delim,
                output_delim,
                only_delimited,
                out,
            );
            start = i + 1;
        }
    }
    if start < data.len() {
        process_record(
            &data[start..],
            false,
            terminator,
            mode,
            selection,
            delim,
            output_delim,
            only_delimited,
            out,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn process_record(
    record: &[u8],
    had_terminator: bool,
    terminator: u8,
    mode: Mode,
    selection: &Selection,
    delim: &[u8],
    output_delim: &[u8],
    only_delimited: bool,
    out: &mut Vec<u8>,
) {
    match mode {
        Mode::Bytes => {
            let positions = selection.selected_positions(record.len());
            emit_indexed(record, &positions, output_delim, out);
        }
        Mode::Chars => {
            // Decode UTF-8 if valid; otherwise treat each byte as one char so
            // arbitrary binary data round-trips without replacement chars.
            let chars: Vec<&[u8]> = match std::str::from_utf8(record) {
                Ok(text) => {
                    let bytes = text.as_bytes();
                    let mut v = Vec::new();
                    for (idx, ch) in text.char_indices() {
                        v.push(&bytes[idx..idx + ch.len_utf8()]);
                    }
                    v
                }
                Err(_) => record.chunks(1).collect(),
            };
            let positions = selection.selected_positions(chars.len());
            let mut prev: Option<usize> = None;
            for p in positions {
                if let Some(prev) = prev {
                    if p != prev + 1 {
                        out.extend_from_slice(output_delim);
                    }
                }
                out.extend_from_slice(chars[p - 1]);
                prev = Some(p);
            }
        }
        Mode::Fields => {
            let fields = split_fields(record, delim);
            if fields.len() == 1 && !contains_delim(record, delim) {
                // No delimiter on the line: -s suppresses it, otherwise the
                // whole line is emitted untouched.
                if only_delimited {
                    return;
                }
                out.extend_from_slice(record);
            } else {
                let positions = selection.selected_positions(fields.len());
                let mut first = true;
                for p in positions {
                    if !first {
                        out.extend_from_slice(output_delim);
                    }
                    first = false;
                    out.extend_from_slice(fields[p - 1]);
                }
            }
        }
    }
    if had_terminator {
        out.push(terminator);
    }
}

fn emit_indexed(record: &[u8], positions: &[usize], output_delim: &[u8], out: &mut Vec<u8>) {
    let mut prev: Option<usize> = None;
    for &p in positions {
        if let Some(prev) = prev {
            if p != prev + 1 {
                out.extend_from_slice(output_delim);
            }
        }
        out.push(record[p - 1]);
        prev = Some(p);
    }
}

fn contains_delim(record: &[u8], delim: &[u8]) -> bool {
    if delim.is_empty() {
        return false;
    }
    record.windows(delim.len()).any(|w| w == delim)
}

/// Split `record` on every occurrence of `delim` (not collapsing consecutive
/// delimiters), returning the field slices in order.
fn split_fields<'a>(record: &'a [u8], delim: &[u8]) -> Vec<&'a [u8]> {
    if delim.is_empty() || delim.len() > record.len() {
        if delim.is_empty() {
            return vec![record];
        }
        return vec![record];
    }
    let mut fields = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i + delim.len() <= record.len() {
        if &record[i..i + delim.len()] == delim {
            fields.push(&record[start..i]);
            i += delim.len();
            start = i;
        } else {
            i += 1;
        }
    }
    fields.push(&record[start..]);
    fields
}

fn print_help(w: &mut dyn Write) -> std::io::Result<()> {
    write!(
        w,
        "Usage: cut OPTION... [FILE]...\n\
Print selected parts of lines from each FILE to standard output.\n\n\
With no FILE, or when FILE is -, read standard input.\n\n\
  -b, --bytes=LIST        select only these bytes\n\
  -c, --characters=LIST   select only these characters\n\
  -d, --delimiter=DELIM   use DELIM instead of TAB for field delimiter\n\
  -f, --fields=LIST       select only these fields; also print any line\n\
                          that contains no delimiter character, unless\n\
                          the -s option is specified\n\
  -n                      (ignored)\n\
      --complement        complement the set of selected bytes, characters\n\
                          or fields\n\
  -s, --only-delimited    do not print lines not containing delimiters\n\
      --output-delimiter=STRING  use STRING as the output delimiter;\n\
                          the default is to use the input delimiter\n\
  -z, --zero-terminated   line delimiter is NUL, not newline\n\
      --help              display this help and exit\n\
      --version           output version information and exit\n\n\
Each LIST is made up of one range, or many ranges separated by commas.\n\
Selected input is written in the same order that it is read.\n\
Each range is one of:\n\n\
  N                 N'th byte, character or field, counted from 1\n\
  N-                from N'th byte, character or field, to end of line\n\
  N-M               from N'th to M'th (included) byte, character or field\n\
  -M                from first to M'th (included) byte, character or field\n"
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
            "cut",
            &osargs,
            &mut sin,
            &mut sout,
            &mut serr,
            &fs,
            &cwd,
            crate::run,
        );
        let code = format!("{:?}", code);
        // ExitCode doesn't expose the raw value on stable; parse "ExitCode(unix_exit_status(N))".
        let n = code
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .next()
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        (n, sout, serr)
    }

    #[test]
    fn bytes_single_and_ranges() {
        let (c, out, _) = invoke(&["-b", "2-4"], b"abcdef\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"bcd\n");
        let (_, out, _) = invoke(&["-b", "1,3,5-"], b"abcdef\n");
        assert_eq!(out, b"acef\n");
        let (_, out, _) = invoke(&["-b", "-3"], b"abcdef\n");
        assert_eq!(out, b"abc\n");
        let (_, out, _) = invoke(&["-b", "5-"], b"abc\n");
        assert_eq!(out, b"\n");
    }

    #[test]
    fn unordered_and_overlapping_ranges_are_merged() {
        let (_, out, _) = invoke(&["-b", "4,1-2,2-3,6"], b"abcdef\n");
        assert_eq!(out, b"abcdf\n");
        let (_, out, _) = invoke(&["-b", "1-3,2-5"], b"abcdef\n");
        assert_eq!(out, b"abcde\n");
    }

    #[test]
    fn complement_bytes() {
        let (_, out, _) = invoke(&["-b", "2-3", "--complement"], b"abcdef\n");
        assert_eq!(out, b"adef\n");
        let (_, out, _) = invoke(&["-b", "1-", "--complement"], b"abcdef\n");
        assert_eq!(out, b"\n");
    }

    #[test]
    fn output_delimiter_for_noncontiguous() {
        let (_, out, _) = invoke(
            &["-b", "1,3,5", "--output-delimiter=:"],
            b"abcdef\n",
        );
        assert_eq!(out, b"a:c:e\n");
        // Contiguous positions get no inserted delimiter.
        let (_, out, _) = invoke(&["-b", "1-3", "--output-delimiter=:"], b"abcdef\n");
        assert_eq!(out, b"abc\n");
    }

    #[test]
    fn chars_unicode() {
        let (_, out, _) = invoke(&["-c", "2-3"], "héllo\n".as_bytes());
        assert_eq!(out, "él\n".as_bytes());
        let (_, out, _) = invoke(&["-c", "1,4"], "αβγδ\n".as_bytes());
        assert_eq!(out, "αδ\n".as_bytes());
    }

    #[test]
    fn chars_invalid_utf8_treated_as_bytes() {
        let (_, out, _) = invoke(&["-c", "2-3"], b"a\xffb\n");
        assert_eq!(out, b"\xffb\n");
    }

    #[test]
    fn fields_default_tab() {
        let (_, out, _) = invoke(&["-f", "2"], b"a\tb\tc\n");
        assert_eq!(out, b"b\n");
        let (_, out, _) = invoke(&["-f", "1,3"], b"a\tb\tc\n");
        assert_eq!(out, b"a\tc\n");
        let (_, out, _) = invoke(&["-f", "1,3", "--output-delimiter=::"], b"a\tb\tc\n");
        assert_eq!(out, b"a::c\n");
    }

    #[test]
    fn fields_custom_delimiter() {
        let (_, out, _) = invoke(&["-d", ",", "-f", "2"], b"a,b,c\n");
        assert_eq!(out, b"b\n");
        // Consecutive delimiters create empty fields.
        let (_, out, _) = invoke(&["-d", ",", "-f", "2"], b"a,,c\n");
        assert_eq!(out, b"\n");
        let (_, out, _) = invoke(&["-d", ",", "-f", "3"], b"a,,c\n");
        assert_eq!(out, b"c\n");
    }

    #[test]
    fn fields_without_delimiter_and_only_delimited() {
        let (_, out, _) = invoke(&["-f", "2"], b"nodelim\n");
        assert_eq!(out, b"nodelim\n");
        let (_, out, _) = invoke(&["-f", "2", "-s"], b"nodelim\na\tb\n");
        assert_eq!(out, b"b\n");
        let (_, out, _) = invoke(&["-f", "2", "--complement"], b"a\tb\tc\n");
        assert_eq!(out, b"a\tc\n");
    }

    #[test]
    fn missing_fields_simply_absent() {
        let (_, out, _) = invoke(&["-f", "2-5"], b"a\tb\n");
        assert_eq!(out, b"b\n");
        let (_, out, _) = invoke(&["-f", "3"], b"a\tb\n");
        assert_eq!(out, b"\n");
    }

    #[test]
    fn zero_terminated() {
        let (_, out, _) = invoke(&["-z", "-d", ",", "-f", "2"], b"a,b\0c,d\0");
        assert_eq!(out, b"b\0d\0");
    }

    #[test]
    fn preserves_missing_final_terminator() {
        let (_, out, _) = invoke(&["-b", "1-2"], b"abc");
        assert_eq!(out, b"ab");
        let (_, out, _) = invoke(&["-b", "1-2"], b"abc\ndef");
        assert_eq!(out, b"ab\nde");
    }

    #[test]
    fn errors() {
        let (c, _, err) = invoke(&["-b", "0"], b"x\n");
        assert_eq!(c, 1);
        assert!(String::from_utf8_lossy(&err).contains("invalid byte list"));
        let (c, _, err) = invoke(&["-b", "1,,2"], b"x\n");
        assert_eq!(c, 1);
        assert!(String::from_utf8_lossy(&err).contains("invalid byte list"));
        let (c, _, err) = invoke(&["-b", "3-1"], b"x\n");
        assert_eq!(c, 1);
        assert!(String::from_utf8_lossy(&err).contains("invalid byte list"));
        let (c, _, err) = invoke(&["-b", "1", "-f", "1"], b"x\n");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("only one type of list"));
        let (c, _, _) = invoke(&[], b"x\n");
        assert_eq!(c, EXIT_USAGE);
        let (c, _, err) = invoke(&["-d", "ab", "-f", "1"], b"x\n");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("single character"));
        let (c, _, err) = invoke(&["-s", "-b", "1"], b"x\n");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("-s is only allowed with -f"));
    }

    #[test]
    fn files_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("one.txt");
        let f2 = dir.path().join("two.txt");
        std::fs::write(&f1, b"a\tb\nc\td\n").unwrap();
        std::fs::write(&f2, b"e\tf\n").unwrap();
        let p1 = f1.to_str().unwrap();
        let p2 = f2.to_str().unwrap();
        let (c, out, _) = invoke(&["-f", "1", p1, p2], b"");
        assert_eq!(c, 0);
        assert_eq!(out, b"a\nc\ne\n");
        let missing = dir.path().join("missing").to_str().unwrap().to_string();
        let (c, out, err) = invoke(&["-f", "1", p1, &missing], b"");
        assert_eq!(c, 1);
        assert_eq!(out, b"a\nc\n");
        assert!(String::from_utf8_lossy(&err).contains("missing"));
    }

    #[test]
    fn dash_reads_stdin_among_files() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("one.txt");
        std::fs::write(&f1, b"x\ty\n").unwrap();
        let (c, out, _) = invoke(&["-d", "\t", "-f", "2", f1.to_str().unwrap(), "-"], b"p\tq\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"y\nq\n");
    }

    #[test]
    fn help_and_version() {
        let (c, out, _) = invoke(&["--help"], b"");
        assert_eq!(c, 0);
        assert!(String::from_utf8_lossy(&out).contains("Usage: cut"));
        let (c, out, _) = invoke(&["--version"], b"");
        assert_eq!(c, 0);
        assert!(String::from_utf8_lossy(&out).contains("cut (wash)"));
    }
}
