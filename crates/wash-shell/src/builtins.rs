//! Shell builtins (`echo`, `printf`, `cd`, `test`, `read`, `export`, `set`,
//! `trap`, `alias`, `type`, `command`, `getopts`, ...).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use wash_uucore::{find_in_path, shell_quote, FileSystem, RealFs};

use crate::ast::Script;
use crate::expand::{self, ExpandedArg};
use crate::executor::{self, DispatchMode, ExecResult, Flow};
use crate::state::{is_valid_var_name, JobProc, ShellState, Var, VarValue};

pub fn is_builtin(name: &str) -> bool {
    !canonical_builtin_name(name).is_empty()
}

pub fn is_special_builtin(name: &str) -> bool {
    matches!(
        canonical_builtin_name(name),
        ":" | "."
            | "source"
            | "break"
            | "continue"
            | "eval"
            | "exec"
            | "exit"
            | "export"
            | "readonly"
            | "return"
            | "set"
            | "shift"
            | "times"
            | "trap"
            | "unset"
            | "local"
            | "declare"
            | "typeset"
    )
}

/// Canonical builtin name for an invoked name, or `""` when not a builtin.
pub fn canonical_builtin_name(name: &str) -> &'static str {
    match name {
        ":" => ":",
        "true" => "true",
        "false" => "false",
        "." => ".",
        "source" => "source",
        "break" => "break",
        "continue" => "continue",
        "eval" => "eval",
        "exec" => "exec",
        "exit" => "exit",
        "export" => "export",
        "readonly" => "readonly",
        "return" => "return",
        "set" => "set",
        "shift" => "shift",
        "times" => "times",
        "trap" => "trap",
        "unset" => "unset",
        "local" => "local",
        "declare" => "declare",
        "typeset" => "typeset",
        "let" => "let",
        "builtin" => "builtin",
        "command" => "command",
        "caller" => "caller",
        "getopts" => "getopts",
        "hash" => "hash",
        "umask" => "umask",
        "wait" => "wait",
        "jobs" => "jobs",
        "fg" => "fg",
        "bg" => "bg",
        "kill" => "kill",
        "pwd" => "pwd",
        "cd" => "cd",
        "clear" | "cls" => "clear",
        "echo" => "echo",
        "printf" => "printf",
        "test" => "test",
        "[" => "[",
        "read" => "read",
        "mapfile" => "mapfile",
        "readarray" => "readarray",
        "alias" => "alias",
        "unalias" => "unalias",
        "type" => "type",
        "shopt" => "shopt",
        "help" => "help",
        "dirs" => "dirs",
        "pushd" => "pushd",
        "popd" => "popd",
        "history" => "history",
        "enable" => "enable",
        "ulimit" => "ulimit",
        "disown" => "disown",
        _ => "",
    }
}

/// Execute a builtin. `argv[0]` is the canonical name.
pub fn run_builtin(state: &mut ShellState, name: &'static str, argv: &[String]) -> ExecResult {
    let args = &argv[1..];
    match name {
        ":" | "true" => Ok(Flow::Normal(0)),
        "false" => Ok(Flow::Normal(1)),
        "clear" => builtin_clear(state),
        "echo" => builtin_echo(state, args),
        "printf" => builtin_printf(state, args),
        "cd" => builtin_cd(state, args),
        "pwd" => builtin_pwd(state, args),
        "exit" => builtin_exit(state, args),
        "return" => builtin_return(state, args),
        "break" => builtin_break(state, args, true),
        "continue" => builtin_break(state, args, false),
        "shift" => builtin_shift(state, args),
        "set" => builtin_set(state, args),
        "shopt" => builtin_shopt(state, args),
        "unset" => builtin_unset(state, args),
        "export" => builtin_export(state, args, false),
        "readonly" => builtin_export(state, args, true),
        "declare" | "typeset" => builtin_declare(state, args, false),
        "local" => builtin_declare(state, args, true),
        "let" => builtin_let(state, args),
        "eval" => builtin_eval(state, args),
        "exec" => builtin_exec(state, args),
        "source" | "." => builtin_source(state, args),
        "trap" => builtin_trap(state, args),
        "alias" => builtin_alias(state, args),
        "unalias" => builtin_unalias(state, args),
        "type" => builtin_type(state, args),
        "command" => builtin_command(state, args),
        "builtin" => builtin_builtin(state, args),
        "test" => builtin_test(state, args, false),
        "[" => builtin_test(state, args, true),
        "read" => builtin_read(state, args),
        "mapfile" | "readarray" => builtin_mapfile(state, args),
        "getopts" => builtin_getopts(state, args),
        "wait" => builtin_wait(state, args),
        "jobs" => builtin_jobs(state, args),
        "kill" => builtin_kill(state, args),
        "fg" | "bg" => {
            state.error(&format!("{}: no job control", name));
            Ok(Flow::Normal(1))
        }
        "umask" => builtin_umask(state, args),
        "dirs" => builtin_dirs(state, args),
        "pushd" => builtin_pushd(state, args),
        "popd" => builtin_popd(state, args),
        "history" => builtin_history(state, args),
        "help" => builtin_help(state, args),
        "hash" => builtin_hash(state, args),
        "times" => builtin_times(state, args),
        "caller" => builtin_caller(state, args),
        "enable" => Ok(Flow::Normal(0)),
        "ulimit" => builtin_ulimit(state, args),
        "disown" => Ok(Flow::Normal(0)),
        _ => {
            state.error(&format!("{}: command not found", name));
            Ok(Flow::Normal(127))
        }
    }
}

// ===========================================================================
// echo / printf
// ===========================================================================

/// `clear` / `cls`: clear the screen, erase scrollback and home the cursor.
fn builtin_clear(state: &mut ShellState) -> ExecResult {
    // CSI 2J (erase display) + CSI 3J (erase scrollback) + CSI H (home).
    state.write_stdout_str("\x1b[2J\x1b[3J\x1b[H");
    Ok(Flow::Normal(0))
}

fn builtin_echo(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut trailing_newline = true;
    let mut interpret = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a.len() >= 2 && a.starts_with('-') && a[1..].chars().all(|c| matches!(c, 'n' | 'e' | 'E')) {
            for c in a[1..].chars() {
                match c {
                    'n' => trailing_newline = false,
                    'e' => interpret = true,
                    'E' => interpret = false,
                    _ => {}
                }
            }
            i += 1;
        } else {
            break;
        }
    }
    let mut out: Vec<u8> = Vec::new();
    let mut halted = false;
    for (idx, a) in args[i..].iter().enumerate() {
        if idx > 0 {
            out.push(b' ');
        }
        if interpret {
            let (bytes, stop) = echo_interpret(a);
            out.extend_from_slice(&bytes);
            if stop {
                halted = true;
                break;
            }
        } else {
            out.extend_from_slice(a.as_bytes());
        }
    }
    if trailing_newline && !halted {
        out.push(b'\n');
    }
    state.write_stdout(&out);
    Ok(Flow::Normal(0))
}

fn echo_interpret(s: &str) -> (Vec<u8>, bool) {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 >= bytes.len() {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        let b = bytes[i];
        i += 1;
        match b {
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'c' => return (out, true),
            b'e' | b'E' => out.push(0x1b),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(0x0b),
            b'\\' => out.push(b'\\'),
            b'0'..=b'7' => {
                let mut val = (b - b'0') as u32;
                let mut n = 1;
                while n < 3 && i < bytes.len() && (b'0'..=b'7').contains(&bytes[i]) {
                    val = val * 8 + (bytes[i] - b'0') as u32;
                    i += 1;
                    n += 1;
                }
                out.push(val as u8);
            }
            b'x' => {
                let mut val = 0u32;
                let mut n = 0;
                while n < 2 && i < bytes.len() {
                    if let Some(d) = (bytes[i] as char).to_digit(16) {
                        val = val * 16 + d;
                        i += 1;
                        n += 1;
                    } else {
                        break;
                    }
                }
                out.push(val as u8);
            }
            b'u' | b'U' => {
                let max = if b == b'u' { 4 } else { 8 };
                let mut val = 0u32;
                let mut n = 0;
                while n < max && i < bytes.len() {
                    if let Some(d) = (bytes[i] as char).to_digit(16) {
                        val = val * 16 + d;
                        i += 1;
                        n += 1;
                    } else {
                        break;
                    }
                }
                if let Some(c) = char::from_u32(val) {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            }
            other => {
                out.push(b'\\');
                out.push(other);
            }
        }
    }
    (out, false)
}

#[derive(Default, Clone)]
struct PrintfSpec {
    minus: bool,
    plus: bool,
    space: bool,
    zero: bool,
    alternate: bool,
    width: Option<usize>,
    precision: Option<usize>,
}

fn builtin_printf(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut var_name: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a == "-v" {
            i += 1;
            if i >= args.len() {
                state.error("printf: -v: option requires an argument");
                return Ok(Flow::Normal(2));
            }
            var_name = Some(args[i].clone());
            i += 1;
            continue;
        }
        if let Some(v) = a.strip_prefix("-v") {
            if !v.is_empty() {
                var_name = Some(v.to_string());
                i += 1;
                continue;
            }
        }
        break;
    }
    if i >= args.len() {
        state.error("printf: usage: printf [-v var] format [arguments]");
        return Ok(Flow::Normal(2));
    }
    let format = args[i].clone();
    let values = &args[i + 1..];
    let mut out = String::new();
    let mut errs: Vec<String> = Vec::new();
    let mut status = 0;
    let mut arg_idx = 0usize;
    let mut first_pass = true;
    loop {
        if !first_pass && arg_idx >= values.len() {
            break;
        }
        first_pass = false;
        let start_arg = arg_idx;
        let mut halted = false;
        format_printf_pass(&format, values, &mut arg_idx, &mut out, &mut errs, &mut status, &mut halted);
        if halted {
            break;
        }
        if arg_idx >= values.len() || arg_idx == start_arg {
            break;
        }
    }
    for e in &errs {
        state.error(e);
    }
    match var_name {
        Some(name) => {
            if let Err(e) = printf_assign(state, &name, &out) {
                state.error(&format!("printf: {}", e));
                status = 1;
            }
        }
        None => state.write_stdout(out.as_bytes()),
    }
    Ok(Flow::Normal(status))
}

fn printf_assign(state: &mut ShellState, target: &str, value: &str) -> Result<(), String> {
    if let Some(open) = target.find('[') {
        if target.ends_with(']') {
            let base = &target[..open];
            let idx_raw = &target[open + 1..target.len() - 1];
            if !is_valid_var_name(base) {
                return Err(format!("`{}': not a valid identifier", target));
            }
            if state.var_is_assoc(base) {
                return state.set_assoc(base, idx_raw, value, false);
            }
            let expanded = expand::expand_text(state, idx_raw, 0, 0).map_err(|e| e.message)?;
            let idx = expand::eval_arith(state, &expanded).map_err(|e| e.message)?;
            return state.set_indexed(base, idx, value, false);
        }
    }
    state.set_var(target, value.to_string())
}

