//! GNU-style command line parsing.
//!
//! Supported syntax:
//!
//! * short options: `-r`, clustered `-rf`, attached values `-n10`, separate
//!   values `-n 10`
//! * long options: `--recursive`, `--max-depth=2`, `--max-depth 2`
//! * optional values: `--color` or `--color=always` (long); `-C` or `-Calways`
//!   (short). Optional values are never taken from the following argument.
//! * `--` terminates option parsing; `-` is an operand.
//! * by default options may be interspersed with operands (GNU permutation).
//!   Set [`ParseConfig::interspersed`] to `false` for strict POSIX mode.
//!
//! Options are described with a static table of [`OptSpec`]s. Parsing keeps
//! the order in which options appeared, which matters for options such as
//! `sort -k1,1 -k2,2` or repeated `-e` in `sed`.

use std::ffi::{OsStr, OsString};
use std::fmt;

use crate::error::{ToolError, EXIT_USAGE};

/// Whether an option accepts a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgKind {
    /// Boolean flag, takes no value.
    Flag,
    /// Requires a value.
    Value,
    /// Accepts a value only when attached (`--opt=value` or `-ovalue`).
    OptionalValue,
}

/// Description of a single option.
#[derive(Debug, Clone, Copy)]
pub struct OptSpec {
    /// Single-character alias, if any.
    pub short: Option<char>,
    /// Long name without the leading `--`.
    pub long: &'static str,
    pub kind: ArgKind,
}

impl OptSpec {
    pub const fn flag(long: &'static str, short: Option<char>) -> Self {
        Self {
            short,
            long,
            kind: ArgKind::Flag,
        }
    }

    pub const fn value(long: &'static str, short: Option<char>) -> Self {
        Self {
            short,
            long,
            kind: ArgKind::Value,
        }
    }

    pub const fn optional(long: &'static str, short: Option<char>) -> Self {
        Self {
            short,
            long,
            kind: ArgKind::OptionalValue,
        }
    }
}

/// Parser configuration.
#[derive(Debug, Clone, Copy)]
pub struct ParseConfig {
    /// Allow options after the first operand (GNU default: `true`).
    pub interspersed: bool,
}

impl Default for ParseConfig {
    fn default() -> Self {
        Self { interspersed: true }
    }
}

/// One occurrence of an option on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedOpt {
    pub long: &'static str,
    pub short: Option<char>,
    pub value: Option<OsString>,
}

/// Result of parsing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedArgs {
    pub opts: Vec<ParsedOpt>,
    pub operands: Vec<OsString>,
}

impl ParsedArgs {
    /// True if the flag `long` was given at least once.
    pub fn has(&self, long: &str) -> bool {
        self.opts.iter().any(|o| o.long == long)
    }

    /// Number of occurrences of `long`.
    pub fn count(&self, long: &str) -> usize {
        self.opts.iter().filter(|o| o.long == long).count()
    }

    /// Last value given for `long` (for repeatable options the last wins,
    /// mirroring GNU getopt convention).
    pub fn value(&self, long: &str) -> Option<&OsStr> {
        self.opts
            .iter()
            .rev()
            .find(|o| o.long == long)
            .and_then(|o| o.value.as_deref())
    }

    /// All values given for `long`, in command-line order.
    pub fn values(&self, long: &str) -> Vec<&OsStr> {
        self.opts
            .iter()
            .filter(|o| o.long == long)
            .filter_map(|o| o.value.as_deref())
            .collect()
    }

    /// All occurrences of `long` in order, including flags.
    pub fn occurrences<'a>(&'a self, long: &'a str) -> impl Iterator<Item = &'a ParsedOpt> + 'a {
        self.opts.iter().filter(move |o| o.long == long)
    }

    /// Iterate over operands as `&str`, failing on non-UTF-8 input.
    pub fn operands_str(&self) -> Result<Vec<&str>, ToolError> {
        self.operands
            .iter()
            .map(|o| {
                o.to_str()
                    .ok_or_else(|| ToolError::usage("operand is not valid UTF-8"))
            })
            .collect()
    }
}

