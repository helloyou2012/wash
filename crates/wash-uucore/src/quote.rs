//! Quoting helpers shared by `printf %q`, the shell and the ConPTY command
//! line builder.

/// Quote a string so a POSIX shell re-parses it as exactly one word that
/// expands to `s`.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-')
        })
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Quote one argument for a Windows command line parsed by
/// `CommandLineToArgvW` / the MSVC CRT.
///
/// Rules: an argument containing whitespace, quotes or an empty argument is
/// wrapped in `"..."`. Backslashes are literal except immediately before a
/// double quote (or the closing quote), where they are doubled.
pub fn win32_quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"' || c == '\n' || c == '\r') {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..backslashes * 2 + 1 {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(other);
            }
        }
    }
    for _ in 0..backslashes * 2 {
        out.push('\\');
    }
    out.push('"');
    out
}

/// Join argv (including the program as element 0) into a Windows command
/// line.
pub fn win32_join_args<S: AsRef<str>>(args: &[S]) -> String {
    args.iter()
        .map(|a| win32_quote_arg(a.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_quoting() {
        assert_eq!(shell_quote("abc"), "abc");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("$HOME"), "'$HOME'");
    }

    #[test]
    fn windows_quoting() {
        assert_eq!(win32_quote_arg("plain"), "plain");
        assert_eq!(win32_quote_arg(""), "\"\"");
        assert_eq!(win32_quote_arg("a b"), "\"a b\"");
        assert_eq!(win32_quote_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(win32_quote_arg("C:\\Program Files\\"), "\"C:\\Program Files\\\\\"");
        assert_eq!(win32_quote_arg("C:\\dir with space\\"), "\"C:\\dir with space\\\\\"");
        assert_eq!(
            win32_join_args(&["prog.exe", "a b", "c"]),
            "prog.exe \"a b\" c"
        );
    }
}