#[allow(clippy::too_many_arguments)]
fn format_printf_pass(
    format: &str,
    values: &[String],
    arg_idx: &mut usize,
    out: &mut String,
    errs: &mut Vec<String>,
    status: &mut i32,
    halted: &mut bool,
) {
    let chars: Vec<char> = format.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            i += 1;
            if i >= chars.len() {
                out.push('\\');
                break;
            }
            let e = chars[i];
            i += 1;
            match e {
                'a' => out.push('\x07'),
                'b' => out.push('\x08'),
                'e' | 'E' => out.push('\x1b'),
                'f' => out.push('\x0c'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'v' => out.push('\x0b'),
                '\\' => out.push('\\'),
                '\'' => out.push('\''),
                '"' => out.push('"'),
                '?' => out.push('?'),
                'c' => {
                    *halted = true;
                    return;
                }
                '0'..='7' => {
                    let mut val = (e as u32) - ('0' as u32);
                    let mut n = 1;
                    while n < 3 && i < chars.len() && ('0'..='7').contains(&chars[i]) {
                        val = val * 8 + (chars[i] as u32 - '0' as u32);
                        i += 1;
                        n += 1;
                    }
                    out.push(char::from_u32(val & 0xff).unwrap_or('\0'));
                }
                'x' => {
                    let mut val = 0u32;
                    let mut n = 0;
                    while n < 2 && i < chars.len() {
                        if let Some(d) = chars[i].to_digit(16) {
                            val = val * 16 + d;
                            i += 1;
                            n += 1;
                        } else {
                            break;
                        }
                    }
                    out.push(char::from_u32(val).unwrap_or('\0'));
                }
                'u' | 'U' => {
                    let max = if e == 'u' { 4 } else { 8 };
                    let mut val = 0u32;
                    let mut n = 0;
                    while n < max && i < chars.len() {
                        if let Some(d) = chars[i].to_digit(16) {
                            val = val * 16 + d;
                            i += 1;
                            n += 1;
                        } else {
                            break;
                        }
                    }
                    if let Some(ch) = char::from_u32(val) {
                        out.push(ch);
                    }
                }
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
            continue;
        }
        if c != '%' {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        if i >= chars.len() {
            out.push('%');
            break;
        }
        if chars[i] == '%' {
            out.push('%');
            i += 1;
            continue;
        }
        let mut spec = PrintfSpec::default();
        loop {
            match chars.get(i).copied() {
                Some('-') => spec.minus = true,
                Some('+') => spec.plus = true,
                Some(' ') => spec.space = true,
                Some('0') => spec.zero = true,
                Some('#') => spec.alternate = true,
                _ => break,
            }
            i += 1;
        }
        // Width
        if chars.get(i) == Some(&'*') {
            i += 1;
            let w = next_printf_arg(values, arg_idx).and_then(|a| a.trim().parse::<i64>().ok()).unwrap_or(0);
            if w < 0 {
                spec.minus = true;
                spec.width = Some((-w) as usize);
            } else {
                spec.width = Some(w as usize);
            }
        } else {
            let start = i;
            while chars.get(i).is_some_and(|c| c.is_ascii_digit()) {
                i += 1;
            }
            if i > start {
                spec.width = chars[start..i].iter().collect::<String>().parse().ok();
            }
        }
        // Precision
        if chars.get(i) == Some(&'.') {
            i += 1;
            if chars.get(i) == Some(&'*') {
                i += 1;
                let p = next_printf_arg(values, arg_idx).and_then(|a| a.trim().parse::<i64>().ok()).unwrap_or(0);
                if p >= 0 {
                    spec.precision = Some(p as usize);
                }
            } else {
                let start = i;
                while chars.get(i).is_some_and(|c| c.is_ascii_digit()) {
                    i += 1;
                }
                spec.precision = Some(if i > start {
                    chars[start..i].iter().collect::<String>().parse().unwrap_or(0)
                } else {
                    0
                });
            }
        }
        let Some(conv) = chars.get(i).copied() else {
            break;
        };
        i += 1;
        match conv {
            's' => {
                let v = next_printf_arg(values, arg_idx).unwrap_or_default();
                out.push_str(&pad_string(&truncate_precision(&v, spec.precision), &spec));
            }
            'b' => {
                let v = next_printf_arg(values, arg_idx).unwrap_or_default();
                let (bytes, stop) = echo_interpret(&v);
                let text = String::from_utf8_lossy(&bytes).into_owned();
                out.push_str(&pad_string(&truncate_precision(&text, spec.precision), &spec));
                if stop {
                    *halted = true;
                    return;
                }
            }
            'q' => {
                let v = next_printf_arg(values, arg_idx).unwrap_or_default();
                out.push_str(&pad_string(&shell_quote(&v), &spec));
            }
            'c' => {
                let v = next_printf_arg(values, arg_idx).unwrap_or_default();
                let ch = v.chars().next().unwrap_or('\0');
                out.push_str(&pad_string(&ch.to_string(), &spec));
            }
            'd' | 'i' | 'u' | 'o' | 'x' | 'X' => {
                let raw = next_printf_arg(values, arg_idx).unwrap_or_default();
                let (n, ok) = parse_printf_int(&raw);
                if !ok {
                    errs.push(format!("printf: '{}': invalid number", raw));
                    *status = 1;
                }
                let rendered = format_int(conv, n, &spec);
                out.push_str(&rendered);
            }
            'f' | 'F' | 'e' | 'E' | 'g' | 'G' => {
                let raw = next_printf_arg(values, arg_idx).unwrap_or_default();
                let v: f64 = raw.trim().parse().unwrap_or(0.0);
                out.push_str(&format_float(conv, v, &spec));
            }
            other => {
                out.push('%');
                out.push(other);
            }
        }
    }
}

fn next_printf_arg(values: &[String], idx: &mut usize) -> Option<String> {
    if *idx < values.len() {
        let v = values[*idx].clone();
        *idx += 1;
        Some(v)
    } else {
        None
    }
}

fn truncate_precision(s: &str, prec: Option<usize>) -> String {
    match prec {
        Some(p) => s.chars().take(p).collect(),
        None => s.to_string(),
    }
}

fn pad_string(s: &str, spec: &PrintfSpec) -> String {
    let width = spec.width.unwrap_or(0);
    let len = s.chars().count();
    if len >= width {
        return s.to_string();
    }
    let pad = " ".repeat(width - len);
    if spec.minus {
        format!("{}{}", s, pad)
    } else {
        format!("{}{}", pad, s)
    }
}

fn parse_printf_int(raw: &str) -> (i64, bool) {
    let t = raw.trim();
    if t.is_empty() {
        return (0, true);
    }
    if let Some(rest) = t.strip_prefix('\'').or_else(|| t.strip_prefix('"')) {
        let c = rest.chars().next().unwrap_or('\0');
        return (c as i64, true);
    }
    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return match i64::from_str_radix(hex, 16) {
            Ok(v) => (v, true),
            Err(_) => (0, false),
        };
    }
    if (t.starts_with('-') || t.starts_with('+')) && t.len() > 1 {
        let (sign, rest) = t.split_at(1);
        if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            return match i64::from_str_radix(hex, 16) {
                Ok(v) => (if sign == "-" { -v } else { v }, true),
                Err(_) => (0, false),
            };
        }
        if rest.len() > 1 && rest.starts_with('0') && rest.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            if let Ok(v) = i64::from_str_radix(&rest[1..], 8) {
                return (if sign == "-" { -v } else { v }, true);
            }
        }
    }
    if t.len() > 1 && t.starts_with('0') && t.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return match i64::from_str_radix(&t[1..], 8) {
            Ok(v) => (v, true),
            Err(_) => (0, false),
        };
    }
    match t.parse::<i64>() {
        Ok(v) => (v, true),
        Err(_) => (0, false),
    }
}

fn format_int(conv: char, n: i64, spec: &PrintfSpec) -> String {
    let (sign, mag) = if n < 0 {
        ("-", n.unsigned_abs())
    } else if spec.plus {
        ("+", n as u64)
    } else if spec.space {
        (" ", n as u64)
    } else {
        ("", n as u64)
    };
    let digits = match conv {
        'o' => format!("{:o}", mag),
        'x' => format!("{:x}", mag),
        'X' => format!("{:X}", mag),
        _ => format!("{}", mag),
    };
    let prefix = match conv {
        'o' if spec.alternate && !digits.starts_with('0') => "0",
        'x' if spec.alternate && mag != 0 => "0x",
        'X' if spec.alternate && mag != 0 => "0X",
        _ => "",
    };
    let mut digits = digits;
    if let Some(p) = spec.precision {
        if digits.len() < p {
            digits = format!("{}{}", "0".repeat(p - digits.len()), digits);
        }
        if p == 0 && mag == 0 {
            digits.clear();
        }
    }
    let body_len = sign.len() + prefix.len() + digits.len();
    let width = spec.width.unwrap_or(0);
    if body_len >= width {
        return format!("{}{}{}", sign, prefix, digits);
    }
    let pad = width - body_len;
    if spec.minus {
        format!("{}{}{}{}", sign, prefix, digits, " ".repeat(pad))
    } else if spec.zero && spec.precision.is_none() {
        format!("{}{}{}{}", sign, prefix, "0".repeat(pad), digits)
    } else {
        format!("{}{}{}{}", " ".repeat(pad), sign, prefix, digits)
    }
}

fn format_float(conv: char, v: f64, spec: &PrintfSpec) -> String {
    let prec = spec.precision.unwrap_or(6);
    let (neg, abs) = if v.is_sign_negative() { (true, -v) } else { (false, v) };
    let sign = if neg {
        "-".to_string()
    } else if spec.plus {
        "+".to_string()
    } else if spec.space {
        " ".to_string()
    } else {
        String::new()
    };
    let body = if abs.is_nan() {
        "nan".to_string()
    } else if abs.is_infinite() {
        "inf".to_string()
    } else {
        match conv {
            'f' | 'F' => format!("{:.*}", prec, abs),
            'e' | 'E' => {
                let s = format!("{:.*e}", prec, abs);
                if conv == 'E' {
                    s.to_uppercase()
                } else {
                    s
                }
            }
            'g' | 'G' => {
                let p = if prec == 0 { 1 } else { prec };
                let exp = if abs == 0.0 { 0 } else { abs.log10().floor() as i32 };
                let mut s = if exp < -4 || exp >= p as i32 {
                    format!("{:.*e}", p - 1, abs)
                } else {
                    format!("{:.*}", (p as i32 - 1 - exp).max(0) as usize, abs)
                };
                if !spec.alternate {
                    if let Some(e_pos) = s.find(['e', 'E']) {
                        let (mant, exp_part) = s.split_at(e_pos);
                        let trimmed = if mant.contains('.') {
                            mant.trim_end_matches('0').trim_end_matches('.')
                        } else {
                            mant
                        };
                        s = format!("{}{}", trimmed, exp_part);
                    } else if s.contains('.') {
                        s = s.trim_end_matches('0').trim_end_matches('.').to_string();
                    }
                }
                if conv == 'G' {
                    s.to_uppercase()
                } else {
                    s
                }
            }
            _ => format!("{:.*}", prec, abs),
        }
    };
    let full_len = sign.len() + body.chars().count();
    let width = spec.width.unwrap_or(0);
    if full_len >= width {
        return format!("{}{}", sign, body);
    }
    let pad = width - full_len;
    if spec.minus {
        format!("{}{}{}", sign, body, " ".repeat(pad))
    } else if spec.zero {
        format!("{}{}{}", sign, "0".repeat(pad), body)
    } else {
        format!("{}{}{}", " ".repeat(pad), sign, body)
    }
}

// ===========================================================================
// cd / pwd
// ===========================================================================

fn builtin_cd(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut physical = state.options.physical;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a == "-P" || a == "-e" {
            physical = true;
            i += 1;
        } else if a == "-L" {
            physical = false;
            i += 1;
        } else if a == "-@" || a == "-" {
            break;
        } else if a.starts_with('-') && a.len() > 1 {
            // Combined flags like -Pe
            if a[1..].chars().all(|c| matches!(c, 'P' | 'L' | 'e' | '@')) {
                if a[1..].contains('P') {
                    physical = true;
                }
                if a[1..].contains('L') {
                    physical = false;
                }
                i += 1;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    let operands = &args[i..];
    if operands.len() > 1 {
        state.error("cd: too many arguments");
        return Ok(Flow::Normal(1));
    }
    let (target, print) = if operands.is_empty() {
        match state.get_var("HOME") {
            Some(h) if !h.is_empty() => (h, false),
            _ => {
                state.error("cd: HOME not set");
                return Ok(Flow::Normal(1));
            }
        }
    } else if operands[0] == "-" {
        match state.oldpwd.clone().or_else(|| state.get_var("OLDPWD").map(PathBuf::from)) {
            Some(p) => (p.to_string_lossy().into_owned(), true),
            None => {
                state.error("cd: OLDPWD not set");
                return Ok(Flow::Normal(1));
            }
        }
    } else {
        (operands[0].clone(), false)
    };
    if target.is_empty() {
        state.error("cd: : No such file or directory");
        return Ok(Flow::Normal(1));
    }
    let mut used_cdpath = false;
    let mut candidate = PathBuf::new();
    if !target.starts_with('/') && !target.starts_with('.') {
        if let Some(cdpath) = state.get_var("CDPATH") {
            for dir in cdpath.split(':') {
                let base = if dir.is_empty() {
                    state.cwd.clone()
                } else {
                    let p = PathBuf::from(dir);
                    if p.is_absolute() {
                        p
                    } else {
                        state.cwd.join(p)
                    }
                };
                let cand = base.join(&target);
                if cand.is_dir() {
                    candidate = cand;
                    used_cdpath = true;
                    break;
                }
            }
        }
    }
    if candidate.as_os_str().is_empty() {
        let p = Path::new(&target);
        candidate = if p.is_absolute() {
            p.to_path_buf()
        } else {
            state.cwd.join(p)
        };
    }
    let md = match std::fs::metadata(&candidate) {
        Ok(m) => m,
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                "No such file or directory".to_string()
            } else if e.kind() == std::io::ErrorKind::NotADirectory {
                "Not a directory".to_string()
            } else {
                e.to_string()
            };
            state.error(&format!("cd: {}: {}", target, msg));
            return Ok(Flow::Normal(1));
        }
    };
    if !md.is_dir() {
        state.error(&format!("cd: {}: Not a directory", target));
        return Ok(Flow::Normal(1));
    }
    let new_dir = if physical {
        match std::fs::canonicalize(&candidate) {
            Ok(p) => p,
            Err(_) => candidate.clone(),
        }
    } else {
        // Logical normalization: resolve `.` and `..` lexically.
        let base = if Path::new(&target).is_absolute() {
            PathBuf::from("/")
        } else {
            state.cwd.clone()
        };
        let joined = if Path::new(&target).is_absolute() {
            PathBuf::from(&target)
        } else if used_cdpath {
            candidate.clone()
        } else {
            base.join(&target)
        };
        lexical_normalize(&joined)
    };
    state.change_dir(new_dir.clone());
    if print || used_cdpath {
        let s = new_dir.to_string_lossy().into_owned();
        state.write_stdout_str(&format!("{}\n", s));
    }
    Ok(Flow::Normal(0))
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let absolute = path.is_absolute();
    for comp in path.components() {
        use std::path::Component;
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !absolute {
                    out.push("..");
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        if absolute {
            out.push("/");
        } else {
            out.push(".");
        }
    }
    out
}

fn builtin_pwd(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut physical = false;
    for a in args {
        if a == "--" {
            break;
        }
        if a == "-P" {
            physical = true;
        } else if a == "-L" {
            physical = false;
        } else if a.starts_with('-') && a.len() > 1 {
            if a[1..].chars().all(|c| c == 'P' || c == 'L') && a[1..].contains('P') {
                physical = true;
            } else {
                state.error(&format!("pwd: {}: invalid option", a));
                return Ok(Flow::Normal(2));
            }
        }
    }
    let dir = if physical {
        std::fs::canonicalize(&state.cwd).unwrap_or_else(|_| state.cwd.clone())
    } else {
        match state.get_var("PWD") {
            Some(p) => {
                // Logical PWD is valid only if it points at the same inode.
                let pp = PathBuf::from(&p);
                let ok = match (std::fs::canonicalize(&pp), std::fs::canonicalize(&state.cwd)) {
                    (Ok(a), Ok(b)) => a == b,
                    _ => false,
                };
                if ok {
                    pp
                } else {
                    state.cwd.clone()
                }
            }
            None => state.cwd.clone(),
        }
    };
    state.write_stdout_str(&format!("{}\n", dir.display()));
    Ok(Flow::Normal(0))
}

// ===========================================================================
// exit / return / break / continue / shift
// ===========================================================================

fn parse_exit_code(s: &str) -> Result<i32, ()> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(0);
    }
    match t.parse::<i64>() {
        Ok(v) => Ok((v & 0xff) as i32),
        Err(_) => Err(()),
    }
}

