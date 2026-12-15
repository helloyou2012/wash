//! awk value model, numeric conversions and printf-style formatting.

use std::cmp::Ordering;

/// An awk scalar. `StrNum` is a string that came from input (a field,
/// `getline`, `ARGV`, `ENVIRON`, ...) and is also a valid number; it compares
/// numerically against numbers and string-wise against pure strings.
#[derive(Clone, Debug)]
pub enum Value {
    Num(f64),
    Str(String),
    StrNum(String, f64),
}

impl Value {
    /// The value of an uninitialised variable: `""` and `0`.
    pub fn uninit() -> Value {
        Value::StrNum(String::new(), 0.0)
    }

    /// Make a value from input text (strnum if it looks numeric, else string).
    pub fn input(s: String) -> Value {
        match parse_full_number(&s) {
            Some(n) => Value::StrNum(s, n),
            None => Value::Str(s),
        }
    }

    pub fn is_numeric_like(&self) -> bool {
        matches!(self, Value::Num(_) | Value::StrNum(_, _))
    }

    pub fn to_num(&self) -> f64 {
        match self {
            Value::Num(n) => *n,
            Value::StrNum(_, n) => *n,
            Value::Str(s) => str_to_num_prefix(s),
        }
    }

    pub fn to_str(&self, convfmt: &str) -> String {
        match self {
            Value::Num(n) => num_to_string(*n, convfmt),
            Value::Str(s) => s.clone(),
            Value::StrNum(s, _) => s.clone(),
        }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Value::Num(n) => *n != 0.0,
            Value::Str(s) => !s.is_empty(),
            Value::StrNum(_, n) => *n != 0.0,
        }
    }
}

/// Parse a string in its entirety as a number (for strnum classification).
pub fn parse_full_number(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    if matches!(lower.as_str(), "inf" | "+inf" | "infinity" | "+infinity") {
        return Some(f64::INFINITY);
    }
    if matches!(lower.as_str(), "-inf" | "-infinity") {
        return Some(f64::NEG_INFINITY);
    }
    if matches!(lower.as_str(), "nan" | "+nan" | "-nan") {
        return Some(f64::NAN);
    }
    let bytes = t.as_bytes();
    let mut i = 0;
    if matches!(bytes.get(i), Some(b'+') | Some(b'-')) {
        i += 1;
    }
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - int_start;
    let mut frac_digits = 0;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let fs = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - fs;
    }
    if int_digits == 0 && frac_digits == 0 {
        return None;
    }
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let es = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == es {
            return None;
        }
    }
    if i != bytes.len() {
        return None;
    }
    t.parse::<f64>().ok()
}

/// Parse a leading numeric prefix (C `strtod`-like) for string→number coercion.
pub fn str_to_num_prefix(s: &str) -> f64 {
    let t = s.trim_start();
    let bytes = t.as_bytes();
    let mut i = 0;
    let mut sign = 1.0f64;
    if let Some(&c) = bytes.get(i) {
        if c == b'+' || c == b'-' {
            if c == b'-' {
                sign = -1.0;
            }
            i += 1;
        }
    }
    // Hexadecimal prefix (C99 strtod).
    if bytes.get(i) == Some(&b'0') && matches!(bytes.get(i + 1), Some(b'x') | Some(b'X')) {
        let hs = i + 2;
        let mut j = hs;
        while j < bytes.len() && bytes[j].is_ascii_hexdigit() {
            j += 1;
        }
        if j > hs {
            let digits = &t[hs..j];
            let val = u64::from_str_radix(digits, 16).unwrap_or(0) as f64;
            return sign * val;
        }
    }
    let mut saw_digit = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
        saw_digit = true;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            saw_digit = true;
        }
    }
    if !saw_digit {
        return 0.0;
    }
    // Optional exponent only when followed by digits.
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let save = i;
        i += 1;
        if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
            i += 1;
        }
        let ds = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == ds {
            i = save;
        }
    }
    t[..i].parse::<f64>().unwrap_or(0.0)
}

pub fn compare_values(a: &Value, b: &Value, convfmt: &str) -> Ordering {
    if a.is_numeric_like() && b.is_numeric_like() {
        let x = a.to_num();
        let y = b.to_num();
        match x.partial_cmp(&y) {
            Some(o) => o,
            None => 0.0f64.total_cmp(&0.0),
        }
    } else {
        a.to_str(convfmt).cmp(&b.to_str(convfmt))
    }
}

