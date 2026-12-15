//! `printf` — format and print data.
//!
//! Implements the POSIX `printf` utility: a format string with the standard
//! conversion specifiers (`%s %b %c %d %i %u %o %x %X %e %E %f %g %G %%`),
//! plus the GNU flags (`-`, `+`, space, `#`, `0`, field width, precision).
//! The format is reused cyclically when there are more operands than
//! conversions, matching coreutils.

use std::io::Write;

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolError, ToolResult};

const SPECS: &[OptSpec] = &[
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
        write!(ctx.stdout, "printf (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let operands = parsed.operands;
    if operands.is_empty() {
        return Err(ToolError::usage("missing operand"));
    }
    let format = operands[0].to_string_lossy().into_owned();
    let args = &operands[1..];

    // Split the format into (literal, conversion) pieces.
    let pieces = parse_format(&format);

    let mut arg_index = 0usize;
    // Repeat the format until operands are exhausted. On a pass that
    // consumes nothing, stop to avoid an infinite loop.
    let mut halted = false;
    'outer: while arg_index < args.len() {
        let mut consumed = 0;
        for (literal, spec) in &pieces {
            // Backslash escapes are interpreted in the *format* literal text
            // (POSIX), but not in %s arguments.
            if !literal.is_empty() {
                let mut buf = Vec::with_capacity(literal.len());
                let halts = interpret_format_escapes(literal, &mut buf);
                ctx.stdout.write_all(&buf)?;
                if halts {
                    halted = true;
                    break 'outer;
                }
            }
            if let Some(spec) = spec {
                if spec.kind == Kind::Percent {
                    // `%%` emits a literal percent and consumes no argument.
                    render_spec(&mut *ctx.stdout, spec, std::ffi::OsStr::new(""))?;
                } else if let Some(arg) = args.get(arg_index) {
                    render_spec(&mut *ctx.stdout, spec, arg)?;
                    arg_index += 1;
                    consumed += 1;
                } else {
                    // Missing argument: POSIX says treat as empty/zero.
                    render_spec(&mut *ctx.stdout, spec, std::ffi::OsStr::new(""))?;
                }
            }
        }
        if consumed == 0 {
            break;
        }
    }
    // With no arguments at all, the format is still emitted once (with all
    // conversions rendered as empty/zero) so that `printf 'x\n'` works.
    if args.is_empty() && !halted {
        for (literal, spec) in &pieces {
            let mut buf = Vec::with_capacity(literal.len());
            let halts = interpret_format_escapes(literal, &mut buf);
            ctx.stdout.write_all(&buf)?;
            if halts {
                break;
            }
            if let Some(spec) = spec {
                render_spec(&mut *ctx.stdout, spec, std::ffi::OsStr::new(""))?;
            }
        }
    }
    let _ = halted;
    ctx.stdout.flush()?;
    Ok(())
}

/// One parsed segment of a format string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    String,
    Escapes,
    Char,
    Signed,
    Unsigned,
    Octal,
    HexLower,
    HexUpper,
    Float,
    Percent,
}

#[derive(Debug, Clone)]
struct Spec {
    kind: Kind,
    /// Original conversion character (e.g. `f`, `e`, `g`, `E`, `G`).
    conv: char,
    minus: bool,
    plus: bool,
    space: bool,
    zero: bool,
    alternate: bool,
    width: Option<usize>,
    precision: Option<usize>,
}