fn builtin_exit(state: &mut ShellState, args: &[String]) -> ExecResult {
    let code = if args.is_empty() {
        state.last_status
    } else {
        match parse_exit_code(&args[0]) {
            Ok(c) => {
                if args.len() > 1 {
                    state.error("exit: too many arguments");
                    return Ok(Flow::Normal(1));
                }
                c
            }
            Err(()) => {
                state.error(&format!("exit: {}: numeric argument required", args[0]));
                2
            }
        }
    };
    Ok(Flow::Exit(code))
}

fn builtin_return(state: &mut ShellState, args: &[String]) -> ExecResult {
    if state.func_depth == 0 && state.source_depth == 0 {
        state.error("return: can only `return' from a function or sourced script");
        return Ok(Flow::Normal(1));
    }
    let code = if args.is_empty() {
        state.last_status
    } else {
        match parse_exit_code(&args[0]) {
            Ok(c) => c,
            Err(()) => {
                state.error(&format!("return: {}: numeric argument required", args[0]));
                2
            }
        }
    };
    Ok(Flow::Return(code))
}

fn builtin_break(state: &mut ShellState, args: &[String], is_break: bool) -> ExecResult {
    let n: u32 = if args.is_empty() {
        1
    } else {
        match args[0].parse::<i64>() {
            Ok(v) if v >= 1 => v as u32,
            _ => {
                state.error(&format!("{}: {}: loop count out of range", if is_break { "break" } else { "continue" }, args[0]));
                return Ok(Flow::Normal(1));
            }
        }
    };
    if state.loop_depth == 0 {
        state.error(&format!("{}: only meaningful in a `for', `while', or `until' loop", if is_break { "break" } else { "continue" }));
        return Ok(Flow::Normal(0));
    }
    if is_break {
        Ok(Flow::Break(n))
    } else {
        Ok(Flow::Continue(n))
    }
}

fn builtin_shift(state: &mut ShellState, args: &[String]) -> ExecResult {
    let n: i64 = if args.is_empty() {
        1
    } else {
        match args[0].trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                state.error(&format!("shift: {}: numeric argument required", args[0]));
                return Ok(Flow::Normal(1));
            }
        }
    };
    if n < 0 || n as usize > state.positional.len() {
        state.error(&format!("shift: {}: shift count out of range", n));
        return Ok(Flow::Normal(1));
    }
    state.positional.drain(0..n as usize);
    Ok(Flow::Normal(0))
}

// ===========================================================================
// set / shopt
// ===========================================================================

fn builtin_set(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.is_empty() {
        let mut names: Vec<String> = state.vars.keys().cloned().collect();
        names.sort();
        let mut out = String::new();
        for name in &names {
            let v = &state.vars[name];
            let rendered = match &v.value {
                VarValue::Scalar(s) => shell_quote(s),
                VarValue::Array(map) => {
                    let items: Vec<String> = map.iter().map(|(i, val)| format!("[{}]={}", i, shell_quote(val))).collect();
                    format!("({})", items.join(" "))
                }
                VarValue::Assoc(map) => {
                    let items: Vec<String> = map.iter().map(|(k, val)| format!("[{}]={}", shell_quote(k), shell_quote(val))).collect();
                    format!("({})", items.join(" "))
                }
            };
            out.push_str(&format!("{}={}\n", name, rendered));
        }
        state.write_stdout_str(&out);
        return Ok(Flow::Normal(0));
    }
    let mut i = 0;
    let mut positional_set = false;
    let mut new_positional: Vec<String> = Vec::new();
    while i < args.len() {
        let a = args[i].clone();
        i += 1;
        if a == "--" {
            new_positional.extend_from_slice(&args[i..]);
            positional_set = true;
            break;
        }
        if a == "-" {
            state.options.xtrace = false;
            state.options.verbose = false;
            continue;
        }
        if a == "+" {
            continue;
        }
        let is_minus = a.starts_with('-');
        let is_plus = a.starts_with('+');
        if (is_minus || is_plus) && a.len() > 1 {
            let on = is_minus;
            let chars: Vec<char> = a[1..].chars().collect();
            let mut j = 0;
            while j < chars.len() {
                let c = chars[j];
                j += 1;
                match c {
                    'e' => state.options.errexit = on,
                    'u' => state.options.nounset = on,
                    'x' => state.options.xtrace = on,
                    'f' => state.options.noglob = on,
                    'a' => state.options.allexport = on,
                    'C' => state.options.noclobber = on,
                    'B' => state.options.braceexpand = on,
                    'n' => state.options.noexec = on,
                    'v' => state.options.verbose = on,
                    'm' => state.options.monitor = on,
                    'b' => {}
                    'h' => {}
                    'H' => state.options.histexpand = on,
                    'P' => state.options.physical = on,
                    'k' => state.options.keyword = on,
                    't' => state.options.onecmd = on,
                    'p' => {}
                    'i' => state.options.interactive = on,
                    'o' => {
                        let name = if j < chars.len() {
                            let rest: String = chars[j..].iter().collect();
                            j = chars.len();
                            Some(rest)
                        } else if i < args.len() {
                            let n = args[i].clone();
                            i += 1;
                            Some(n)
                        } else {
                            None
                        };
                        match name {
                            None => {
                                let mut out = String::new();
                                for opt in crate::state::Options::NAMES {
                                    let val = state.options.get_named(opt).unwrap_or(false);
                                    if on {
                                        out.push_str(&format!("{:<16}{}\n", opt, if val { "on" } else { "off" }));
                                    } else {
                                        out.push_str(&format!("set {}o {}\n", if val { "-" } else { "+" }, opt));
                                    }
                                }
                                state.write_stdout_str(&out);
                            }
                            Some(n) => {
                                if !state.options.set_named(&n, on) {
                                    state.error(&format!("set: {}: invalid option name", n));
                                    return Ok(Flow::Normal(2));
                                }
                                if n == "interactive" && on {
                                    state.shopt.insert("expand_aliases".into(), true);
                                }
                            }
                        }
                    }
                    'O' => {
                        let name = if j < chars.len() {
                            let rest: String = chars[j..].iter().collect();
                            j = chars.len();
                            Some(rest)
                        } else if i < args.len() {
                            let n = args[i].clone();
                            i += 1;
                            Some(n)
                        } else {
                            None
                        };
                        match name {
                            None => {
                                let keys: Vec<String> = state.shopt.keys().cloned().collect();
                                for k in keys {
                                    let v = state.shopt[&k];
                                    state.write_stdout_str(&format!("{:<28}{}\n", k, if v { "on" } else { "off" }));
                                }
                            }
                            Some(n) => {
                                if !state.set_shopt(&n, on) {
                                    state.error(&format!("set: {}: invalid shell option name", n));
                                    return Ok(Flow::Normal(2));
                                }
                            }
                        }
                    }
                    other => {
                        state.error(&format!("set: {}{}: invalid option", if on { "-" } else { "+" }, other));
                        return Ok(Flow::Normal(2));
                    }
                }
            }
            continue;
        }
        // Non-option argument: positional parameter.
        positional_set = true;
        new_positional.push(a);
    }
    if positional_set {
        state.positional = new_positional;
    }
    let _ = i;
    Ok(Flow::Normal(0))
}

fn builtin_shopt(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut set_mode = false;
    let mut unset_mode = false;
    let mut quiet = false;
    let mut print_mode = false;
    let mut options_mode = false;
    let mut names: Vec<String> = Vec::new();
    for a in args {
        if a == "--" {
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    's' => set_mode = true,
                    'u' => unset_mode = true,
                    'q' => quiet = true,
                    'p' => print_mode = true,
                    'o' => options_mode = true,
                    other => {
                        state.error(&format!("shopt: -{}: invalid option", other));
                        return Ok(Flow::Normal(2));
                    }
                }
            }
        } else {
            names.push(a.clone());
        }
    }
    if options_mode {
        let list: Vec<String> = if names.is_empty() {
            crate::state::Options::NAMES.iter().map(|s| s.to_string()).collect()
        } else {
            names
        };
        let mut status = 0;
        for n in list {
            match state.options.get_named(&n) {
                Some(v) => {
                    if set_mode {
                        state.options.set_named(&n, true);
                    } else if unset_mode {
                        state.options.set_named(&n, false);
                    } else if quiet {
                        if !v {
                            status = 1;
                        }
                    } else if print_mode {
                        state.write_stdout_str(&format!("set {}o {}\n", if v { "-" } else { "+" }, n));
                    } else {
                        state.write_stdout_str(&format!("{:<28}{}\n", n, if v { "on" } else { "off" }));
                    }
                }
                None => {
                    if !quiet {
                        state.error(&format!("shopt: {}: invalid option name", n));
                    }
                    status = 1;
                }
            }
        }
        return Ok(Flow::Normal(status));
    }
    if names.is_empty() {
        let keys: Vec<String> = state.shopt.keys().cloned().collect();
        let mut out = String::new();
        for k in keys {
            let v = state.shopt[&k];
            if print_mode {
                out.push_str(&format!("shopt {} {}\n", if v { "-s" } else { "-u" }, k));
            } else {
                out.push_str(&format!("{:<28}{}\n", k, if v { "on" } else { "off" }));
            }
        }
        state.write_stdout_str(&out);
        return Ok(Flow::Normal(0));
    }
    let mut status = 0;
    for n in names {
        match state.shopt.get(&n).copied() {
            Some(v) => {
                if set_mode {
                    state.shopt.insert(n, true);
                } else if unset_mode {
                    state.shopt.insert(n, false);
                } else if quiet {
                    if !v {
                        status = 1;
                    }
                } else if print_mode {
                    state.write_stdout_str(&format!("shopt {} {}\n", if v { "-s" } else { "-u" }, n));
                } else {
                    state.write_stdout_str(&format!("{:<28}{}\n", n, if v { "on" } else { "off" }));
                }
            }
            None => {
                if !quiet {
                    state.error(&format!("shopt: {}: invalid shell option name", n));
                }
                status = 1;
            }
        }
    }
    Ok(Flow::Normal(status))
}

// ===========================================================================
// unset / export / readonly / declare / local / let
// ===========================================================================

fn builtin_unset(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut unset_functions = false;
    let mut unset_vars = true;
    let mut names = Vec::new();
    let mut opts_done = false;
    for a in args {
        if !opts_done && a == "--" {
            opts_done = true;
            continue;
        }
        if !opts_done && a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    'f' => {
                        unset_functions = true;
                        unset_vars = false;
                    }
                    'v' => {
                        unset_vars = true;
                        unset_functions = false;
                    }
                    'n' => {}
                    other => {
                        state.error(&format!("unset: -{}: invalid option", other));
                        return Ok(Flow::Normal(2));
                    }
                }
            }
            continue;
        }
        names.push(a.clone());
    }
    let mut status = 0;
    for name in names {
        if unset_functions {
            state.functions.remove(&name);
            continue;
        }
        if !unset_vars {
            continue;
        }
        if let Some(open) = name.find('[') {
            if name.ends_with(']') {
                let base = &name[..open];
                let idx_raw = &name[open + 1..name.len() - 1];
                if state.var_readonly(base) {
                    state.error(&format!("unset: {}: cannot unset: readonly variable", base));
                    status = 1;
                    continue;
                }
                if idx_raw == "@" || idx_raw == "*" {
                    if state.var_readonly(base) {
                        state.error(&format!("unset: {}: cannot unset: readonly variable", base));
                        status = 1;
                    } else {
                        state.vars.remove(base);
                    }
                    continue;
                }
                let is_assoc = state.var_is_assoc(base);
                if is_assoc {
                    let key = expand::expand_text(state, idx_raw, 0, 0).unwrap_or_else(|_| idx_raw.to_string());
                    if let Some(var) = state.vars.get_mut(base) {
                        if let VarValue::Assoc(map) = &mut var.value {
                            map.remove(&key);
                        }
                    }
                } else {
                    let expanded = expand::expand_text(state, idx_raw, 0, 0).unwrap_or_else(|_| idx_raw.to_string());
                    if let Ok(idx) = expand::eval_arith(state, &expanded) {
                        if let Some(var) = state.vars.get_mut(base) {
                            if let VarValue::Array(map) = &mut var.value {
                                map.remove(&idx);
                            }
                        }
                    }
                }
                continue;
            }
        }
        if let Err(e) = state.unset_var(&name) {
            state.error(&format!("unset: {}", e));
            status = 1;
        }
    }
    let _ = &mut status;
    Ok(Flow::Normal(status))
}