pub fn values_equal(a: &Value, b: &Value, convfmt: &str) -> bool {
    compare_values(a, b, convfmt) == Ordering::Equal
}

// ---- number formatting ----------------------------------------------------

/// Convert a number to a string for `print` (using OFMT) or for string
/// concatenation (using CONVFMT). Integral values are always printed in
/// integer form, matching awk.
pub fn num_to_string(n: f64, fmt: &str) -> String {
    if n.is_nan() {
        return "nan".into();
    }
    if n.is_infinite() {
        return if n.is_sign_negative() { "-inf".into() } else { "inf".into() };
    }
    if n == 0.0 {
        return "0".into();
    }
    if n.fract() == 0.0 && n.abs() < 1e16 {
        return format!("{}", n as i64);
    }
    format_with_spec(n, fmt)
}

/// Format a float according to a format string like `%.6g`, `%.2f`, `%10.3e`.
/// Only the subset of printf syntax relevant to OFMT/CONVFMT is honoured; an
/// invalid format silently falls back to `%.6g`.
pub fn format_with_spec(n: f64, fmt: &str) -> String {
    let Some(pct) = fmt.find('%') else {
        return c_general(n.abs(), 6, false, false);
    };
    let chars: Vec<char> = fmt[pct + 1..].chars().collect();
    let mut i = 0;
    let mut minus = false;
    let mut plus = false;
    let mut space = false;
    let mut zero = false;
    let mut hash = false;
    while i < chars.len() {
        match chars[i] {
            '-' => minus = true,
            '+' => plus = true,
            ' ' => space = true,
            '0' => zero = true,
            '#' => hash = true,
            _ => break,
        }
        i += 1;
    }
    let ws = i;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    let width: usize = chars[ws..i].iter().collect::<String>().parse().unwrap_or(0);
    let mut prec: Option<usize> = None;
    if i < chars.len() && chars[i] == '.' {
        i += 1;
        let ps = i;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
        prec = Some(if i > ps {
            chars[ps..i].iter().collect::<String>().parse().unwrap_or(0)
        } else {
            0
        });
    }
    let conv = chars.get(i).copied().unwrap_or('g');
    let (sign, body) = if n.is_nan() {
        ("".to_string(), "nan".to_string())
    } else if n.is_infinite() {
        (if n.is_sign_negative() { "-".into() } else { "".into() }, "inf".to_string())
    } else {
        let neg = n.is_sign_negative() && n != 0.0;
        let sign = if neg {
            "-".to_string()
        } else if plus {
            "+".to_string()
        } else if space {
            " ".to_string()
        } else {
            String::new()
        };
        let abs = n.abs();
        let body = match conv {
            'f' | 'F' => {
                let p = prec.unwrap_or(6);
                let mut s = c_fixed(abs, p);
                if hash && p == 0 {
                    s.push('.');
                }
                s
            }
            'e' | 'E' => c_exp(abs, prec.unwrap_or(6), conv == 'E'),
            'g' | 'G' => c_general(abs, prec.unwrap_or(6), conv == 'G', hash),
            'd' | 'i' => format!("{}", abs.trunc() as i64),
            _ => c_general(abs, 6, false, false),
        };
        (sign, body)
    };
    let total = sign.len() + body.len();
    if total >= width {
        format!("{}{}", sign, body)
    } else if minus {
        format!("{}{}{}", sign, body, " ".repeat(width - total))
    } else if zero && n.is_finite() {
        format!("{}{}{}", sign, "0".repeat(width - total), body)
    } else {
        format!("{}{}{}", " ".repeat(width - total), sign, body)
    }
}

fn c_fixed(abs: f64, prec: usize) -> String {
    format!("{:.*}", prec, abs)
}

fn c_exp(abs: f64, prec: usize, upper: bool) -> String {
    let s = format!("{:.*e}", prec, abs);
    let (mant, exp) = match s.split_once('e') {
        Some(v) => v,
        None => return s,
    };
    let e: i32 = exp.parse().unwrap_or(0);
    format!(
        "{}{}{}{:02}",
        mant,
        if upper { 'E' } else { 'e' },
        if e < 0 { '-' } else { '+' },
        e.abs()
    )
}