/// Returns `(literal_text, Some(spec))` pairs. A trailing literal has a `None`
/// spec. The first element's literal is the text before the first `%`.
fn parse_format(format: &str) -> Vec<(String, Option<Spec>)> {
    let bytes = format.as_bytes();
    let mut pieces: Vec<(String, Option<Spec>)> = Vec::new();
    let mut literal = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'%' {
                i += 1;
            }
            literal.push_str(&format[start..i]);
            continue;
        }
        // At a '%'.
        let spec_start = i;
        i += 1;
        if i >= bytes.len() {
            // Trailing lone '%' is undefined; emit it literally.
            literal.push('%');
            break;
        }
        if bytes[i] == b'%' {
            i += 1;
            pieces.push((std::mem::take(&mut literal), Some(Spec::new(Kind::Percent))));
            continue;
        }
        let mut spec = Spec::new(Kind::Percent);
        // Flags.
        loop {
            match bytes.get(i).copied() {
                Some(b'-') => spec.minus = true,
                Some(b'+') => spec.plus = true,
                Some(b' ') => spec.space = true,
                Some(b'0') => spec.zero = true,
                Some(b'#') => spec.alternate = true,
                _ => break,
            }
            i += 1;
        }
        // Width.
        if bytes.get(i) == Some(&b'*') {
            i += 1; // dynamic width unsupported -> no width
        } else {
            let wstart = i;
            while bytes.get(i).is_some_and(|b| b.is_ascii_digit()) {
                i += 1;
            }
            if i > wstart {
                spec.width = format[wstart..i].parse().ok();
            }
        }
        // Precision.
        if bytes.get(i) == Some(&b'.') {
            i += 1;
            if bytes.get(i) == Some(&b'*') {
                i += 1;
            } else {
                let pstart = i;
                while bytes.get(i).is_some_and(|b| b.is_ascii_digit()) {
                    i += 1;
                }
                spec.precision = if i > pstart {
                    format[pstart..i].parse().ok()
                } else {
                    Some(0)
                };
            }
        }
        // Conversion character.
        if let Some(&c) = bytes.get(i) {
            spec.conv = c as char;
        }
        match bytes.get(i).copied() {
            Some(b's') => spec.kind = Kind::String,
            Some(b'b') => spec.kind = Kind::Escapes,
            Some(b'c') => spec.kind = Kind::Char,
            Some(b'd') | Some(b'i') => spec.kind = Kind::Signed,
            Some(b'u') => spec.kind = Kind::Unsigned,
            Some(b'o') => spec.kind = Kind::Octal,
            Some(b'x') => spec.kind = Kind::HexLower,
            Some(b'X') => spec.kind = Kind::HexUpper,
            Some(b'f') | Some(b'F') | Some(b'e') | Some(b'E') | Some(b'g') | Some(b'G') => {
                spec.kind = Kind::Float
            }
            _ => {
                // Unknown conversion: emit the '%' and everything scanned so
                // far literally, consuming the offending character, then
                // continue scanning after it.
                let end = (i + 1).min(bytes.len());
                literal.push_str(&format[spec_start..end]);
                i = end;
                continue;
            }
        }
        i += 1;
        pieces.push((std::mem::take(&mut literal), Some(spec)));
    }
    pieces.push((literal, None));
    pieces
}

impl Spec {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            conv: '\0',
            minus: false,
            plus: false,
            space: false,
            zero: false,
            alternate: false,
            width: None,
            precision: None,
        }
    }
}

fn render_spec(w: &mut dyn Write, spec: &Spec, arg: &std::ffi::OsStr) -> std::io::Result<()> {
    match spec.kind {
        Kind::Percent => w.write_all(b"%"),
        Kind::String => write_string(w, spec, &arg.to_string_lossy()),
        Kind::Escapes => {
            let text = arg.to_string_lossy();
            let mut buf = Vec::with_capacity(text.len());
            interpret_escapes(&text, &mut buf);
            write_string(w, spec, &String::from_utf8_lossy(&buf))
        }
        Kind::Char => {
            let text = arg.to_string_lossy();
            let c = text.chars().next().unwrap_or('\0');
            write_string(w, spec, &c.to_string())
        }
        Kind::Signed | Kind::Unsigned | Kind::Octal | Kind::HexLower | Kind::HexUpper => {
            write_integer(w, spec, parse_int(arg))
        }
        Kind::Float => write_float(
            w,
            spec,
            arg.to_string_lossy().parse().unwrap_or(f64::NAN),
        ),
    }
}