fn builtin_export(state: &mut ShellState, args: &[String], readonly: bool) -> ExecResult {
    let name = if readonly { "readonly" } else { "export" };
    let mut print = false;
    let mut unexport = false;
    let mut operands = Vec::new();
    let mut opts_done = false;
    for a in args {
        if !opts_done && a == "--" {
            opts_done = true;
            continue;
        }
        if !opts_done && a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    'p' => print = true,
                    'n' => unexport = true,
                    'f' => {}
                    other => {
                        state.error(&format!("{}: -{}: invalid option", name, other));
                        return Ok(Flow::Normal(2));
                    }
                }
            }
            continue;
        }
        operands.push(a.clone());
    }
    let mut status = 0;
    if operands.is_empty() || print {
        let mut names: Vec<String> = if operands.is_empty() {
            state
                .vars
                .iter()
                .filter(|(_, v)| if readonly { v.readonly } else { v.exported })
                .map(|(k, _)| k.clone())
                .collect()
        } else {
            operands.clone()
        };
        names.sort();
        for n in names {
            if let Some(v) = state.vars.get(&n) {
                let rendered = match &v.value {
                    VarValue::Scalar(s) => double_quote(s),
                    VarValue::Array(map) => format!(
                        "({})",
                        map.iter()
                            .map(|(i, s)| format!("[{}]={}", i, double_quote(s)))
                            .collect::<Vec<_>>()
                            .join(" ")
                    ),
                    VarValue::Assoc(map) => format!(
                        "({})",
                        map.iter()
                            .map(|(k, s)| format!("[{}]={}", shell_quote(k), double_quote(s)))
                            .collect::<Vec<_>>()
                            .join(" ")
                    ),
                };
                let prefix = if readonly {
                    if v.readonly { "declare -r" } else { "declare --" }
                } else if v.exported {
                    "declare -x"
                } else {
                    "declare --"
                };
                state.write_stdout_str(&format!("{} {}={}\n", prefix, n, rendered));
            } else if operands.is_empty() {
            } else if readonly {
                state.error(&format!("{}: {}: not a variable", name, n));
                status = 1;
            } else {
                state.error(&format!("{}: {}: not a variable", name, n));
                status = 1;
            }
        }
        if operands.is_empty() {
            return Ok(Flow::Normal(0));
        }
    }
    for op in &operands {
        let (var_name, append, value) = split_name_value(op);
        if value.is_some() {
            if append {
                if let Err(e) = state.append_var(&var_name, value.as_deref().unwrap_or("")) {
                    state.error(&format!("{}: {}", name, e));
                    status = 1;
                    continue;
                }
            } else if let Err(e) = state.set_var(&var_name, value.clone().unwrap_or_default()) {
                state.error(&format!("{}: {}", name, e));
                status = 1;
                continue;
            }
        }
        if readonly {
            if let Err(e) = state.mark_readonly(&var_name) {
                state.error(&format!("{}: {}", name, e));
                status = 1;
            }
        } else if unexport {
            if let Err(e) = state.export_var(&var_name, false) {
                state.error(&format!("{}: {}", name, e));
                status = 1;
            }
        } else if let Err(e) = state.export_var(&var_name, true) {
            state.error(&format!("{}: {}", name, e));
            status = 1;
        }
    }
    Ok(Flow::Normal(status))
}

/// Split `name=value` / `name+=value` into `(name, append, Some(value))`, or a
/// bare name into `(name, false, None)`.
fn split_name_value(arg: &str) -> (String, bool, Option<String>) {
    if let Some(pos) = arg.find('=') {
        let (left, right) = arg.split_at(pos);
        let value = right[1..].to_string();
        if let Some(name) = left.strip_suffix('+') {
            return (name.to_string(), true, Some(value));
        }
        return (left.to_string(), false, Some(value));
    }
    (arg.to_string(), false, None)
}

/// Double-quote a value for `declare -p` / `export -p` output.
fn double_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' | '$' | '`' => {
                out.push('\\');
                out.push(c);
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

fn var_attr_prefix(v: &Var) -> String {
    let mut s = String::from("declare");
    if v.is_assoc() {
        s.push_str(" -A");
    } else if v.is_array() {
        s.push_str(" -a");
    }
    if v.integer {
        s.push_str(" -i");
    }
    if v.exported {
        s.push_str(" -x");
    }
    if v.readonly {
        s.push_str(" -r");
    }
    if s == "declare" {
        s.push_str(" --");
    }
    s
}

fn print_declared(state: &mut ShellState, names: &[String], all: bool) {
    let mut list: Vec<String> = if all {
        state.vars.keys().cloned().collect()
    } else {
        names.to_vec()
    };
    list.sort();
    let mut out = String::new();
    for n in list {
        if let Some(v) = state.vars.get(&n) {
            let prefix = var_attr_prefix(v);
            let rendered = match &v.value {
                VarValue::Scalar(s) => format!("{}={}", n, double_quote(s)),
                VarValue::Array(map) => format!(
                    "{}=({})",
                    n,
                    map.iter()
                        .map(|(i, s)| format!("[{}]={}", i, double_quote(s)))
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
                VarValue::Assoc(map) => format!(
                    "{}=({})",
                    n,
                    map.iter()
                        .map(|(k, s)| format!("[{}]={}", shell_quote(k), double_quote(s)))
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
            };
            out.push_str(&format!("{} {}\n", prefix, rendered));
        }
    }
    state.write_stdout_str(&out);
}

fn builtin_declare(state: &mut ShellState, args: &[String], local: bool) -> ExecResult {
    let mut attrs_a = false;
    let mut attrs_assoc = false;
    let mut attrs_x = false;
    let mut attrs_r = false;
    let mut attrs_i = false;
    let mut attrs_p = false;
    let mut attrs_f = false;
    let mut attrs_cap_f = false;
    let mut attrs_g = false;
    let mut operands = Vec::new();
    let mut opts_done = false;
    for a in args {
        if !opts_done && a == "--" {
            opts_done = true;
            continue;
        }
        if !opts_done && a.starts_with('-') && a.len() > 1 {
            for c in a[1..].chars() {
                match c {
                    'a' => attrs_a = true,
                    'A' => attrs_assoc = true,
                    'x' => attrs_x = true,
                    'r' => attrs_r = true,
                    'i' => attrs_i = true,
                    'p' => attrs_p = true,
                    'f' => attrs_f = true,
                    'F' => attrs_cap_f = true,
                    'g' => attrs_g = true,
                    'n' => {}
                    other => {
                        state.error(&format!("declare: -{}: invalid option", other));
                        return Ok(Flow::Normal(2));
                    }
                }
            }
            continue;
        }
        operands.push(a.clone());
    }
    if local && state.scopes.is_empty() {
        state.error("local: can only be used in a function");
        return Ok(Flow::Normal(1));
    }
    if attrs_f || attrs_cap_f {
        if operands.is_empty() {
            let mut out = String::new();
            for (n, func) in &state.functions {
                if attrs_cap_f {
                    out.push_str(&format!("{}\n", n));
                } else {
                    out.push_str(&format!("{} ()\n{}\n", n, crate::unparse::unparse_command(&func.body)));
                }
            }
            state.write_stdout_str(&out);
            return Ok(Flow::Normal(0));
        }
        let mut status = 0;
        for n in &operands {
            if let Some(func) = state.functions.get(n) {
                if attrs_cap_f {
                    state.write_stdout_str(&format!("{}\n", n));
                } else {
                    state.write_stdout_str(&format!("{} ()\n{}\n", n, crate::unparse::unparse_command(&func.body)));
                }
            } else {
                status = 1;
                if !attrs_cap_f {
                    state.error(&format!("declare: {}: not a function", n));
                }
            }
        }
        return Ok(Flow::Normal(status));
    }
    if operands.is_empty() || (attrs_p && operands.iter().all(|o| !o.contains('='))) {
        print_declared(state, &operands, operands.is_empty());
        return Ok(Flow::Normal(0));
    }
    let mut status = 0;
    let in_function = !state.scopes.is_empty();
    for op in &operands {
        let (var_name, append, value) = split_name_value(op);
        if let Some(open) = var_name.find('[') {
            if var_name.ends_with(']') {
                // Element assignment: `declare arr[2]=x`.
                let base = &var_name[..open];
                let idx_raw = &var_name[open + 1..var_name.len() - 1];
                let v = value.unwrap_or_default();
                let res = if state.var_is_assoc(base) {
                    state.set_assoc(base, idx_raw, &v, append)
                } else {
                    match expand::expand_text(state, idx_raw, 0, 0)
                        .ok()
                        .and_then(|e| expand::eval_arith(state, &e).ok())
                    {
                        Some(i) => state.set_indexed(base, i, &v, append),
                        None => Err(format!("{}: bad array subscript", var_name)),
                    }
                };
                if let Err(e) = res {
                    state.error(&format!("declare: {}", e));
                    status = 1;
                }
                continue;
            }
        }
        if !is_valid_var_name(&var_name) {
            state.error(&format!("declare: `{}': not a valid identifier", op));
            status = 1;
            continue;
        }
        if local || (in_function && !attrs_g) {
            if let Err(e) = state.declare_local(&var_name) {
                state.error(&format!("declare: {}", e));
                status = 1;
                continue;
            }
        }
        // Array/assoc type conversion.
        if attrs_assoc && !state.var_is_assoc(&var_name) {
            let prev = state.vars.get(&var_name).cloned();
            let mut v = Var::assoc();
            if let Some(p) = prev {
                v.exported = p.exported;
                v.readonly = p.readonly;
            }
            state.vars.insert(var_name.clone(), v);
        } else if attrs_a && !state.var_is_array(&var_name) {
            let prev = state.vars.get(&var_name).cloned();
            let mut v = Var::array();
            if let Some(p) = prev {
                v.exported = p.exported;
                v.readonly = p.readonly;
                if let Some(s) = p.scalar_value() {
                    if let VarValue::Array(map) = &mut v.value {
                        map.insert(0, s.to_string());
                    }
                }
            } else if state.options.allexport {
                v.exported = true;
            }
            state.vars.insert(var_name.clone(), v);
        } else {
            state.ensure_var(&var_name);
        }
        if let Some(val) = value {
            let res = if append {
                state.append_var(&var_name, &val)
            } else if state.var_is_assoc(&var_name) {
                state.set_assoc(&var_name, "0", &val, false)
            } else if let Some(v) = state.vars.get(&var_name) {
                if v.is_array() {
                    state.set_indexed(&var_name, 0, &val, false)
                } else {
                    state.set_var(&var_name, val)
                }
            } else {
                state.set_var(&var_name, val)
            };
            if let Err(e) = res {
                state.error(&format!("declare: {}", e));
                status = 1;
                continue;
            }
        }
        if let Some(v) = state.vars.get_mut(&var_name) {
            if attrs_x {
                v.exported = true;
            }
            if attrs_i {
                v.integer = true;
            }
            if attrs_r {
                v.readonly = true;
            }
        }
        if attrs_p {
            print_declared(state, &[var_name.clone()], false);
        }
    }
    Ok(Flow::Normal(status))
}

fn builtin_let(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.is_empty() {
        state.error("let: expression expected");
        return Ok(Flow::Normal(1));
    }
    let mut last = 0i64;
    let mut status = 0;
    for a in args {
        let expanded = expand::expand_text(state, a, 0, 0).unwrap_or_else(|_| a.clone());
        match expand::eval_arith(state, &expanded) {
            Ok(v) => last = v,
            Err(e) => {
                state.error(&format!("let: {}: {}", a, e.message));
                status = 1;
            }
        }
    }
    if status != 0 {
        Ok(Flow::Normal(1))
    } else {
        Ok(Flow::Normal(if last != 0 { 0 } else { 1 }))
    }
}

// ===========================================================================
// eval / exec / source / trap
// ===========================================================================

fn builtin_eval(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.is_empty() {
        return Ok(Flow::Normal(0));
    }
    let source = args.join(" ");
    let flow = executor::exec_source_flow(state, &source, "<eval>")?;
    Ok(flow)
}

fn builtin_exec(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a == "-a" || a == "-c" || a == "-l" {
            if a == "-a" {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if a.starts_with('-') && a.len() > 1 && a[1..].chars().all(|c| matches!(c, 'c' | 'l' | 'a')) {
            i += 1;
            continue;
        }
        break;
    }
    if i >= args.len() {
        // Redirections were already applied permanently by the executor for
        // `exec` without operands; with only flags this is a no-op.
        return Ok(Flow::Normal(0));
    }
    let name = &args[i];
    let rest: Vec<ExpandedArg> = args[i + 1..]
        .iter()
        .map(|a| ExpandedArg::new(a.clone(), false))
        .collect();
    let result = executor::dispatch_command(state, name, &rest, &[], DispatchMode::Normal, &Script::default(), false)?;
    let status = result.status();
    Ok(Flow::Exit(status))
}

fn builtin_source(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut operands: &[String] = args;
    if let Some(first) = args.first() {
        if first == "--" {
            operands = &args[1..];
        }
    }
    let Some(file) = operands.first() else {
        state.error("source: filename argument required");
        return Ok(Flow::Normal(2));
    };
    let resolved: PathBuf = if file.contains('/') {
        let p = Path::new(file);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            state.cwd.join(p)
        }
    } else {
        let mut found = None;
        if state.shopt_enabled("sourcepath") {
            let path_var = state.env_value("PATH").map(std::ffi::OsString::from);
            let fs = RealFs::new();
            found = find_in_path(
                std::ffi::OsStr::new(file),
                path_var.as_deref(),
                None,
                &state.cwd,
                &fs as &dyn FileSystem,
            );
        }
        match found {
            Some(p) => p,
            None => state.cwd.join(file),
        }
    };
    let content = match std::fs::read(&resolved) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => {
            state.error(&format!("{}: {}", resolved.display(), e));
            return Ok(Flow::Normal(1));
        }
    };
    if state.source_depth >= 64 {
        state.error("source: maximum nesting level exceeded");
        return Ok(Flow::Normal(1));
    }
    let saved_positional = if operands.len() > 1 {
        Some(std::mem::replace(&mut state.positional, operands[1..].to_vec()))
    } else {
        None
    };
    state.source_depth += 1;
    let display = resolved.to_string_lossy().into_owned();
    let result = executor::exec_source_flow(state, &content, &display);
    state.source_depth -= 1;
    if let Some(saved) = saved_positional {
        state.positional = saved;
    }
    match result? {
        Flow::Return(code) => Ok(Flow::Normal(code)),
        other => Ok(other),
    }
}

fn normalize_signal_name(name: &str) -> Option<String> {
    let upper = name.to_ascii_uppercase();
    let stripped = upper.strip_prefix("SIG").unwrap_or(&upper);
    if matches!(stripped, "EXIT" | "ERR" | "DEBUG" | "RETURN") {
        return Some(stripped.to_string());
    }
    if stripped == "0" {
        return Some("EXIT".to_string());
    }
    if stripped.chars().all(|c| c.is_ascii_digit()) && !stripped.is_empty() {
        let n: i32 = stripped.parse().ok()?;
        return Some(signal_name_for(n).unwrap_or(stripped).to_string());
    }
    if signal_number_for(stripped).is_some() {
        return Some(stripped.to_string());
    }
    None
}

