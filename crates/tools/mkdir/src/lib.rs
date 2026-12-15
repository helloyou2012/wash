//! `mkdir` — make directories.

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult, EXIT_FAILURE};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("mode", Some('m')),
    OptSpec::flag("parents", Some('p')),
    OptSpec::flag("verbose", Some('v')),
    OptSpec::flag("help", None),
    OptSpec::flag("version", None),
];

// The -m option takes a value; model it as a flag with attached value.
// We handle -m by re-scanning args manually since OptSpec::flag does not
// consume a value. Declare it as Value for correct parsing.
const SPECS_V: &[OptSpec] = &[
    OptSpec::value("mode", Some('m')),
    OptSpec::flag("parents", Some('p')),
    OptSpec::flag("verbose", Some('v')),
    OptSpec::flag("help", None),
    OptSpec::flag("version", None),
];

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let _ = SPECS; // keep the flag table referenced (documentation)
    let parsed = parse_args(&ctx.args, SPECS_V, ParseConfig::default())?;

    if parsed.has("help") {
        print_help(ctx)?;
        return Ok(());
    }
    if parsed.has("version") {
        write!(ctx.stdout, "mkdir (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    if parsed.operands.is_empty() {
        return Err(wash_uucore::ToolError::usage("missing operand"));
    }

    let parents = parsed.has("parents");
    let verbose = parsed.has("verbose");
    let mode = parsed.value("mode").and_then(|m| parse_mode(m.to_string_lossy().as_ref()));

    let mut first_err = None;
    for operand in &parsed.operands {
        let path = ctx.path(operand);
        let result = if parents {
            ctx.fs.create_dir_all(&path)
        } else {
            ctx.fs.create_dir(&path)
        };
        match result {
            Ok(()) => {
                if let Some(m) = mode {
                    if let Err(e) = ctx.fs.set_permissions(&path, m) {
                        ctx.path_error(&path, &e);
                        first_err = Some(());
                    }
                }
                if verbose {
                    write!(ctx.stdout, "mkdir: created directory '{}'\n", path.display())?;
                }
            }
            Err(e) => {
                ctx.path_error(&path, &e);
                first_err = Some(());
            }
        }
    }
    if first_err.is_some() {
        return Err(wash_uucore::ToolError::reported(EXIT_FAILURE));
    }
    Ok(())
}

/// Parse an octal mode such as `755` or `a+rwx`.
fn parse_mode(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    if let Ok(m) = u32::from_str_radix(s, 8) {
        if s.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            return Some(m);
        }
    }
    // Symbolic modes are applied to a base of 0o777 & ~umask; support a
    // common subset (`a+rwx`, `u=rwx,g=rx,o=`).
    let mut mode: u32 = 0o777;
    let mut default_umask = 0o022;
    if let Ok(umask) = std::env::var("WASH_UMASK").or_else(|_| std::env::var("UMASK")) {
        if let Ok(u) = u32::from_str_radix(&umask, 8) {
            default_umask = u;
        }
    }
    mode &= !default_umask;
    for clause in s.split(',') {
        let clause = clause.trim();
        if clause.is_empty() {
            continue;
        }
        let (who, perms) = match clause.find(|c| matches!(c, '+' | '-' | '=')) {
            Some(i) => (&clause[..i], &clause[i..]),
            None => return None,
        };
        let who = if who.is_empty() { "a" } else { who };
        let op = perms.chars().next()?;
        let permstr = &perms[1..];
        let mut bits = 0u32;
        for p in permstr.chars() {
            bits |= match p {
                'r' => 0o444,
                'w' => 0o222,
                'x' => 0o111,
                _ => return None,
            };
        }
        let mut mask = 0u32;
        for w in who.chars() {
            mask |= match w {
                'u' => 0o700,
                'g' => 0o070,
                'o' => 0o007,
                'a' => 0o777,
                _ => return None,
            };
        }
        let bits = bits & mask;
        match op {
            '+' => mode |= bits,
            '-' => mode &= !bits,
            '=' => mode = (mode & !mask) | bits,
            _ => return None,
        }
    }
    Some(mode)
}

fn print_help(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: mkdir [OPTION]... DIRECTORY...\n\
Create the DIRECTORY(ies), if they do not already exist.\n\n\
  -m, --mode=MODE   set file mode (as in chmod), not a=rwx - umask\n\
  -p, --parents     no error if existing, make parent directories as needed\n\
  -v, --verbose     print a message for each created directory\n\
      --help        display this help and exit\n\
      --version     output version information and exit\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use wash_uucore::{run_tool_code, RealFs};

    fn run(args: &[&str]) -> (i32, Vec<u8>, Vec<u8>) {
        let osargs: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut sin: &[u8] = b"";
        let mut sout = Vec::new();
        let mut serr = Vec::new();
        let fs = RealFs;
        let cwd = std::env::temp_dir();
        let code = run_tool_code("mkdir", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
        (code, sout, serr)
    }

    fn p(path: &std::path::Path) -> &str {
        path.to_str().unwrap()
    }

    #[test]
    fn creates_single_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("newdir");
        let (code, _, err) = run(&[p(&target)]);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert!(target.is_dir());
    }

    #[test]
    fn parents_creates_chain_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a/b/c");
        assert_eq!(run(&["-p", p(&target)]).0, 0);
        assert!(target.is_dir());
        // Existing directory with -p is not an error.
        assert_eq!(run(&["-p", p(&target)]).0, 0);
    }

    #[test]
    fn existing_directory_without_parents_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (code, _, err) = run(&[p(dir.path())]);
        assert_eq!(code, 1);
        assert!(!err.is_empty());
    }

    #[test]
    fn missing_parent_without_parents_fails() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("missing/child");
        let (code, _, _) = run(&[p(&target)]);
        assert_eq!(code, 1);
        assert!(!target.exists());
    }

    #[test]
    fn mode_option_octal() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let target = dir.path().join("private");
            let (code, _, _) = run(&["-m", "700", p(&target)]);
            assert_eq!(code, 0);
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[test]
    fn verbose_prints_created_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("loud");
        let (code, o, _) = run(&["-v", p(&target)]);
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&o).contains("loud"));
    }

    #[test]
    fn missing_operand_is_usage_error() {
        let (code, _, _) = run(&[]);
        assert_eq!(code, 2);
    }
}
