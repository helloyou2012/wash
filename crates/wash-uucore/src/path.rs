//! Path dialect contract.
//!
//! MSYS2 rewrites arguments by *guessing* whether they look like paths. That
//! is convenient until it corrupts a regex, a URL, or an argument containing
//! spaces. wash instead uses a deterministic, per-subprocess contract:
//!
//! * [`PathDialect::Posix`] — a POSIX-layer child process (a wash tool or a
//!   bundled Unix utility). Arguments are passed through **verbatim**:
//!   `/tmp/foo` and `/dev/null` stay `/tmp/foo` and `/dev/null`. The tool
//!   itself maps them into the host namespace via [`resolve_cli_path`].
//! * [`PathDialect::Win32`] — a native Win32 child process (`cmd.exe`,
//!   `notepad.exe`, a Rust `x86_64-pc-windows-msvc` binary, ...). Unquoted
//!   POSIX path arguments are translated to `C:\...` form, and the **only**
//!   device translation is the exact token `/dev/null` → `nul`.
//! * Arguments that came from a quoted word are **never** rewritten in either
//!   dialect. The shell records quote provenance per argument and passes it
//!   to [`translate_arg`].
//!
//! Drive mapping is fixed and does not probe the filesystem:
//!
//! * `/c/...` and `/cygdrive/c/...` → `C:\...`
//! * everything else under the POSIX root (`/tmp/x`, `/usr/bin`) maps to
//!   `<root>\tmp\x`, `<root>\usr\bin`. `root` is `WASH_ROOT` if set, else
//!   `<SystemDrive>\wash` on Windows, else `C:\wash`.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Which path dialect a child process speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathDialect {
    /// POSIX-layer process: arguments are passed verbatim.
    Posix,
    /// Native Win32 process: unquoted POSIX paths are translated.
    Win32,
}

/// Deterministic mapping between the POSIX namespace and Win32 paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathMapping {
    /// Win32 directory that hosts `/` (e.g. `C:\wash`).
    pub root: String,
    /// Drive used when a Windows path is rendered as `/c/...` (used by the
    /// inverse mapping).
    pub default_drive: char,
}

impl PathMapping {
    pub fn new(root: impl Into<String>, default_drive: char) -> Self {
        let mut root = root.into().replace('/', "\\");
        while root.len() > 3 && root.ends_with('\\') {
            root.pop();
        }
        if root.len() == 2 && root.ends_with(':') {
            root.push('\\');
        }
        let default_drive = default_drive.to_ascii_uppercase();
        Self {
            root,
            default_drive,
        }
    }

    /// Mapping configured from the environment. Pure: never probes the
    /// filesystem, so callers get the same answer on any host.
    pub fn from_env() -> Self {
        let root = std::env::var("WASH_ROOT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| {
                let drive = std::env::var("SystemDrive")
                    .ok()
                    .and_then(|v| v.chars().next())
                    .filter(|c| c.is_ascii_alphabetic())
                    .unwrap_or('C');
                format!("{}:\\wash", drive.to_ascii_uppercase())
            });
        Self::new(root, 'C')
    }

    fn root_components(&self) -> (Option<char>, Vec<String>) {
        let mut comps = split_win_components(&self.root);
        // A root like "C:\wash" splits into ["C:", "wash"]; "C:\" into ["C:"].
        if let Some(first) = comps.first() {
            if is_drive_component(first) {
                let drive = first.chars().next();
                comps.remove(0);
                return (drive, comps);
            }
        }
        (None, comps)
    }
}

fn is_drive_component(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn split_win_components(s: &str) -> Vec<String> {
    s.split(['\\', '/'])
        .filter(|p| !p.is_empty())
        .map(|p| p.to_string())
        .collect()
}

/// Lexically normalize POSIX path components, preserving leading `/`/`..`.
fn normalize_posix(input: &str) -> (bool, Vec<String>) {
    let absolute = input.starts_with('/');
    let mut out: Vec<String> = Vec::new();
    for comp in input.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                if matches!(out.last().map(String::as_str), Some(p) if p != "..") {
                    out.pop();
                } else if !absolute {
                    out.push("..".into());
                }
            }
            other => out.push(other.to_string()),
        }
    }
    (absolute, out)
}