fn builtin_trap(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut i = 0;
    let mut print_only = false;
    let mut list_only = false;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                i += 1;
                break;
            }
            "-p" => {
                print_only = true;
                i += 1;
            }
            "-l" => {
                list_only = true;
                i += 1;
            }
            a if a.starts_with('-') && a.len() > 1 => {
                // Unknown option; let it be treated as action unless it looks
                // like a signal (e.g. -INT is not valid for trap).
                break;
            }
            _ => break,
        }
    }
    if list_only {
        state.write_stdout_str(&format!("{}\n", signal_names_line()));
        return Ok(Flow::Normal(0));
    }
    if args[i..].is_empty() || print_only {
        let sigs: Vec<String> = args[i..].to_vec();
        let mut out = String::new();
        for (sig, cmd) in &state.traps {
            if sigs.is_empty() || sigs.iter().any(|s| normalize_signal_name(s).as_deref() == Some(sig.as_str())) {
                out.push_str(&format!("trap -- {} {}\n", shell_quote(cmd), sig));
            }
        }
        state.write_stdout_str(&out);
        return Ok(Flow::Normal(0));
    }
    let action = args[i].clone();
    let sig_args = &args[i + 1..];
    if sig_args.is_empty() {
        state.error("trap: usage: trap [-lp] [[arg] signal_spec ...]");
        return Ok(Flow::Normal(2));
    }
    let mut status = 0;
    for s in sig_args {
        let Some(sig) = normalize_signal_name(s) else {
            state.error(&format!("trap: {}: invalid signal specification", s));
            status = 1;
            continue;
        };
        if action == "-" {
            state.traps.remove(&sig);
            state.ignored_signals.remove(&sig);
        } else if action.is_empty() {
            state.traps.remove(&sig);
            state.ignored_signals.insert(sig, true);
        } else {
            state.ignored_signals.remove(&sig);
            state.traps.insert(sig, action.clone());
        }
    }
    Ok(Flow::Normal(status))
}

// ===========================================================================
// alias / unalias / type / command / builtin
// ===========================================================================

fn builtin_alias(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.is_empty() {
        let mut out = String::new();
        for (name, value) in &state.aliases {
            out.push_str(&format!("alias {}='{}'\n", name, value.replace('\'', "'\\''")));
        }
        state.write_stdout_str(&out);
        return Ok(Flow::Normal(0));
    }
    let mut status = 0;
    let mut out = String::new();
    for a in args {
        if let Some((name, value)) = a.split_once('=') {
            state.aliases.insert(name.to_string(), value.to_string());
        } else if let Some(value) = state.aliases.get(a) {
            out.push_str(&format!("alias {}='{}'\n", a, value.replace('\'', "'\\''")));
        } else {
            state.error(&format!("alias: {}: not found", a));
            status = 1;
        }
    }
    state.write_stdout_str(&out);
    Ok(Flow::Normal(status))
}

fn builtin_unalias(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.iter().any(|a| a == "-a") {
        state.aliases.clear();
        return Ok(Flow::Normal(0));
    }
    if args.is_empty() {
        state.error("unalias: usage: unalias [-a] name [name ...]");
        return Ok(Flow::Normal(2));
    }
    let mut status = 0;
    for a in args {
        if state.aliases.remove(a).is_none() {
            state.error(&format!("unalias: {}: not found", a));
            status = 1;
        }
    }
    Ok(Flow::Normal(status))
}

fn find_external(state: &ShellState, name: &str) -> Option<PathBuf> {
    let path_var = state.env_value("PATH").map(std::ffi::OsString::from);
    let pathext = state.env_value("PATHEXT").map(std::ffi::OsString::from);
    let fs = RealFs::new();
    find_in_path(
        std::ffi::OsStr::new(name),
        path_var.as_deref(),
        pathext.as_deref(),
        &state.cwd,
        &fs as &dyn FileSystem,
    )
}

fn builtin_type(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut all = false;
    let mut type_only = false;
    let mut path_only = false;
    let mut force_path = false;
    let mut names = Vec::new();
    for a in args {
        if a == "--" {
            continue;
        }
        if a.starts_with('-') && a.len() > 1 && a[1..].chars().all(|c| matches!(c, 'a' | 't' | 'p' | 'P' | 'f' | 'V')) {
            for c in a[1..].chars() {
                match c {
                    'a' => all = true,
                    't' => type_only = true,
                    'p' => path_only = true,
                    'P' => force_path = true,
                    'f' | 'V' => {}
                    _ => {}
                }
            }
        } else {
            names.push(a.clone());
        }
    }
    let mut status = 0;
    let mut out = String::new();
    for name in &names {
        let mut found = false;
        let mut lines: Vec<String> = Vec::new();
        if !force_path {
            if let Some(alias) = state.aliases.get(name) {
                found = true;
                lines.push(if type_only {
                    "alias".to_string()
                } else if path_only {
                    String::new()
                } else {
                    format!("{} is aliased to `{}'", name, alias)
                });
            }
            if state.functions.contains_key(name) {
                found = true;
                lines.push(if type_only {
                    "function".to_string()
                } else if path_only {
                    String::new()
                } else {
                    format!("{} is a function", name)
                });
            }
            if is_builtin(name) {
                found = true;
                lines.push(if type_only {
                    "builtin".to_string()
                } else if path_only {
                    String::new()
                } else {
                    format!("{} is a shell builtin", name)
                });
            }
        }
        if let Some(p) = find_external(state, name) {
            found = true;
            if type_only {
                lines.push("file".to_string());
            } else if path_only {
                lines.push(p.to_string_lossy().into_owned());
            } else {
                lines.push(format!("{} is {}", name, p.display()));
            }
        }
        if !found {
            status = 1;
            if !type_only {
                state.error(&format!("type: {}: not found", name));
            }
            continue;
        }
        if type_only || path_only {
            if all {
                let first = lines.into_iter().find(|l| !l.is_empty()).unwrap_or_default();
                if !first.is_empty() {
                    out.push_str(&first);
                    out.push('\n');
                }
            } else {
                let first = lines.into_iter().find(|l| !l.is_empty()).unwrap_or_default();
                if !first.is_empty() {
                    out.push_str(&first);
                    out.push('\n');
                }
            }
        } else {
            if !all {
                if let Some(l) = lines.into_iter().next() {
                    out.push_str(&l);
                    out.push('\n');
                }
            } else {
                for l in lines {
                    out.push_str(&l);
                    out.push('\n');
                }
            }
        }
    }
    state.write_stdout_str(&out);
    Ok(Flow::Normal(status))
}

fn builtin_command(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut i = 0;
    let mut verbose_v = false;
    let mut verbose_cap_v = false;
    let mut use_default_path = false;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if a.starts_with('-') && a.len() > 1 {
            let mut ok = true;
            for c in a[1..].chars() {
                match c {
                    'p' => use_default_path = true,
                    'v' => verbose_v = true,
                    'V' => {
                        verbose_cap_v = true;
                        verbose_v = false;
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                i += 1;
                continue;
            }
        }
        break;
    }
    if i >= args.len() {
        return Ok(Flow::Normal(0));
    }
    // `command -p` searches a guaranteed default PATH. Temporarily override
    // the shell's PATH for the duration of the lookup/dispatch.
    let saved_path = if use_default_path {
        let prev = state.vars.get("PATH").cloned();
        let _ = state.export_var("PATH", true);
        let _ = state.set_var("PATH", default_path());
        Some(prev)
    } else {
        None
    };
    let result = builtin_command_inner(state, args, i, verbose_v, verbose_cap_v);
    if let Some(prev) = saved_path {
        match prev {
            Some(v) => {
                state.vars.insert("PATH".to_string(), v);
            }
            None => {
                state.vars.remove("PATH");
            }
        }
    }
    result
}

fn default_path() -> String {
    if cfg!(windows) {
        "C:\\Windows\\System32;C:\\Windows".to_string()
    } else {
        "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".to_string()
    }
}

fn builtin_command_inner(
    state: &mut ShellState,
    args: &[String],
    i: usize,
    verbose_v: bool,
    verbose_cap_v: bool,
) -> ExecResult {
    if verbose_v {
        let mut status = 0;
        let mut out = String::new();
        for name in &args[i..] {
            if let Some(alias) = state.aliases.get(name) {
                out.push_str(&format!("alias {}={}\n", name, shell_quote(alias)));
            } else if state.functions.contains_key(name) {
                out.push_str(&format!("{}\n", name));
            } else if is_builtin(name) {
                out.push_str(&format!("{}\n", canonical_builtin_name(name)));
            } else if let Some(p) = find_external(state, name) {
                out.push_str(&format!("{}\n", p.display()));
            } else {
                status = 1;
            }
        }
        state.write_stdout_str(&out);
        return Ok(Flow::Normal(status));
    }
    if verbose_cap_v {
        let mut type_args = vec!["-V".to_string()];
        type_args.extend(args[i..].iter().cloned());
        return builtin_type(state, &type_args);
    }
    let name = args[i].clone();
    let rest: Vec<ExpandedArg> = args[i + 1..]
        .iter()
        .map(|a| ExpandedArg::new(a.clone(), false))
        .collect();
    executor::dispatch_command(
        state,
        &name,
        &rest,
        &[],
        DispatchMode::NoFunctions,
        &Script::default(),
        false,
    )
}

fn builtin_builtin(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.is_empty() {
        state.error("builtin: usage: builtin [shell-builtin [arg ...]]");
        return Ok(Flow::Normal(2));
    }
    let name = args[0].clone();
    if !is_builtin(&name) {
        state.error(&format!("builtin: {}: not a shell builtin", name));
        return Ok(Flow::Normal(1));
    }
    let rest: Vec<ExpandedArg> = args[1..]
        .iter()
        .map(|a| ExpandedArg::new(a.clone(), false))
        .collect();
    executor::dispatch_command(
        state,
        &name,
        &rest,
        &[],
        DispatchMode::BuiltinOnly,
        &Script::default(),
        false,
    )
}

// ===========================================================================
// test / [
// ===========================================================================

fn builtin_test(state: &mut ShellState, args: &[String], bracket: bool) -> ExecResult {
    let mut operands: Vec<String> = args.to_vec();
    if bracket {
        match operands.last() {
            Some(last) if last == "]" => {
                operands.pop();
            }
            _ => {
                state.error("[: missing `]'");
                return Ok(Flow::Normal(2));
            }
        }
    }
    match eval_test_expr(state, &operands) {
        Ok(true) => Ok(Flow::Normal(0)),
        Ok(false) => Ok(Flow::Normal(1)),
        Err(msg) => {
            state.error(&format!("{}: {}", if bracket { "[" } else { "test" }, msg));
            Ok(Flow::Normal(2))
        }
    }
}

struct TestParser<'a> {
    args: &'a [String],
    pos: usize,
    cwd: PathBuf,
}

impl<'a> TestParser<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.args.get(self.pos).map(|s| s.as_str())
    }
    fn bump(&mut self) -> Option<&'a str> {
        let v = self.args.get(self.pos).map(|s| s.as_str());
        if v.is_some() {
            self.pos += 1;
        }
        v
    }
    fn parse_or(&mut self) -> Result<bool, String> {
        let mut left = self.parse_and()?;
        while self.peek() == Some("-o") {
            self.bump();
            let right = self.parse_and()?;
            left = left || right;
        }
        Ok(left)
    }
    fn parse_and(&mut self) -> Result<bool, String> {
        let mut left = self.parse_not()?;
        while self.peek() == Some("-a") {
            self.bump();
            let right = self.parse_not()?;
            left = left && right;
        }
        Ok(left)
    }
    fn parse_not(&mut self) -> Result<bool, String> {
        if self.peek() == Some("!") {
            self.bump();
            let v = self.parse_not()?;
            return Ok(!v);
        }
        self.parse_primary()
    }
    fn parse_primary(&mut self) -> Result<bool, String> {
        let Some(first) = self.peek() else {
            return Err("argument expected".to_string());
        };
        if first == "(" {
            self.bump();
            let v = self.parse_or()?;
            if self.bump() != Some(")") {
                return Err("`)' expected".to_string());
            }
            return Ok(v);
        }
        // Binary operator: three-token lookahead.
        if let Some(op) = self.args.get(self.pos + 1).map(|s| s.as_str()) {
            if is_test_binop(op) {
                let lhs = self.bump().unwrap().to_string();
                self.bump();
                let Some(rhs) = self.bump() else {
                    return Err(format!("{}: argument expected", op));
                };
                return test_binop(&lhs, op, rhs, &self.cwd);
            }
        }
        if is_test_unary(first) {
            if self.pos + 1 >= self.args.len() {
                return Err(format!("{}: argument expected", first));
            }
            self.bump();
            let arg = self.bump().unwrap();
            return test_unary(first, arg, &self.cwd);
        }
        self.bump();
        Ok(!first.is_empty())
    }
}

fn is_test_unary(op: &str) -> bool {
    matches!(
        op,
        "-n" | "-z" | "-e" | "-a" | "-f" | "-d" | "-r" | "-w" | "-x" | "-s" | "-L" | "-h"
            | "-b" | "-c" | "-p" | "-S" | "-t" | "-g" | "-u" | "-k" | "-O" | "-G" | "-v"
    )
}

fn is_test_binop(op: &str) -> bool {
    matches!(
        op,
        "=" | "==" | "!=" | "<" | ">" | "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" | "-nt"
            | "-ot" | "-ef"
    )
}

