//! `cp` — copy files and directories.

use std::io;
use std::path::{Path, PathBuf};

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolResult, EXIT_FAILURE};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("recursive", Some('r')),
    OptSpec::flag("force", Some('f')),
    OptSpec::flag("interactive", Some('i')),
    OptSpec::flag("no-clobber", Some('n')),
    OptSpec::flag("update", Some('u')),
    OptSpec::flag("verbose", Some('v')),
    OptSpec::flag("preserve", Some('p')),
    OptSpec::flag("parents", None),
    OptSpec::flag("dereference", Some('L')),
    OptSpec::flag("no-dereference", Some('P')),
    OptSpec::flag("symbolic-link", Some('s')),
    OptSpec::flag("link", Some('l')),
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
        write!(ctx.stdout, "cp (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let operands = &parsed.operands;
    if operands.len() < 2 {
        return Err(wash_uucore::ToolError::usage(
            "missing file operand or destination",
        ));
    }

    let recursive = parsed.has("recursive");
    let force = parsed.has("force");
    let verbose = parsed.has("verbose");
    let preserve = parsed.has("preserve");
    let no_clobber = parsed.has("no-clobber");
    let update = parsed.has("update");
    let as_link = parsed.has("link");
    let as_symlink = parsed.has("symbolic-link");

    let dest = ctx.path(&operands[operands.len() - 1]);
    let sources: Vec<PathBuf> = operands[..operands.len() - 1]
        .iter()
        .map(|o| ctx.path(o))
        .collect();

    let dest_is_dir = ctx.fs.metadata(&dest).map(|m| m.is_dir()).unwrap_or(false);
    let multiple = sources.len() > 1;

    if multiple && !dest_is_dir {
        let _ = writeln!(
            ctx.stderr,
            "cp: target '{}' is not a directory",
            dest.display()
        );
        return Err(wash_uucore::ToolError::reported(EXIT_FAILURE));
    }

    let fs = ctx.fs;
    let stdout = &mut *ctx.stdout;
    let stderr = &mut *ctx.stderr;
    let mut failed = false;

    for src in &sources {
        let target = if dest_is_dir {
            dest.join(src.file_name().expect("source has a file name"))
        } else {
            dest.clone()
        };
        if *src == target {
            let _ = writeln!(stderr, "cp: '{}' and '{}' are the same file", src.display(), target.display());
            failed = true;
            continue;
        }
        let result = if as_link {
            fs.hard_link(src, &target)
        } else if as_symlink {
            fs.symlink(src, &target)
        } else {
            copy_node(fs, src, &target, recursive, force, preserve, no_clobber, update)
        };
        match result {
            Ok(()) => {
                if verbose {
                    writeln!(stdout, "'{}' -> '{}'", src.display(), target.display())?;
                }
            }
            Err(e) => {
                writeln!(stderr, "cp: cannot copy '{}' to '{}': {}", src.display(), target.display(), e)?;
                failed = true;
            }
        }
    }

    if failed {
        return Err(wash_uucore::ToolError::reported(EXIT_FAILURE));
    }
    Ok(())
}

fn copy_node(
    fs: &dyn wash_uucore::FileSystem,
    src: &Path,
    dst: &Path,
    recursive: bool,
    force: bool,
    preserve: bool,
    no_clobber: bool,
    update: bool,
) -> io::Result<()> {
    let md = fs.symlink_metadata(src)?;
    if md.is_symlink() {
        // Copy the link itself (cp -P default for symlinks in many cases; we
        // follow GNU's -P default when no -L/-H given).
        let target = fs.read_link(src)?;
        if fs.symlink_metadata(dst).is_ok() && no_clobber {
            return Ok(());
        }
        if fs.exists(dst) && !force {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "File exists"));
        }
        if fs.exists(dst) {
            remove_dest(fs, dst)?;
        }
        return fs.symlink(&target, dst);
    }
    if md.is_dir() {
        if !recursive {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "-r not specified; omitting directory"));
        }
        return copy_dir(fs, src, dst, recursive, force, preserve, no_clobber, update);
    }
    copy_file(fs, src, dst, force, preserve, no_clobber, update)
}

fn copy_file(
    fs: &dyn wash_uucore::FileSystem,
    src: &Path,
    dst: &Path,
    force: bool,
    preserve: bool,
    no_clobber: bool,
    update: bool,
) -> io::Result<()> {
    let src_md = fs.metadata(src)?;
    if let Ok(dst_md) = fs.metadata(dst) {
        if no_clobber {
            return Ok(());
        }
        if update {
            if let (Some(st), Some(dt)) = (src_md.modified, dst_md.modified) {
                if st <= dt {
                    return Ok(());
                }
            }
        }
        if !force {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "File exists"));
        }
        remove_dest(fs, dst)?;
    }
    fs.copy_file(src, dst)?;
    if preserve {
        if let Some(mode) = src_md.mode {
            fs.set_permissions(dst, mode)?;
        }
    }
    Ok(())
}