fn parse_int(arg: &std::ffi::OsStr) -> i128 {
    let t = arg.to_string_lossy();
    let t = t.trim();
    // POSIX: a leading ' or " introduces a character constant; its value is
    // the numeric code of the character that follows (0 if there is none).
    if let Some(rest) = t.strip_prefix(['\'', '"']) {
        return rest.chars().next().map(|c| c as u32 as i128).unwrap_or(0);
    }
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return i128::from_str_radix(hex, 16).unwrap_or(0);
    }
    if t.len() > 1 && t.starts_with('0') {
        if let Ok(v) = i128::from_str_radix(&t[1..], 8) {
            return v;
        }
    }
    t.parse::<i128>().unwrap_or(0)
}

fn write_string(w: &mut dyn Write, spec: &Spec, s: &str) -> std::io::Result<()> {
    let truncated;
    let s = match spec.precision {
        Some(p) => {
            let mut end = 0;
            let mut count = 0;
            for (i, c) in s.char_indices() {
                if count >= p {
                    break;
                }
                end = i + c.len_utf8();
                count += 1;
            }
            truncated = &s[..end];
            truncated
        }
        None => s,
    };
    let width = spec.width.unwrap_or(0);
    let len = s.chars().count();
    if len >= width {
        w.write_all(s.as_bytes())
    } else if spec.minus {
        w.write_all(s.as_bytes())?;
        w.write_all(&b" ".repeat(width - len))
    } else {
        w.write_all(&b" ".repeat(width - len))?;
        w.write_all(s.as_bytes())
    }
}

fn write_integer(w: &mut dyn Write, spec: &Spec, n: i128) -> std::io::Result<()> {
    let (radix, prefix, lowercase, is_signed): (u32, &str, bool, bool) = match spec.kind {
        Kind::Signed => (10, "", true, true),
        Kind::Unsigned => (10, "", true, false),
        Kind::Octal => (8, "0", true, false),
        Kind::HexLower => (16, "0x", true, false),
        Kind::HexUpper => (16, "0X", false, false),
        _ => return Ok(()),
    };
    let (sign, magnitude) = if is_signed && n < 0 {
        ("-", n.unsigned_abs())
    } else if spec.plus {
        ("+", n.unsigned_abs())
    } else if spec.space {
        (" ", n.unsigned_abs())
    } else {
        ("", n.unsigned_abs())
    };
    let digits = format_digits(magnitude, radix, lowercase);
    let zero_precision = spec.precision.unwrap_or(0).saturating_sub(digits.len());
    let show_prefix = spec.alternate && radix != 10 && magnitude != 0;
    let body_len = sign.len() + if show_prefix { prefix.len() } else { 0 } + zero_precision + digits.len();
    let width = spec.width.unwrap_or(0);
    let pad = width.saturating_sub(body_len);

    let mut out = String::new();
    let padch = if spec.zero && spec.precision.is_none() { '0' } else { ' ' };
    if !spec.minus && padch == ' ' {
        for _ in 0..pad {
            out.push(' ');
        }
    }
    out.push_str(sign);
    if show_prefix {
        out.push_str(prefix);
    }
    if !spec.minus && padch == '0' {
        for _ in 0..pad {
            out.push('0');
        }
    }
    for _ in 0..zero_precision {
        out.push('0');
    }
    out.push_str(&digits);
    if spec.minus {
        for _ in 0..pad {
            out.push(' ');
        }
    }
    w.write_all(out.as_bytes())
}

fn format_digits(mut n: u128, radix: u32, lowercase: bool) -> String {
    if n == 0 {
        return "0".to_string();
    }
    let table = if lowercase {
        b"0123456789abcdef".as_slice()
    } else {
        b"0123456789ABCDEF".as_slice()
    };
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(table[(n % radix as u128) as usize]);
        n /= radix as u128;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap()
}

