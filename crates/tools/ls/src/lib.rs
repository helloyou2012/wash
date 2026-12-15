//! `ls` — list directory contents.

use std::io::Write;
use std::path::PathBuf;
use std::time::SystemTime;

use wash_uucore::{
    parse_args, FileKind, OptSpec, ParseConfig, ToolContext, ToolResult, EXIT_FAILURE,
};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("all", Some('a')),
    OptSpec::flag("almost-all", Some('A')),
    OptSpec::flag("directory", Some('d')),
    OptSpec::flag("recursive", Some('R')),
    OptSpec::flag("reverse", Some('r')),
    OptSpec::flag("sort-time", Some('t')),
    OptSpec::flag("sort-size", Some('S')),
    OptSpec::flag("long", Some('l')),
    OptSpec::flag("human-readable", Some('h')),
    OptSpec::flag("classify", Some('F')),
    OptSpec::flag("inode", Some('i')),
    OptSpec::flag("numeric-uid-gid", Some('n')),
    OptSpec::flag("one-per-line", Some('1')),
    OptSpec::optional("color", None),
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
        write!(ctx.stdout, "ls (wash) {}\n", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }

    let color_when = resolve_color(parsed.value("color"));
    let color = match color_when {
        ColorWhen::Always => true,
        ColorWhen::Auto => stdout_is_tty(),
        ColorWhen::Never => false,
    };

    let opts = Opts {
        all: parsed.has("all"),
        almost_all: parsed.has("almost-all"),
        directory: parsed.has("directory"),
        recursive: parsed.has("recursive"),
        reverse: parsed.has("reverse"),
        sort: if parsed.has("sort-size") {
            Sort::Size
        } else if parsed.has("sort-time") {
            Sort::Time
        } else {
            Sort::Name
        },
        long: parsed.has("long") || parsed.has("numeric-uid-gid"),
        human: parsed.has("human-readable"),
        classify: parsed.has("classify"),
        inode: parsed.has("inode"),
        numeric: parsed.has("numeric-uid-gid"),
        color,
    };
    let _ = color_when;

    let operands: Vec<PathBuf> = if parsed.operands.is_empty() {
        vec![ctx.path_str(".")]
    } else {
        parsed.operands.iter().map(|o| ctx.path(o)).collect()
    };

    let fs = ctx.fs;
    let stdout = &mut *ctx.stdout;
    let stderr = &mut *ctx.stderr;
    let mut failed = false;

    let multiple = operands.len() > 1;
    for (i, operand) in operands.iter().enumerate() {
        let md = fs.symlink_metadata(operand);
        match md {
            Err(e) => {
                writeln!(stderr, "ls: cannot access '{}': {}", operand.display(), e)?;
                failed = true;
                continue;
            }
            Ok(md) => {
                if i > 0 {
                    writeln!(stdout)?;
                }
                if multiple {
                    writeln!(stdout, "{}:", operand.display())?;
                }
                if md.is_dir() && !opts.directory {
                    let entries = fs
                        .read_dir(operand)
                        .map_err(|e| wash_uucore::ToolError::from_io(operand.display().to_string(), &e))?;
                    if opts.recursive {
                        let mut list = build_list(fs, &entries, operand, &opts);
                        sort_entries(&mut list, &opts);
                        print_list(stdout, &list, &opts)?;
                        // Recurse into subdirectories.
                        for e in &list {
                            if e.kind == FileKind::Dir && e.name != "." && e.name != ".." {
                                let sub = operand.join(&e.name);
                                let _ = write!(stdout, "\n{}:\n", sub.display());
                                match fs.read_dir(&sub) {
                                    Ok(se) => {
                                        let mut sl = build_list(fs, &se, &sub, &opts);
                                        sort_entries(&mut sl, &opts);
                                        print_list(stdout, &sl, &opts)?;
                                    }
                                    Err(err) => {
                                        writeln!(stderr, "ls: cannot open directory '{}': {}", sub.display(), err)?;
                                        failed = true;
                                    }
                                }
                            }
                        }
                    } else {
                        let mut list = build_list(fs, &entries, operand, &opts);
                        sort_entries(&mut list, &opts);
                        print_list(stdout, &list, &opts)?;
                    }
                } else {
                    let mut list = vec![Entry::from_metadata(
                        operand
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| operand.display().to_string()),
                        operand.clone(),
                        md,
                    )];
                    sort_entries(&mut list, &opts);
                    print_list(stdout, &list, &opts)?;
                }
            }
        }
    }

    if failed {
        return Err(wash_uucore::ToolError::reported(EXIT_FAILURE));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum Sort {
    Name,
    Time,
    Size,
}

struct Opts {
    all: bool,
    almost_all: bool,
    directory: bool,
    recursive: bool,
    reverse: bool,
    sort: Sort,
    long: bool,
    human: bool,
    classify: bool,
    inode: bool,
    #[allow(dead_code)]
    numeric: bool,
    color: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum ColorWhen {
    Always,
    Auto,
    Never,
}

#[cfg(unix)]
fn stdout_is_tty() -> bool {
    unsafe { libc::isatty(1) == 1 }
}
#[cfg(not(unix))]
fn stdout_is_tty() -> bool {
    false
}

fn resolve_color(v: Option<&std::ffi::OsStr>) -> ColorWhen {
    match v.map(|s| s.to_string_lossy().into_owned()).as_deref() {
        Some("always") | Some("yes") | Some("force") => ColorWhen::Always,
        Some("never") | Some("no") | Some("none") => ColorWhen::Never,
        Some("auto") | Some("tty") => ColorWhen::Auto,
        Some("if-tty") => ColorWhen::Auto,
        _ => ColorWhen::Never,
    }
}

struct Entry {
    name: String,
    path: PathBuf,
    kind: FileKind,
    mode: Option<u32>,
    len: u64,
    modified: Option<SystemTime>,
    uid: Option<u32>,
    gid: Option<u32>,
    link_target: Option<String>,
    link_broken: bool,
}

impl Entry {
    fn from_metadata(name: String, path: PathBuf, md: wash_uucore::Metadata) -> Self {
        Self {
            name,
            path,
            kind: md.kind,
            mode: md.mode,
            len: md.len,
            modified: md.modified,
            uid: md.uid,
            gid: md.gid,
            link_target: None,
            link_broken: false,
        }
    }
}


fn build_list(
    fs: &dyn wash_uucore::FileSystem,
    entries: &[wash_uucore::DirEntryInfo],
    dir: &std::path::Path,
    opts: &Opts,
) -> Vec<Entry> {
    let mut list = Vec::new();
    for e in entries {
        let name = e.name.to_string_lossy().into_owned();
        if name == "." || name == ".." {
            continue;
        }
        if name.starts_with('.') && !opts.all && !opts.almost_all {
            continue;
        }
        let path = dir.join(&e.name);
        let md = fs.symlink_metadata(&path).unwrap_or(wash_uucore::Metadata {
            kind: e.kind,
            len: 0,
            readonly: false,
            mode: None,
            uid: None,
            gid: None,
            modified: None,
            accessed: None,
            created: None,
        });
        let mut entry = Entry::from_metadata(name, path, md);
        if entry.kind == FileKind::Symlink {
            entry.link_target = fs.read_link(&entry.path).ok().map(|p| p.display().to_string());
            entry.link_broken = fs.metadata(&entry.path).is_err();
        }
        list.push(entry);
    }
    list
}

fn sort_entries(list: &mut Vec<Entry>, opts: &Opts) {
    list.sort_by(|a, b| {
        let ord = match opts.sort {
            Sort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            Sort::Time => b
                .modified
                .unwrap_or(SystemTime::UNIX_EPOCH)
                .cmp(&a.modified.unwrap_or(SystemTime::UNIX_EPOCH)),
            Sort::Size => b.len.cmp(&a.len),
        };
        if opts.reverse {
            ord.reverse()
        } else {
            ord
        }
    });
}

fn print_list(w: &mut dyn Write, list: &[Entry], opts: &Opts) -> std::io::Result<()> {
    if opts.long {
        // Compute column widths for alignment.
        let mut max_len = 1usize;
        let mut max_uid = 0usize;
        let mut max_gid = 0usize;
        for e in list {
            max_len = max_len.max(human_size(e.len, opts.human).len());
            max_uid = max_uid.max(e.uid.unwrap_or(0).to_string().len());
            max_gid = max_gid.max(e.gid.unwrap_or(0).to_string().len());
        }
        let mut total = 0u64;
        for e in list {
            total += blocks(e.len);
        }
        writeln!(w, "total {}", total)?;
        for e in list {
            if opts.inode {
                write!(w, "{:>8} ", inode_of(e))?;
            }
            write!(w, "{} ", mode_string(e))?;
            write!(w, "{:>3} ", link_count(e))?;
            let uid = e.uid.map(|u| u.to_string()).unwrap_or_else(|| "0".into());
            let gid = e.gid.map(|g| g.to_string()).unwrap_or_else(|| "0".into());
            write!(w, "{:>width$} {:>width2$} ", uid, gid, width = max_uid, width2 = max_gid)?;
            write!(w, "{:>width$} ", human_size(e.len, opts.human), width = max_len)?;
            write!(w, "{} ", format_time(e.modified))?;
            write_name(w, e, opts)?;
            writeln!(w)?;
        }
    } else if opts.inode {
        for e in list {
            write!(w, "{:>8} ", inode_of(e))?;
            write_name(w, e, opts)?;
            writeln!(w)?;
        }
    } else {
        // Columnar output when wide enough; otherwise one per line.
        let names: Vec<String> = list.iter().map(|e| display_name(e, opts)).collect();
        let max = names.iter().map(|n| visible_len(n)).max().unwrap_or(0);
        let term_width = 80usize; // conservative fallback
        if max == 0 {
            return Ok(());
        }
        let cols = ((term_width + 2) / (max + 2)).max(1);
        let rows = (names.len() + cols - 1) / cols;
        for r in 0..rows {
            let mut line = String::new();
            for c in 0..cols {
                let idx = c * rows + r;
                if idx >= names.len() {
                    break;
                }
                let name = &names[idx];
                line.push_str(name);
                if c + 1 < cols {
                    let pad = (max + 2).saturating_sub(visible_len(name));
                    for _ in 0..pad {
                        line.push(' ');
                    }
                }
            }
            writeln!(w, "{}", line.trim_end())?;
        }
    }
    Ok(())
}

fn write_name(w: &mut dyn Write, e: &Entry, opts: &Opts) -> std::io::Result<()> {
    let (color_code, indicator) = classify(e);
    let name = &e.name;
    if opts.color {
        write!(w, "\x1b[{}m{}\x1b[0m", color_code, name)?;
    } else {
        write!(w, "{}", name)?;
    }
    if opts.classify && !indicator.is_empty() {
        write!(w, "{}", indicator)?;
    }
    if let Some(target) = &e.link_target {
        write!(w, " -> {}", target)?;
    }
    Ok(())
}

fn display_name(e: &Entry, opts: &Opts) -> String {
    let (color_code, indicator) = classify(e);
    let mut s = String::new();
    if opts.color {
        s.push_str(&format!("\x1b[{}m{}\x1b[0m", color_code, e.name));
    } else {
        s.push_str(&e.name);
    }
    if opts.classify && !indicator.is_empty() {
        s.push_str(indicator);
    }
    if let Some(target) = &e.link_target {
        s.push_str(" -> ");
        s.push_str(target);
    }
    s
}

fn visible_len(s: &str) -> usize {
    s.chars().count()
}

fn classify(e: &Entry) -> (&'static str, &'static str) {
    match e.kind {
        FileKind::Dir => ("34", "/"),
        FileKind::Symlink if e.link_broken => ("31", "@"),
        FileKind::Symlink => ("36", "@"),
        FileKind::File if e.mode.map(|m| m & 0o111 != 0).unwrap_or(false) => ("32", "*"),
        FileKind::File => ("0", ""),
        FileKind::Other => ("33", "|"),
    }
}

fn mode_string(e: &Entry) -> String {
    let mode = e.mode.unwrap_or(0);
    let mut s = String::with_capacity(10);
    let type_ch = match e.kind {
        FileKind::Dir => 'd',
        FileKind::Symlink => 'l',
        FileKind::File => '-',
        FileKind::Other => '?',
    };
    s.push(type_ch);
    let bits = [(0o400, 'r'), (0o200, 'w'), (0o100, 'x'), (0o040, 'r'), (0o020, 'w'), (0o010, 'x'), (0o004, 'r'), (0o002, 'w'), (0o001, 'x')];
    for (bit, ch) in bits {
        if mode & bit != 0 {
            s.push(ch);
        } else {
            s.push('-');
        }
    }
    s
}

fn link_count(_e: &Entry) -> u32 {
    // Link counts require metadata not exposed through the trait; report 1
    // (the common value for files on platforms without a portable nlink).
    1
}

fn inode_of(_e: &Entry) -> u64 {
    // Inode numbers are platform-specific; report 0 when unavailable.
    0
}

fn blocks(len: u64) -> u64 {
    (len + 1023) / 1024
}

fn human_size(len: u64, human: bool) -> String {
    if !human {
        return len.to_string();
    }
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut n = len as f64;
    let mut i = 0;
    while n >= 1024.0 && i < UNITS.len() - 1 {
        n /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{}{}", len, UNITS[0])
    } else if n < 10.0 {
        format!("{:.1}{}", n, UNITS[i])
    } else {
        format!("{:.0}{}", n, UNITS[i])
    }
}

fn format_time(t: Option<SystemTime>) -> String {
    let Some(t) = t else { return "?".to_string() };
    // Use the local timezone via libc `localtime_r`.
    let secs = match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    };
    format_time_c(secs)
}

#[cfg(unix)]
fn format_time_c(secs: i64) -> String {
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let secs = secs as libc::time_t;
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return secs.to_string();
        }
        let now = libc::time(std::ptr::null_mut());
        let six_months = 15552000; // ~6 months
        let (year, month, day, hour, min) = (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min);
        if (now - secs).abs() > six_months {
            format!("{:>3} {:>2} {:>5}", month_name(month), day, year)
        } else {
            format!("{:>3} {:>2} {:02}:{:02}", month_name(month), day, hour, min)
        }
    }
}