fn eval_test_expr(state: &mut ShellState, args: &[String]) -> Result<bool, String> {
    // POSIX special cases for small argument counts.
    match args.len() {
        0 => return Ok(false),
        1 => return Ok(!args[0].is_empty()),
        _ => {}
    }
    let mut parser = TestParser {
        args,
        pos: 0,
        cwd: state.cwd.clone(),
    };
    let result = parser.parse_or()?;
    if parser.pos != args.len() {
        return Err(format!("{}: unexpected operator", args[parser.pos]));
    }
    let _ = state;
    Ok(result)
}

fn test_unary(op: &str, arg: &str, cwd: &Path) -> Result<bool, String> {
    let path = if Path::new(arg).is_absolute() {
        PathBuf::from(arg)
    } else {
        cwd.join(arg)
    };
    Ok(match op {
        "-n" => !arg.is_empty(),
        "-z" => arg.is_empty(),
        "-e" | "-a" => std::fs::symlink_metadata(&path).is_ok(),
        "-f" => std::fs::metadata(&path).map(|m| m.is_file()).unwrap_or(false),
        "-d" => std::fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false),
        "-s" => std::fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false),
        "-L" | "-h" => std::fs::symlink_metadata(&path).map(|m| m.file_type().is_symlink()).unwrap_or(false),
        "-r" | "-w" | "-x" => {
            let mode = match op {
                "-r" => 4,
                "-w" => 2,
                _ => 1,
            };
            #[cfg(unix)]
            {
                use std::ffi::CString;
                use std::os::unix::ffi::OsStrExt;
                match CString::new(path.as_os_str().as_bytes()) {
                    Ok(c) => unsafe { libc::access(c.as_ptr(), mode) == 0 },
                    Err(_) => false,
                }
            }
            #[cfg(not(unix))]
            {
                let _ = mode;
                std::fs::metadata(&path).is_ok()
            }
        }
        "-t" => {
            let fd: i32 = arg.trim().parse().unwrap_or(-1);
            #[cfg(unix)]
            {
                fd >= 0 && unsafe { libc::isatty(fd) == 1 }
            }
            #[cfg(not(unix))]
            {
                let _ = fd;
                false
            }
        }
        "-b" | "-c" | "-p" | "-S" => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::FileTypeExt;
                std::fs::symlink_metadata(&path)
                    .map(|m| {
                        let ft = m.file_type();
                        match op {
                            "-b" => ft.is_block_device(),
                            "-c" => ft.is_char_device(),
                            "-p" => ft.is_fifo(),
                            "-S" => ft.is_socket(),
                            _ => false,
                        }
                    })
                    .unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                let _ = &path;
                false
            }
        }
        "-g" | "-u" | "-k" => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::metadata(&path)
                    .map(|m| {
                        let bits = m.permissions().mode();
                        match op {
                            "-g" => bits & 0o2000 != 0,
                            "-u" => bits & 0o4000 != 0,
                            _ => bits & 0o1000 != 0,
                        }
                    })
                    .unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                let _ = &path;
                false
            }
        }
        "-O" | "-G" => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                std::fs::metadata(&path)
                    .map(|m| {
                        if op == "-O" {
                            m.uid() == unsafe { libc::getuid() }
                        } else {
                            m.gid() == unsafe { libc::getgid() }
                        }
                    })
                    .unwrap_or(false)
            }
            #[cfg(not(unix))]
            {
                let _ = &path;
                false
            }
        }
        "-v" => {
            // Builtin `test -v` isn't standard but harmless: treat as non-empty.
            !arg.is_empty()
        }
        _ => return Err(format!("{}: unary operator expected", op)),
    })
}

fn test_binop(lhs: &str, op: &str, rhs: &str, cwd: &Path) -> Result<bool, String> {
    Ok(match op {
        "=" | "==" => lhs == rhs,
        "!=" => lhs != rhs,
        "<" => lhs < rhs,
        ">" => lhs > rhs,
        "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => {
            let a: i64 = lhs.trim().parse().map_err(|_| format!("{}: integer expression expected", lhs))?;
            let b: i64 = rhs.trim().parse().map_err(|_| format!("{}: integer expression expected", rhs))?;
            match op {
                "-eq" => a == b,
                "-ne" => a != b,
                "-lt" => a < b,
                "-le" => a <= b,
                "-gt" => a > b,
                _ => a >= b,
            }
        }
        "-nt" | "-ot" | "-ef" => {
            let lp = if Path::new(lhs).is_absolute() { PathBuf::from(lhs) } else { cwd.join(lhs) };
            let rp = if Path::new(rhs).is_absolute() { PathBuf::from(rhs) } else { cwd.join(rhs) };
            let lm = std::fs::metadata(&lp);
            let rm = std::fs::metadata(&rp);
            match op {
                "-nt" => match (lm.as_ref().ok().and_then(|m| m.modified().ok()), rm.as_ref().ok().and_then(|m| m.modified().ok())) {
                    (Some(a), Some(b)) => a > b,
                    (Some(_), None) => true,
                    _ => false,
                },
                "-ot" => match (lm.as_ref().ok().and_then(|m| m.modified().ok()), rm.as_ref().ok().and_then(|m| m.modified().ok())) {
                    (Some(a), Some(b)) => a < b,
                    (None, Some(_)) => true,
                    _ => false,
                },
                _ => match (lm, rm) {
                    (Ok(a), Ok(b)) => {
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::MetadataExt;
                            a.dev() == b.dev() && a.ino() == b.ino()
                        }
                        #[cfg(not(unix))]
                        {
                            let _ = (a, b);
                            false
                        }
                    }
                    _ => false,
                },
            }
        }
        _ => return Err(format!("{}: binary operator expected", op)),
    })
}

// ===========================================================================
// read / mapfile / getopts
// ===========================================================================