fn c_general(abs: f64, prec: usize, upper: bool, alt: bool) -> String {
    let p = prec.max(1);
    // Probe exponent using rounding at p significant digits.
    let probe = format!("{:.*e}", p - 1, abs);
    let exp: i32 = probe
        .split_once('e')
        .and_then(|(_, e)| e.parse::<i32>().ok())
        .unwrap_or(0);
    if exp < -4 || exp >= p as i32 {
        let s = c_exp(abs, p - 1, upper);
        if alt {
            s
        } else {
            strip_g_zeros(s, true)
        }
    } else {
        let frac = (p as i32 - 1 - exp).max(0) as usize;
        let s = c_fixed(abs, frac);
        if alt {
            if !s.contains('.') {
                format!("{}.", s)
            } else {
                s
            }
        } else {
            strip_g_zeros(s, false)
        }
    }
}

fn strip_g_zeros(s: String, is_exp: bool) -> String {
    if is_exp {
        if let Some(pos) = s.find(['e', 'E']) {
            let mant = strip_trailing_zeros(s[..pos].to_string());
            return format!("{}{}", mant, &s[pos..]);
        }
    }
    strip_trailing_zeros(s)
}

fn strip_trailing_zeros(mut s: String) -> String {
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    s
}

// ---- printf / sprintf -----------------------------------------------------

