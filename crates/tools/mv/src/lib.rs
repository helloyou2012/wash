//! `mv` — move (rename) files.

use std::io;
use std::path::{Path, PathBuf};

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult, EXIT_FAILURE};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("force", Some('f')),
    OptSpec::flag("interactive", Some('i')),
    OptSpec::flag("no-clobber", Some('n')),
    OptSpec::flag("verbose", Some('v')),
    OptSpec::flag("strip-trailing-slashes", None),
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
        write!(ctx.stdout, "mv (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let operands = &parsed.operands;
    if operands.len() < 2 {
        return Err(wash_uucore::ToolError::usage("missing file operand or destination"));
    }

    let force = parsed.has("force");
    let verbose = parsed.has("verbose");
    let no_clobber = parsed.has("no-clobber");

    let dest = ctx.path(&operands[operands.len() - 1]);
    let sources: Vec<PathBuf> = operands[..operands.len() - 1].iter().map(|o| ctx.path(o)).collect();

    let dest_is_dir = ctx.fs.metadata(&dest).map(|m| m.is_dir()).unwrap_or(false);
    let multiple = sources.len() > 1;
    let strip_trailing = parsed.has("strip-trailing-slashes");

    if multiple && !dest_is_dir {
        writeln!(ctx.stderr, "mv: target '{}' is not a directory", dest.display())?;
        return Err(wash_uucore::ToolError::reported(EXIT_FAILURE));
    }

    let fs = ctx.fs;
    let stdout = &mut *ctx.stdout;
    let stderr = &mut *ctx.stderr;
    let mut failed = false;

    for src in &sources {
        let src = if strip_trailing && src.ends_with("/") && !src.is_absolute() {
            PathBuf::from(src.to_string_lossy().trim_end_matches('/'))
        } else {
            src.clone()
        };
        let target = if dest_is_dir {
            dest.join(src.file_name().expect("source has a file name"))
        } else {
            dest.clone()
        };
        if src == target {
            continue;
        }
        if let Err(e) = move_node(fs, &src, &target, force, no_clobber) {
            writeln!(stderr, "mv: cannot move '{}' to '{}': {}", src.display(), target.display(), e)?;
            failed = true;
        } else if verbose {
            writeln!(stdout, "'{}' -> '{}'", src.display(), target.display())?;
        }
    }

    if failed {
        return Err(wash_uucore::ToolError::reported(EXIT_FAILURE));
    }
    Ok(())
}

fn move_node(
    fs: &dyn wash_uucore::FileSystem,
    src: &Path,
    dst: &Path,
    force: bool,
    no_clobber: bool,
) -> io::Result<()> {
    if no_clobber && fs.symlink_metadata(dst).is_ok() {
        return Ok(());
    }
    if force {
        // Remove an existing destination first (POSIX: rename would clobber
        // a file but not a non-empty directory).
        if let Ok(md) = fs.symlink_metadata(dst) {
            if md.is_dir() {
                fs.remove_dir_all(dst)?;
            } else {
                fs.remove_file(dst)?;
            }
        }
    }
    // Try a plain rename first (fast path).
    match fs.rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_e) => {
            // Cross-device or unsupported rename: copy + remove.
            let md = fs.symlink_metadata(src)?;
            if md.is_dir() {
                copy_dir_recursive(fs, src, dst)?;
                fs.remove_dir_all(src)?;
                Ok(())
            } else {
                fs.copy_file(src, dst)?;
                if let Some(mode) = fs.metadata(src).ok().and_then(|m| m.mode) {
                    let _ = fs.set_permissions(dst, mode);
                }
                fs.remove_file(src)?;
                Ok(())
            }
        }
    }
}

fn copy_dir_recursive(
    fs: &dyn wash_uucore::FileSystem,
    src: &Path,
    dst: &Path,
) -> io::Result<()> {
    fs.create_dir_all(dst)?;
    for entry in fs.read_dir(src)? {
        let child_src = src.join(&entry.name);
        let child_dst = dst.join(&entry.name);
        let md = fs.symlink_metadata(&child_src)?;
        if md.is_dir() {
            copy_dir_recursive(fs, &child_src, &child_dst)?;
        } else if md.is_symlink() {
            let t = fs.read_link(&child_src)?;
            fs.symlink(&t, &child_dst)?;
        } else {
            fs.copy_file(&child_src, &child_dst)?;
            if let Some(mode) = md.mode {
                let _ = fs.set_permissions(&child_dst, mode);
            }
        }
    }
    Ok(())
}

fn print_help(ctx: &mut ToolContext<'_>) -> io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: mv [OPTION]... [-T] SOURCE DEST\n\
         or:  mv [OPTION]... SOURCE... DIRECTORY\n\
Rename SOURCE to DEST, or move SOURCE(s) to DIRECTORY.\n\n\
  -f, --force           do not prompt before overwriting\n\
  -i, --interactive     prompt before overwrite (ignored without a TTY)\n\
  -n, --no-clobber      do not overwrite an existing file\n\
  -v, --verbose         explain what is being done\n\
      --help            display this help and exit\n\
      --version         output version information and exit\n"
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
        let code = run_tool_code("mv", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
        (code, sout, serr)
    }

    fn p(path: &std::path::Path) -> &str {
        path.to_str().unwrap()
    }

    #[test]
    fn renames_file() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::write(&src, "payload").unwrap();
        let (code, _, err) = run(&[p(&src), p(&dst)]);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert!(!src.exists());
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "payload");
    }

    #[test]
    fn moves_into_directory() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("note.txt");
        let out = dir.path().join("place");
        std::fs::create_dir(&out).unwrap();
        std::fs::write(&src, "hi").unwrap();
        assert_eq!(run(&[p(&src), p(&out)]).0, 0);
        assert!(out.join("note.txt").is_file());
        assert!(!src.exists());
    }

    #[test]
    fn moves_directory_tree() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("tree");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/f"), "v").unwrap();
        let dst = dir.path().join("moved");
        assert_eq!(run(&[p(&src), p(&dst)]).0, 0);
        assert_eq!(std::fs::read_to_string(dst.join("sub/f")).unwrap(), "v");
    }

    #[test]
    fn no_clobber_preserves_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::write(&src, "new").unwrap();
        std::fs::write(&dst, "old").unwrap();
        assert_eq!(run(&["-n", p(&src), p(&dst)]).0, 0);
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "old");
        assert!(src.exists());
    }

    #[test]
    fn overwrites_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::write(&src, "new").unwrap();
        std::fs::write(&dst, "old").unwrap();
        assert_eq!(run(&[p(&src), p(&dst)]).0, 0);
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "new");
    }

    #[test]
    fn missing_source_exit_one() {
        let dir = tempfile::tempdir().unwrap();
        let (code, _, err) = run(&[p(&dir.path().join("missing")), p(&dir.path().join("dst"))]);
        assert_eq!(code, 1);
        assert!(!err.is_empty());
    }

    #[test]
    fn missing_destination_operand_is_usage_error() {
        assert_eq!(run(&["onlyone"]).0, 2);
    }
}