fn builtin_read(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut raw = false;
    let mut prompt: Option<String> = None;
    let mut nchars: Option<usize> = None;
    let mut exact_n = false;
    let mut delim = b'\n';
    let mut array_name: Option<String> = None;
    let mut names: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].clone();
        i += 1;
        if a == "--" {
            names.extend_from_slice(&args[i..]);
            break;
        }
        if a.starts_with('-') && a.len() > 1 && names.is_empty() {
            let chars: Vec<char> = a[1..].chars().collect();
            let mut j = 0;
            while j < chars.len() {
                let c = chars[j];
                j += 1;
                let mut take_value = |state: &mut ShellState| -> Option<String> {
                    if j < chars.len() {
                        let rest: String = chars[j..].iter().collect();
                        j = chars.len();
                        Some(rest)
                    } else if i < args.len() {
                        let v = args[i].clone();
                        i += 1;
                        Some(v)
                    } else {
                        state.error(&format!("read: -{}: option requires an argument", c));
                        None
                    }
                };
                match c {
                    'r' => raw = true,
                    's' | 'e' => {}
                    'p' => {
                        if let Some(v) = take_value(state) {
                            prompt = Some(v);
                        } else {
                            return Ok(Flow::Normal(2));
                        }
                    }
                    'n' => {
                        if let Some(v) = take_value(state) {
                            nchars = v.trim().parse().ok();
                        } else {
                            return Ok(Flow::Normal(2));
                        }
                    }
                    'N' => {
                        if let Some(v) = take_value(state) {
                            nchars = v.trim().parse().ok();
                            exact_n = true;
                        } else {
                            return Ok(Flow::Normal(2));
                        }
                    }
                    'd' => {
                        if let Some(v) = take_value(state) {
                            delim = v.as_bytes().first().copied().unwrap_or(0);
                        } else {
                            return Ok(Flow::Normal(2));
                        }
                    }
                    'a' => {
                        if let Some(v) = take_value(state) {
                            array_name = Some(v);
                        } else {
                            return Ok(Flow::Normal(2));
                        }
                    }
                    't' | 'u' => {
                        if take_value(state).is_none() {
                            return Ok(Flow::Normal(2));
                        }
                    }
                    'i' => {
                        let _ = take_value(state);
                    }
                    other => {
                        state.error(&format!("read: -{}: invalid option", other));
                        return Ok(Flow::Normal(2));
                    }
                }
            }
            continue;
        }
        names.push(a);
    }
    if names.is_empty() && array_name.is_none() {
        names.push("REPLY".to_string());
    }
    if let Some(p) = &prompt {
        state.write_stderr_str(p);
    }
    // Read bytes, handling backslash line continuation when not -r.
    let mut buf: Vec<u8> = Vec::new();
    let mut eof = false;
    loop {
        let chunk = if let Some(n) = nchars {
            if exact_n {
                state.io.stdin.read_until_n(delim, Some(n))
            } else {
                state.io.stdin.read_until_n(delim, Some(n))
            }
        } else {
            state.io.stdin.read_until(delim)
        };
        let Ok(chunk) = chunk else {
            return Ok(Flow::Normal(1));
        };
        if chunk.is_empty() {
            eof = true;
            break;
        }
        buf.extend_from_slice(&chunk);
        if !raw && delim == b'\n' && !exact_n {
            // If the line ends with an odd number of backslashes before the
            // newline, remove the backslash+newline and read more.
            let mut bs = 0;
            for &b in buf.iter().rev().skip(1) {
                if b == b'\\' {
                    bs += 1;
                } else {
                    break;
                }
            }
            if bs % 2 == 1 {
                buf.pop(); // newline
                buf.pop(); // backslash
                continue;
            }
        }
        break;
    }
    if buf.is_empty() && eof {
        return Ok(Flow::Normal(1));
    }
    // Strip the trailing delimiter (unless -N exact).
    if !(exact_n && nchars.is_some()) && buf.last() == Some(&delim) {
        buf.pop();
    }
    // Process backslashes when not raw.
    let mut text = if raw {
        String::from_utf8_lossy(&buf).into_owned()
    } else {
        let mut out: Vec<u8> = Vec::new();
        let mut k = 0;
        while k < buf.len() {
            if buf[k] == b'\\' && k + 1 < buf.len() {
                out.push(buf[k + 1]);
                k += 2;
            } else {
                out.push(buf[k]);
                k += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let ifs = state.ifs();
    if let Some(arr) = array_name {
        let fields = read_split_all(&text, &ifs);
        let _ = state.unset_var(&arr);
        for (idx, f) in fields.into_iter().enumerate() {
            if let Err(e) = state.set_indexed(&arr, idx as i64, &f, false) {
                state.error(&format!("read: {}", e));
                return Ok(Flow::Normal(1));
            }
        }
        return Ok(Flow::Normal(0));
    }
    if names.len() == 1 {
        let value = ifs_trim(&text, &ifs);
        if let Err(e) = state.set_var(&names[0], value) {
            state.error(&format!("read: {}", e));
            return Ok(Flow::Normal(1));
        }
        return Ok(Flow::Normal(0));
    }
    let fields = read_split_limited(&text, &ifs, names.len());
    for (idx, name) in names.iter().enumerate() {
        let value = fields.get(idx).cloned().unwrap_or_default();
        if !is_valid_var_name(name) {
            state.error(&format!("read: `{}': not a valid identifier", name));
            return Ok(Flow::Normal(2));
        }
        if let Err(e) = state.set_var(name, value) {
            state.error(&format!("read: {}", e));
            return Ok(Flow::Normal(1));
        }
    }
    let _ = &mut text;
    Ok(Flow::Normal(0))
}

fn is_ifs_char(c: char, ifs: &str) -> bool {
    ifs.contains(c)
}

fn ifs_trim(s: &str, ifs: &str) -> String {
    if ifs.is_empty() {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut start = 0;
    while start < chars.len() && is_ifs_char(chars[start], ifs) {
        start += 1;
    }
    let mut end = chars.len();
    while end > start && is_ifs_char(chars[end - 1], ifs) {
        end -= 1;
    }
    chars[start..end].iter().collect()
}

/// Split for `read`: like field splitting, but a non-whitespace IFS delimiter
/// yields an empty field and trailing delimiters do not.
fn read_split_all(s: &str, ifs: &str) -> Vec<String> {
    read_split_limited(s, ifs, usize::MAX)
}

fn read_split_limited(s: &str, ifs: &str, max_fields: usize) -> Vec<String> {
    if ifs.is_empty() {
        return vec![s.to_string()];
    }
    let ifs_ws: Vec<char> = ifs.chars().filter(|c| matches!(c, ' ' | '\t' | '\n')).collect();
    let ifs_nonws: Vec<char> = ifs.chars().filter(|c| !matches!(c, ' ' | '\t' | '\n')).collect();
    let chars: Vec<char> = s.chars().collect();
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    while i < chars.len() && ifs_ws.contains(&chars[i]) {
        i += 1;
    }
    while i < chars.len() {
        if fields.len() + 1 == max_fields {
            // Last field gets the remainder, trimmed of trailing IFS whitespace.
            let rest: String = chars[i..].iter().collect();
            let trimmed = rest.trim_end_matches(|c| ifs_ws.contains(&c));
            fields.push(trimmed.to_string());
            return fields;
        }
        let c = chars[i];
        if ifs_ws.contains(&c) {
            let mut j = i;
            while j < chars.len() && ifs_ws.contains(&chars[j]) {
                j += 1;
            }
            let mut had_nonws = false;
            if j < chars.len() && ifs_nonws.contains(&chars[j]) {
                had_nonws = true;
                j += 1;
                while j < chars.len() && ifs_ws.contains(&chars[j]) {
                    j += 1;
                }
            }
            if !cur.is_empty() {
                fields.push(std::mem::take(&mut cur));
            } else if had_nonws {
                fields.push(String::new());
            }
            i = j;
            continue;
        }
        if ifs_nonws.contains(&c) {
            i += 1;
            if !cur.is_empty() {
                fields.push(std::mem::take(&mut cur));
            } else {
                fields.push(String::new());
            }
            while i < chars.len() && ifs_ws.contains(&chars[i]) {
                i += 1;
            }
            continue;
        }
        cur.push(c);
        i += 1;
    }
    if !cur.is_empty() {
        fields.push(cur);
    }
    fields
}

fn builtin_mapfile(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut strip = false;
    let mut count: Option<usize> = None;
    let mut origin = 0i64;
    let mut skip = 0usize;
    let mut delim = b'\n';
    let mut target: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].clone();
        i += 1;
        if a == "--" {
            if i < args.len() {
                target = Some(args[i].clone());
            }
            break;
        }
        if a.starts_with('-') && a.len() > 1 && target.is_none() {
            let chars: Vec<char> = a[1..].chars().collect();
            let mut j = 0;
            while j < chars.len() {
                let c = chars[j];
                j += 1;
                let mut take = |state: &mut ShellState| -> Option<String> {
                    if j < chars.len() {
                        let rest: String = chars[j..].iter().collect();
                        j = chars.len();
                        Some(rest)
                    } else if i < args.len() {
                        let v = args[i].clone();
                        i += 1;
                        Some(v)
                    } else {
                        state.error(&format!("mapfile: -{}: option requires an argument", c));
                        None
                    }
                };
                match c {
                    't' => strip = true,
                    'n' => {
                        count = take(state).and_then(|v| v.trim().parse().ok());
                    }
                    'O' => {
                        origin = take(state).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                    }
                    's' => {
                        skip = take(state).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                    }
                    'd' => {
                        delim = take(state).and_then(|v| v.as_bytes().first().copied()).unwrap_or(b'\n');
                    }
                    'u' | 'C' | 'c' => {
                        let _ = take(state);
                    }
                    other => {
                        state.error(&format!("mapfile: -{}: invalid option", other));
                        return Ok(Flow::Normal(2));
                    }
                }
            }
            continue;
        }
        if target.is_none() {
            target = Some(a);
        }
    }
    let name = target.unwrap_or_else(|| "MAPFILE".to_string());
    if !is_valid_var_name(&name) {
        state.error(&format!("mapfile: `{}': not a valid identifier", name));
        return Ok(Flow::Normal(2));
    }
    let _ = state.unset_var(&name);
    let mut lines: Vec<String> = Vec::new();
    let mut skipped = 0usize;
    loop {
        let Ok(chunk) = state.io.stdin.read_until(delim) else {
            break;
        };
        if chunk.is_empty() {
            break;
        }
        let mut line_bytes = chunk;
        if line_bytes.last() == Some(&delim) {
            line_bytes.pop();
        }
        let _ = strip;
        if skipped < skip {
            skipped += 1;
            continue;
        }
        lines.push(String::from_utf8_lossy(&line_bytes).into_owned());
        if let Some(c) = count {
            if lines.len() >= c {
                break;
            }
        }
    }
    let mut idx = origin;
    for line in lines {
        if let Err(e) = state.set_indexed(&name, idx, &line, false) {
            state.error(&format!("mapfile: {}", e));
            return Ok(Flow::Normal(1));
        }
        idx += 1;
    }
    Ok(Flow::Normal(0))
}

fn builtin_getopts(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.len() < 2 {
        state.error("getopts: usage: getopts optstring name [arg ...]");
        return Ok(Flow::Normal(2));
    }
    let optstring_raw = &args[0];
    let silent = optstring_raw.starts_with(':');
    let optstring: Vec<char> = optstring_raw.trim_start_matches(':').chars().collect();
    let var_name = &args[1];
    if !is_valid_var_name(var_name) {
        state.error(&format!("getopts: `{}': not a valid identifier", var_name));
        return Ok(Flow::Normal(2));
    }
    let explicit_args: Vec<String> = args[2..].to_vec();
    let use_explicit = !explicit_args.is_empty();
    let argv: Vec<String> = if use_explicit {
        explicit_args
    } else {
        state.positional.clone()
    };

    let mut optind: usize = state.get_var("OPTIND").and_then(|s| s.parse().ok()).unwrap_or(1);
    if optind == 0 {
        optind = 1;
    }
    let mut char_pos = state.getopts_char;
    let mut idx = optind - 1;

    loop {
        if idx >= argv.len() {
            let _ = state.set_var(var_name, "?");
            let _ = state.set_var("OPTIND", (idx + 1).to_string());
            state.getopts_char = 0;
            return Ok(Flow::Normal(1));
        }
        let arg = &argv[idx];
        if char_pos == 0 {
            if arg == "--" {
                let _ = state.set_var(var_name, "?");
                let _ = state.set_var("OPTIND", (idx + 2).to_string());
                state.getopts_char = 0;
                return Ok(Flow::Normal(1));
            }
            if !arg.starts_with('-') || arg == "-" {
                let _ = state.set_var(var_name, "?");
                let _ = state.set_var("OPTIND", (idx + 1).to_string());
                state.getopts_char = 0;
                return Ok(Flow::Normal(1));
            }
        }
        let arg_chars: Vec<char> = arg.chars().skip(1).collect();
        if char_pos >= arg_chars.len() {
            idx += 1;
            char_pos = 0;
            continue;
        }
        let c = arg_chars[char_pos];
        char_pos += 1;
        // Find option in optstring.
        let pos = optstring.iter().position(|&x| x == c);
        let Some(pos) = pos else {
            // Unknown option.
            let mut next_idx = idx;
            let mut next_pos = char_pos;
            if next_pos >= arg_chars.len() {
                next_idx += 1;
                next_pos = 0;
            }
            let _ = state.set_var("OPTIND", (next_idx + 1).to_string());
            state.getopts_char = next_pos;
            let _ = state.set_var(var_name, "?");
            if silent {
                let _ = state.set_var("OPTARG", c.to_string());
            } else {
                state.error(&format!("getopts: illegal option -- {}", c));
                let _ = state.unset_var("OPTARG");
            }
            return Ok(Flow::Normal(0));
        };
        let takes_arg = optstring.get(pos + 1) == Some(&':');
        if takes_arg {
            if char_pos < arg_chars.len() {
                let rest: String = arg_chars[char_pos..].iter().collect();
                let _ = state.set_var("OPTARG", rest);
                let _ = state.set_var("OPTIND", (idx + 2).to_string());
                state.getopts_char = 0;
            } else if idx + 1 < argv.len() {
                let _ = state.set_var("OPTARG", argv[idx + 1].clone());
                let _ = state.set_var("OPTIND", (idx + 3).to_string());
                state.getopts_char = 0;
            } else {
                let _ = state.set_var("OPTIND", (idx + 2).to_string());
                state.getopts_char = 0;
                if silent {
                    let _ = state.set_var(var_name, ":");
                    let _ = state.set_var("OPTARG", c.to_string());
                } else {
                    state.error(&format!("getopts: option requires an argument -- {}", c));
                    let _ = state.set_var(var_name, "?");
                    let _ = state.unset_var("OPTARG");
                }
                return Ok(Flow::Normal(0));
            }
        } else {
            let mut next_idx = idx;
            let mut next_pos = char_pos;
            if next_pos >= arg_chars.len() {
                next_idx += 1;
                next_pos = 0;
            }
            let _ = state.set_var("OPTIND", (next_idx + 1).to_string());
            state.getopts_char = next_pos;
            let _ = state.unset_var("OPTARG");
        }
        let _ = state.set_var(var_name, c.to_string());
        return Ok(Flow::Normal(0));
    }
}

// ===========================================================================
// jobs / wait / kill / umask / dirs / history / misc
// ===========================================================================

fn builtin_wait(state: &mut ShellState, args: &[String]) -> ExecResult {
    state.poll_jobs();
    let targets: Vec<u32> = args.iter().filter_map(|a| a.parse::<u32>().ok()).collect();
    let mut last_status = 0;
    let mut handled: Vec<u32> = Vec::new();
    let mut handles_to_join: Vec<(u32, std::thread::JoinHandle<i32>)> = Vec::new();
    {
        let mut jobs = match state.jobs.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut remove_ids = Vec::new();
        for job in jobs.iter_mut() {
            if !targets.is_empty() && !targets.contains(&job.pid) {
                continue;
            }
            handled.push(job.pid);
            if job.done {
                if let Some(s) = job.status {
                    last_status = s;
                }
                remove_ids.push(job.id);
                continue;
            }
            match &mut job.proc {
                JobProc::Child(child) => match child.wait() {
                    Ok(st) => {
                        let code = if let Some(c) = st.code() {
                            c
                        } else {
                            #[cfg(unix)]
                            {
                                use std::os::unix::process::ExitStatusExt;
                                st.signal().map(|s| 128 + s).unwrap_or(1)
                            }
                            #[cfg(not(unix))]
                            {
                                1
                            }
                        };
                        job.done = true;
                        job.status = Some(code);
                        last_status = code;
                    }
                    Err(_) => {
                        job.done = true;
                        job.status = Some(1);
                        last_status = 1;
                    }
                },
                JobProc::Threads(handles) => {
                    let taken = std::mem::take(handles);
                    for h in taken {
                        let pid = job.pid;
                        handles_to_join.push((pid, h));
                    }
                    job.done = true;
                    if job.status.is_none() {
                        job.status = Some(0);
                    }
                }
            }
            remove_ids.push(job.id);
        }
        jobs.retain(|j| !remove_ids.contains(&j.id));
    }
    for (pid, h) in handles_to_join {
        if let Ok(code) = h.join() {
            last_status = code;
            let mut jobs = match state.jobs.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            for j in jobs.iter_mut() {
                if j.pid == pid {
                    j.status = Some(code);
                }
            }
        }
    }
    if !targets.is_empty() {
        // Waiting for a pid that is not one of our jobs: bash reports 127.
        for t in &targets {
            if !handled.contains(t) {
                last_status = 127;
            }
        }
    }
    state.last_bg_status = Some(last_status);
    Ok(Flow::Normal(last_status))
}

fn builtin_jobs(state: &mut ShellState, _args: &[String]) -> ExecResult {
    state.poll_jobs();
    let jobs = match state.jobs.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let mut out = String::new();
    for job in jobs.iter() {
        let state_str = if job.done {
            match job.status {
                Some(0) => "Done".to_string(),
                Some(c) => format!("Exit {}", c),
                None => "Done".to_string(),
            }
        } else {
            "Running".to_string()
        };
        out.push_str(&format!("[{}] {}  {}\n", job.id, state_str, job.command));
    }
    drop(jobs);
    state.write_stdout_str(&out);
    Ok(Flow::Normal(0))
}

#[cfg(target_os = "macos")]
const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1), ("INT", 2), ("QUIT", 3), ("ILL", 4), ("TRAP", 5), ("ABRT", 6), ("EMT", 7),
    ("FPE", 8), ("KILL", 9), ("BUS", 10), ("SEGV", 11), ("SYS", 12), ("PIPE", 13), ("ALRM", 14),
    ("TERM", 15), ("URG", 16), ("STOP", 17), ("TSTP", 18), ("CONT", 19), ("CHLD", 20), ("TTIN", 21),
    ("TTOU", 22), ("IO", 23), ("XCPU", 24), ("XFSZ", 25), ("VTALRM", 26), ("PROF", 27),
    ("WINCH", 28), ("INFO", 29), ("USR1", 30), ("USR2", 31),
];

#[cfg(not(target_os = "macos"))]
const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1), ("INT", 2), ("QUIT", 3), ("ILL", 4), ("TRAP", 5), ("ABRT", 6), ("BUS", 7),
    ("FPE", 8), ("KILL", 9), ("USR1", 10), ("SEGV", 11), ("USR2", 12), ("PIPE", 13),
    ("ALRM", 14), ("TERM", 15), ("STKFLT", 16), ("CHLD", 17), ("CONT", 18), ("STOP", 19),
    ("TSTP", 20), ("TTIN", 21), ("TTOU", 22), ("URG", 23), ("XCPU", 24), ("XFSZ", 25),
    ("VTALRM", 26), ("PROF", 27), ("WINCH", 28), ("IO", 29), ("PWR", 30), ("SYS", 31),
];

fn signal_number_for(name: &str) -> Option<i32> {
    if let Ok(n) = name.parse::<i32>() {
        return Some(n);
    }
    let upper = name.to_ascii_uppercase();
    let stripped = upper.strip_prefix("SIG").unwrap_or(&upper);
    SIGNALS.iter().find(|(n, _)| *n == stripped).map(|(_, v)| *v)
}

fn signal_name_for(num: i32) -> Option<&'static str> {
    SIGNALS.iter().find(|(_, v)| *v == num).map(|(n, _)| *n)
}

fn signal_names_line() -> String {
    SIGNALS
        .iter()
        .map(|(n, _)| format!("{}) SIG{}", signal_number_for(n).unwrap_or(0), n))
        .collect::<Vec<_>>()
        .join(" ")
}

