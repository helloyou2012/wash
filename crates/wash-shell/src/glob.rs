//! Pathname expansion (globbing) with `*`, `?`, `[...]` and `**`.
//!
//! The caller passes the field text together with a per-character mask that
//! records which characters originated from quoted context (or from escaped
//! characters). Quoted metacharacters are matched literally, matching POSIX
//! word-expansion semantics.

use std::fs;
use std::path::{Path, PathBuf};

use crate::pattern::fnmatch;

#[derive(Debug, Clone, Copy, Default)]
pub struct GlobOpts {
    pub dotglob: bool,
    pub nocaseglob: bool,
    pub globstar: bool,
}

/// True if the field contains at least one active (unquoted) glob character.
pub fn has_active_glob(text: &str, quoted: &[bool]) -> bool {
    let mut chars = text.char_indices();
    while let Some((i, c)) = chars.next() {
        let q = quoted.get(i).copied().unwrap_or(false);
        if !q {
            match c {
                '\\' => {
                    // Escaped literal backslash (not glob syntax).
                    chars.next();
                }
                '*' | '?' | '[' => return true,
                _ => {}
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
struct Candidate {
    fs_path: PathBuf,
    display: String,
    is_dir: bool,
}

#[derive(Debug, Clone)]
struct Segment {
    /// Pattern with quoted metacharacters backslash-escaped for `fnmatch`.
    pattern: String,
    /// Literal filename when the segment has no active glob characters.
    literal: Option<String>,
    /// True if the segment starts with a literal `.` (allows matching hidden).
    starts_dot: bool,
    is_globstar: bool,
    has_glob: bool,
}

fn compile_segment(text: &str, quoted: &[bool]) -> Segment {
    let mut pattern = String::new();
    let mut literal = String::new();
    let mut has_glob = false;
    let mut all_unquoted = true;
    let mut first_char: Option<char> = None;
    let mut offset = 0usize;
    for c in text.chars() {
        let len = c.len_utf8();
        let q = quoted.get(offset).copied().unwrap_or(false);
        offset += len;
        if first_char.is_none() {
            first_char = Some(c);
        }
        if q {
            all_unquoted = false;
        }
        let active_glob = !q && matches!(c, '*' | '?' | '[');
        if active_glob {
            has_glob = true;
        }
        if q || matches!(c, '*' | '?' | '[' | ']' | '\\') {
            if q || c == '\\' {
                pattern.push('\\');
            }
        }
        pattern.push(c);
        literal.push(c);
    }
    let is_globstar = text == "**" && all_unquoted;
    Segment {
        pattern,
        literal: if has_glob { None } else { Some(literal) },
        starts_dot: first_char == Some('.'),
        is_globstar,
        has_glob,
    }
}

fn join_display(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_string()
    } else if base.ends_with('/') {
        format!("{}{}", base, name)
    } else {
        format!("{}/{}", base, name)
    }
}

fn hidden_blocked(name: &str, seg: &Segment, opts: &GlobOpts) -> bool {
    name.starts_with('.') && !opts.dotglob && !seg.starts_dot
}

/// Expand `pattern` relative to `cwd`. Returns sorted matches, or an empty
/// vector when nothing matched (callers decide between literal, nullglob and
/// failglob behaviour).
pub fn glob(pattern: &str, quoted: &[bool], cwd: &Path, opts: &GlobOpts) -> Vec<String> {
    let absolute = pattern.starts_with('/');
    let trailing_slash = pattern.ends_with('/') && pattern.len() > 1;

    // Split into path segments while preserving byte offsets into `quoted`.
    let mut raw_segments: Vec<(&str, &[bool])> = Vec::new();
    let mut start = 0usize;
    for (i, c) in pattern.char_indices() {
        if c == '/' {
            if i > start {
                raw_segments.push((&pattern[start..i], &quoted[start..i]));
            }
            start = i + 1;
        }
    }
    if start < pattern.len() {
        raw_segments.push((&pattern[start..], &quoted[start..]));
    }
    if raw_segments.is_empty() {
        return Vec::new();
    }
    let segments: Vec<Segment> = raw_segments
        .iter()
        .map(|(text, q)| compile_segment(text, q))
        .collect();

    let mut current = vec![Candidate {
        fs_path: if absolute {
            PathBuf::from("/")
        } else {
            cwd.to_path_buf()
        },
        display: if absolute { "/".to_string() } else { String::new() },
        is_dir: true,
    }];

    for (idx, seg) in segments.iter().enumerate() {
        let is_last = idx + 1 == segments.len();
        let mut next: Vec<Candidate> = Vec::new();

        if seg.is_globstar && opts.globstar {
            for cand in &current {
                if is_last {
                    // `**` as the last segment matches all entries recursively.
                    let mut all = Vec::new();
                    collect_all(&cand.fs_path, &cand.display, opts, &mut all);
                    next.extend(all);
                } else {
                    // Zero or more directories.
                    let mut dirs = vec![cand.clone()];
                    collect_dirs(&cand.fs_path, &cand.display, opts, &mut dirs);
                    // Descendants are added by collect_dirs too; avoid
                    // duplicating the base entry.
                    for d in dirs {
                        if d.display == cand.display && d.fs_path == cand.fs_path {
                            next.push(d);
                        } else {
                            next.push(d);
                        }
                    }
                }
            }
            current = next;
            continue;
        }

        for cand in &current {
            if let Some(lit) = &seg.literal {
                // Literal segment: no directory scan.
                let child_fs = cand.fs_path.join(lit);
                let meta = fs::metadata(&child_fs).ok();
                let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                if meta.is_none() {
                    continue;
                }
                if !is_last && !is_dir {
                    continue;
                }
                next.push(Candidate {
                    fs_path: child_fs,
                    display: join_display(&cand.display, lit),
                    is_dir,
                });
                continue;
            }
            if !cand.is_dir {
                continue;
            }
            let Ok(entries) = fs::read_dir(&cand.fs_path) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy().into_owned();
                if hidden_blocked(&name, seg, opts) {
                    continue;
                }
                if !fnmatch(&seg.pattern, &name, opts.nocaseglob) {
                    continue;
                }
                let child_fs = entry.path();
                let is_dir = fs::metadata(&child_fs).map(|m| m.is_dir()).unwrap_or(false);
                if !is_last && !is_dir {
                    continue;
                }
                if !seg.has_glob && !is_last && !is_dir {
                    continue;
                }
                next.push(Candidate {
                    fs_path: child_fs,
                    display: join_display(&cand.display, &name),
                    is_dir,
                });
            }
        }
        current = next;
        if current.is_empty() {
            break;
        }
    }

    let mut results: Vec<String> = current
        .into_iter()
        .filter(|c| !trailing_slash || c.is_dir)
        .map(|c| {
            if trailing_slash && !c.display.ends_with('/') {
                format!("{}/", c.display)
            } else {
                c.display
            }
        })
        .collect();
    results.sort();
    results.dedup();
    results
}

/// Collect all entries under `base` (files and directories), recursively.
fn collect_all(base: &Path, display: &str, opts: &GlobOpts, out: &mut Vec<Candidate>) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') && !opts.dotglob {
            continue;
        }
        let child_fs = entry.path();
        let ft = entry.file_type().ok();
        let is_symlink = ft.as_ref().map(|t| t.is_symlink()).unwrap_or(false);
        let is_dir = fs::metadata(&child_fs).map(|m| m.is_dir()).unwrap_or(false);
        let child_display = join_display(display, &name);
        out.push(Candidate {
            fs_path: child_fs.clone(),
            display: child_display.clone(),
            is_dir,
        });
        // Do not follow symlinked directories while recursing (cycle guard).
        if is_dir && !is_symlink {
            collect_all(&child_fs, &child_display, opts, out);
        }
    }
}

/// Collect descendant directories under `base` (not including `base`).
fn collect_dirs(base: &Path, display: &str, opts: &GlobOpts, out: &mut Vec<Candidate>) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') && !opts.dotglob {
            continue;
        }
        let child_fs = entry.path();
        let ft = entry.file_type().ok();
        let is_symlink = ft.as_ref().map(|t| t.is_symlink()).unwrap_or(false);
        let is_dir = fs::metadata(&child_fs).map(|m| m.is_dir()).unwrap_or(false);
        if !is_dir {
            continue;
        }
        let child_display = join_display(display, &name);
        out.push(Candidate {
            fs_path: child_fs.clone(),
            display: child_display.clone(),
            is_dir: true,
        });
        if !is_symlink {
            collect_dirs(&child_fs, &child_display, opts, out);
        }
    }
}