/// Implement awk's `sprintf`/`printf` formatting.
pub fn awk_sprintf(fmt: &str, args: &[Value], convfmt: &str) -> String {
    let chars: Vec<char> = fmt.chars().collect();
    let mut out = String::new();
    let mut i = 0usize;
    let mut argi = 0usize;
    let next_arg = |argi: &mut usize| -> Value {
        let v = args.get(*argi).cloned().unwrap_or_else(Value::uninit);
        *argi += 1;
        v
    };
    while i < chars.len() {
        let c = chars[i];
        if c != '%' {
            out.push(c);
            i += 1;
            continue;
        }
        let spec_start = i;
        i += 1;
        if i < chars.len() && chars[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }
        let mut minus = false;
        let mut plus = false;
        let mut space = false;
        let mut zero = false;
        let mut hash = false;
        while i < chars.len() {
            match chars[i] {
                '-' => minus = true,
                '+' => plus = true,
                ' ' => space = true,
                '0' => zero = true,
                '#' => hash = true,
                _ => break,
            }
            i += 1;
        }
        let mut width: i64 = 0;
        if i < chars.len() && chars[i] == '*' {
            i += 1;
            let v = next_arg(&mut argi);
            width = v.to_num() as i64;
        } else {
            let ws = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            if i > ws {
                width = chars[ws..i].iter().collect::<String>().parse().unwrap_or(0);
            }
        }
        if width < 0 {
            minus = true;
            width = -width;
        }
        let width = width as usize;
        let mut prec: Option<usize> = None;
        if i < chars.len() && chars[i] == '.' {
            i += 1;
            if i < chars.len() && chars[i] == '*' {
                i += 1;
                let v = next_arg(&mut argi);
                let p = v.to_num() as i64;
                prec = if p >= 0 { Some(p as usize) } else { None };
            } else {
                let ps = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                prec = Some(if i > ps {
                    chars[ps..i].iter().collect::<String>().parse().unwrap_or(0)
                } else {
                    0
                });
            }
        }
        // Skip C length modifiers.
        while i < chars.len() && matches!(chars[i], 'l' | 'h' | 'L' | 'j' | 'z' | 't') {
            i += 1;
        }
        if i >= chars.len() {
            out.extend(chars[spec_start..].iter());
            break;
        }
        let conv = chars[i];
        i += 1;

        let pad_string = |body: &str, width: usize, minus: bool| -> String {
            let len = body.chars().count();
            if len >= width {
                body.to_string()
            } else if minus {
                format!("{}{}", body, " ".repeat(width - len))
            } else {
                format!("{}{}", " ".repeat(width - len), body)
            }
        };

        match conv {
            '%' => {
                out.push('%');
                // %% consumed no argument; undo nothing (argi untouched).
            }
            's' => {
                let v = next_arg(&mut argi);
                let s = v.to_str(convfmt);
                let truncated: String = match prec {
                    Some(p) => s.chars().take(p).collect(),
                    None => s,
                };
                out.push_str(&pad_string(&truncated, width, minus));
            }
            'c' => {
                let v = next_arg(&mut argi);
                let ch = match &v {
                    Value::Num(n) | Value::StrNum(_, n) => {
                        let code = *n as i64;
                        if code > 0 {
                            char::from_u32(code as u32).unwrap_or('\0')
                        } else {
                            '\0'
                        }
                    }
                    Value::Str(s) => s.chars().next().unwrap_or('\0'),
                };
                let mut body = String::new();
                body.push(ch);
                out.push_str(&pad_string(&body, width, minus));
            }
            'd' | 'i' => {
                let v = next_arg(&mut argi);
                let n = v.to_num();
                let iv: i64 = f64_to_i64(n);
                let sign = if iv < 0 {
                    "-"
                } else if plus {
                    "+"
                } else if space {
                    " "
                } else {
                    ""
                };
                let mut digits = format!("{}", iv.unsigned_abs());
                if let Some(p) = prec {
                    if p == 0 && iv == 0 {
                        digits.clear();
                    } else if digits.len() < p {
                        digits = format!("{}{}", "0".repeat(p - digits.len()), digits);
                    }
                }
                assemble(&mut out, sign, "", &digits, width, minus, zero && prec.is_none());
            }
            'u' | 'o' | 'x' | 'X' => {
                let v = next_arg(&mut argi);
                let n = v.to_num();
                let uv: u64 = if n.is_nan() {
                    0
                } else if n >= 0.0 {
                    if n >= u64::MAX as f64 {
                        u64::MAX
                    } else {
                        n.trunc() as u64
                    }
                } else {
                    f64_to_i64(n) as u64
                };
                let (mut digits, prefix) = match conv {
                    'u' => (format!("{}", uv), ""),
                    'o' => {
                        let d = format!("{:o}", uv);
                        if hash && !d.starts_with('0') {
                            (d, "0")
                        } else {
                            (d, "")
                        }
                    }
                    'x' => (format!("{:x}", uv), if hash && uv != 0 { "0x" } else { "" }),
                    _ => (format!("{:X}", uv), if hash && uv != 0 { "0X" } else { "" }),
                };
                if let Some(p) = prec {
                    if p == 0 && uv == 0 {
                        digits.clear();
                    } else if digits.len() < p {
                        digits = format!("{}{}", "0".repeat(p - digits.len()), digits);
                    }
                }
                assemble(&mut out, "", prefix, &digits, width, minus, zero && prec.is_none());
            }
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let v = next_arg(&mut argi);
                let n = v.to_num();
                let p = prec.unwrap_or(6);
                if n.is_nan() {
                    let body = if conv.is_ascii_uppercase() { "NAN" } else { "nan" };
                    out.push_str(&pad_string(body, width, minus));
                    continue;
                }
                if n.is_infinite() {
                    let sign = if n.is_sign_negative() {
                        "-"
                    } else if plus {
                        "+"
                    } else if space {
                        " "
                    } else {
                        ""
                    };
                    let body = if conv.is_ascii_uppercase() { "INF" } else { "inf" };
                    let full = format!("{}{}", sign, body);
                    out.push_str(&pad_string(&full, width, minus));
                    continue;
                }
                let sign = if n.is_sign_negative() && n != 0.0 {
                    "-"
                } else if plus {
                    "+"
                } else if space {
                    " "
                } else {
                    ""
                };
                let abs = n.abs();
                let body = match conv {
                    'f' | 'F' => {
                        let mut s = c_fixed(abs, p);
                        if hash && p == 0 {
                            s.push('.');
                        }
                        s
                    }
                    'e' | 'E' => c_exp(abs, p, conv == 'E'),
                    _ => c_general(abs, p, conv == 'G', hash),
                };
                assemble(&mut out, sign, "", &body, width, minus, zero);
            }
            other => {
                // Unknown conversion: emit literally.
                out.extend(chars[spec_start..i].iter());
                let _ = other;
            }
        }
    }
    out
}

fn f64_to_i64(n: f64) -> i64 {
    if n.is_nan() {
        0
    } else if n >= i64::MAX as f64 {
        i64::MAX
    } else if n <= i64::MIN as f64 {
        i64::MIN
    } else {
        n.trunc() as i64
    }
}