/// A command-line syntax error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgError {
    UnknownShort(char),
    UnknownLong(String),
    MissingValue(String),
    UnexpectedValue(String),
    InvalidUtf8(String),
}

impl ArgError {
    pub fn into_tool_error(self) -> ToolError {
        ToolError::new(EXIT_USAGE, self.to_string())
    }
}

impl fmt::Display for ArgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArgError::UnknownShort(c) => write!(f, "invalid option -- '{}'", c),
            ArgError::UnknownLong(name) => write!(f, "unrecognized option '--{}'", name),
            ArgError::MissingValue(name) => write!(f, "option '{}' requires an argument", name),
            ArgError::UnexpectedValue(name) => {
                write!(f, "option '{}' doesn't allow an argument", name)
            }
            ArgError::InvalidUtf8(what) => write!(f, "{} is not valid UTF-8", what),
        }
    }
}

impl From<ArgError> for ToolError {
    fn from(e: ArgError) -> Self {
        e.into_tool_error()
    }
}

/// Parse `args` (excluding argv[0]) according to `specs`.
pub fn parse_args(
    args: &[OsString],
    specs: &[OptSpec],
    config: ParseConfig,
) -> Result<ParsedArgs, ArgError> {
    let mut out = ParsedArgs::default();
    let mut i = 0;
    let mut options_done = false;
    while i < args.len() {
        let arg = &args[i];
        i += 1;

        if options_done {
            out.operands.push(arg.clone());
            continue;
        }

        let Some(text) = arg.to_str() else {
            if sys_leading_byte(arg) == Some(b'-') {
                return Err(ArgError::InvalidUtf8("option".into()));
            }
            out.operands.push(arg.clone());
            if !config.interspersed {
                options_done = true;
            }
            continue;
        };

        if text == "--" {
            options_done = true;
            continue;
        }

        if text == "-" || !text.starts_with('-') {
            out.operands.push(arg.clone());
            if !config.interspersed {
                options_done = true;
            }
            continue;
        }

        if let Some(long_body) = text.strip_prefix("--") {
            let (name, inline) = match long_body.split_once('=') {
                Some((n, v)) => (n, Some(OsString::from(v))),
                None => (long_body, None),
            };
            let Some(spec) = specs.iter().find(|s| s.long == name) else {
                return Err(ArgError::UnknownLong(name.to_string()));
            };
            let value = match spec.kind {
                ArgKind::Flag => {
                    if inline.is_some() {
                        return Err(ArgError::UnexpectedValue(format!("--{}", name)));
                    }
                    None
                }
                ArgKind::OptionalValue => inline,
                ArgKind::Value => match inline {
                    Some(v) => Some(v),
                    None => {
                        if i >= args.len() {
                            return Err(ArgError::MissingValue(format!("--{}", name)));
                        }
                        let v = args[i].clone();
                        i += 1;
                        Some(v)
                    }
                },
            };
            out.opts.push(ParsedOpt {
                long: spec.long,
                short: spec.short,
                value,
            });
            continue;
        }

        // Short option cluster: `-abc`. Iterate over chars; options are ASCII,
        // but we still walk char boundaries so a non-ASCII unknown option
        // produces a clean error.
        let cluster = &text[1..];
        let mut chars = cluster.char_indices();
        while let Some((idx, c)) = chars.next() {
            let Some(spec) = specs.iter().find(|s| s.short == Some(c)) else {
                return Err(ArgError::UnknownShort(c));
            };
            let rest_start = idx + c.len_utf8();
            let rest = &cluster[rest_start..];
            match spec.kind {
                ArgKind::Flag => {
                    out.opts.push(ParsedOpt {
                        long: spec.long,
                        short: spec.short,
                        value: None,
                    });
                }
                ArgKind::OptionalValue => {
                    out.opts.push(ParsedOpt {
                        long: spec.long,
                        short: spec.short,
                        value: if rest.is_empty() {
                            None
                        } else {
                            Some(OsString::from(rest))
                        },
                    });
                    break;
                }
                ArgKind::Value => {
                    let value = if !rest.is_empty() {
                        OsString::from(rest)
                    } else if i < args.len() {
                        let v = args[i].clone();
                        i += 1;
                        v
                    } else {
                        return Err(ArgError::MissingValue(format!("-{}", c)));
                    };
                    out.opts.push(ParsedOpt {
                        long: spec.long,
                        short: spec.short,
                        value: Some(value),
                    });
                    break;
                }
            }
        }
    }
    Ok(out)
}

