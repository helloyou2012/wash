//! Shell pattern matching (fnmatch) used by `case`, `[[ == ]]`, parameter
//! expansion operators (`#`, `%`, `/`) and pathname expansion.

use std::collections::HashMap;

/// True if `c` belongs to the POSIX character class `name`.
pub fn in_posix_class(name: &str, c: char) -> bool {
    match name {
        "alnum" => c.is_ascii_alphanumeric(),
        "alpha" => c.is_ascii_alphabetic(),
        "ascii" => c.is_ascii(),
        "blank" => c == ' ' || c == '\t',
        "cntrl" => c.is_ascii_control(),
        "digit" => c.is_ascii_digit(),
        "graph" => c.is_ascii_graphic(),
        "lower" => c.is_ascii_lowercase(),
        "print" => c.is_ascii_graphic() || c == ' ',
        "punct" => c.is_ascii_punctuation(),
        "space" => c.is_ascii_whitespace(),
        "upper" => c.is_ascii_uppercase(),
        "word" => c.is_ascii_alphanumeric() || c == '_',
        "xdigit" => c.is_ascii_hexdigit(),
        _ => false,
    }
}

fn eq_char(a: char, b: char, casefold: bool) -> bool {
    if a == b {
        return true;
    }
    if casefold {
        return a.to_ascii_lowercase() == b.to_ascii_lowercase();
    }
    false
}

/// Match one character against a bracket expression starting at `pat[pi]`
/// (which must be `[`). Returns `(matched, index just past the closing ']')`,
/// or `None` if the bracket expression is unterminated.
fn match_bracket(pat: &[char], pi: usize, c: char, casefold: bool) -> Option<(bool, usize)> {
    let n = pat.len();
    let mut i = pi + 1;
    let mut negate = false;
    if i < n && (pat[i] == '!' || pat[i] == '^') {
        negate = true;
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < n {
        if pat[i] == ']' && !first {
            return Some((matched != negate, i + 1));
        }
        first = false;
        // POSIX class [:name:]
        if pat[i] == '[' && i + 1 < n && pat[i + 1] == ':' {
            let mut j = i + 2;
            let mut name = String::new();
            while j + 1 < n && !(pat[j] == ':' && pat[j + 1] == ']') {
                name.push(pat[j]);
                j += 1;
            }
            if j + 1 < n {
                if in_posix_class(&name, c) {
                    matched = true;
                } else if casefold {
                    let lower = c.to_ascii_lowercase();
                    let upper = c.to_ascii_uppercase();
                    if in_posix_class(&name, lower) || in_posix_class(&name, upper) {
                        matched = true;
                    }
                }
                i = j + 2;
                continue;
            }
        }
        // Escaped char inside brackets.
        let lo = if pat[i] == '\\' && i + 1 < n {
            i += 1;
            pat[i]
        } else {
            pat[i]
        };
        // Range?
        if i + 2 < n && pat[i + 1] == '-' && pat[i + 2] != ']' {
            let mut hi_i = i + 2;
            let hi = if pat[hi_i] == '\\' && hi_i + 1 < n {
                hi_i += 1;
                pat[hi_i]
            } else {
                pat[hi_i]
            };
            let c2 = if casefold { c.to_ascii_lowercase() } else { c };
            let lo2 = if casefold { lo.to_ascii_lowercase() } else { lo };
            let hi2 = if casefold { hi.to_ascii_lowercase() } else { hi };
            if lo2 <= c2 && c2 <= hi2 {
                matched = true;
            }
            i = hi_i + 1;
            continue;
        }
        if eq_char(lo, c, casefold) {
            matched = true;
        }
        i += 1;
    }
    None
}

/// Full-match `text` against shell `pattern`.
pub fn fnmatch(pattern: &str, text: &str, casefold: bool) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let mut memo: HashMap<(usize, usize), bool> = HashMap::new();
    match_here(&pat, &txt, 0, 0, casefold, &mut memo)
}