fn write_float(w: &mut dyn Write, spec: &Spec, f: f64) -> std::io::Result<()> {
    let precision = spec.precision.unwrap_or(6);
    let conv = spec.conv;
    let upper = conv.is_ascii_uppercase();
    let (sign, body) = if f.is_nan() {
        ("", if upper { "NAN".to_string() } else { "nan".to_string() })
    } else if f.is_infinite() {
        if f.is_sign_negative() {
            ("-", if upper { "INF".to_string() } else { "inf".to_string() })
        } else {
            ("", if upper { "INF".to_string() } else { "inf".to_string() })
        }
    } else {
        let negative = f.is_sign_negative();
        let mag = f.abs();
        let rendered = match conv.to_ascii_lowercase() {
            'e' => format_scientific(mag, precision, spec.alternate, upper),
            'g' => format_general(mag, precision, spec.alternate, upper),
            _ => {
                let mut s = format!("{:.*}", precision, mag);
                if spec.alternate && precision == 0 && !s.contains('.') {
                    s.push('.');
                }
                s
            }
        };
        (if negative { "-" } else { "" }, rendered)
    };
    let sign = if !sign.is_empty() {
        sign.to_string()
    } else if spec.plus {
        "+".to_string()
    } else if spec.space {
        " ".to_string()
    } else {
        String::new()
    };
    let full = format!("{}{}", sign, body);
    let width = spec.width.unwrap_or(0);
    if full.len() >= width {
        w.write_all(full.as_bytes())
    } else if spec.minus {
        w.write_all(full.as_bytes())?;
        w.write_all(&b" ".repeat(width - full.len()))
    } else if spec.zero {
        w.write_all(sign.as_bytes())?;
        w.write_all(&b"0".repeat(width - full.len()))?;
        w.write_all(body.as_bytes())
    } else {
        w.write_all(&b" ".repeat(width - full.len()))?;
        w.write_all(full.as_bytes())
    }
}

/// Render `mag` in C `%e` style: `d.dddddde±XX` with at least two exponent
/// digits.
fn format_scientific(mag: f64, precision: usize, alternate: bool, upper: bool) -> String {
    let raw = format!("{:.*e}", precision, mag);
    let (mantissa, exp) = raw.split_once('e').unwrap_or((&raw, "0"));
    let exp_num: i32 = exp.parse().unwrap_or(0);
    let mut mantissa = mantissa.to_string();
    if alternate && precision == 0 && !mantissa.contains('.') {
        mantissa.push('.');
    }
    let e = if upper { 'E' } else { 'e' };
    format!("{}{}{}{:02}", mantissa, e, if exp_num < 0 { '-' } else { '+' }, exp_num.abs())
}

/// Render `mag` in C `%g` style: choose `%e` when the decimal exponent is
/// less than -4 or at least `precision`, otherwise `%f`; trailing zeros (and
/// a trailing decimal point unless `#`) are removed.
fn format_general(mag: f64, precision: usize, alternate: bool, upper: bool) -> String {
    let p = if precision == 0 { 1 } else { precision };
    if mag == 0.0 {
        return if alternate {
            format!("{:.*}", p.saturating_sub(1), 0.0)
        } else {
            "0".to_string()
        };
    }
    let exp = mag.log10().floor() as i32;
    if exp < -4 || exp >= p as i32 {
        let mut s = format_scientific(mag, p - 1, alternate, upper);
        if !alternate {
            let (mant, exp_part) = s.split_once(['e', 'E']).unwrap_or((&s, ""));
            let trimmed = trim_fraction(mant);
            let e = if upper { 'E' } else { 'e' };
            s = format!("{}{}{}", trimmed, e, exp_part);
        }
        s
    } else {
        let frac = (p as i32 - 1 - exp).max(0) as usize;
        let s = format!("{:.*}", frac, mag);
        if alternate {
            s
        } else {
            trim_fraction(&s).to_string()
        }
    }
}

fn trim_fraction(s: &str) -> &str {
    if !s.contains('.') {
        return s;
    }
    let t = s.trim_end_matches('0');
    t.trim_end_matches('.')
}

