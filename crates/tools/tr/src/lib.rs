//! `tr` — translate or delete characters.


use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("delete", Some('d')),
    OptSpec::flag("squeeze-repeats", Some('s')),
    OptSpec::flag("complement", Some('c')),
    OptSpec::flag("truncate-set1", Some('t')),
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
        write!(ctx.stdout, "tr (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let delete = parsed.has("delete");
    let squeeze = parsed.has("squeeze-repeats");
    let complement = parsed.has("complement");

    let operands = &parsed.operands;
    if operands.is_empty() {
        return Err(wash_uucore::ToolError::usage("missing operand"));
    }
    let set1 = expand_set(&operands[0].to_string_lossy());
    let set2 = operands
        .get(1)
        .map(|o| expand_set(&o.to_string_lossy()))
        .unwrap_or_default();

    // Operand requirements: translate needs SET1 and SET2; -d needs SET1;
    // -s with a single operand squeezes SET1.
    let needs_set2 = !delete && !squeeze;
    if needs_set2 && operands.len() < 2 {
        return Err(wash_uucore::ToolError::usage(
            "missing operand after STRING1",
        ));
    }
    if (delete || squeeze) && operands.len() < 1 {
        return Err(wash_uucore::ToolError::usage("missing operand"));
    }

    let table = build_table(&set1, &set2, delete, complement);

    let stdin = &mut *ctx.stdin;
    let stdout = &mut *ctx.stdout;
    let mut buf = Vec::new();
    stdin.read_to_end(&mut buf)?;

    let squeeze_chars: Vec<u8> = if squeeze {
        let src = if complement { complement_of(&set1) } else { set1.clone() };
        let dst = if delete { Vec::new() } else { set2.clone() };
        // Squeeze uses set2's last character for runs of set1 chars.
        let sc = if dst.is_empty() { src.clone() } else { vec![dst[dst.len() - 1]] };
        sc
    } else {
        Vec::new()
    };

    let mut out = Vec::with_capacity(buf.len());
    let mut prev: Option<u8> = None;
    for &b in &buf {
        let write_byte = if delete {
            let in_set = if complement {
                !set1.contains(&b)
            } else {
                set1.contains(&b)
            };
            if in_set {
                continue;
            }
            b
        } else {
            table[b as usize]
        };
        if squeeze && squeeze_chars.contains(&write_byte) && prev == Some(write_byte) {
            continue;
        }
        out.push(write_byte);
        prev = Some(write_byte);
    }
    stdout.write_all(&out)?;
    stdout.flush()?;
    Ok(())
}

fn build_table(set1: &[u8], set2: &[u8], delete: bool, complement: bool) -> [u8; 256] {
    let mut table = [0u8; 256];
    for i in 0..256u16 {
        table[i as usize] = i as u8;
    }
    if delete {
        return table; // deletion handled separately
    }
    let s1: Vec<u8> = if complement { complement_of(set1) } else { set1.to_vec() };
    let s2 = set2.to_vec();
    if s1.is_empty() {
        return table;
    }
    let mut i = 0;
    for &c in &s1 {
        let mapped = if i < s2.len() {
            s2[i]
        } else {
            *s2.last().unwrap_or(&c)
        };
        table[c as usize] = mapped;
        i += 1;
    }
    table
}

fn complement_of(set: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    for b in 0u16..256 {
        if !set.contains(&(b as u8)) {
            v.push(b as u8);
        }
    }
    v
}