fn sys_leading_byte(arg: &OsStr) -> Option<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        arg.as_bytes().first().copied()
    }
    #[cfg(not(unix))]
    {
        arg.to_string_lossy().as_bytes().first().copied()
    }
}

/// Parse a numeric option value, reporting a GNU-style diagnostic on failure.
pub fn parse_usize(value: &OsStr, opt: &str) -> Result<usize, ToolError> {
    let text = value
        .to_str()
        .ok_or_else(|| ToolError::usage(format!("invalid number of '{}'", opt)))?;
    text.parse::<usize>()
        .map_err(|_| ToolError::usage(format!("invalid number of '{}': '{}'", opt, text)))
}

/// Parse a signed integer option value.
pub fn parse_i64(value: &OsStr, opt: &str) -> Result<i64, ToolError> {
    let text = value
        .to_str()
        .ok_or_else(|| ToolError::usage(format!("invalid number of '{}'", opt)))?;
    text.parse::<i64>()
        .map_err(|_| ToolError::usage(format!("invalid number of '{}': '{}'", opt, text)))
}

/// Parse a byte-count / line-count suffix such as `10K`, `2M`, `1G`, `1KiB`.
/// Decimal suffixes are powers of 1000, `KiB`-style suffixes powers of 1024.
pub fn parse_size(value: &OsStr) -> Result<u64, ToolError> {
    let text = value
        .to_str()
        .ok_or_else(|| ToolError::usage("size is not valid UTF-8"))?;
    let s = text.trim();
    if s.is_empty() {
        return Err(ToolError::usage("invalid size: ''"));
    }
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, suffix) = s.split_at(split);
    let n: f64 = num
        .parse()
        .map_err(|_| ToolError::usage(format!("invalid size: '{}'", text)))?;
    if !n.is_finite() || n < 0.0 {
        return Err(ToolError::usage(format!("invalid size: '{}'", text)));
    }
    let mult: u64 = match suffix.to_ascii_lowercase().as_str() {
        "" => 1,
        "b" | "c" => 1,
        "k" | "kb" => 1_000,
        "m" | "mb" => 1_000_000,
        "g" | "gb" => 1_000_000_000,
        "t" | "tb" => 1_000_000_000_000,
        "ki" | "kib" => 1_024,
        "mi" | "mib" => 1_048_576,
        "gi" | "gib" => 1_073_741_824,
        "ti" | "tib" => 1_099_511_627_776,
        other => {
            return Err(ToolError::usage(format!(
                "invalid size suffix '{}' in '{}'",
                other, text
            )))
        }
    };
    Ok((n * mult as f64) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    const SPECS: &[OptSpec] = &[
        OptSpec::flag("recursive", Some('r')),
        OptSpec::flag("force", Some('f')),
        OptSpec::flag("verbose", Some('v')),
        OptSpec::value("max-depth", Some('d')),
        OptSpec::value("output", Some('o')),
        OptSpec::optional("color", Some('C')),
    ];

    #[test]
    fn clusters_and_attached_values() {
        let p = parse_args(
            &os(&["-rfv", "-n", "3", "-d4", "a", "b"]),
            &[OptSpec::flag("recursive", Some('r')), OptSpec::flag("force", Some('f')), OptSpec::flag("verbose", Some('v')), OptSpec::value("max-depth", Some('d'))],
            ParseConfig::default(),
        );
        // -n is not in this spec table: must fail with UnknownShort.
        let err = p.unwrap_err();
        assert_eq!(err, ArgError::UnknownShort('n'));
    }

    #[test]
    fn parses_short_and_long_forms() {
        let p = parse_args(
            &os(&["-rfv", "--max-depth=3", "--output", "out.txt", "-d", "4", "a", "b"]),
            SPECS,
            ParseConfig::default(),
        )
        .unwrap();
        assert!(p.has("recursive") && p.has("force") && p.has("verbose"));
        assert_eq!(p.values("max-depth"), vec![OsStr::new("3"), OsStr::new("4")]);
        assert_eq!(p.value("max-depth"), Some(OsStr::new("4")));
        assert_eq!(p.value("output"), Some(OsStr::new("out.txt")));
        assert_eq!(p.operands, os(&["a", "b"]));
    }

    #[test]
    fn attached_short_value_and_optional_values() {
        let p = parse_args(
            &os(&["-d4", "-oout.txt", "--color=always", "--color", "-Cnever", "-C", "x"]),
            SPECS,
            ParseConfig::default(),
        )
        .unwrap();
        assert_eq!(p.value("max-depth"), Some(OsStr::new("4")));
        assert_eq!(p.value("output"), Some(OsStr::new("out.txt")));
        let colors: Vec<_> = p.occurrences("color").collect();
        assert_eq!(colors.len(), 4);
        assert_eq!(colors[0].value.as_deref(), Some(OsStr::new("always")));
        assert_eq!(colors[1].value, None);
        assert_eq!(colors[2].value.as_deref(), Some(OsStr::new("never")));
        assert_eq!(colors[3].value, None);
        assert_eq!(p.operands, os(&["x"]));
    }

    #[test]
    fn double_dash_and_dash_operand() {
        let p = parse_args(&os(&["-f", "--", "-r", "--", "-"]), SPECS, ParseConfig::default()).unwrap();
        assert!(p.has("force"));
        assert!(!p.has("recursive"));
        assert_eq!(p.operands, os(&["-r", "--", "-"]));
    }

    #[test]
    fn posix_mode_stops_at_first_operand() {
        let cfg = ParseConfig {
            interspersed: false,
        };
        let p = parse_args(&os(&["file", "-v", "-f"]), SPECS, cfg).unwrap();
        assert!(p.opts.is_empty());
        assert_eq!(p.operands, os(&["file", "-v", "-f"]));
    }

    #[test]
    fn missing_and_unexpected_values() {
        assert_eq!(
            parse_args(&os(&["--max-depth"]), SPECS, ParseConfig::default()).unwrap_err(),
            ArgError::MissingValue("--max-depth".into())
        );
        assert_eq!(
            parse_args(&os(&["-d"]), SPECS, ParseConfig::default()).unwrap_err(),
            ArgError::MissingValue("-d".into())
        );
        assert_eq!(
            parse_args(&os(&["--force=yes"]), SPECS, ParseConfig::default()).unwrap_err(),
            ArgError::UnexpectedValue("--force".into())
        );
        assert_eq!(
            parse_args(&os(&["--nope"]), SPECS, ParseConfig::default()).unwrap_err(),
            ArgError::UnknownLong("nope".into())
        );
        assert_eq!(
            parse_args(&os(&["-x"]), SPECS, ParseConfig::default()).unwrap_err(),
            ArgError::UnknownShort('x')
        );
    }

    #[test]
    fn value_may_look_like_an_option() {
        let p = parse_args(&os(&["--output", "--force"]), SPECS, ParseConfig::default()).unwrap();
        assert_eq!(p.value("output"), Some(OsStr::new("--force")));
        assert!(!p.has("force"));
    }

    #[test]
    fn size_suffixes() {
        assert_eq!(parse_size(OsStr::new("10")).unwrap(), 10);
        assert_eq!(parse_size(OsStr::new("2K")).unwrap(), 2000);
        assert_eq!(parse_size(OsStr::new("2KiB")).unwrap(), 2048);
        assert_eq!(parse_size(OsStr::new("1.5M")).unwrap(), 1_500_000);
        assert!(parse_size(OsStr::new("1XB")).is_err());
    }
}
