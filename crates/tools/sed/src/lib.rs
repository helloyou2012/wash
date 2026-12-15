//! `sed` — stream editor.
//!
//! A self-contained implementation of POSIX `sed` with the commonly used GNU
//! extensions. The crate is split into:
//!
//! * [`script`] — regex translation (POSIX BRE/ERE → `regex`), the command
//!   AST and the script parser;
//! * [`engine`] — streaming input with two-record lookahead, address/range
//!   matching and the command interpreter;
//! * this module — command-line parsing, file handling (including `-i`) and
//!   the [`run`] entry point shared by the standalone binary and the shell
//!   builtin bridge.
//!
//! Known limitations: back-references inside patterns are rejected (the
//! `regex` crate does not support them), `e` is not implemented, and regexes
//! operate on bytes with ASCII classes (`.` matches any byte except `\n`).

pub mod engine;
pub mod script;

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use wash_uucore::{
    parse_args, resolve_cli_path, FileSystem, OptSpec, ParseConfig, ToolContext, ToolError,
    ToolResult,
};

use engine::{ExecOptions, InputSpec};
use script::parse_script;

const SPECS: &[OptSpec] = &[
    OptSpec::flag("quiet", Some('n')),
    OptSpec::flag("silent", None),
    OptSpec::value("expression", Some('e')),
    OptSpec::value("file", Some('f')),
    OptSpec::flag("extended-regexp", Some('E')),
    OptSpec::flag("regexp-extended", Some('r')),
    OptSpec::optional("in-place", Some('i')),
    OptSpec::flag("separate", Some('s')),
    OptSpec::flag("null-data", Some('z')),
    OptSpec::flag("unbuffered", Some('u')),
    OptSpec::value("line-length", Some('l')),
    OptSpec::flag("debug", None),
    OptSpec::flag("posix", None),
    OptSpec::flag("follow-symlinks", None),
    OptSpec::flag("sandbox", None),
    OptSpec::flag("help", None),
    OptSpec::flag("version", None),
];

/// Entry point used by the standalone binary and the shell bridge.
pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let code = run_cli_impl(
        &ctx.args,
        ctx.stdin,
        ctx.stdout,
        ctx.stderr,
        ctx.fs,
        &ctx.cwd,
    );
    if code == 0 {
        Ok(())
    } else {
        Err(ToolError::reported(code))
    }
}