fn assemble(
    out: &mut String,
    sign: &str,
    prefix: &str,
    body: &str,
    width: usize,
    minus: bool,
    zero_pad: bool,
) {
    let total = sign.len() + prefix.len() + body.len();
    if total >= width {
        out.push_str(sign);
        out.push_str(prefix);
        out.push_str(body);
        return;
    }
    let pad = width - total;
    if minus {
        out.push_str(sign);
        out.push_str(prefix);
        out.push_str(body);
        for _ in 0..pad {
            out.push(' ');
        }
    } else if zero_pad {
        out.push_str(sign);
        out.push_str(prefix);
        for _ in 0..pad {
            out.push('0');
        }
        out.push_str(body);
    } else {
        for _ in 0..pad {
            out.push(' ');
        }
        out.push_str(sign);
        out.push_str(prefix);
        out.push_str(body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strnum_classification() {
        assert!(matches!(Value::input("42".into()), Value::StrNum(_, n) if n == 42.0));
        assert!(matches!(Value::input(" 3.5e2 ".into()), Value::StrNum(_, n) if n == 350.0));
        assert!(matches!(Value::input("42abc".into()), Value::Str(s) if s == "42abc"));
        assert!(matches!(Value::input("".into()), Value::Str(_)));
        assert_eq!(str_to_num_prefix("  12abc"), 12.0);
        assert_eq!(str_to_num_prefix("abc"), 0.0);
        assert_eq!(str_to_num_prefix("-1.5e2x"), -150.0);
    }

    #[test]
    fn number_to_string() {
        assert_eq!(num_to_string(42.0, "%.6g"), "42");
        assert_eq!(num_to_string(3.14159265, "%.6g"), "3.14159");
        assert_eq!(num_to_string(1000000.5, "%.6g"), "1e+06");
        assert_eq!(num_to_string(0.000012345, "%.6g"), "1.2345e-05");
        assert_eq!(num_to_string(3.14159, "%.2f"), "3.14");
        assert_eq!(num_to_string(-2.5, "%.3g"), "-2.5");
        assert_eq!(num_to_string(123456789.0, "%.6g"), "123456789");
    }

    #[test]
    fn sprintf_basics() {
        let a = |s: &str| Value::Str(s.into());
        let n = |x: f64| Value::Num(x);
        assert_eq!(awk_sprintf("%d|%5d|%-5d|%05d", &[n(42.0), n(42.0), n(42.0), n(42.0)], "%.6g"), "42|   42|42   |00042");
        assert_eq!(awk_sprintf("%s=%s", &[a("x"), n(3.5)], "%.6g"), "x=3.5");
        assert_eq!(awk_sprintf("%.2f|%e|%g", &[n(3.14159), n(1234.5), n(0.0001)], "%.6g"), "3.14|1.234500e+03|0.0001");
        assert_eq!(awk_sprintf("%x|%X|%#x|%o|%#o", &[n(255.0), n(255.0), n(255.0), n(8.0), n(8.0)], "%.6g"), "ff|FF|0xff|10|010");
        assert_eq!(awk_sprintf("%c%c|%-4s|", &[n(65.0), a("hello"), a("ab")], "%.6g"), "Ah|ab  |");
        assert_eq!(awk_sprintf("%*d|%.*f", &[n(5.0), n(7.0), n(2.0), n(3.14159)], "%.6g"), "    7|3.14");
        assert_eq!(awk_sprintf("100%% done", &[], "%.6g"), "100% done");
        assert_eq!(awk_sprintf("%5.2s|", &[a("abcdef")], "%.6g"), "   ab|");
        assert_eq!(awk_sprintf("%d|%s|", &[], "%.6g"), "0||");
        assert_eq!(awk_sprintf("%i %u", &[n(-5.0), n(-1.0)], "%.6g"), "-5 18446744073709551615");
    }

    #[test]
    fn comparisons() {
        let conv = "%.6g";
        // StrNum vs Num compares numerically.
        assert!(values_equal(&Value::input("10".into()), &Value::Num(10.0), conv));
        assert!(!values_equal(&Value::input("10".into()), &Value::Str("10".into()), conv) == false);
        // Pure string "10" vs Str "10.0" compares as strings (not equal).
        assert!(!values_equal(&Value::Str("10".into()), &Value::Str("10.0".into()), conv));
        // Pure string vs number compares as strings.
        assert_eq!(compare_values(&Value::Str("abc".into()), &Value::Num(2.0), conv), Ordering::Greater);
        assert_eq!(compare_values(&Value::Str("10".into()), &Value::Num(2.0), conv), Ordering::Less);
    }
}