fn copy_dir(
    fs: &dyn wash_uucore::FileSystem,
    src: &Path,
    dst: &Path,
    recursive: bool,
    force: bool,
    preserve: bool,
    no_clobber: bool,
    update: bool,
) -> io::Result<()> {
    if fs.metadata(dst).is_ok() {
        if no_clobber {
            return Ok(());
        }
    } else {
        fs.create_dir_all(dst)?;
    }
    let entries = fs.read_dir(src)?;
    for entry in entries {
        let child_src = src.join(&entry.name);
        let child_dst = dst.join(&entry.name);
        copy_node(fs, &child_src, &child_dst, recursive, force, preserve, no_clobber, update)?;
    }
    if preserve {
        if let Ok(md) = fs.metadata(src) {
            if let Some(mode) = md.mode {
                fs.set_permissions(dst, mode)?;
            }
        }
    }
    Ok(())
}

fn remove_dest(fs: &dyn wash_uucore::FileSystem, dst: &Path) -> io::Result<()> {
    match fs.symlink_metadata(dst) {
        Ok(md) if md.is_dir() => fs.remove_dir_all(dst),
        Ok(_) => fs.remove_file(dst),
        Err(_) => Ok(()),
    }
}

fn print_help(ctx: &mut ToolContext<'_>) -> io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: cp [OPTION]... [-T] SOURCE DEST\n\
         or:  cp [OPTION]... SOURCE... DIRECTORY\n\
Copy SOURCE to DEST, or multiple SOURCE(s) to DIRECTORY.\n\n\
  -f, --force           if an existing destination cannot be opened, remove it and try again\n\
  -i, --interactive     prompt before overwrite (ignored without a TTY)\n\
  -l, --link            hard link files instead of copying\n\
  -n, --no-clobber      do not overwrite an existing file\n\
  -p                    preserve mode and ownership\n\
  -r, --recursive       copy directories recursively\n\
  -s, --symbolic-link   make symbolic links instead of copying\n\
  -u, --update          copy only when SOURCE is newer than DEST or DEST missing\n\
  -v, --verbose         explain what is being done\n\
  -L, --dereference     always follow symbolic links in SOURCE\n\
  -P, --no-dereference  never follow symbolic links in SOURCE\n\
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
        let code = run_tool_code("cp", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
        (code, sout, serr)
    }

    fn p(path: &std::path::Path) -> &str {
        path.to_str().unwrap()
    }

    #[test]
    fn copies_file_contents() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::write(&src, "hello").unwrap();
        let (code, _, err) = run(&[p(&src), p(&dst)]);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "hello");
    }

    #[test]
    fn copies_into_directory() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.txt");
        let outdir = dir.path().join("out");
        std::fs::create_dir(&outdir).unwrap();
        std::fs::write(&src, "data").unwrap();
        assert_eq!(run(&[p(&src), p(&outdir)]).0, 0);
        assert_eq!(std::fs::read_to_string(outdir.join("src.txt")).unwrap(), "data");
    }

    #[test]
    fn recursive_copies_tree() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("tree");
        std::fs::create_dir_all(src.join("a/b")).unwrap();
        std::fs::write(src.join("a/b/file"), "deep").unwrap();
        let dst = dir.path().join("copy");
        let (code, _, err) = run(&["-r", p(&src), p(&dst)]);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        assert_eq!(std::fs::read_to_string(dst.join("a/b/file")).unwrap(), "deep");
    }

    #[test]
    fn refuses_directory_without_r() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("d");
        std::fs::create_dir(&src).unwrap();
        assert_eq!(run(&[p(&src), p(&dir.path().join("x"))]).0, 1);
    }

    #[test]
    fn no_clobber_keeps_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::write(&src, "new").unwrap();
        std::fs::write(&dst, "old").unwrap();
        assert_eq!(run(&["-n", p(&src), p(&dst)]).0, 0);
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "old");
    }

    #[test]
    fn without_force_existing_destination_is_error() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::write(&src, "new").unwrap();
        std::fs::write(&dst, "old").unwrap();
        assert_eq!(run(&[p(&src), p(&dst)]).0, 1);
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "old");
        assert_eq!(run(&["-f", p(&src), p(&dst)]).0, 0);
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "new");
    }

    #[test]
    fn multiple_sources_require_directory_target() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        let notdir = dir.path().join("target");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let (code, _, _) = run(&[p(&a), p(&b), p(&notdir)]);
        assert_eq!(code, 1);
    }

    #[test]
    fn verbose_reports_copy() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("s");
        let dst = dir.path().join("d");
        std::fs::write(&src, "x").unwrap();
        let (code, o, _) = run(&["-v", p(&src), p(&dst)]);
        assert_eq!(code, 0);
        assert!(String::from_utf8_lossy(&o).contains("->"));
    }
}