/// Translate a POSIX-style path into a Win32 path according to `mapping`.
///
/// Inputs that are not absolute POSIX paths are returned unchanged. The
/// result uses `\` separators. See the module docs for the exact rules.
pub fn posix_to_win32(input: &str, mapping: &PathMapping) -> String {
    if !input.starts_with('/') {
        return input.to_string();
    }
    let (_, mut comps) = normalize_posix(input);

    // `/cygdrive/c/...`
    if comps.first().map(String::as_str) == Some("cygdrive")
        && comps.get(1).map(|c| c.len() == 1 && c.as_bytes()[0].is_ascii_alphabetic()) == Some(true)
    {
        let drive = comps[1].to_ascii_uppercase();
        let rest = comps.split_off(2);
        return format_drive_path(drive.as_bytes()[0] as char, &rest);
    }

    // `/c/...`
    if let Some(first) = comps.first() {
        if first.len() == 1 && first.as_bytes()[0].is_ascii_alphabetic() {
            let drive = first.to_ascii_uppercase();
            let rest = comps.split_off(1);
            return format_drive_path(drive.as_bytes()[0] as char, &rest);
        }
    }

    // Root-relative path: `<root>\...`.
    let (drive, mut root_comps) = mapping.root_components();
    // Resolve `..` against the root components.
    for c in &comps {
        if c == ".." {
            // normalize_posix already removed internal ".."; any surviving
            // leading ".." is not possible for absolute paths.
            continue;
        }
        root_comps.push(c.clone());
    }
    let mut out = String::new();
    if let Some(d) = drive {
        out.push(d);
        out.push(':');
    }
    for c in &root_comps {
        out.push('\\');
        out.push_str(c);
    }
    if out.is_empty() {
        out.push('\\');
    }
    out
}

fn format_drive_path(drive: char, comps: &[String]) -> String {
    let mut out = String::new();
    out.push(drive);
    out.push(':');
    for c in comps {
        out.push('\\');
        out.push_str(c);
    }
    if out.len() == 2 {
        out.push('\\');
    }
    out
}

