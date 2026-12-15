//! ERE-to-Rust-regex translation for awk patterns.
//!
//! awk uses POSIX extended regular expressions. Differences from the `regex`
//! crate handled here:
//!
//! * `\<` / `\>` and `\y` are word boundaries; `\b` is a backspace literal;
//! * back-references (`\1`..`\9`) are rejected;
//! * control escapes (`\n \t \r \f \v \a`) become literal characters;
//! * POSIX character classes (`[[:alpha:]]`, ...) are passed through;
//! * `.` matches any character including newline (awk records can contain
//!   newlines), while `^`/`$` anchor only the start/end of the string.

use regex::{Regex, RegexBuilder};

pub fn translate_awk_regex(pat: &str) -> Result<String, String> {
    let chars: Vec<char> = pat.chars().collect();
    let mut out = String::with_capacity(pat.len() + 8);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '[' {
            let (piece, next) = translate_bracket(&chars, i)?;
            out.push_str(&piece);
            i = next;
            continue;
        }
        if c == '\\' {
            if i + 1 >= chars.len() {
                return Err("trailing backslash in regular expression".into());
            }
            let n = chars[i + 1];
            i += 2;
            match n {
                '1'..='9' => return Err("back references are not supported".into()),
                '<' | '>' | 'y' => out.push_str("\\b"),
                'B' => out.push_str("\\B"),
                'w' | 'W' | 's' | 'S' => {
                    out.push('\\');
                    out.push(n);
                }
                'b' => out.push_str("\\x08"),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'f' => out.push('\x0c'),
                'v' => out.push('\x0b'),
                'a' => out.push('\x07'),
                'd' => out.push_str("[0-9]"),
                'D' => out.push_str("[^0-9]"),
                other => out.push_str(&regex::escape(&other.to_string())),
            }
            continue;
        }
        if matches!(c, '(' | ')' | '{' | '}' | '+' | '?' | '|' | '.' | '*' | '^' | '$') {
            out.push(c);
        } else if c == ']' {
            out.push_str("\\]");
        } else {
            out.push(c);
        }
        i += 1;
    }
    Ok(out)
}

fn translate_bracket(chars: &[char], start: usize) -> Result<(String, usize), String> {
    let mut out = String::new();
    out.push('[');
    let mut i = start + 1;
    if i < chars.len() && chars[i] == '^' {
        out.push('^');
        i += 1;
    }
    if i < chars.len() && chars[i] == ']' {
        out.push_str("\\]");
        i += 1;
    }
    let mut closed = false;
    while i < chars.len() {
        let c = chars[i];
        if c == ']' {
            out.push(']');
            i += 1;
            closed = true;
            break;
        }
        if c == '[' && i + 1 < chars.len() && matches!(chars[i + 1], ':' | '.' | '=') {
            let kind = chars[i + 1];
            let mut j = i + 2;
            let mut found = None;
            while j + 1 < chars.len() {
                if chars[j] == kind && chars[j + 1] == ']' {
                    found = Some(j + 2);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found {
                if kind == ':' {
                    for ch in &chars[i..end] {
                        out.push(*ch);
                    }
                } else {
                    for ch in &chars[i + 2..end - 2] {
                        push_class_literal(&mut out, *ch);
                    }
                }
                i = end;
                continue;
            }
        }
        if c == '\\' {
            if i + 1 < chars.len() {
                let n = chars[i + 1];
                match n {
                    '\\' | ']' | '^' | '[' => {
                        out.push('\\');
                        out.push(n);
                    }
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    other => push_class_literal(&mut out, other),
                }
                i += 2;
                continue;
            }
            return Err("unterminated character class".into());
        }
        push_class_literal(&mut out, c);
        i += 1;
    }
    if !closed {
        return Err("unterminated character class".into());
    }
    Ok((out, i))
}

fn push_class_literal(out: &mut String, c: char) {
    if matches!(c, '\\' | ']' | '[' | '^') {
        out.push('\\');
    }
    out.push(c);
}

/// Compile an awk ERE string into a `regex::Regex`.
pub fn compile_awk_regex(pat: &str) -> Result<Regex, String> {
    let translated = translate_awk_regex(pat)?;
    RegexBuilder::new(&translated)
        .dot_matches_new_line(true)
        .multi_line(false)
        .size_limit(16 * 1024 * 1024)
        .build()
        .map_err(|e| {
            let msg = e.to_string();
            format!("invalid regular expression /{}/: {}", pat, msg.lines().next().unwrap_or(""))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_translation() {
        assert_eq!(translate_awk_regex("a+b").unwrap(), "a+b");
        assert_eq!(translate_awk_regex("\\<x\\>").unwrap(), "\\bx\\b");
        assert_eq!(translate_awk_regex("a\\.b").unwrap(), "a\\.b");
        assert!(translate_awk_regex("(a)\\1").is_err());
        assert_eq!(translate_awk_regex("[[:digit:]]+").unwrap(), "[[:digit:]]+");
        assert_eq!(translate_awk_regex("[]a]").unwrap(), "[\\]a]");
    }

    #[test]
    fn dot_matches_newline() {
        let re = compile_awk_regex("a.b").unwrap();
        assert!(re.is_match("a\nb"));
    }
}