/// Run sed with explicit streams and filesystem. Returns the exit code.
/// All diagnostics are written to `stderr`.
pub fn run_cli_impl(
    args: &[OsString],
    stdin: &mut dyn Read,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    fs: &dyn FileSystem,
    cwd: &Path,
) -> i32 {
    let parsed = match parse_args(args, SPECS, ParseConfig::default()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(stderr, "sed: {}", e);
            let _ = writeln!(stderr, "Usage: sed [OPTION]... {{SCRIPT|IPCOMMAND-FILE}} [input-file]...");
            return 2;
        }
    };

    if parsed.has("help") {
        let _ = write!(stdout, "{}", HELP);
        return 0;
    }
    if parsed.has("version") {
        let _ = writeln!(stdout, "sed (wash) {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if parsed.has("debug") {
        let _ = writeln!(stderr, "sed: --debug is not supported");
        return 2;
    }

    let quiet = parsed.has("quiet") || parsed.has("silent") || parsed.has("silent");
    let separate = parsed.has("separate");
    let zero = parsed.has("null-data");
    let extended = parsed.has("extended-regexp") || parsed.has("regexp-extended");
    let in_place = parsed.has("in-place");
    let follow_symlinks = parsed.has("follow-symlinks");
    let suffix: Option<OsString> = parsed.value("in-place").map(|s| s.to_os_string());

    let list_width = match parsed.value("line-length") {
        Some(v) => match v.to_string_lossy().parse::<usize>() {
            Ok(n) => n,
            Err(_) => {
                let _ = writeln!(stderr, "sed: invalid line length: {}", v.to_string_lossy());
                return 2;
            }
        },
        None => 70,
    };

    // Assemble the script from -e/-f options in command-line order.
    let mut script_bytes: Vec<u8> = Vec::new();
    let mut got_script = false;
    let mut script_error = false;
    for opt in &parsed.opts {
        match opt.long {
            "expression" => {
                if got_script {
                    script_bytes.push(b'\n');
                }
                got_script = true;
                if let Some(v) = &opt.value {
                    script_bytes.extend_from_slice(os_bytes(v).as_slice());
                }
            }
            "file" => {
                if got_script {
                    script_bytes.push(b'\n');
                }
                got_script = true;
                let name = opt.value.as_ref().map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
                let mut data = Vec::new();
                if name == "-" {
                    if stdin.read_to_end(&mut data).is_err() {
                        script_error = true;
                        break;
                    }
                } else {
                    let path = resolve_cli_path(&cwd.join(&name));
                    match fs.open_read(&path) {
                        Ok(mut f) => {
                            if f.read_to_end(&mut data).is_err() {
                                let _ = writeln!(stderr, "sed: couldn't open file {}: read error", name);
                                script_error = true;
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = writeln!(stderr, "sed: couldn't open file {}: {}", name, e);
                            script_error = true;
                            break;
                        }
                    }
                }
                script_bytes.extend_from_slice(&data);
            }
            _ => {}
        }
    }
    if script_error {
        return 2;
    }

    let operands: Vec<OsString> = parsed.operands.clone();
    let file_operands: &[OsString] = if got_script {
        &operands
    } else {
        if operands.is_empty() {
            let _ = writeln!(stderr, "sed: missing command");
            let _ = writeln!(stderr, "Usage: sed [OPTION]... {{SCRIPT|IPCOMMAND-FILE}} [input-file]...");
            return 2;
        }
        script_bytes.extend_from_slice(&os_bytes(&operands[0]));
        &operands[1..]
    };

    let script = match parse_script(&script_bytes, extended) {
        Ok(s) => s,
        Err(msg) => {
            let _ = writeln!(stderr, "sed: {}", msg);
            return 1;
        }
    };
    let quiet = quiet || script.quiet;

    if in_place {
        if file_operands.is_empty() {
            let _ = writeln!(stderr, "sed: no input files while in-place editing");
            return 2;
        }
        return run_in_place(
            &script,
            file_operands,
            quiet,
            zero,
            list_width,
            suffix,
            follow_symlinks,
            stdin,
            stderr,
            fs,
            cwd,
        );
    }

    let inputs: Vec<InputSpec> = if file_operands.is_empty() {
        vec![InputSpec {
            display: "-".to_string(),
            path: None,
        }]
    } else {
        file_operands
            .iter()
            .map(|o| {
                let name = o.to_string_lossy().into_owned();
                if name == "-" {
                    InputSpec {
                        display: "-".to_string(),
                        path: None,
                    }
                } else {
                    InputSpec {
                        display: name,
                        path: Some(resolve_cli_path(&cwd.join(o))),
                    }
                }
            })
            .collect()
    };
    let opts = ExecOptions {
        quiet,
        separate,
        zero,
        list_width,
        cwd: cwd.to_path_buf(),
    };
    engine::run_script(&script, inputs, &opts, stdin, stdout, stderr, fs)
}

#[allow(clippy::too_many_arguments)]
fn run_in_place(
    script: &script::Script,
    files: &[OsString],
    quiet: bool,
    zero: bool,
    list_width: usize,
    suffix: Option<OsString>,
    follow_symlinks: bool,
    stdin: &mut dyn Read,
    stderr: &mut dyn Write,
    fs: &dyn FileSystem,
    cwd: &Path,
) -> i32 {
    let mut final_code = 0i32;
    let pid = std::process::id();
    let mut seq = 0u64;
    for file in files {
        let name = file.to_string_lossy().into_owned();
        if name == "-" {
            let _ = writeln!(stderr, "sed: can't read -: No such file or directory");
            final_code = 2;
            continue;
        }
        let path = resolve_cli_path(&cwd.join(file));
        // With --follow-symlinks, edit the symlink target and leave the link
        // itself in place.
        let path = if follow_symlinks && matches!(fs.symlink_metadata(&path).map(|m| m.kind), Ok(wash_uucore::FileKind::Symlink)) {
            match fs.read_link(&path) {
                Ok(target) => {
                    let abs = if target.is_absolute() {
                        target
                    } else {
                        path.parent().map(|p| p.join(&target)).unwrap_or(target)
                    };
                    fs.canonicalize(&abs).unwrap_or(abs)
                }
                Err(e) => {
                    let _ = writeln!(stderr, "sed: can't read {}: {}", name, e);
                    final_code = 2;
                    continue;
                }
            }
        } else {
            path
        };
        let parent = path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        let base = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into());

        // Pick a unique temporary file name in the same directory.
        let temp_path = loop {
            seq += 1;
            let candidate = parent.join(format!(".{}.washi{}.{}.tmp", base, pid, seq));
            if !fs.exists(&candidate) {
                break candidate;
            }
        };

        let mut temp_writer = match fs.open_write(&temp_path, false, true, true) {
            Ok(w) => w,
            Err(e) => {
                let _ = writeln!(stderr, "sed: couldn't open temporary file {}: {}", temp_path.display(), e);
                final_code = 2;
                continue;
            }
        };

        let inputs = vec![InputSpec {
            display: name.clone(),
            path: Some(path.clone()),
        }];
        let opts = ExecOptions {
            quiet,
            separate: true,
            zero,
            list_width,
            cwd: cwd.to_path_buf(),
        };
        let code = engine::run_script(
            script,
            inputs,
            &opts,
            stdin,
            &mut *temp_writer,
            stderr,
            fs,
        );
        let _ = temp_writer.flush();
        drop(temp_writer);

        if code == 2 || code == 1 {
            let _ = fs.remove_file(&temp_path);
            if code > final_code {
                final_code = code;
            }
            continue;
        }
        if code > final_code {
            final_code = code;
        }

        // Preserve the original permission bits on the replacement.
        if let Ok(md) = fs.metadata(&path) {
            if let Some(mode) = md.mode {
                let _ = fs.set_permissions(&temp_path, mode);
            }
        }

        match &suffix {
            Some(suf) if !suf.is_empty() => {
                let mut backup_os = path.as_os_str().to_os_string();
                backup_os.push(suf);
                let backup = PathBuf::from(backup_os);
                if fs.exists(&backup) {
                    let _ = fs.remove_file(&backup);
                }
                if let Err(e) = fs.rename(&path, &backup) {
                    let _ = writeln!(
                        stderr,
                        "sed: cannot rename {}: {}",
                        path.display(),
                        e
                    );
                    let _ = fs.remove_file(&temp_path);
                    final_code = final_code.max(1);
                    continue;
                }
                if let Err(e) = fs.rename(&temp_path, &path) {
                    let _ = writeln!(
                        stderr,
                        "sed: cannot rename {}: {}",
                        temp_path.display(),
                        e
                    );
                    let _ = fs.remove_file(&temp_path);
                    final_code = final_code.max(1);
                    continue;
                }
            }
            _ => {
                if let Err(_e) = fs.rename(&temp_path, &path) {
                    // On platforms where rename does not replace an existing
                    // file, remove the target and retry once.
                    let _ = fs.remove_file(&path);
                    if let Err(e2) = fs.rename(&temp_path, &path) {
                        let _ = writeln!(
                            stderr,
                            "sed: cannot rename {}: {}",
                            temp_path.display(),
                            e2
                        );
                        let _ = fs.remove_file(&temp_path);
                        final_code = final_code.max(1);
                        continue;
                    }
                }
            }
        }
    }
    final_code
}

