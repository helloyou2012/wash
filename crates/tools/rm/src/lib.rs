//! `rm` — remove files or directories.

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult, EXIT_FAILURE};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("force", Some('f')),
    OptSpec::flag("recursive", Some('r')),
    OptSpec::flag("verbose", Some('v')),
    OptSpec::flag("dir", Some('d')),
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
        write!(ctx.stdout, "rm (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    if parsed.operands.is_empty() {
        return Err(wash_uucore::ToolError::usage("missing operand"));
    }

    let recursive = parsed.has("recursive") || parsed.has("dir");
    let force = parsed.has("force");
    let verbose = parsed.has("verbose");

    let fs = ctx.fs;
    let paths: Vec<_> = parsed.operands.iter().map(|o| ctx.path(o)).collect();
    let stdout = &mut *ctx.stdout;
    let stderr = &mut *ctx.stderr;
    let mut failed = false;

    for path in &paths {
        if !fs.exists(&path) {
            if !force {
                writeln!(stderr, "rm: cannot remove '{}': No such file or directory", path.display())?;
                failed = true;
            }
            continue;
        }
        match remove_one(fs, &path, recursive, force) {
            Ok(()) => {
                if verbose {
                    writeln!(stdout, "removed '{}'", path.display())?;
                }
            }
            Err(e) => {
                if !force {
                    writeln!(stderr, "rm: cannot remove '{}': {}", path.display(), e)?;
                    failed = true;
                }
            }
        }
    }

    if failed {
        return Err(wash_uucore::ToolError::reported(EXIT_FAILURE));
    }
    Ok(())
}

fn remove_one(
    fs: &dyn wash_uucore::FileSystem,
    path: &std::path::Path,
    recursive: bool,
    force: bool,
) -> std::io::Result<()> {
    let md = fs.symlink_metadata(path)?;
    if md.is_dir() {
        if !recursive {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "is a directory",
            ));
        }
        fs.remove_dir_all(path)
    } else {
        // Handle read-only files: attempt removal, and on PermissionDenied
        // with force, clear the read-only bit and retry (Windows behaviour).
        match fs.remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if force && e.kind() == std::io::ErrorKind::PermissionDenied => {
                fs.set_permissions(path, 0o600)?;
                fs.remove_file(path)
            }
            Err(e) => Err(e),
        }
    }
}

fn print_help(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: rm [OPTION]... [FILE]...\n\
Remove (unlink) the FILE(s).\n\n\
  -d, --dir             remove empty directories\n\
  -f, --force           ignore nonexistent files and arguments, never prompt\n\
  -i                    prompt before every removal (ignored without a TTY)\n\
  -r, -R, --recursive   remove directories and their contents recursively\n\
  -v, --verbose         explain what is being done\n\
      --help            display this help and exit\n\
      --version         output version information and exit\n\n\
By default, rm does not remove directories. Use --recursive (-r or -R)\n\
to remove each listed directory, too, along with all of its contents.\n"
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
        let code = run_tool_code("rm", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
        (code, sout, serr)
    }

    fn p(path: &std::path::Path) -> &str {
        path.to_str().unwrap()
    }

    #[test]
    fn removes_file() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f");
        std::fs::write(&f, "x").unwrap();
        assert_eq!(run(&[p(&f)]).0, 0);
        assert!(!f.exists());
    }

    #[test]
    fn missing_file_errors_unless_force() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("missing");
        let (code, _, err) = run(&[p(&f)]);
        assert_eq!(code, 1);
        assert!(!err.is_empty());
        assert_eq!(run(&["-f", p(&f)]).0, 0);
    }

    #[test]
    fn directory_needs_recursive() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("inner"), "x").unwrap();
        assert_eq!(run(&[p(&sub)]).0, 1);
        assert!(sub.exists());
        assert_eq!(run(&["-r", p(&sub)]).0, 0);
        assert!(!sub.exists());
    }

    #[test]
    fn force_recursive_removes_tree() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("a/b/c");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("f"), "x").unwrap();
        assert_eq!(run(&["-rf", p(&dir.path().join("a"))]).0, 0);
        assert!(!dir.path().join("a").exists());
    }

    #[test]
    fn verbose_lists_removed() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("v");
        std::fs::write(&f, "").unwrap();
        let (code, o, _) = run(&["-v", p(&f)]);
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&o).contains("removed"));
    }

    #[test]
    fn missing_operand_is_usage_error() {
        assert_eq!(run(&[]).0, 2);
    }
}