/// Interpret backslash escapes in a format literal. Returns true if a `\c`
/// halt escape was encountered (after which no further output is produced).
fn interpret_format_escapes(s: &str, out: &mut Vec<u8>) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 >= bytes.len() {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        // Handle the escapes that consume multiple characters (octal, hex)
        // by delegating the whole escape sequence to `interpret_escapes`.
        let b = bytes[i + 1];
        if b == b'c' {
            return true;
        }
        if b == b'0' || (b'0'..=b'7').contains(&b) || b == b'x' {
            let mut j = i + 2;
            let max = if b == b'0' || (b'0'..=b'7').contains(&b) {
                // Up to three octal digits total starting at b.
                3
            } else {
                2
            };
            let mut digits = 1;
            while j < bytes.len() && digits < max {
                let ok = if b == b'x' {
                    bytes[j].is_ascii_hexdigit()
                } else {
                    (b'0'..=b'7').contains(&bytes[j])
                };
                if !ok {
                    break;
                }
                j += 1;
                digits += 1;
            }
            let mut one = Vec::new();
            interpret_escapes(&s[i..j], &mut one);
            out.extend_from_slice(&one);
            i = j;
            continue;
        }
        let mut one = Vec::new();
        interpret_escapes(&s[i..i + 2], &mut one);
        out.extend_from_slice(&one);
        i += 2;
    }
    false
}

fn interpret_escapes(s: &str, out: &mut Vec<u8>) {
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
            b'c' => return,
            b'e' | b'E' => out.push(0x1b),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(0x0b),
            b'\\' => out.push(b'\\'),
            b'\'' => out.push(b'\''),
            b'"' => out.push(b'"'),
            b'0'..=b'7' => {
                let mut val = (b - b'0') as u32;
                let mut n = 1;
                while n < 3 && i < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
                    val = val * 8 + (bytes[i] - b'0') as u32;
                    i += 1;
                    n += 1;
                }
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
            other => {
                out.push(b'\\');
                out.push(other);
            }
        }
    }
}

fn print_help(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: printf FORMAT [ARGUMENT]...\n\
         or:  printf OPTION\n\
Print ARGUMENT(s) according to FORMAT, or execute according to OPTION.\n\n\
  --help         display this help and exit\n\
  --version      output version information and exit\n\n\
FORMAT controls the output as in C printf. Interpreted sequences are:\n\
  \\\\      backslash     \\a      alert (BEL)\n\
  \\b      backspace     \\c      produce no further output\n\
  \\e      escape        \\f      form feed\n\
  \\n      new line      \\r      carriage return\n\
  \\t      horizontal tab  \\v    vertical tab\n\
  \\0NNN   byte with octal value NNN (1 to 3 digits)\n\
  \\xHH    byte with hexadecimal value HH (1 to 2 digits)\n\n\
The format is re-used as necessary to consume all of the arguments.\n"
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
        let code = run_tool_code("printf", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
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
    fn format_strings_and_ints() {
        assert_eq!(out(&["%s:%d", "x", "42"]), "x:42");
        assert_eq!(out(&["%05d|%-5s|%+d", "7", "ab", "3"]), "00007|ab   |+3");
        assert_eq!(out(&["%u %o %#x %#X", "7", "8", "255", "255"]), "7 10 0xff 0XFF");
    }

    #[test]
    fn format_reused_for_extra_args() {
        assert_eq!(out(&["%s;", "a", "b", "c"]), "a;b;c;");
        assert_eq!(out(&["x\n"]), "x\n");
        assert_eq!(out(&["%d-%s|", "1", "a", "2"]), "1-a|2-|");
    }

    #[test]
    fn floats_and_chars() {
        assert_eq!(out(&["%.2f %e", "3.14159", "1"]), "3.14 1.000000e+00");
        assert_eq!(out(&["%c%c", "abc", "z"]), "az");
        assert_eq!(out(&["%6.2f|", "1.5"]), "  1.50|");
    }

    #[test]
    fn escapes_in_format_and_b() {
        assert_eq!(out(&["a\\tb\\n"]), "a\tb\n");
        assert_eq!(out(&["%b\n", r"x\ty"]), "x\ty\n");
        assert_eq!(out(&["%% %s", "ok"]), "% ok");
    }

    #[test]
    fn numeric_prefix_and_quotes() {
        assert_eq!(out(&["%d %d %d", "010", "0x10", "'A"]), "8 16 65");
    }

    #[test]
    fn invalid_number_is_zero() {
        assert_eq!(out(&["%d", "abc"]), "0");
    }

    #[test]
    fn missing_operand_is_usage_error() {
        let (code, _, err) = run(&[], b"");
        assert_eq!(code, 2);
        assert!(!err.is_empty());
    }
}