/// Raw bytes of an `OsString` (lossy on non-Unix hosts).
fn os_bytes(s: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        s.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        s.to_string_lossy().as_bytes().to_vec()
    }
}

const HELP: &str = "\
Usage: sed [OPTION]... {script-only-if-no-other-script} [input-file]...

  -n, --quiet, --silent
                 suppress automatic printing of pattern space
  -e script, --expression=script
                 add the script to the commands to be executed
  -f script-file, --file=script-file
                 add the contents of script-file to the commands to be executed
  -i[SUFFIX], --in-place[=SUFFIX]
                 edit files in place (makes backup if SUFFIX supplied)
  -l N, --line-length=N
                 specify the desired line-wrap length for the `l' command
  -E, -r, --regexp-extended
                 use extended regular expressions in the script
  -s, --separate
                 consider files as separate rather than as a single continuous
                 long stream
  -u, --unbuffered
                 load minimal amounts of data from the input files
  -z, --null-data
                 separate lines by NUL characters
      --posix    disable all GNU extensions
      --help     display this help and exit
      --version  output version information and exit

If no -e, --expression, -f, or --file option is given, then the first
non-option argument is taken as the sed script to interpret. All remaining
arguments are names of input files; if no input files are specified, then the
standard input is read.
";

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use wash_uucore::RealFs;

    fn run(args: &[&str], input: &[u8], cwd: &Path) -> (i32, String, String) {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut stdin = std::io::Cursor::new(input.to_vec());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run_cli_impl(&args, &mut stdin, &mut out, &mut err, &RealFs, cwd);
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    fn sed(args: &[&str], input: &str) -> (i32, String, String) {
        let dir = tempfile::tempdir().unwrap();
        run(args, input.as_bytes(), dir.path())
    }

    #[test]
    fn substitute_basic_and_global() {
        let (c, o, _) = sed(&["s/foo/bar/"], "foo foo\n");
        assert_eq!((c, o.as_str()), (0, "bar foo\n"));
        let (_, o, _) = sed(&["s/foo/bar/g"], "foo foo\n");
        assert_eq!(o, "bar bar\n");
        let (_, o, _) = sed(&["s/o/0/2"], "foo boo\n");
        assert_eq!(o, "fo0 boo\n");
        let (_, o, _) = sed(&["s/o/0/2g"], "foooo boo\n");
        assert_eq!(o, "fo000 b00\n");
    }

    #[test]
    fn substitute_captures_and_whole_match() {
        let (_, o, _) = sed(&["s/\\([a-z]*\\) \\([0-9]*\\)/\\2:\\1/"], "abc 123\n");
        assert_eq!(o, "123:abc\n");
        let (_, o, _) = sed(&["s/[a-z][a-z]*/<&>/g"], "one two\n");
        assert_eq!(o, "<one> <two>\n");
        let (_, o, _) = sed(&["s/foo/a\\/b\\&c/"], "foo\n");
        assert_eq!(o, "a/b&c\n");
        // ERE with groups
        let (_, o, _) = sed(&["-E", "s/([a-z]+)-([0-9]+)/\\2_\\1/"], "abc-42\n");
        assert_eq!(o, "42_abc\n");
    }

    #[test]
    fn substitute_alternate_delimiter_and_flags() {
        let (_, o, _) = sed(&["s|/usr/local|/opt|"], "/usr/local/bin\n");
        assert_eq!(o, "/opt/bin\n");
        let (_, o, _) = sed(&["s#a/b#c#"], "a/b\n");
        assert_eq!(o, "c\n");
        let (_, o, _) = sed(&["-n", "s/foo/bar/p"], "foo\nfoo\n");
        assert_eq!(o, "bar\nbar\n");
        let (_, o, _) = sed(&["s/ABC/xyz/I"], "abc\n");
        assert_eq!(o, "xyz\n");
    }

    #[test]
    fn substitute_empty_matches() {
        let (_, o, _) = sed(&["s/x*/-/g"], "abc\n");
        assert_eq!(o, "-a-b-c-\n");
        let (_, o, _) = sed(&["s/a*/X/g"], "aaa\n");
        assert_eq!(o, "X\n");
        let (_, o, _) = sed(&["s/a*/X/g"], "abc\n");
        assert_eq!(o, "XbXcX\n");
        let (_, o, _) = sed(&["s/^/> /"], "a\n");
        assert_eq!(o, "> a\n");
        let (_, o, _) = sed(&["s/$/./"], "a\n");
        assert_eq!(o, "a.\n");
    }

    #[test]
    fn bre_vs_ere() {
        // In BRE, + and ? and | and () are literal unless escaped.
        let (_, o, _) = sed(&["s/a+b/X/"], "a+b aaaab\n");
        assert_eq!(o, "X aaaab\n");
        let (_, o, _) = sed(&["s/a\\+b/X/"], "a+b aaaab\n");
        assert_eq!(o, "a+b X\n");
        let (_, o, _) = sed(&["-E", "s/a+b/X/"], "a+b aaaab\n");
        assert_eq!(o, "a+b X\n");
        let (_, o, _) = sed(&["-E", "s/a\\+b/X/"], "a+b aaaab\n");
        assert_eq!(o, "X aaaab\n");
        let (_, o, _) = sed(&["s/\\<cat\\>/dog/"], "cat catalog\n");
        assert_eq!(o, "dog catalog\n");
    }

    #[test]
    fn addresses_line_regex_range() {
        let input = "one\ntwo\nthree\nfour\nfive\n";
        let (_, o, _) = sed(&["2d"], input);
        assert_eq!(o, "one\nthree\nfour\nfive\n");
        let (_, o, _) = sed(&["/three/d"], input);
        assert_eq!(o, "one\ntwo\nfour\nfive\n");
        let (_, o, _) = sed(&["2,4d"], input);
        assert_eq!(o, "one\nfive\n");
        let (_, o, _) = sed(&["/two/,/four/d"], input);
        assert_eq!(o, "one\nfive\n");
        // The end regex of a range is not tested against the line that
        // started the range, so this range runs to EOF.
        let (_, o, _) = sed(&["/two/,/two/d"], input);
        assert_eq!(o, "one\n");
        // End regex is not tested on the starting line (line 2), and "two"
        // never occurs again, so everything from line 2 is deleted.
        let (_, o, _) = sed(&["2,/two/d"], input);
        assert_eq!(o, "one\n");
        let (_, o, _) = sed(&["$d"], input);
        assert_eq!(o, "one\ntwo\nthree\nfour\n");
        let (_, o, _) = sed(&["2,$d"], input);
        assert_eq!(o, "one\n");
        let (_, o, _) = sed(&["2,/one/d"], input);
        assert_eq!(o, "one\n");
    }

    #[test]
    fn gnu_step_plus_and_zero_ranges() {
        let input = "1\n2\n3\n4\n5\n6\n";
        let (_, o, _) = sed(&["0~2d"], input);
        assert_eq!(o, "1\n3\n5\n");
        let (_, o, _) = sed(&["2~3d"], input);
        assert_eq!(o, "1\n3\n4\n6\n");
        let (_, o, _) = sed(&["2,+2d"], input);
        assert_eq!(o, "1\n5\n6\n");
        let (_, o, _) = sed(&["2,~4d"], input);
        assert_eq!(o, "1\n5\n6\n");
        let (_, o, _) = sed(&["0,/2/d"], input);
        assert_eq!(o, "3\n4\n5\n6\n");
        let (_, o, _) = sed(&["0,/1/d"], input);
        assert_eq!(o, "2\n3\n4\n5\n6\n");
        // Unlike 0,/1/, a range starting at 1 does not test /1/ on line 1.
        let (_, o, _) = sed(&["1,/1/d"], input);
        assert_eq!(o, "");
    }

    #[test]
    fn negation_and_blocks() {
        let input = "a\nb\nc\nd\n";
        let (_, o, _) = sed(&["2!d"], input);
        assert_eq!(o, "b\n");
        let (_, o, _) = sed(&["-n", "/b/,/c/!p"], input);
        assert_eq!(o, "a\nd\n");
        let (_, o, _) = sed(&["2,3{ s/^/>/; s/$/</; }"], input);
        assert_eq!(o, "a\n>b<\n>c<\nd\n");
        let (_, o, _) = sed(&["-n", "2{p;p}"], input);
        assert_eq!(o, "b\nb\n");
        let (_, o, _) = sed(&["1,2!{s/./X/}"], input);
        assert_eq!(o, "a\nb\nX\nX\n");
    }

    #[test]
    fn quit_and_delete_first() {
        let input = "1\n2\n3\n4\n";
        let (_, o, _) = sed(&["2q"], input);
        assert_eq!(o, "1\n2\n");
        let (c, o, _) = sed(&["-n", "2{p;q5}"], input);
        assert_eq!((c, o.as_str()), (5, "2\n"));
        let (c, o, _) = sed(&["2Q7"], input);
        assert_eq!((c, o.as_str()), (7, "1\n"));
        let (_, o, _) = sed(&["-n", "$p"], input);
        assert_eq!(o, "4\n");
    }

    #[test]
    fn hold_space_operations() {
        // Reverse lines using h/G/x style hold space.
        let input = "a\nb\nc\n";
        let (_, o, _) = sed(&["-n", "1!G; h; $p"], input);
        assert_eq!(o, "c\nb\na\n");
        let (_, o, _) = sed(&["-n", "H; $!d; x; s/\\n/:/g; p"], input);
        assert_eq!(o, ":a:b:c\n");
        let (_, o, _) = sed(&["-n", "h; s/a/X/; G; p"], "abc\n");
        // pattern becomes Xbc, then G appends hold: Xbc\nabc
        assert_eq!(o, "Xbc\nabc\n");
        let (_, o, _) = sed(&["-n", "x; p"], "abc\n");
        assert_eq!(o, "\n");
        let (_, o, _) = sed(&["-n", "h; s/.*/changed/; x; p"], "abc\n");
        assert_eq!(o, "abc\n");
    }

    #[test]
    fn next_and_append_next() {
        let input = "1\n2\n3\n4\n5\n";
        // n: print pattern, then replace with next line and continue.
        let (_, o, _) = sed(&["-n", "n;p"], input);
        assert_eq!(o, "2\n4\n");
        let (_, o, _) = sed(&["n;d"], input);
        assert_eq!(o, "1\n3\n5\n");
        // N joins pairs.
        let (_, o, _) = sed(&["N;s/\\n/,/"], input);
        assert_eq!(o, "1,2\n3,4\n5\n");
        let (_, o, _) = sed(&["-n", "N;s/\\n/,/;p"], input);
        assert_eq!(o, "1,2\n3,4\n");
        let (_, o, _) = sed(&["N;P;D"], "a\nb\nc\nd\n");
        assert_eq!(o, "a\nb\nc\nd\n");
        let (_, o, _) = sed(&["N;P;D"], "a\nb\nc\n");
        assert_eq!(o, "a\nb\nc\n");
    }

    #[test]
    fn print_commands_and_clear() {
        let (_, o, _) = sed(&["-n", "2p"], "a\nb\nc\n");
        assert_eq!(o, "b\n");
        let (_, o, _) = sed(&["-n", "N;P"], "1\n2\n3\n4\n");
        assert_eq!(o, "1\n3\n");
        let (_, o, _) = sed(&["="], "a\nb\n");
        assert_eq!(o, "1\na\n2\nb\n");
        let (_, o, _) = sed(&["2z"], "a\nb\nc\n");
        assert_eq!(o, "a\n\nc\n");
    }

    #[test]
    fn append_insert_change() {
        let input = "1\n2\n3\n";
        let (_, o, _) = sed(&["2a\\\nAPPEND"], input);
        assert_eq!(o, "1\n2\nAPPEND\n3\n");
        let (_, o, _) = sed(&["2a APPEND"], input);
        assert_eq!(o, "1\n2\nAPPEND\n3\n");
        let (_, o, _) = sed(&["2i\\\nINSERT"], input);
        assert_eq!(o, "1\nINSERT\n2\n3\n");
        let (_, o, _) = sed(&["2i INSERT"], input);
        assert_eq!(o, "1\nINSERT\n2\n3\n");
        let (_, o, _) = sed(&["2c\\\nCHANGED"], input);
        assert_eq!(o, "1\nCHANGED\n3\n");
        let (_, o, _) = sed(&["2,3c X"], input);
        assert_eq!(o, "1\nX\n");
        let (_, o, _) = sed(&["2a\\\nL1\\\nL2"], input);
        assert_eq!(o, "1\n2\nL1\nL2\n3\n");
        let (_, o, _) = sed(&["2a\\\nline\\nnext"], input);
        assert_eq!(o, "1\n2\nline\nnext\n3\n");
        let (_, o, _) = sed(&["-n", "$a END"], "only");
        assert_eq!(o, "END\n");
    }

    #[test]
    fn transliterate() {
        let (_, o, _) = sed(&["y/abc/xyz/"], "cab\n");
        assert_eq!(o, "zxy\n");
        let (_, o, _) = sed(&["y|a/b|X+Y|"], "a/b\n");
        assert_eq!(o, "X+Y\n");
        let (_, o, _) = sed(&["y/ab/\\n\\t/"], "ab\n");
        assert_eq!(o, "\n\t\n");
        let (c, _, e) = sed(&["y/ab/x/"], "ab\n");
        assert_eq!(c, 1);
        assert!(e.contains("different lengths"), "{}", e);
    }

    #[test]
    fn branching_with_labels() {
        // Join lines ending with backslash.
        let input = "foo\\\nbar\nbaz\n";
        let script = ":a; /\\\\$/{N; s/\\\\\\n//; ba}";
        let (_, o, _) = sed(&[script], input);
        assert_eq!(o, "foobar\nbaz\n");
        // t branches after successful substitution.
        let (_, o, _) = sed(&["-n", "s/a/b/; t yes; s/.*/no/; b; :yes; p"], "a\nc\n");
        assert_eq!(o, "b\n");
        // T branches when no substitution happened.
        let (_, o, _) = sed(&["-n", "s/a/b/; T skip; s/.*/changed/; :skip; p"], "a\nc\n");
        assert_eq!(o, "changed\nc\n");
        // loop via b with counter
        let (_, o, _) = sed(&["-n", ":x; s/a/b/; tx; p"], "aaa\n");
        assert_eq!(o, "bbb\n");
    }

    #[test]
    fn multiple_scripts_and_comments() {
        let (_, o, _) = sed(&["-e", "s/a/b/", "-e", "s/b/c/"], "a\n");
        assert_eq!(o, "c\n");
        let (_, o, _) = sed(&["s/a/b/ # comment\n s/b/c/"], "a\n");
        assert_eq!(o, "c\n");
        // #n as first line disables auto-print.
        let (_, o, _) = sed(&["#n\np\n# comment\np"], "x\n");
        assert_eq!(o, "x\nx\n");
        let (_, o, _) = sed(&["#!/usr/bin/sed -f\ns/x/y/"], "x\n");
        assert_eq!(o, "y\n");
    }

    #[test]
    fn unicode_and_binary_data() {
        let (_, o, _) = sed(&["s/世界/世界!/"], "你好世界\n");
        assert_eq!(o, "你好世界!\n");
        let (_, o, _) = sed(&["s/./X/g"], "héllo\n");
        // Byte regex: each byte is a character, so non-ASCII bytes match one by one.
        assert_eq!(o.chars().filter(|&c| c == 'X').count(), 6);
        // NUL bytes pass through.
        let (_, o, _) = sed(&["s/a/b/"], "a\0a\n");
        assert!(o.starts_with("b\0a\n"));
    }

    #[test]
    fn missing_final_newline_is_preserved() {
        let (_, o, _) = sed(&["s/foo/bar/"], "foo");
        assert_eq!(o, "bar");
        let (_, o, _) = sed(&["p"], "foo");
        assert_eq!(o, "foofoo");
        let (_, o, _) = sed(&["-n", "p"], "a\nb");
        assert_eq!(o, "a\nb");
        let (_, o, _) = sed(&["a tail"], "x");
        // Appended text always gets a newline; pattern line keeps its lack of one.
        assert_eq!(o, "xtail\n");
    }

    #[test]
    fn list_command() {
        let (_, o, _) = sed(&["-n", "l"], "a\tb\\c\x01\n");
        assert_eq!(o, "a\\tb\\\\c\\001$\n");
        let (_, o, _) = sed(&["-n", "l 10"], "abcdefghijklmnop\n");
        assert_eq!(o, "abcdefghi\\\njklmnop$\n");
        let (_, o, _) = sed(&["-n", "l"], "line1\nline2\n");
        assert!(o.starts_with("line1$\nline2$\n"));
        let (_, o, _) = sed(&["-n", "N;l"], "line1\nline2\n");
        assert_eq!(o, "line1\\nline2$\n");
    }

    #[test]
    fn read_write_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("in.txt"), "a\nb\nc\n").unwrap();
        fs::write(dir.path().join("extra.txt"), "EXTRA1\nEXTRA2\n").unwrap();
        // r appends file contents after the current line.
        let (c, o, _) = run(&["2r extra.txt", "in.txt"], b"", dir.path());
        assert_eq!(c, 0);
        assert_eq!(o, "a\nb\nEXTRA1\nEXTRA2\nc\n");
        // R appends one line per invocation.
        let (_, o, _) = run(&["R extra.txt\nR extra.txt\nR extra.txt", "in.txt"], b"", dir.path());
        assert_eq!(o, "a\nEXTRA1\nEXTRA2\nb\nc\n");
        // w writes selected lines to a file.
        let (c, o, _) = run(&["-n", "2w out.txt", "in.txt"], b"", dir.path());
        assert_eq!(c, 0);
        assert_eq!(o, "");
        assert_eq!(fs::read_to_string(dir.path().join("out.txt")).unwrap(), "b\n");
        // s///w writes only when a substitution happened.
        let (_, _, _) = run(&["s/a/A/w s.txt\ns/c/C/w s.txt", "in.txt"], b"", dir.path());
        assert_eq!(fs::read_to_string(dir.path().join("s.txt")).unwrap(), "A\nC\n");
        // W writes only the first line of the pattern space.
        let (_, _, _) = run(&["N;W first.txt", "in.txt"], b"", dir.path());
        assert_eq!(fs::read_to_string(dir.path().join("first.txt")).unwrap(), "a\n");
        // r on a missing file is silently ignored.
        let (c, o, _) = run(&["1r nope.txt", "in.txt"], b"", dir.path());
        assert_eq!(c, 0);
        assert_eq!(o, "a\nb\nc\n");
    }

    #[test]
    fn multiple_input_files_and_separate() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("f1"), "1\n2\n").unwrap();
        fs::write(dir.path().join("f2"), "3\n4\n").unwrap();
        // Without -s, $ is the last line overall.
        let (_, o, _) = run(&["-n", "$p", "f1", "f2"], b"", dir.path());
        assert_eq!(o, "4\n");
        let (_, o, _) = run(&["-n", "$=", "f1", "f2"], b"", dir.path());
        assert_eq!(o, "4\n");
        // With -s, numbering and $ are per file.
        let (_, o, _) = run(&["-sn", "$p", "f1", "f2"], b"", dir.path());
        assert_eq!(o, "2\n4\n");
        let (_, o, _) = run(&["-sn", "$=", "f1", "f2"], b"", dir.path());
        assert_eq!(o, "2\n2\n");
        // Missing file: continue with others, exit code 2.
        let (c, o, e) = run(&["-n", "p", "nope", "f2"], b"", dir.path());
        assert_eq!(c, 2);
        assert_eq!(o, "3\n4\n");
        assert!(e.contains("can't read nope"), "{}", e);
        // stdin can be mixed with files.
        let (c, o, _) = run(&["-n", "$p", "-", "f2"], b"5\n6\n", dir.path());
        assert_eq!(c, 0);
        assert_eq!(o, "4\n");
    }

    #[test]
    fn script_files_and_stdin() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("s.sed"), "s/a/b/\ns/b/c/\n").unwrap();
        let (c, o, _) = run(&["-f", "s.sed"], b"a\n", dir.path());
        assert_eq!((c, o.as_str()), (0, "c\n"));
        // -f - reads the script from stdin; no input left.
        let (c, o, _) = run(&["-f", "-"], b"s/a/b/\na\n", dir.path());
        assert_eq!((c, o.as_str()), (0, ""));
        // -f combined with -e in order.
        fs::write(dir.path().join("p.sed"), "s/b/c/\n").unwrap();
        let (_, o, _) = run(&["-e", "s/a/b/", "-f", "p.sed"], b"a\n", dir.path());
        assert_eq!(o, "c\n");
        let (c, _, e) = run(&["-f", "missing.sed"], b"", dir.path());
        assert_eq!(c, 2);
        assert!(e.contains("couldn't open file"), "{}", e);
    }

    #[test]
    fn in_place_editing() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("file.txt");
        fs::write(&f, "foo\nbar\nfoo\n").unwrap();
        let (c, o, _) = run(&["-i", "s/foo/baz/", "file.txt"], b"", dir.path());
        assert_eq!(c, 0);
        assert_eq!(o, "");
        assert_eq!(fs::read_to_string(&f).unwrap(), "baz\nbar\nbaz\n");
        // No stray temp files.
        let entries: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(entries.len(), 1, "{:?}", entries);

        // With backup suffix.
        let (c, _, _) = run(&["-i.bak", "s/baz/qux/", "file.txt"], b"", dir.path());
        assert_eq!(c, 0);
        assert_eq!(fs::read_to_string(&f).unwrap(), "qux\nbar\nqux\n");
        assert_eq!(fs::read_to_string(dir.path().join("file.txt.bak")).unwrap(), "baz\nbar\nbaz\n");

        // Multiple files, per-file $ and line numbers.
        fs::write(dir.path().join("a.txt"), "1\n2\n").unwrap();
        fs::write(dir.path().join("b.txt"), "3\n4\n").unwrap();
        let (c, _, _) = run(&["-i", "$ s/$/!/", "a.txt", "b.txt"], b"", dir.path());
        assert_eq!(c, 0);
        assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "1\n2!\n");
        assert_eq!(fs::read_to_string(dir.path().join("b.txt")).unwrap(), "3\n4!\n");

        // Permissions preserved.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
            let _ = run(&["-i", "s/x/y/", "file.txt"], b"", dir.path());
            let mode = fs::metadata(&f).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640);
        }

        // Missing file returns 2 but other files are still processed.
        let (c, _, e) = run(&["-i", "s/a/b/", "nope.txt", "a.txt"], b"", dir.path());
        assert_eq!(c, 2);
        assert!(e.contains("can't read nope.txt"), "{}", e);
        assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "1\n2!\n");

        // --follow-symlinks edits the target and keeps the link.
        #[cfg(unix)]
        {
            let real = dir.path().join("real.txt");
            fs::write(&real, "one\n").unwrap();
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let (c, _, _) = run(&["-i", "--follow-symlinks", "s/one/1/", "link.txt"], b"", dir.path());
            assert_eq!(c, 0);
            assert_eq!(fs::read_to_string(&real).unwrap(), "1\n");
            assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        }

        // No files with -i is an error.
        let (c, _, e) = run(&["-i", "s/a/b/"], b"", dir.path());
        assert_eq!(c, 2);
        assert!(e.contains("no input files"), "{}", e);
        // "-" is not allowed with -i.
        let (c, _, e) = run(&["-i", "s/a/b/", "-"], b"a\n", dir.path());
        assert_eq!(c, 2);
        assert!(e.contains("can't read -"), "{}", e);
    }

    #[test]
    fn zero_delimited() {
        let (c, o, _) = sed(&["-z", "s/a/b/g"], "a\0a\n");
        assert_eq!(c, 0);
        assert_eq!(o, "b\0b\n");
        let (_, o, _) = sed(&["-z", "y/\\n/ /"], "a\nb\0c\0");
        assert_eq!(o, "a b\0c\0");
        let (_, o, _) = sed(&["-zn", "$p"], "a\0b\0");
        assert_eq!(o, "b\0");
    }

    #[test]
    fn error_cases() {
        // Unknown option.
        let (c, _, e) = sed(&["-Z", "p"], "x\n");
        assert_eq!(c, 2);
        assert!(e.contains("invalid option"), "{}", e);
        // Missing script.
        let (c, _, e) = sed(&[], "");
        assert_eq!(c, 2);
        assert!(e.contains("missing command"), "{}", e);
        // Syntax errors.
        for bad in ["s/a/b", "k", "s/a/b/z", "1,", "{ p", "p }", "y/ab/c/", ":"] {
            let (c, o, e) = sed(&[bad], "x\n");
            assert_eq!(c, 1, "script {:?} -> {} {:?}", bad, c, e);
            assert_eq!(o, "", "script {:?} produced output", bad);
            assert!(!e.is_empty(), "script {:?} no diagnostic", bad);
        }
        // Backreference in pattern.
        let (c, _, e) = sed(&["s/\\(a\\)\\1/x/"], "aa\n");
        assert_eq!(c, 1);
        assert!(e.contains("back references"), "{}", e);
        // Invalid regex.
        let (c, _, e) = sed(&["s/[a/x/"], "a\n");
        assert_eq!(c, 1);
        assert!(!e.is_empty());
        // Numbered substitution with 0.
        let (c, _, _e) = sed(&["s/a/b/0"], "a\n");
        assert_eq!(c, 1);
        // Missing file for -e script with no operands reads stdin, not error.
        let (c, o, _) = sed(&["-e", "s/a/b/"], "a\n");
        assert_eq!((c, o.as_str()), (0, "b\n"));
    }

    #[test]
    fn default_never_panics_on_weird_input() {
        let weird: Vec<u8> = (0u8..=255).collect();
        let scripts = [
            "s/./X/g", "y/\\x00/0/", "p", "d", "N;P;D", "l", "=", "s/.*/&/", "G", "h;G;x",
        ];
        let dir = tempfile::tempdir().unwrap();
        for s in scripts {
            let (_, _, _) = run(&[s], &weird, dir.path());
        }
    }
}