fn match_here(
    pat: &[char],
    txt: &[char],
    pi: usize,
    ti: usize,
    casefold: bool,
    memo: &mut HashMap<(usize, usize), bool>,
) -> bool {
    if let Some(&v) = memo.get(&(pi, ti)) {
        return v;
    }
    let result = if pi == pat.len() {
        ti == txt.len()
    } else {
        match pat[pi] {
            '*' => {
                // Collapse consecutive stars.
                let mut next_pi = pi;
                while next_pi < pat.len() && pat[next_pi] == '*' {
                    next_pi += 1;
                }
                // Try matching zero characters first, then consume one.
                let mut k = ti;
                loop {
                    if match_here(pat, txt, next_pi, k, casefold, memo) {
                        // Cannot early-return without memoizing? It's fine.
                        memo.insert((pi, ti), true);
                        return true;
                    }
                    if k >= txt.len() {
                        break;
                    }
                    k += 1;
                }
                false
            }
            '?' => ti < txt.len() && match_here(pat, txt, pi + 1, ti + 1, casefold, memo),
            '[' => {
                if ti >= txt.len() {
                    false
                } else {
                    match match_bracket(pat, pi, txt[ti], casefold) {
                        Some((m, next_pi)) => {
                            m && match_here(pat, txt, next_pi, ti + 1, casefold, memo)
                        }
                        None => {
                            // Unterminated '[' is literal.
                            eq_char('[', txt[ti], casefold)
                                && match_here(pat, txt, pi + 1, ti + 1, casefold, memo)
                        }
                    }
                }
            }
            '\\' => {
                let (lit, next_pi) = if pi + 1 < pat.len() {
                    (pat[pi + 1], pi + 2)
                } else {
                    ('\\', pi + 1)
                };
                ti < txt.len()
                    && eq_char(lit, txt[ti], casefold)
                    && match_here(pat, txt, next_pi, ti + 1, casefold, memo)
            }
            c => {
                ti < txt.len()
                    && eq_char(c, txt[ti], casefold)
                    && match_here(pat, txt, pi + 1, ti + 1, casefold, memo)
            }
        }
    };
    memo.insert((pi, ti), result);
    result
}

/// Length in bytes of the shortest/longest prefix of `text` matching
/// `pattern`. Returns `None` if no prefix matches.
pub fn match_prefix(pattern: &str, text: &str, longest: bool, casefold: bool) -> Option<usize> {
    let mut ends: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    ends.push(text.len());
    if longest {
        ends.reverse();
    }
    for end in ends {
        if fnmatch(pattern, &text[..end], casefold) {
            return Some(end);
        }
    }
    None
}

/// Length in bytes of the shortest/longest suffix of `text` matching
/// `pattern`. Returns `None` if no suffix matches.
pub fn match_suffix(pattern: &str, text: &str, longest: bool, casefold: bool) -> Option<usize> {
    let mut starts: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    if longest {
        // Try the longest suffix first: smallest start index first.
        starts.sort();
    } else {
        // Shortest suffix first: largest start index first.
        starts.sort();
        starts.reverse();
    }
    for start in starts {
        if fnmatch(pattern, &text[start..], casefold) {
            return Some(text.len() - start);
        }
    }
    None
}

/// Escape one character so it is treated literally in a shell pattern.
pub fn escape_pattern_char(c: char) -> String {
    match c {
        '*' | '?' | '[' | ']' | '\\' => format!("\\{}", c),
        other => other.to_string(),
    }
}

/// True when an unescaped pattern contains glob metacharacters.
pub fn has_glob_chars(pattern: &str) -> bool {
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '*' | '?' | '[' => return true,
            _ => {}
        }
    }
    false
}

/// Strip backslash escapes from a pattern, producing the literal text.
pub fn unescape_pattern(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basics() {
        assert!(fnmatch("*.txt", "notes.txt", false));
        assert!(!fnmatch("*.txt", "notes.md", false));
        assert!(fnmatch("a?c", "abc", false));
        assert!(!fnmatch("a?c", "ac", false));
        assert!(fnmatch("[a-c]x", "bx", false));
        assert!(!fnmatch("[a-c]x", "dx", false));
        assert!(fnmatch("[!a-c]x", "dx", false));
        assert!(fnmatch("[[:digit:]]*", "42abc", false));
        assert!(fnmatch("a\\*b", "a*b", false));
        assert!(!fnmatch("a\\*b", "axxb", false));
    }

    #[test]
    fn casefold() {
        assert!(fnmatch("FOO*", "foobar", true));
        assert!(!fnmatch("FOO*", "foobar", false));
    }

    #[test]
    fn prefix_suffix() {
        assert_eq!(match_prefix("a*", "abcabc", false, false), Some(1));
        assert_eq!(match_prefix("a*", "abcabc", true, false), Some(6));
        assert_eq!(match_prefix("x*", "abc", true, false), None);
        assert_eq!(match_suffix("*c", "abcabc", false, false), Some(1));
        assert_eq!(match_suffix("a*c", "abcabc", true, false), Some(6));
        assert_eq!(match_suffix("*b", "abc", true, false), None);
    }
}