/// Inverse mapping: render a Win32 path in POSIX form. Used for environment
/// variables (`PWD`, `HOME`) exposed to POSIX-layer programs.
pub fn win32_to_posix(input: &str, mapping: &PathMapping) -> String {
    let mut comps = split_win_components(input);
    if comps.is_empty() {
        return input.to_string();
    }
    let mut drive = None;
    if is_drive_component(&comps[0]) {
        drive = comps.remove(0).chars().next();
    }
    // UNC path (`\\server\share`): leave untouched.
    if input.starts_with("\\\\") || input.starts_with("//") {
        return input.replace('\\', "/");
    }
    let (root_drive, root_comps) = mapping.root_components();
    if let (Some(d), Some(rd)) = (drive, root_drive) {
        if d.eq_ignore_ascii_case(&rd)
            && comps.len() >= root_comps.len()
            && comps
                .iter()
                .zip(root_comps.iter())
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            let rest = &comps[root_comps.len()..];
            if rest.is_empty() {
                return "/".to_string();
            }
            return format!("/{}", rest.join("/"));
        }
    }
    // Drive path: `C:\Users\x` → `/c/Users/x`.
    let mut out = String::new();
    if let Some(d) = drive {
        out.push('/');
        out.push(d.to_ascii_lowercase());
    }
    for c in &comps {
        out.push('/');
        out.push_str(c);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

/// True if `arg` is a single POSIX-looking absolute path token that a Win32
/// child would need translated. Device tokens are handled by `translate_arg`.
fn looks_like_posix_path(arg: &str) -> bool {
    arg.starts_with('/') && arg.len() > 1
}

/// Translate one argument for a child process speaking `dialect`.
///
/// `quoted` is the shell's quote provenance for the argument: when true the
/// argument is returned verbatim no matter what it looks like.
pub fn translate_arg(arg: &OsStr, dialect: PathDialect, quoted: bool) -> OsString {
    if dialect == PathDialect::Posix || quoted {
        return arg.to_os_string();
    }
    let Some(text) = arg.to_str() else {
        return arg.to_os_string();
    };
    if text == "/dev/null" {
        return OsString::from("nul");
    }
    if looks_like_posix_path(text) {
        return OsString::from(posix_to_win32(text, &PathMapping::from_env()));
    }
    arg.to_os_string()
}

/// Translate a batch of arguments carrying per-argument quote provenance.
pub fn translate_args(args: &[(OsString, bool)], dialect: PathDialect) -> Vec<OsString> {
    args.iter()
        .map(|(a, quoted)| translate_arg(a, dialect, *quoted))
        .collect()
}

/// Decide the dialect for a program path/name. Programs under the wash POSIX
/// root or installed from the bundled toolset are POSIX-layer; everything
/// else is treated as native Win32.
pub fn dialect_for_program(program: &OsStr) -> PathDialect {
    let Some(text) = program.to_str() else {
        return PathDialect::Win32;
    };
    let lower = text.to_ascii_lowercase();
    let posix_layer = [
        "wash-tool-", "echo", "printf", "cat", "cp", "mv", "rm", "mkdir", "touch", "ls", "grep",
        "sed", "awk", "cut", "sort", "uniq", "wc", "tr", "head", "tail", "ps", "kill", "sleep",
        "env", "which",
    ];
    let base = lower
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(&lower)
        .trim_end_matches(".exe");
    if posix_layer.contains(&base) {
        return PathDialect::Posix;
    }
    if lower.starts_with("/usr/") || lower.starts_with("/bin/") || lower.starts_with("/tmp/") {
        return PathDialect::Posix;
    }
    PathDialect::Win32
}


/// Search `PATH` for an executable named `program`.
///
/// * `program` containing a path separator is resolved directly against
///   `cwd` and returned if it names an existing regular file (following
///   symlinks).
/// * Otherwise each `PATH` element (split on `;` on Windows, `:` elsewhere)
///   is tried in order; an empty element means the current directory.
/// * On Windows, when `program` has no extension, each extension in
///   `PATHEXT` (default `.COM;.EXE;.BAT;.CMD`) is appended in order.
/// * On Unix a candidate must have at least one execute bit set.
///
/// Returns the path of the first match. Pure with respect to `fs`: it never
/// consults the host environment itself.
pub fn find_in_path(
    program: &OsStr,
    path_var: Option<&OsStr>,
    pathext_var: Option<&OsStr>,
    cwd: &Path,
    fs: &dyn crate::fs::FileSystem,
) -> Option<PathBuf> {
    let Some(prog) = program.to_str() else {
        return None;
    };
    if prog.is_empty() {
        return None;
    }
    let has_sep = prog.contains('/') || (cfg!(windows) && prog.contains('\\'));
    let is_executable = |p: &Path| -> bool {
        let Ok(md) = fs.metadata(p) else {
            return false;
        };
        if !md.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            md.mode.map(|m| m & 0o111 != 0).unwrap_or(true)
        }
        #[cfg(not(unix))]
        {
            let _ = &md;
            true
        }
    };
    let with_extensions = |base: PathBuf, out: &mut Vec<PathBuf>| {
        #[cfg(windows)]
        {
            let has_ext = base.extension().is_some();
            if !has_ext {
                let exts = pathext_var
                    .and_then(|v| v.to_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
                let mut any = false;
                for ext in exts.split(';').filter(|e| !e.is_empty()) {
                    any = true;
                    let mut s = base.as_os_str().to_os_string();
                    s.push(ext);
                    out.push(PathBuf::from(s));
                }
                if !any {
                    out.push(base);
                }
                return;
            }
        }
        #[cfg(not(windows))]
        {
            let _ = pathext_var;
        }
        out.push(base);
    };
    if has_sep {
        let base = if Path::new(prog).is_absolute() {
            PathBuf::from(prog)
        } else {
            cwd.join(prog)
        };
        let mut candidates = Vec::new();
        with_extensions(base, &mut candidates);
        return candidates.into_iter().find(|p| is_executable(p));
    }
    let sep = if cfg!(windows) { ';' } else { ':' };
    let path_var = path_var?;
    let path_str = path_var.to_string_lossy();
    for dir in path_str.split(sep) {
        let base_dir = if dir.is_empty() {
            cwd.to_path_buf()
        } else {
            PathBuf::from(resolve_cli_path(Path::new(dir)))
        };
        let base_dir = if base_dir.is_absolute() {
            base_dir
        } else {
            cwd.join(base_dir)
        };
        let mut candidates = Vec::new();
        with_extensions(base_dir.join(prog), &mut candidates);
        if let Some(found) = candidates.into_iter().find(|p| is_executable(p)) {
            return Some(found);
        }
    }
    None
}

/// Map a CLI-supplied path into the host namespace.
///
/// * On Unix this is the identity.
/// * On Windows a path starting with `/` (POSIX absolute, including drive
///   forms like `/c/...`) is translated with [`posix_to_win32`]; `/dev/null`
///   becomes `nul`. Relative paths are returned unchanged.
pub fn resolve_cli_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if text == "/dev/null" {
                return PathBuf::from("nul");
            }
            if text.starts_with('/') {
                let mapped = posix_to_win32(text, &PathMapping::from_env());
                return PathBuf::from(mapped);
            }
        }
        path.to_path_buf()
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping() -> PathMapping {
        PathMapping::new("C:\\wash", 'C')
    }

    #[test]
    fn drive_paths() {
        let m = mapping();
        assert_eq!(posix_to_win32("/c/Users/alice/file.txt", &m), "C:\\Users\\alice\\file.txt");
        assert_eq!(posix_to_win32("/D/data", &m), "D:\\data");
        assert_eq!(posix_to_win32("/cygdrive/c/Windows", &m), "C:\\Windows");
        assert_eq!(posix_to_win32("/c", &m), "C:\\");
        assert_eq!(posix_to_win32("/c/", &m), "C:\\");
    }

    #[test]
    fn root_relative_paths() {
        let m = mapping();
        assert_eq!(posix_to_win32("/tmp/x", &m), "C:\\wash\\tmp\\x");
        assert_eq!(posix_to_win32("/usr/bin/sh", &m), "C:\\wash\\usr\\bin\\sh");
        assert_eq!(posix_to_win32("/", &m), "C:\\wash");
        assert_eq!(posix_to_win32("/tmp//a/./b/../c", &m), "C:\\wash\\tmp\\a\\c");
        let root = PathMapping::new("D:\\", 'D');
        assert_eq!(posix_to_win32("/tmp", &root), "D:\\tmp");
        let rel = PathMapping::new("sandbox\\root", 'C');
        assert_eq!(posix_to_win32("/tmp", &rel), "\\sandbox\\root\\tmp");
    }

    #[test]
    fn non_absolute_arguments_are_untouched() {
        let m = mapping();
        assert_eq!(posix_to_win32("relative/path", &m), "relative/path");
        assert_eq!(posix_to_win32("-v", &m), "-v");
        assert_eq!(posix_to_win32("", &m), "");
        assert_eq!(posix_to_win32("s/foo/bar/", &m), "s/foo/bar/");
    }

    #[test]
    fn inverse_mapping() {
        let m = mapping();
        assert_eq!(win32_to_posix("C:\\Users\\alice", &m), "/c/Users/alice");
        assert_eq!(win32_to_posix("C:\\wash\\tmp\\x", &m), "/tmp/x");
        assert_eq!(win32_to_posix("C:\\wash", &m), "/");
        assert_eq!(win32_to_posix("D:\\data\\x", &m), "/d/data/x");
        assert_eq!(win32_to_posix("C:\\", &m), "/c");
    }

    #[test]
    fn translation_contract() {
        let os = |s: &str| OsString::from(s);
        // POSIX layer: verbatim, unquoted or quoted.
        assert_eq!(translate_arg(&os("/dev/null"), PathDialect::Posix, false), os("/dev/null"));
        assert_eq!(translate_arg(&os("/tmp/x"), PathDialect::Posix, false), os("/tmp/x"));
        // Win32 layer: only unquoted args are rewritten.
        assert_eq!(translate_arg(&os("/dev/null"), PathDialect::Win32, false), os("nul"));
        assert_eq!(translate_arg(&os("/dev/null"), PathDialect::Win32, true), os("/dev/null"));
        assert_eq!(
            translate_arg(&os("/c/Windows/notepad.exe"), PathDialect::Win32, false),
            os("C:\\Windows\\notepad.exe")
        );
        // Quoted POSIX path stays untouched.
        assert_eq!(
            translate_arg(&os("/tmp/my file"), PathDialect::Win32, true),
            os("/tmp/my file")
        );
        // Non-path arguments are never rewritten.
        for a in ["https://example.com/a", "a/b", "s/a/b/", "C:\\already\\win", "-flag"] {
            assert_eq!(translate_arg(&os(a), PathDialect::Win32, false), os(a), "{}", a);
        }
        // A drive-form path is translated even though it is not a "device".
        assert_eq!(
            translate_arg(&os("/tmp/a b"), PathDialect::Win32, false),
            os("C:\\wash\\tmp\\a b")
        );
        // Non-UTF-8 arguments pass through.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let weird = OsString::from_vec(vec![b'/', 0xff, 0xfe]);
            assert_eq!(translate_arg(&weird, PathDialect::Win32, false), weird);
        }
    }

    #[test]
    fn program_dialects() {
        assert_eq!(dialect_for_program(OsStr::new("/usr/bin/cat")), PathDialect::Posix);
        assert_eq!(dialect_for_program(OsStr::new("C:\\wash\\bin\\grep.exe")), PathDialect::Posix);
        assert_eq!(dialect_for_program(OsStr::new("C:\\Windows\\System32\\cmd.exe")), PathDialect::Win32);
        assert_eq!(dialect_for_program(OsStr::new("notepad")), PathDialect::Win32);
    }

    #[test]
    fn find_in_path_respects_order_and_execute_bit() {
        use crate::fs::{FileSystem, RealFs};
        let dir = tempfile::tempdir().unwrap();
        let fs = RealFs::new();
        let bin1 = dir.path().join("bin1");
        let bin2 = dir.path().join("bin2");
        fs.create_dir_all(&bin1).unwrap();
        fs.create_dir_all(&bin2).unwrap();

        // Windows resolves executables through PATHEXT, so the fixture uses an
        // .EXE suffix there; Unix uses a bare file with the execute bit set.
        let exe_name = if cfg!(windows) { "tool.EXE" } else { "tool" };
        let f1 = bin1.join(exe_name);
        let f2 = bin2.join(exe_name);
        std::fs::write(&f1, "#!/bin/sh\n").unwrap();
        std::fs::write(&f2, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            let plain = bin2.join("data");
            std::fs::write(&plain, "x").unwrap();
            fs.set_permissions(&f1, 0o755).unwrap();
            fs.set_permissions(&f2, 0o755).unwrap();
            fs.set_permissions(&plain, 0o644).unwrap();
            let sep = ':';
            let path_var = std::ffi::OsString::from(format!(
                "{}{}{}",
                bin1.display(),
                sep,
                bin2.display()
            ));
            let found = find_in_path(
                std::ffi::OsStr::new("tool"),
                Some(&path_var),
                None,
                dir.path(),
                &fs,
            );
            assert_eq!(found, Some(f1.clone()));
            assert_eq!(
                find_in_path(
                    std::ffi::OsStr::new("data"),
                    Some(&path_var),
                    None,
                    dir.path(),
                    &fs
                ),
                None
            );
            assert_eq!(
                find_in_path(
                    std::ffi::OsStr::new("missing"),
                    Some(&path_var),
                    None,
                    dir.path(),
                    &fs
                ),
                None
            );
        }
        #[cfg(windows)]
        {
            let sep = ';';
            let path_var = std::ffi::OsString::from(format!(
                "{}{}{}",
                bin1.display(),
                sep,
                bin2.display()
            ));
            // No extension in the request: PATHEXT (.EXE) is appended.
            let found = find_in_path(
                std::ffi::OsStr::new("tool"),
                Some(&path_var),
                None,
                dir.path(),
                &fs,
            );
            assert_eq!(found, Some(f1.clone()));
            assert_eq!(
                find_in_path(
                    std::ffi::OsStr::new("missing"),
                    Some(&path_var),
                    None,
                    dir.path(),
                    &fs
                ),
                None
            );
        }
        // Program with a path separator resolves relative to cwd (no PATH
        // lookup, so the exact file name is required).
        let rel = Path::new("bin2").join(exe_name);
        assert_eq!(
            find_in_path(rel.as_os_str(), None, None, dir.path(), &fs),
            Some(f2)
        );
    }
}