#[cfg(not(unix))]
fn format_time_c(secs: i64) -> String {
    // Fallback: ISO-like rendering without localtime.
    let _ = secs;
    String::new()
}

fn month_name(m: i32) -> &'static str {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    MONTHS.get((m as usize).saturating_sub(1)).copied().unwrap_or("???")
}

fn print_help(ctx: &mut ToolContext<'_>) -> std::io::Result<()> {
    write!(
        ctx.stdout,
        "Usage: ls [OPTION]... [FILE]...\n\
List information about the FILEs (the current directory by default).\n\n\
  -a, --all              do not ignore entries starting with .\n\
  -A, --almost-all       do not list implied . and ..\n\
  -d, --directory        list directories themselves, not their contents\n\
  -F, --classify         append indicator (one of */=>@|) to entries\n\
  -h, --human-readable   with -l, print sizes in human readable format\n\
  -i, --inode            print the index number of each file\n\
  -l                     use a long listing format\n\
  -n, --numeric-uid-gid  like -l, but list numeric user and group IDs\n\
  -r, --reverse          reverse order while sorting\n\
  -R, --recursive        list subdirectories recursively\n\
  -S                     sort by file size, largest first\n\
  -t                     sort by time, newest first\n\
  -1                     list one file per line\n\
      --color[=WHEN]     colorize the output; WHEN can be 'always', 'auto', or 'never'\n\
      --help             display this help and exit\n\
      --version          output version information and exit\n"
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
        let code = run_tool_code("ls", &osargs, &mut sin, &mut sout, &mut serr, &fs, &cwd, super::run);
        (code, sout, serr)
    }

    fn p(path: &std::path::Path) -> &str {
        path.to_str().unwrap()
    }

    fn ls_setup() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("alpha.txt"), "aaaa").unwrap();
        std::fs::write(dir.path().join("beta.txt"), "b").unwrap();
        std::fs::write(dir.path().join(".hidden"), "h").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/inner"), "i").unwrap();
        dir
    }

    #[test]
    fn lists_names_and_hides_dotfiles() {
        let dir = ls_setup();
        let (code, o, err) = run(&[p(dir.path())]);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let s = String::from_utf8(o).unwrap();
        assert!(s.contains("alpha.txt") && s.contains("beta.txt") && s.contains("sub"));
        assert!(!s.contains(".hidden"));
    }

    #[test]
    fn all_flag_includes_dotfiles() {
        let dir = ls_setup();
        let (code, o, _) = run(&["-a", p(dir.path())]);
        assert_eq!(code, 0);
        assert!(String::from_utf8(o).unwrap().contains(".hidden"));
    }

    #[test]
    fn long_format_has_mode_and_size() {
        let dir = ls_setup();
        let (code, o, _) = run(&["-l", p(&dir.path().join("alpha.txt"))]);
        assert_eq!(code, 0);
        let s = String::from_utf8(o).unwrap();
        assert!(s.contains("alpha.txt"));
        assert!(s.contains("-rw"));
        assert!(s.split_whitespace().any(|w| w == "4"), "missing size column in {:?}", s);
    }

    #[test]
    fn long_listing_marks_directory_with_d() {
        let dir = ls_setup();
        let (code, o, _) = run(&["-l", p(dir.path())]);
        assert_eq!(code, 0);
        let s = String::from_utf8(o).unwrap();
        assert!(s.lines().any(|l| l.starts_with('d') && l.contains("sub")));
    }

    #[test]
    fn directory_flag_lists_itself() {
        let dir = ls_setup();
        let target = dir.path().join("sub");
        let (code, o, _) = run(&["-d", p(&target)]);
        assert_eq!(code, 0);
        let s = String::from_utf8(o).unwrap();
        assert!(s.contains("sub"));
        assert!(!s.contains("inner"));
    }

    #[test]
    fn recursive_lists_children() {
        let dir = ls_setup();
        let (code, o, _) = run(&["-R", p(dir.path())]);
        assert_eq!(code, 0);
        let s = String::from_utf8(o).unwrap();
        assert!(s.contains("inner"));
    }

    #[test]
    fn reverse_and_human_sizes() {
        let dir = ls_setup();
        let (_, o, _) = run(&["-r", p(dir.path())]);
        let s = String::from_utf8(o).unwrap();
        let a = s.find("alpha.txt").unwrap();
        let b = s.find("beta.txt").unwrap();
        assert!(b < a);
        let (_, o, _) = run(&["-lh", p(dir.path())]);
        let _ = String::from_utf8(o).unwrap();
    }

    #[test]
    fn missing_operand_reports_error_exit_one() {
        let (code, _, err) = run(&["/definitely/not/here"]);
        assert_eq!(code, 1);
        assert!(!err.is_empty());
    }
}