fn builtin_kill(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.is_empty() {
        state.error("kill: usage: kill [-s sigspec | -n signum | -sigspec] pid | jobspec ... or kill -l [sigspec]");
        return Ok(Flow::Normal(2));
    }
    let mut i = 0;
    let mut sig: i32 = 15;
    let mut list_mode = false;
    let mut list_arg: Option<String> = None;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if list_mode {
            list_arg = Some(a.clone());
            i += 1;
            continue;
        }
        if a == "-l" || a == "-L" {
            list_mode = true;
            i += 1;
            continue;
        }
        if a == "-s" || a == "-n" {
            i += 1;
            if i >= args.len() {
                state.error(&format!("kill: {}: option requires an argument", a));
                return Ok(Flow::Normal(2));
            }
            match signal_number_for(&args[i]) {
                Some(n) => sig = n,
                None => {
                    state.error(&format!("kill: {}: invalid signal specification", args[i]));
                    return Ok(Flow::Normal(1));
                }
            }
            i += 1;
            continue;
        }
        if a.starts_with('-') && a.len() > 1 {
            let name = &a[1..];
            if let Some(n) = signal_number_for(name) {
                sig = n;
                i += 1;
                continue;
            }
            state.error(&format!("kill: {}: invalid option", a));
            return Ok(Flow::Normal(2));
        }
        break;
    }
    if list_mode {
        match list_arg {
            None => {
                state.write_stdout_str(&format!("{}\n", signal_names_line()));
            }
            Some(arg) => {
                if let Ok(n) = arg.parse::<i32>() {
                    let code = if n > 128 { n - 128 } else { n };
                    if let Some(name) = signal_name_for(code) {
                        state.write_stdout_str(&format!("{}\n", name));
                    } else {
                        return Ok(Flow::Normal(1));
                    }
                } else if let Some(n) = signal_number_for(&arg) {
                    state.write_stdout_str(&format!("{}\n", n));
                } else {
                    state.error(&format!("kill: {}: invalid signal specification", arg));
                    return Ok(Flow::Normal(1));
                }
            }
        }
        return Ok(Flow::Normal(0));
    }
    let mut status = 0;
    let pids = &args[i..];
    if pids.is_empty() {
        state.error("kill: usage: kill [-s sigspec | -n signum | -sigspec] pid | jobspec ...");
        return Ok(Flow::Normal(2));
    }
    for p in pids {
        match p.parse::<i32>() {
            Ok(pid) => {
                #[cfg(unix)]
                {
                    let rc = unsafe { libc::kill(pid, sig) };
                    if rc != 0 {
                        let e = std::io::Error::last_os_error();
                        state.error(&format!("kill: ({}) - {}", pid, e));
                        status = 1;
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = (pid, sig);
                    state.error(&format!("kill: ({}) - Operation not supported", pid));
                    status = 1;
                }
            }
            Err(_) => {
                state.error(&format!("kill: {}: arguments must be process or job IDs", p));
                status = 1;
            }
        }
    }
    Ok(Flow::Normal(status))
}

fn builtin_umask(state: &mut ShellState, args: &[String]) -> ExecResult {
    #[cfg(unix)]
    {
        let mut i = 0;
        let mut symbolic = false;
        while i < args.len() && args[i] == "-S" {
            symbolic = true;
            i += 1;
        }
        if i >= args.len() {
            let cur = unsafe {
                let old = libc::umask(0);
                libc::umask(old);
                old
            };
            if symbolic {
                let perms = !cur & 0o777;
                let fmt = |shift: u32| -> String {
                    let bits = (perms >> shift) & 7;
                    let mut s = String::new();
                    if bits & 4 != 0 {
                        s.push('r');
                    }
                    if bits & 2 != 0 {
                        s.push('w');
                    }
                    if bits & 1 != 0 {
                        s.push('x');
                    }
                    s
                };
                state.write_stdout_str(&format!("u={},g={},o={}\n", fmt(6), fmt(3), fmt(0)));
            } else {
                state.write_stdout_str(&format!("{:04o}\n", cur));
            }
            return Ok(Flow::Normal(0));
        }
        let arg = &args[i];
        if let Ok(mode) = u32::from_str_radix(arg, 8) {
            if mode <= 0o777 {
                unsafe {
                    libc::umask(mode as libc::mode_t);
                }
                return Ok(Flow::Normal(0));
            }
        }
        state.error(&format!("umask: {}: octal number out of range", arg));
        Ok(Flow::Normal(1))
    }
    #[cfg(not(unix))]
    {
        let _ = args;
        state.write_stdout_str("0022\n");
        Ok(Flow::Normal(0))
    }
}

fn dir_stack_listing(state: &ShellState) -> Vec<PathBuf> {
    let mut list = vec![state.cwd.clone()];
    for d in state.dir_stack.iter().rev() {
        list.push(d.clone());
    }
    list
}

fn builtin_dirs(state: &mut ShellState, args: &[String]) -> ExecResult {
    let mut per_line = false;
    let mut numbered = false;
    let mut clear = false;
    let mut i = 0;
    let mut index: Option<i64> = None;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-c" => clear = true,
            "-p" => per_line = true,
            "-v" => {
                numbered = true;
                per_line = true;
            }
            "-l" => {}
            "-cl" | "-lc" => clear = true,
            _ => {
                if let Some(stripped) = a.strip_prefix('+').or_else(|| a.strip_prefix('-')) {
                    let neg = a.starts_with('-');
                    if let Ok(n) = stripped.parse::<i64>() {
                        index = Some(if neg { -n } else { n });
                    }
                }
            }
        }
        i += 1;
    }
    if clear {
        state.dir_stack.clear();
        return Ok(Flow::Normal(0));
    }
    let list = dir_stack_listing(state);
    if let Some(n) = index {
        let len = list.len() as i64;
        let pos = if n < 0 { (len + n).rem_euclid(len) } else { n.rem_euclid(len) } as usize;
        if let Some(p) = list.get(pos) {
            state.write_stdout_str(&format!("{}\n", p.display()));
            return Ok(Flow::Normal(0));
        }
        return Ok(Flow::Normal(1));
    }
    let home = state.get_var("HOME").unwrap_or_default();
    let display_path = |p: &Path| -> String {
        let s = p.to_string_lossy().into_owned();
        if !home.is_empty() && s == home {
            "~".to_string()
        } else if !home.is_empty() && s.starts_with(&format!("{}/", home)) {
            format!("~{}", &s[home.len()..])
        } else {
            s
        }
    };
    let mut out = String::new();
    if numbered {
        for (idx, p) in list.iter().enumerate() {
            out.push_str(&format!(" {}  {}\n", idx, display_path(p)));
        }
    } else if per_line {
        for p in &list {
            out.push_str(&format!("{}\n", p.display()));
        }
    } else {
        out.push_str(&list.iter().map(|p| display_path(p)).collect::<Vec<_>>().join(" "));
        out.push('\n');
    }
    state.write_stdout_str(&out);
    Ok(Flow::Normal(0))
}

fn builtin_pushd(state: &mut ShellState, args: &[String]) -> ExecResult {
    let operands: Vec<&String> = args.iter().filter(|a| !a.starts_with('-') || *a == "-").collect();
    if operands.is_empty() {
        if state.dir_stack.is_empty() {
            state.error("pushd: no other directory");
            return Ok(Flow::Normal(1));
        }
        let target = state.dir_stack.pop().unwrap();
        let old = state.cwd.clone();
        state.change_dir(target);
        state.dir_stack.push(old);
        return builtin_dirs(state, &[]);
    }
    let target = operands[0].clone();
    let old = state.cwd.clone();
    let flow = builtin_cd(state, &[target])?;
    if flow.status() == 0 {
        state.dir_stack.push(old);
    }
    if flow.status() == 0 {
        builtin_dirs(state, &[])
    } else {
        Ok(flow)
    }
}

fn builtin_popd(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.iter().any(|a| a == "-n") {
        if state.dir_stack.pop().is_none() {
            state.error("popd: directory stack empty");
            return Ok(Flow::Normal(1));
        }
        return builtin_dirs(state, &[]);
    }
    match state.dir_stack.pop() {
        Some(prev) => {
            state.change_dir(prev);
            builtin_dirs(state, &[])
        }
        None => {
            state.error("popd: directory stack empty");
            Ok(Flow::Normal(1))
        }
    }
}

fn builtin_history(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.is_empty() {
        let mut out = String::new();
        for (i, h) in state.history.iter().enumerate() {
            out.push_str(&format!("{:>5}  {}\n", i + 1, h));
        }
        state.write_stdout_str(&out);
        return Ok(Flow::Normal(0));
    }
    match args[0].as_str() {
        "-c" => {
            state.history.clear();
            Ok(Flow::Normal(0))
        }
        "-d" => {
            if let Some(off) = args.get(1).and_then(|s| s.parse::<i64>().ok()) {
                let len = state.history.len() as i64;
                let idx = if off < 0 { len + off } else { off - 1 };
                if idx >= 0 && (idx as usize) < state.history.len() {
                    state.history.remove(idx as usize);
                }
            }
            Ok(Flow::Normal(0))
        }
        "-s" => {
            let line = args[1..].join(" ");
            if !line.is_empty() {
                state.history.push(line);
            }
            Ok(Flow::Normal(0))
        }
        "-p" => {
            for a in &args[1..] {
                state.write_stdout_str(&format!("{}\n", a));
            }
            Ok(Flow::Normal(0))
        }
        other => {
            if let Ok(n) = other.parse::<usize>() {
                let start = state.history.len().saturating_sub(n);
                let mut out = String::new();
                for (i, h) in state.history.iter().enumerate().skip(start) {
                    out.push_str(&format!("{:>5}  {}\n", i + 1, h));
                }
                state.write_stdout_str(&out);
                Ok(Flow::Normal(0))
            } else {
                state.error(&format!("history: {}: history position out of range", other));
                Ok(Flow::Normal(1))
            }
        }
    }
}

fn builtin_hash(state: &mut ShellState, args: &[String]) -> ExecResult {
    let operands: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if operands.is_empty() {
        return Ok(Flow::Normal(0));
    }
    let mut status = 0;
    for name in operands {
        match find_external(state, name) {
            Some(p) => state.write_stdout_str(&format!("{}\t{}\n", p.display(), name)),
            None => {
                state.error(&format!("hash: {}: not found", name));
                status = 1;
            }
        }
    }
    Ok(Flow::Normal(status))
}

fn builtin_times(state: &mut ShellState, _args: &[String]) -> ExecResult {
    state.write_stdout_str("0m0.000s 0m0.000s\n0m0.000s 0m0.000s\n");
    Ok(Flow::Normal(0))
}

fn builtin_caller(state: &mut ShellState, args: &[String]) -> ExecResult {
    if state.call_stack.is_empty() {
        return Ok(Flow::Normal(1));
    }
    if let Some(expr) = args.first() {
        // Show the call site at frame `expr`.
        if let Ok(n) = expr.parse::<usize>() {
            let len = state.call_stack.len();
            if n < len {
                let idx = len - 1 - n;
                let func = &state.call_stack[idx];
                state.write_stdout_str(&format!("{} {} {}\n", state.current_line, func, state.script_name));
                return Ok(Flow::Normal(0));
            }
            return Ok(Flow::Normal(1));
        }
    }
    let func = state.call_stack.last().cloned().unwrap_or_default();
    state.write_stdout_str(&format!("{} {} {}\n", state.current_line, func, state.script_name));
    Ok(Flow::Normal(0))
}

fn builtin_ulimit(state: &mut ShellState, args: &[String]) -> ExecResult {
    let resource = args.iter().rev().find(|a| a.starts_with('-')).cloned().unwrap_or_else(|| "-f".to_string());
    match resource.as_str() {
        "-a" => {
            state.write_stdout_str("core file size          (blocks, -c) 0\nfile size               (blocks, -f) unlimited\nopen files                      (-n) 256\n");
        }
        _ => {
            state.write_stdout_str("unlimited\n");
        }
    }
    Ok(Flow::Normal(0))
}

fn builtin_help(state: &mut ShellState, args: &[String]) -> ExecResult {
    if args.is_empty() {
        state.write_stdout_str(
            "GNU bash, version 5.2 (wash shell engine)\nThese shell commands are defined internally.\n\n\
: [true] false echo printf cd pwd exit return break continue shift set shopt unset export readonly declare typeset local let eval exec source trap alias unalias type command builtin test [ read mapfile readarray getopts wait jobs kill umask dirs pushd popd clear [cls] history help hash times caller enable ulimit disown\n",
        );
        return Ok(Flow::Normal(0));
    }
    let mut out = String::new();
    for a in args {
        let name = canonical_builtin_name(a);
        if name.is_empty() {
            out.push_str(&format!("{}: no help topics match `{}'\n", state.shell_name, a));
        } else {
            out.push_str(&format!("{}: {}\n    Shell builtin.\n", name, help_summary(name)));
        }
    }
    state.write_stdout_str(&out);
    Ok(Flow::Normal(0))
}

fn help_summary(name: &str) -> &'static str {
    match name {
        ":" => "no-op command; returns success",
        "true" => "return a successful result",
        "false" => "return an unsuccessful result",
        "echo" => "write arguments to the standard output",
        "printf" => "formats and prints arguments",
        "cd" => "change the shell working directory",
        "pwd" => "print the current working directory",
        "clear" => "clear the terminal screen (also available as cls)",
        "exit" => "exit the shell",
        "return" => "return from a shell function",
        "break" => "exit for, while, or until loops",
        "continue" => "resume the next iteration of for, while, or until loops",
        "shift" => "shift positional parameters",
        "set" => "set or unset values of shell options and positional parameters",
        "shopt" => "set and unset shell options",
        "unset" => "unset values and attributes of shell variables and functions",
        "export" => "set export attribute for shell variables",
        "readonly" => "mark shell variables as unchangeable",
        "declare" | "typeset" => "set variable values and attributes",
        "local" => "define local variables",
        "let" => "evaluate arithmetic expressions",
        "eval" => "execute arguments as a shell command",
        "exec" => "replace the shell with the given command",
        "source" | "." => "execute commands from a file in the current shell",
        "trap" => "trap signals and other events",
        "alias" => "define or display aliases",
        "unalias" => "remove alias definitions",
        "type" => "display information about command type",
        "command" => "execute a simple command or display information about commands",
        "builtin" => "execute shell builtins",
        "test" | "[" => "evaluate conditional expression",
        "read" => "read a line from the standard input and split it into fields",
        "mapfile" | "readarray" => "read lines from the standard input into an indexed array variable",
        "getopts" => "parse positional parameters",
        "wait" => "wait for job completion and return exit status",
        "jobs" => "display status of jobs",
        "kill" => "send a signal to a job",
        "umask" => "display or set file mode mask",
        "dirs" => "display directory stack",
        "pushd" => "add directories to stack",
        "popd" => "remove directories from stack",
        "history" => "display or manipulate the history list",
        "help" => "display help on built-in commands",
        "hash" => "remember or display program locations",
        "times" => "display process times",
        "caller" => "return the context of the current subroutine call",
        _ => "shell builtin",
    }
}

// Keep BTreeMap import used on all platforms.
#[allow(dead_code)]
fn _unused_map(_: BTreeMap<String, String>) {}