/// Expand a SET expression supporting ranges (`a-z`), escapes (`\n`, `\t`),
/// octal (`\012`), and character classes (`[:alpha:]`).
fn expand_set(s: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // Character class [:name:]
        if b == b'[' && i + 1 < bytes.len() && bytes[i + 1] == b':' {
            if let Some(close) = s[i..].find(":]") {
                let class = &s[i + 2..i + close];
                out.extend_from_slice(char_class(class));
                i += close + 2;
                continue;
            }
        }
        // Escape sequence.
        if b == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            match next {
                b'n' => out.push(b'\n'),
                b't' => out.push(b'\t'),
                b'r' => out.push(b'\r'),
                b'\\' => out.push(b'\\'),
                b'0'..=b'7' => {
                    let mut val = (next - b'0') as u32;
                    let mut n = 1;
                    let mut j = i + 2;
                    while n < 3 && j < bytes.len() && (b'0'..=b'7').contains(&bytes[j]) {
                        val = val * 8 + (bytes[j] - b'0') as u32;
                        j += 1;
                        n += 1;
                    }
                    out.push(val as u8);
                    i = j;
                    continue;
                }
                other => {
                    out.push(other);
                    i += 2;
                    continue;
                }
            }
            i += 2;
            continue;
        }
        // Range a-z (and reversed z-a).
        if i + 2 < bytes.len() && bytes[i + 1] == b'-' && bytes[i + 2] != b']' {
            let lo = b;
            let hi = bytes[i + 2];
            if lo <= hi {
                for c in lo..=hi {
                    out.push(c);
                }
                i += 3;
                continue;
            } else {
                for c in (hi..=lo).rev() {
                    out.push(c);
                }
                i += 3;
                continue;
            }
        }
        out.push(b);
        i += 1;
    }
    out
}

fn char_class(name: &str) -> &'static [u8] {
    match name {
        "alpha" => b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "alnum" => b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789",
        "digit" => b"0123456789",
        "lower" => b"abcdefghijklmnopqrstuvwxyz",
        "upper" => b"ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "space" => b" \t\n\r\x0b\x0c",
        "blank" => b" \t",
        "punct" => b"!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~",
        "cntrl" => b"\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f\x7f",
        "graph" => b"!\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~",
        "print" => b" !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~",
        "xdigit" => b"0123456789abcdefABCDEF",
        _ => b"",
    }
}

fn print_help(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: tr [OPTION]... SET1 [SET2]\n\
Translate, squeeze, and/or delete characters from standard input.\n\n\
  -c, -C, --complement   use the complement of SET1\n\
  -d, --delete           delete characters in SET1, do not translate\n\
  -s, --squeeze-repeats  replace each sequence of a repeated character that\n\
                         is listed in the last specified SET, with a single\n\
                         occurrence of that character\n\
  -t, --truncate-set1    first truncate SET1 to length of SET2\n\
      --help             display this help and exit\n\
      --version          output version information and exit\n\n\
SETs are specified as strings of characters. Most represent themselves.\n\
Interpreted sequences are \\\\, \\n, \\r, \\t, \\ooo (octal), and ranges a-z.\n\
Character classes are written [:class:] where class is one of alnum, alpha,\n\
blank, cntrl, digit, graph, lower, print, punct, space, upper, xdigit.\n"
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
        let code = run_tool_code("tr", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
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
    fn translate_ranges_and_classes() {
        assert_eq!(out_in(&["a-z", "A-Z"], b"hello world\n"), "HELLO WORLD\n");
        assert_eq!(out_in(&["[:lower:]", "[:upper:]"], b"abcXYZ\n"), "ABCXYZ\n");
    }

    #[test]
    fn translate_pads_to_set1_length() {
        assert_eq!(out_in(&["abc", "xy"], b"aabbcc\n"), "xxyyyy\n");
    }

    #[test]
    fn delete_and_complement() {
        assert_eq!(out_in(&["-d", "aeiou"], b"hello world\n"), "hll wrld\n");
        assert_eq!(out_in(&["-cd", "a-z"], b"ab12cd!\n"), "abcd");
    }

    #[test]
    fn squeeze() {
        assert_eq!(out_in(&["-s", "a"], b"aaabbbccc\n"), "abbbccc\n");
        assert_eq!(out_in(&["-s", "a-z"], b"aabbcc\n"), "abc\n");
    }

    #[test]
    fn escapes_and_octal() {
        assert_eq!(out_in(&["\\n", " "], b"a\nb\n"), "a b ");
        assert_eq!(out_in(&["\\101", "B"], b"A\n"), "B\n");
    }

    #[test]
    fn delete_range() {
        assert_eq!(out_in(&["-d", "a-z"], b"AbC123\n"), "AC123\n");
    }

    #[test]
    fn missing_operand_is_usage_error() {
        let (code, _, err) = run(&[], b"");
        assert_eq!(code, 2);
        assert!(!err.is_empty());
        let (code, _, _) = run(&["abc"], b"");
        assert_eq!(code, 2);
    }
}
