//! awk interpreter: runtime state, expression evaluation, builtins, statements
//! and the top-level record loop.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};

use regex::Regex;
use wash_uucore::{resolve_cli_path, FileSystem};

use crate::ast::*;
use crate::parser::is_lvalue;
use crate::regex_util::compile_awk_regex;
use crate::value::*;

const SIG_EXIT: &str = "\x00exit";
const SIG_NEXT: &str = "\x00next";
const SIG_NEXTFILE: &str = "\x00nextfile";
const SIG_RETURN: &str = "\x00return";
const SIG_BREAK: &str = "\x00break";
const SIG_CONTINUE: &str = "\x00continue";
const MAX_CALL_DEPTH: usize = 512;

enum Var {
    Scalar(Value),
    Array(HashMap<String, Value>),
}

struct Frame {
    saved: Vec<(String, Option<Var>)>,
    aliases: Vec<(String, String)>,
}

struct OutPipe {
    child: Child,
    stdin: Option<ChildStdin>,
}

struct InSource {
    reader: Box<dyn Read + Send>,
    buf: Vec<u8>,
    eof: bool,
}

struct InPipe {
    child: Child,
    source: InSource,
}

/// The awk interpreter. Constructed with the parsed program pieces and the
/// tool context's streams; call [`Interpreter::run`] to execute.
pub struct Interpreter<'a> {
    fs: &'a dyn FileSystem,
    stdin: &'a mut dyn Read,
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,
    cwd: PathBuf,

    vars: HashMap<String, Var>,
    funcs: HashMap<String, Function>,
    frames: Vec<Frame>,
    fields: Vec<String>,
    record: String,
    regex_cache: HashMap<String, Regex>,

    // Main input sequencing.
    argv_idx: usize,
    argc: usize,
    input_started: bool,
    seen_real_file: bool,
    stdin_consumed: bool,
    main_reader: Option<Box<dyn Read + Send>>,
    main_is_stdin: bool,
    main_name: String,
    main_buf: Vec<u8>,
    main_eof: bool,
    have_source: bool,

    // Redirects and getline streams.
    out_files: HashMap<String, Box<dyn Write + Send>>,
    out_pipes: HashMap<String, OutPipe>,
    in_files: HashMap<String, InSource>,
    in_pipes: HashMap<String, InPipe>,

    range_active: Vec<bool>,
    func_array_params: HashMap<String, Vec<bool>>,
    rs_re_cache: Option<(String, Regex)>,
    rng_state: u64,
    last_seed: f64,
    exit_code: i32,
    pending_return: Option<Value>,
    cur_line: usize,
    call_depth: usize,
}

/// Configuration for creating an interpreter.
pub struct InterpInit {
    pub assigns: Vec<(String, String)>,
    pub operands: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl<'a> Interpreter<'a> {
    pub fn new(
        fs: &'a dyn FileSystem,
        stdin: &'a mut dyn Read,
        out: &'a mut dyn Write,
        err: &'a mut dyn Write,
        cwd: PathBuf,
        init: InterpInit,
    ) -> Self {
        let mut vars: HashMap<String, Var> = HashMap::new();
        let set = |vars: &mut HashMap<String, Var>, k: &str, v: Value| {
            vars.insert(k.to_string(), Var::Scalar(v));
        };
        set(&mut vars, "FS", Value::Str(" ".into()));
        set(&mut vars, "OFS", Value::Str(" ".into()));
        set(&mut vars, "ORS", Value::Str("\n".into()));
        set(&mut vars, "RS", Value::Str("\n".into()));
        set(&mut vars, "SUBSEP", Value::Str("\x1c".into()));
        set(&mut vars, "NR", Value::Num(0.0));
        set(&mut vars, "FNR", Value::Num(0.0));
        set(&mut vars, "NF", Value::Num(0.0));
        set(&mut vars, "FILENAME", Value::Str(String::new()));
        set(&mut vars, "RSTART", Value::Num(0.0));
        set(&mut vars, "RLENGTH", Value::Num(0.0));
        set(&mut vars, "CONVFMT", Value::Str("%.6g".into()));
        set(&mut vars, "OFMT", Value::Str("%.6g".into()));

        let mut environ: HashMap<String, Value> = HashMap::new();
        for (k, v) in init.env {
            environ.insert(k, Value::input(v));
        }
        vars.insert("ENVIRON".into(), Var::Array(environ));

        let mut argv: HashMap<String, Value> = HashMap::new();
        argv.insert("0".into(), Value::Str("awk".into()));
        for (i, op) in init.operands.iter().enumerate() {
            argv.insert((i + 1).to_string(), Value::input(op.clone()));
        }
        let argc = init.operands.len() + 1;
        vars.insert("ARGV".into(), Var::Array(argv));
        set(&mut vars, "ARGC", Value::Num(argc as f64));

        let mut interp = Self {
            fs,
            stdin,
            out,
            err,
            cwd,
            vars,
            funcs: HashMap::new(),
            frames: Vec::new(),
            fields: Vec::new(),
            record: String::new(),
            regex_cache: HashMap::new(),
            argv_idx: 1,
            argc,
            input_started: false,
            seen_real_file: false,
            stdin_consumed: false,
            main_reader: None,
            main_is_stdin: false,
            main_name: String::new(),
            main_buf: Vec::new(),
            main_eof: false,
            have_source: false,
            out_files: HashMap::new(),
            out_pipes: HashMap::new(),
            in_files: HashMap::new(),
            in_pipes: HashMap::new(),
            range_active: Vec::new(),
            func_array_params: HashMap::new(),
            rs_re_cache: None,
            rng_state: 1,
            last_seed: 1.0,
            exit_code: 0,
            pending_return: None,
            cur_line: 0,
            call_depth: 0,
        };
        for (name, value) in init.assigns {
            if let Err(e) = interp.set_var(&name, Value::input(value)) {
                let _ = writeln!(interp.err, "awk: {}", e);
            }
        }
        interp
    }

    pub fn report_error(&mut self, msg: &str) {
        let _ = writeln!(self.err, "awk: {}", msg);
    }

    // ---- variables, arrays, fields ----------------------------------------

    fn convfmt(&self) -> String {
        match self.vars.get("CONVFMT") {
            Some(Var::Scalar(v)) => {
                let s = v.to_str("%.6g");
                if s.is_empty() { "%.6g".into() } else { s }
            }
            _ => "%.6g".into(),
        }
    }

    fn get_str_var(&self, name: &str) -> String {
        match self.vars.get(name) {
            Some(Var::Scalar(v)) => v.to_str("%.6g"),
            _ => String::new(),
        }
    }

    fn get_num_var(&self, name: &str) -> f64 {
        match self.vars.get(name) {
            Some(Var::Scalar(v)) => v.to_num(),
            _ => 0.0,
        }
    }

    fn get_var(&self, name: &str) -> Result<Value, String> {
        match self.vars.get(name) {
            Some(Var::Scalar(v)) => Ok(v.clone()),
            Some(Var::Array(_)) => Err(format!("attempt to use array `{}' in scalar context", name)),
            None => Ok(Value::uninit()),
        }
    }

    fn set_var(&mut self, name: &str, val: Value) -> Result<(), String> {
        if name == "NF" {
            let n = val.to_num();
            let n = if n.is_nan() { 0 } else { n.trunc() as i64 };
            return self.set_nf(n);
        }
        match self.vars.get(name) {
            Some(Var::Array(_)) => Err(format!("attempt to use array `{}' in scalar context", name)),
            _ => {
                self.vars.insert(name.to_string(), Var::Scalar(val));
                Ok(())
            }
        }
    }

    fn resolve_array_name(&self, name: &str) -> String {
        let mut cur = name.to_string();
        for _ in 0..64 {
            let mut next: Option<String> = None;
            for frame in self.frames.iter().rev() {
                if let Some((_, target)) = frame.aliases.iter().find(|(p, _)| *p == cur) {
                    next = Some(target.clone());
                    break;
                }
            }
            match next {
                Some(t) if t != cur => cur = t,
                _ => break,
            }
        }
        cur
    }

    fn ensure_array(&mut self, name: &str) -> Result<(), String> {
        let resolved = self.resolve_array_name(name);
        match self.vars.get(&resolved) {
            Some(Var::Array(_)) => Ok(()),
            Some(Var::Scalar(_)) => Err(format!("attempt to use scalar `{}' as an array", name)),
            None => {
                self.vars.insert(resolved, Var::Array(HashMap::new()));
                Ok(())
            }
        }
    }

    fn array_get(&self, name: &str, key: &str) -> Result<Option<Value>, String> {
        let resolved = self.resolve_array_name(name);
        match self.vars.get(&resolved) {
            Some(Var::Array(m)) => Ok(m.get(key).cloned()),
            Some(Var::Scalar(_)) => Err(format!("attempt to use scalar `{}' as an array", name)),
            None => Ok(None),
        }
    }

    /// Fetch an element, creating it with an uninitialised value if absent
    /// (awk auto-vivification when an element is referenced).
    fn array_get_or_create(&mut self, name: &str, key: &str) -> Result<Value, String> {
        self.ensure_array(name)?;
        let resolved = self.resolve_array_name(name);
        if let Some(Var::Array(m)) = self.vars.get_mut(&resolved) {
            Ok(m.entry(key.to_string()).or_insert_with(Value::uninit).clone())
        } else {
            Err(format!("attempt to use scalar `{}' as an array", name))
        }
    }

    fn array_set(&mut self, name: &str, key: String, val: Value) -> Result<(), String> {
        self.ensure_array(name)?;
        let resolved = self.resolve_array_name(name);
        if let Some(Var::Array(m)) = self.vars.get_mut(&resolved) {
            m.insert(key, val);
            Ok(())
        } else {
            Err(format!("attempt to use scalar `{}' as an array", name))
        }
    }

    fn array_delete(&mut self, name: &str, key: &str) -> Result<(), String> {
        let resolved = self.resolve_array_name(name);
        match self.vars.get_mut(&resolved) {
            Some(Var::Array(m)) => {
                m.remove(key);
                Ok(())
            }
            Some(Var::Scalar(_)) => Err(format!("attempt to use scalar `{}' as an array", name)),
            None => Ok(()),
        }
    }

    fn array_clear(&mut self, name: &str) -> Result<(), String> {
        self.ensure_array(name)?;
        let resolved = self.resolve_array_name(name);
        if let Some(Var::Array(m)) = self.vars.get_mut(&resolved) {
            m.clear();
            Ok(())
        } else {
            Err(format!("attempt to use scalar `{}' as an array", name))
        }
    }

    fn array_keys(&self, name: &str) -> Result<Vec<String>, String> {
        let resolved = self.resolve_array_name(name);
        match self.vars.get(&resolved) {
            Some(Var::Array(m)) => Ok(m.keys().cloned().collect()),
            Some(Var::Scalar(_)) => Err(format!("attempt to use scalar `{}' as an array", name)),
            None => Ok(Vec::new()),
        }
    }

    fn is_array_name(&self, name: &str) -> bool {
        let resolved = self.resolve_array_name(name);
        matches!(self.vars.get(&resolved), Some(Var::Array(_)))
    }

    // ---- fields and records -----------------------------------------------

    fn get_field(&self, idx: i64) -> Result<Value, String> {
        if idx < 0 {
            return Err(format!("attempt to access field {}", idx));
        }
        if idx == 0 {
            return Ok(Value::input(self.record.clone()));
        }
        let i = idx as usize;
        if i <= self.fields.len() {
            Ok(Value::input(self.fields[i - 1].clone()))
        } else {
            Ok(Value::uninit())
        }
    }

    fn set_field(&mut self, idx: i64, val: Value) -> Result<(), String> {
        if idx < 0 {
            return Err(format!("attempt to access field {}", idx));
        }
        let s = val.to_str(&self.convfmt());
        if idx == 0 {
            self.set_record(s)?;
            return Ok(());
        }
        let i = idx as usize;
        if self.fields.len() < i {
            self.fields.resize(i, String::new());
        }
        self.fields[i - 1] = s;
        self.rebuild_record();
        Ok(())
    }

    fn set_nf(&mut self, n: i64) -> Result<(), String> {
        let n = n.max(0) as usize;
        if n < self.fields.len() {
            self.fields.truncate(n);
        } else {
            self.fields.resize(n, String::new());
        }
        self.rebuild_record();
        Ok(())
    }

    fn rebuild_record(&mut self) {
        let ofs = self.get_str_var("OFS");
        self.record = self.fields.join(&ofs);
        let n = self.fields.len() as f64;
        self.vars.insert("NF".into(), Var::Scalar(Value::Num(n)));
    }

    fn set_record(&mut self, rec: String) -> Result<(), String> {
        let fs = self.get_str_var("FS");
        let rs = self.get_str_var("RS");
        let paragraph = rs.is_empty();
        let fields = self.split_fields_str(&rec, &fs, false, paragraph)?;
        self.record = rec;
        let n = fields.len() as f64;
        self.fields = fields;
        self.vars.insert("NF".into(), Var::Scalar(Value::Num(n)));
        Ok(())
    }

    fn split_fields_str(
        &mut self,
        record: &str,
        fs: &str,
        fs_is_regex: bool,
        paragraph: bool,
    ) -> Result<Vec<String>, String> {
        if record.is_empty() {
            return Ok(Vec::new());
        }
        if !fs_is_regex && fs == " " {
            return Ok(record
                .split([' ', '\t', '\n'])
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect());
        }
        if !fs_is_regex && fs.is_empty() {
            return Ok(record.chars().map(|c| c.to_string()).collect());
        }
        let mut chars = fs.chars();
        let first = chars.next();
        let single_char = if !fs_is_regex { first.filter(|_| chars.next().is_none()) } else { None };
        if let Some(sep) = single_char {
            let mut out = Vec::new();
            let mut cur = String::new();
            for ch in record.chars() {
                if ch == sep || (paragraph && ch == '\n') {
                    out.push(std::mem::take(&mut cur));
                } else {
                    cur.push(ch);
                }
            }
            out.push(cur);
            return Ok(out);
        }
        // Regular expression FS.
        let pattern = if paragraph {
            format!("({})|\n", fs)
        } else {
            fs.to_string()
        };
        let re = self.get_regex(&pattern)?;
        Ok(re.split(record).map(|s| s.to_string()).collect())
    }

    fn get_regex(&mut self, pat: &str) -> Result<Regex, String> {
        if let Some(re) = self.regex_cache.get(pat) {
            return Ok(re.clone());
        }
        let re = compile_awk_regex(pat)?;
        // Bound the dynamic-regex cache so crafted input cannot grow it
        // without limit.
        if self.regex_cache.len() >= 512 {
            self.regex_cache.clear();
        }
        self.regex_cache.insert(pat.to_string(), re.clone());
        Ok(re)
    }

    fn get_rs_regex(&mut self, rs: &str) -> Result<Regex, String> {
        if let Some((cached, re)) = &self.rs_re_cache {
            if cached == rs {
                return Ok(re.clone());
            }
        }
        let re = compile_awk_regex(rs)?;
        self.rs_re_cache = Some((rs.to_string(), re.clone()));
        Ok(re)
    }

    // ---- main input ---------------------------------------------------------

    fn open_next_main_source(&mut self) -> Result<bool, String> {
        if !self.input_started {
            self.input_started = true;
            self.argv_idx = 1;
            let argc = self.get_num_var("ARGC");
            self.argc = if argc.is_nan() || argc < 0.0 { 0 } else { argc as usize };
        }
        loop {
            if self.argv_idx < self.argc {
                let idx = self.argv_idx;
                self.argv_idx += 1;
                let name = match self.array_get("ARGV", &idx.to_string())? {
                    Some(v) => v.to_str(&self.convfmt()),
                    None => continue,
                };
                if name.is_empty() {
                    continue;
                }
                if let Some((var, val)) = parse_assignment_operand(&name) {
                    self.set_var(&var, Value::input(unescape_awk(&val)))?;
                    continue;
                }
                if name == "-" {
                    self.stdin_consumed = true;
                    self.seen_real_file = true;
                    self.main_is_stdin = true;
                    self.main_reader = None;
                    self.main_name = "-".into();
                    self.main_buf.clear();
                    self.main_eof = false;
                    self.have_source = true;
                    self.vars.insert("FILENAME".into(), Var::Scalar(Value::Str("-".into())));
                    self.vars.insert("FNR".into(), Var::Scalar(Value::Num(0.0)));
                    return Ok(true);
                }
                let path = resolve_cli_path(&self.cwd.join(&name));
                match self.fs.open_read(&path) {
                    Ok(r) => {
                        self.seen_real_file = true;
                        self.main_is_stdin = false;
                        self.main_reader = Some(r);
                        self.main_name = name.clone();
                        self.main_buf.clear();
                        self.main_eof = false;
                        self.have_source = true;
                        self.vars.insert("FILENAME".into(), Var::Scalar(Value::Str(name)));
                        self.vars.insert("FNR".into(), Var::Scalar(Value::Num(0.0)));
                        return Ok(true);
                    }
                    Err(e) => {
                        return Err(format!("can't open file {} for reading: {}", name, e));
                    }
                }
            }
            // No more ARGV entries. If no real file was seen, read stdin.
            if !self.seen_real_file && !self.stdin_consumed {
                self.stdin_consumed = true;
                self.main_is_stdin = true;
                self.main_reader = None;
                self.main_name = "-".into();
                self.main_buf.clear();
                self.main_eof = false;
                self.have_source = true;
                self.vars.insert("FILENAME".into(), Var::Scalar(Value::Str("-".into())));
                self.vars.insert("FNR".into(), Var::Scalar(Value::Num(0.0)));
                return Ok(true);
            }
            return Ok(false);
        }
    }

    fn nextfile_reset(&mut self) {
        self.have_source = false;
        self.main_reader = None;
        self.main_buf.clear();
        self.main_eof = false;
    }

    /// Read the next record from the main input, updating NR/FNR.
    fn read_main_record(&mut self, rs: &str) -> Result<Option<String>, String> {
        loop {
            if !self.have_source && !self.open_next_main_source()? {
                return Ok(None);
            }
            let rs_re = if rs.chars().count() > 1 {
                Some(self.get_rs_regex(rs)?)
            } else {
                None
            };
            let result = if self.main_is_stdin {
                read_record(
                    &mut *self.stdin,
                    &mut self.main_buf,
                    &mut self.main_eof,
                    rs,
                    rs_re.as_ref(),
                )
            } else {
                let reader: &mut dyn Read = self
                    .main_reader
                    .as_mut()
                    .ok_or_else(|| "internal error: missing input reader".to_string())?
                    .as_mut();
                read_record(
                    reader,
                    &mut self.main_buf,
                    &mut self.main_eof,
                    rs,
                    rs_re.as_ref(),
                )
            };
            match result {
                Ok(Some(rec)) => {
                    let nr = self.get_num_var("NR") + 1.0;
                    let fnr = self.get_num_var("FNR") + 1.0;
                    self.vars.insert("NR".into(), Var::Scalar(Value::Num(nr)));
                    self.vars.insert("FNR".into(), Var::Scalar(Value::Num(fnr)));
                    return Ok(Some(rec));
                }
                Ok(None) => {
                    self.have_source = false;
                    self.main_reader = None;
                    self.main_buf.clear();
                    self.main_eof = false;
                }
                Err(e) => {
                    self.have_source = false;
                    self.main_reader = None;
                    return Err(format!("read error on {}: {}", self.main_name, e));
                }
            }
        }
    }

    // ---- output and redirection -------------------------------------------

    fn write_stdout(&mut self, text: &str) -> Result<(), String> {
        self.out
            .write_all(text.as_bytes())
            .map_err(|e| format!("write error: {}", e))
    }

    fn emit(&mut self, text: &str, redirect: Option<&(Redirect, Expr)>) -> Result<(), String> {
        let Some((kind, dest)) = redirect else {
            return self.write_stdout(text);
        };
        let dest_val = self.eval(dest)?;
        let name = dest_val.to_str(&self.convfmt());
        match kind {
            Redirect::Truncate | Redirect::Append => {
                if !self.out_files.contains_key(&name) {
                    let path = resolve_cli_path(&self.cwd.join(&name));
                    let w = if *kind == Redirect::Truncate {
                        self.fs.open_write(&path, false, false, true)
                    } else {
                        self.fs.open_write(&path, true, false, false)
                    }
                    .map_err(|e| format!("can't redirect to `{}': {}", name, e))?;
                    self.out_files.insert(name.clone(), w);
                }
                let w = self.out_files.get_mut(&name).unwrap();
                w.write_all(text.as_bytes())
                    .map_err(|e| format!("write error on `{}': {}", name, e))
            }
            Redirect::Pipe => {
                if !self.out_pipes.contains_key(&name) {
                    let mut child = shell_command(&name)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::inherit())
                        .spawn()
                        .map_err(|e| format!("can't open pipe for `{}': {}", name, e))?;
                    let stdin = child.stdin.take();
                    self.out_pipes.insert(
                        name.clone(),
                        OutPipe {
                            child,
                            stdin,
                        },
                    );
                }
                let p = self.out_pipes.get_mut(&name).unwrap();
                if let Some(stdin) = p.stdin.as_mut() {
                    stdin
                        .write_all(text.as_bytes())
                        .map_err(|e| format!("write error on pipe `{}': {}", name, e))
                } else {
                    Err(format!("pipe `{}' is closed", name))
                }
            }
        }
    }

    fn print_default_record(&mut self, redirect: Option<&(Redirect, Expr)>) -> Result<(), String> {
        let ors = self.get_str_var("ORS");
        let text = format!("{}{}", self.record, ors);
        self.emit(&text, redirect)
    }

    fn close_name(&mut self, name: &str) -> i32 {
        let mut found = false;
        let mut status = 0i32;
        if self.out_pipes.contains_key(name) {
            // Flush awk's own buffered output first so ordering is preserved
            // relative to what the piped command prints when it exits.
            self.flush_all();
        }
        if let Some(mut w) = self.out_files.remove(name) {
            let _ = w.flush();
            found = true;
        }
        if let Some(mut p) = self.out_pipes.remove(name) {
            p.stdin.take();
            if let Ok(st) = p.child.wait() {
                status = st.code().unwrap_or(0);
            }
            found = true;
        }
        if self.in_files.remove(name).is_some() {
            found = true;
        }
        if let Some(mut p) = self.in_pipes.remove(name) {
            drop(p.source);
            if let Ok(st) = p.child.wait() {
                status = st.code().unwrap_or(0);
            }
            found = true;
        }
        if found {
            status
        } else {
            -1
        }
    }

    fn flush_all(&mut self) {
        let _ = self.out.flush();
        for w in self.out_files.values_mut() {
            let _ = w.flush();
        }
        for p in self.out_pipes.values_mut() {
            if let Some(s) = p.stdin.as_mut() {
                let _ = s.flush();
            }
        }
    }

    fn close_all(&mut self) {
        self.flush_all();
        let files: Vec<_> = self.out_files.drain().collect();
        for (_, mut w) in files {
            let _ = w.flush();
        }
        let _ = self.out.flush();
        let pipes: Vec<_> = self.out_pipes.drain().collect();
        for (_, mut p) in pipes {
            p.stdin.take();
            let _ = p.child.wait();
        }
        self.in_files.clear();
        let inpipes: Vec<_> = self.in_pipes.drain().collect();
        for (_, mut p) in inpipes {
            drop(p.source);
            let _ = p.child.wait();
        }
    }

    // ---- expression evaluation --------------------------------------------

    fn eval_str(&mut self, e: &Expr) -> Result<String, String> {
        let v = self.eval(e)?;
        let cf = self.convfmt();
        Ok(v.to_str(&cf))
    }

    fn eval_bool(&mut self, e: &Expr) -> Result<bool, String> {
        Ok(self.eval(e)?.truthy())
    }

    fn eval_subscript_key(&mut self, idxs: &[Expr]) -> Result<String, String> {
        let cf = self.convfmt();
        if idxs.len() == 1 {
            let v = self.eval(&idxs[0])?;
            return Ok(v.to_str(&cf));
        }
        let sep = self.get_str_var("SUBSEP");
        let mut parts = Vec::with_capacity(idxs.len());
        for e in idxs {
            let v = self.eval(e)?;
            parts.push(v.to_str(&cf));
        }
        Ok(parts.join(&sep))
    }

    fn eval_keys(&mut self, keys: &[Expr]) -> Result<String, String> {
        self.eval_subscript_key(keys)
    }

    fn eval_field_index(&mut self, e: &Expr) -> Result<i64, String> {
        let v = self.eval(e)?;
        let n = v.to_num();
        if n.is_nan() {
            return Ok(0);
        }
        if n >= i64::MAX as f64 {
            Ok(i64::MAX)
        } else if n <= i64::MIN as f64 {
            Ok(i64::MIN)
        } else {
            Ok(n.trunc() as i64)
        }
    }

    fn write_lvalue(&mut self, lv: &Expr, val: Value) -> Result<(), String> {
        match lv {
            Expr::Var(name) => self.set_var(name, val),
            Expr::ArrayRef(name, idxs) => {
                let key = self.eval_subscript_key(idxs)?;
                self.array_set(name, key, val)
            }
            Expr::Field(inner) => {
                let idx = self.eval_field_index(inner)?;
                self.set_field(idx, val)
            }
            _ => Err("assignment to non-lvalue".into()),
        }
    }

    fn regex_for_expr(&mut self, e: &Expr) -> Result<Regex, String> {
        if let Expr::Regex(p) = e {
            self.get_regex(p)
        } else {
            let s = self.eval_str(e)?;
            self.get_regex(&s)
        }
    }

    fn eval(&mut self, e: &Expr) -> Result<Value, String> {
        match e {
            Expr::Number(n) => Ok(Value::Num(*n)),
            Expr::Str(s) => Ok(Value::Str(s.clone())),
            Expr::Regex(p) => {
                let re = self.get_regex(p)?;
                Ok(Value::Num(if re.is_match(&self.record) { 1.0 } else { 0.0 }))
            }
            Expr::Var(name) => self.get_var(name),
            Expr::ArrayRef(name, idxs) => {
                let key = self.eval_subscript_key(idxs)?;
                self.array_get_or_create(name, &key)
            }
            Expr::Field(inner) => {
                let idx = self.eval_field_index(inner)?;
                self.get_field(idx)
            }
            Expr::Assign(lv, op, rhs) => self.eval_assign(lv, *op, rhs),
            Expr::IncDec {
                target,
                delta,
                prefix,
            } => {
                let old = self.eval(target)?.to_num();
                let new = old + delta;
                self.write_lvalue(target, Value::Num(new))?;
                Ok(Value::Num(if *prefix { new } else { old }))
            }
            Expr::Binary(op, l, r) => self.eval_binary(*op, l, r),
            Expr::Unary(op, x) => match op {
                UnOp::Not => {
                    let v = self.eval(x)?;
                    Ok(Value::Num(if v.truthy() { 0.0 } else { 1.0 }))
                }
                UnOp::Plus => Ok(Value::Num(self.eval(x)?.to_num())),
                UnOp::Minus => Ok(Value::Num(-self.eval(x)?.to_num())),
            },
            Expr::Logical { and, left, right } => {
                let lv = self.eval(left)?.truthy();
                if *and {
                    if !lv {
                        Ok(Value::Num(0.0))
                    } else {
                        Ok(Value::Num(if self.eval(right)?.truthy() { 1.0 } else { 0.0 }))
                    }
                } else if lv {
                    Ok(Value::Num(1.0))
                } else {
                    Ok(Value::Num(if self.eval(right)?.truthy() { 1.0 } else { 0.0 }))
                }
            }
            Expr::Ternary(c, t, f) => {
                if self.eval(c)?.truthy() {
                    self.eval(t)
                } else {
                    self.eval(f)
                }
            }
            Expr::Match {
                negate,
                left,
                right,
            } => {
                let s = self.eval_str(left)?;
                let re = self.regex_for_expr(right)?;
                let m = re.is_match(&s);
                Ok(Value::Num(if m != *negate { 1.0 } else { 0.0 }))
            }
            Expr::In { keys, array } => {
                let key = self.eval_keys(keys)?;
                let found = self.array_get(array, &key)?.is_some();
                Ok(Value::Num(if found { 1.0 } else { 0.0 }))
            }
            Expr::Call(name, args) => self.eval_call(name, args),
            Expr::Getline {
                var,
                source,
                source_expr,
            } => self.eval_getline(var.as_deref(), *source, source_expr.as_deref()),
            Expr::Tuple(_) => Err("syntax error: unexpected subscript list".into()),
        }
    }

    fn eval_assign(&mut self, lv: &Expr, op: AssignOp, rhs: &Expr) -> Result<Value, String> {
        if op == AssignOp::Assign {
            let val = self.eval(rhs)?;
            self.write_lvalue(lv, val.clone())?;
            return Ok(val);
        }
        let cur = self.eval(lv)?.to_num();
        let r = self.eval(rhs)?.to_num();
        let new = match op {
            AssignOp::Add => cur + r,
            AssignOp::Sub => cur - r,
            AssignOp::Mul => cur * r,
            AssignOp::Div => {
                if r == 0.0 {
                    return Err("division by zero attempted".into());
                }
                cur / r
            }
            AssignOp::Mod => {
                if r == 0.0 {
                    return Err("division by zero attempted in %".into());
                }
                cur % r
            }
            AssignOp::Pow => cur.powf(r),
            AssignOp::Assign => unreachable!(),
        };
        let val = Value::Num(new);
        self.write_lvalue(lv, val.clone())?;
        Ok(val)
    }

    fn eval_binary(&mut self, op: BinOp, l: &Expr, r: &Expr) -> Result<Value, String> {
        let lv = self.eval(l)?;
        let rv = self.eval(r)?;
        let cf = self.convfmt();
        Ok(match op {
            BinOp::Concat => {
                Value::Str(format!("{}{}", lv.to_str(&cf), rv.to_str(&cf)))
            }
            BinOp::Add => Value::Num(lv.to_num() + rv.to_num()),
            BinOp::Sub => Value::Num(lv.to_num() - rv.to_num()),
            BinOp::Mul => Value::Num(lv.to_num() * rv.to_num()),
            BinOp::Div => {
                let d = rv.to_num();
                if d == 0.0 {
                    return Err("division by zero attempted".into());
                }
                Value::Num(lv.to_num() / d)
            }
            BinOp::Mod => {
                let d = rv.to_num();
                if d == 0.0 {
                    return Err("division by zero attempted in %".into());
                }
                Value::Num(lv.to_num() % d)
            }
            BinOp::Pow => Value::Num(lv.to_num().powf(rv.to_num())),
            BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge | BinOp::Eq | BinOp::Ne => {
                let ord = compare_values(&lv, &rv, &cf);
                let b = match op {
                    BinOp::Lt => ord == Ordering::Less,
                    BinOp::Le => ord != Ordering::Greater,
                    BinOp::Gt => ord == Ordering::Greater,
                    BinOp::Ge => ord != Ordering::Less,
                    BinOp::Eq => ord == Ordering::Equal,
                    BinOp::Ne => ord != Ordering::Equal,
                    _ => false,
                };
                Value::Num(if b { 1.0 } else { 0.0 })
            }
        })
    }

    fn eval_call(&mut self, name: &str, args: &[Expr]) -> Result<Value, String> {
        match name {
            "length" => self.builtin_length(args),
            "substr" => self.builtin_substr(args),
            "index" => self.builtin_index(args),
            "split" => self.builtin_split(args),
            "sub" => self.builtin_sub(false, args),
            "gsub" => self.builtin_sub(true, args),
            "match" => self.builtin_match(args),
            "sprintf" => self.builtin_sprintf(args),
            "tolower" | "toupper" => {
                self.builtin_case(name == "toupper", args)
            }
            "sin" | "cos" | "exp" | "log" | "sqrt" | "int" => self.builtin_math(name, args),
            "atan2" => self.builtin_atan2(args),
            "rand" => {
                self.rng_state = self
                    .rng_state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let v = ((self.rng_state >> 11) as f64) / ((1u64 << 53) as f64);
                Ok(Value::Num(v))
            }
            "srand" => {
                let prev = self.last_seed;
                let seed = if let Some(a) = args.first() {
                    let v = self.eval(a)?.to_num();
                    v as u64
                } else {
                    use std::time::{SystemTime, UNIX_EPOCH};
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(1)
                };
                self.last_seed = seed as f64;
                self.rng_state = seed.wrapping_mul(2862933555777941757).wrapping_add(3037000493);
                if self.rng_state == 0 {
                    self.rng_state = 1;
                }
                Ok(Value::Num(prev))
            }
            "system" => self.builtin_system(args),
            "close" => self.builtin_close(args),
            "fflush" => self.builtin_fflush(args),
            _ => {
                if self.funcs.contains_key(name) {
                    self.call_user(name, args)
                } else {
                    Err(format!("calling undefined function `{}'", name))
                }
            }
        }
    }

    // ---- builtins ---------------------------------------------------------

    fn need_args(&self, name: &str, args: &[Expr], min: usize, max: usize) -> Result<(), String> {
        if args.len() < min {
            return Err(format!("not enough arguments to function `{}'", name));
        }
        if args.len() > max {
            return Err(format!("too many arguments to function `{}'", name));
        }
        Ok(())
    }

    fn builtin_length(&mut self, args: &[Expr]) -> Result<Value, String> {
        self.need_args("length", args, 0, 1)?;
        if args.is_empty() {
            return Ok(Value::Num(self.record.chars().count() as f64));
        }
        if let Expr::Var(name) = &args[0] {
            if self.is_array_name(name) {
                let keys = self.array_keys(name)?;
                return Ok(Value::Num(keys.len() as f64));
            }
        }
        let s = self.eval_str(&args[0])?;
        Ok(Value::Num(s.chars().count() as f64))
    }

    fn builtin_substr(&mut self, args: &[Expr]) -> Result<Value, String> {
        self.need_args("substr", args, 2, 3)?;
        let s = self.eval_str(&args[0])?;
        let start = self.eval(&args[1])?.to_num();
        let len = if args.len() == 3 {
            Some(self.eval(&args[2])?.to_num())
        } else {
            None
        };
        let chars: Vec<char> = s.chars().collect();
        let n = chars.len() as i64;
        let to_i = |x: f64| -> i64 {
            if x.is_nan() {
                0
            } else if x >= i64::MAX as f64 {
                i64::MAX
            } else if x <= i64::MIN as f64 {
                i64::MIN
            } else {
                x.trunc() as i64
            }
        };
        let st = to_i(start);
        let out: String = match len {
            None => {
                if st > n {
                    String::new()
                } else {
                    let begin = st.max(1);
                    chars[(begin - 1) as usize..].iter().collect()
                }
            }
            Some(l) => {
                let l = to_i(l);
                if l <= 0 {
                    String::new()
                } else {
                    // Positions below 1 are skipped; the length still counts
                    // from position 1, matching POSIX/gawk/awk behaviour.
                    let begin = st.max(1);
                    let end = begin.saturating_add(l).saturating_sub(1).min(n);
                    if begin > end {
                        String::new()
                    } else {
                        chars[(begin - 1) as usize..end as usize].iter().collect()
                    }
                }
            }
        };
        Ok(Value::Str(out))
    }

    fn builtin_index(&mut self, args: &[Expr]) -> Result<Value, String> {
        self.need_args("index", args, 2, 2)?;
        let s = self.eval_str(&args[0])?;
        let t = self.eval_str(&args[1])?;
        if s.is_empty() {
            return Ok(Value::Num(0.0));
        }
        if t.is_empty() {
            return Ok(Value::Num(1.0));
        }
        match s.find(&t) {
            Some(byte_pos) => {
                let pos = s[..byte_pos].chars().count() + 1;
                Ok(Value::Num(pos as f64))
            }
            None => Ok(Value::Num(0.0)),
        }
    }

    fn builtin_split(&mut self, args: &[Expr]) -> Result<Value, String> {
        self.need_args("split", args, 2, 3)?;
        let s = self.eval_str(&args[0])?;
        let arr_name = match &args[1] {
            Expr::Var(n) => n.clone(),
            _ => return Err("split: second argument is not an array".into()),
        };
        let (fs, fs_is_regex) = if args.len() == 3 {
            match &args[2] {
                Expr::Regex(p) => (p.clone(), true),
                other => (self.eval_str(other)?, false),
            }
        } else {
            (self.get_str_var("FS"), false)
        };
        let parts = self.split_fields_str(&s, &fs, fs_is_regex, false)?;
        self.ensure_array(&arr_name)?;
        self.array_clear(&arr_name)?;
        for (i, part) in parts.iter().enumerate() {
            self.array_set(&arr_name, (i + 1).to_string(), Value::input(part.clone()))?;
        }
        Ok(Value::Num(parts.len() as f64))
    }

    fn builtin_sub(&mut self, global: bool, args: &[Expr]) -> Result<Value, String> {
        let name = if global { "gsub" } else { "sub" };
        self.need_args(name, args, 2, 3)?;
        let re = self.regex_for_expr(&args[0])?;
        let repl = self.eval_str(&args[1])?;
        let target: Option<&Expr> = args.get(2);
        if let Some(t) = target {
            if !is_lvalue(t) {
                return Err(format!("{}: third argument is not an lvalue", name));
            }
        }
        let original = match target {
            Some(t) => self.eval_str(t)?,
            None => self.record.clone(),
        };
        let (new_s, count) = regex_substitute(&original, &re, &repl, global);
        if count > 0 {
            match target {
                Some(t) => self.write_lvalue(t, Value::Str(new_s))?,
                None => self.set_record(new_s)?,
            }
        }
        Ok(Value::Num(count as f64))
    }

    fn builtin_match(&mut self, args: &[Expr]) -> Result<Value, String> {
        self.need_args("match", args, 2, 2)?;
        let s = self.eval_str(&args[0])?;
        let re = self.regex_for_expr(&args[1])?;
        match re.find(&s) {
            Some(m) => {
                let start = s[..m.start()].chars().count() + 1;
                let length = m.as_str().chars().count();
                self.set_var("RSTART", Value::Num(start as f64))?;
                self.set_var("RLENGTH", Value::Num(length as f64))?;
                Ok(Value::Num(start as f64))
            }
            None => {
                self.set_var("RSTART", Value::Num(0.0))?;
                self.set_var("RLENGTH", Value::Num(-1.0))?;
                Ok(Value::Num(0.0))
            }
        }
    }

    fn builtin_sprintf(&mut self, args: &[Expr]) -> Result<Value, String> {
        if args.is_empty() {
            return Err("not enough arguments to function `sprintf'".into());
        }
        let mut vals = Vec::with_capacity(args.len());
        for a in args {
            vals.push(self.eval(a)?);
        }
        let cf = self.convfmt();
        let fmt = vals[0].to_str(&cf);
        Ok(Value::Str(awk_sprintf(&fmt, &vals[1..], &cf)))
    }

    fn builtin_case(&mut self, upper: bool, args: &[Expr]) -> Result<Value, String> {
        self.need_args(if upper { "toupper" } else { "tolower" }, args, 1, 1)?;
        let s = self.eval_str(&args[0])?;
        Ok(Value::Str(if upper {
            s.to_uppercase()
        } else {
            s.to_lowercase()
        }))
    }

    fn builtin_math(&mut self, name: &str, args: &[Expr]) -> Result<Value, String> {
        self.need_args(name, args, 1, 1)?;
        let x = self.eval(&args[0])?.to_num();
        let r = match name {
            "sin" => x.sin(),
            "cos" => x.cos(),
            "exp" => x.exp(),
            "log" => x.ln(),
            "sqrt" => x.sqrt(),
            "int" => x.trunc(),
            _ => f64::NAN,
        };
        Ok(Value::Num(r))
    }

    fn builtin_atan2(&mut self, args: &[Expr]) -> Result<Value, String> {
        self.need_args("atan2", args, 2, 2)?;
        let y = self.eval(&args[0])?.to_num();
        let x = self.eval(&args[1])?.to_num();
        Ok(Value::Num(y.atan2(x)))
    }

    fn builtin_system(&mut self, args: &[Expr]) -> Result<Value, String> {
        self.need_args("system", args, 1, 1)?;
        let cmd = self.eval_str(&args[0])?;
        self.flush_all();
        match shell_command(&cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
        {
            Ok(st) => {
                let code = st.code().unwrap_or(-1);
                Ok(Value::Num(code as f64))
            }
            Err(_) => Ok(Value::Num(-1.0)),
        }
    }

    fn builtin_close(&mut self, args: &[Expr]) -> Result<Value, String> {
        self.need_args("close", args, 1, 1)?;
        let name = self.eval_str(&args[0])?;
        Ok(Value::Num(self.close_name(&name) as f64))
    }

    fn builtin_fflush(&mut self, args: &[Expr]) -> Result<Value, String> {
        self.need_args("fflush", args, 0, 1)?;
        if args.is_empty() {
            self.flush_all();
            return Ok(Value::Num(0.0));
        }
        let name = self.eval_str(&args[0])?;
        if name.is_empty() {
            self.flush_all();
            return Ok(Value::Num(0.0));
        }
        let mut ok = true;
        if name == "/dev/stdout" {
            let _ = self.out.flush();
        }
        if let Some(w) = self.out_files.get_mut(&name) {
            if w.flush().is_err() {
                ok = false;
            }
        } else if let Some(p) = self.out_pipes.get_mut(&name) {
            if let Some(s) = p.stdin.as_mut() {
                if s.flush().is_err() {
                    ok = false;
                }
            }
        } else {
            ok = false;
        }
        Ok(Value::Num(if ok { 0.0 } else { -1.0 }))
    }

    // ---- getline ----------------------------------------------------------

    fn eval_getline(
        &mut self,
        var: Option<&Expr>,
        source: Option<GetlineSource>,
        source_expr: Option<&Expr>,
    ) -> Result<Value, String> {
        let rs = self.get_str_var("RS");
        match source {
            None => match self.read_main_record(&rs)? {
                None => Ok(Value::Num(0.0)),
                Some(rec) => {
                    if let Some(v) = var {
                        self.write_lvalue(v, Value::input(rec))?;
                    } else {
                        self.set_record(rec)?;
                    }
                    Ok(Value::Num(1.0))
                }
            },
            Some(GetlineSource::File) => {
                let Some(se) = source_expr else {
                    return Ok(Value::Num(-1.0));
                };
                let name = self.eval_str(se)?;
                if !self.in_files.contains_key(&name) {
                    let path = resolve_cli_path(&self.cwd.join(&name));
                    match self.fs.open_read(&path) {
                        Ok(r) => {
                            self.in_files.insert(
                                name.clone(),
                                InSource {
                                    reader: r,
                                    buf: Vec::new(),
                                    eof: false,
                                },
                            );
                        }
                        Err(_) => return Ok(Value::Num(-1.0)),
                    }
                }
                let rs_re = if rs.chars().count() > 1 {
                    Some(self.get_rs_regex(&rs)?)
                } else {
                    None
                };
                let result = {
                    let src = self.in_files.get_mut(&name).unwrap();
                    read_record(src.reader.as_mut(), &mut src.buf, &mut src.eof, &rs, rs_re.as_ref())
                };
                match result {
                    Err(_) => Ok(Value::Num(-1.0)),
                    Ok(None) => Ok(Value::Num(0.0)),
                    Ok(Some(rec)) => {
                        if let Some(v) = var {
                            self.write_lvalue(v, Value::input(rec))?;
                        } else {
                            self.set_record(rec)?;
                        }
                        Ok(Value::Num(1.0))
                    }
                }
            }
            Some(GetlineSource::Pipe) => {
                let Some(se) = source_expr else {
                    return Ok(Value::Num(-1.0));
                };
                let cmd = self.eval_str(se)?;
                if !self.in_pipes.contains_key(&cmd) {
                    match shell_command(&cmd)
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::inherit())
                        .spawn()
                    {
                        Ok(mut child) => {
                            let stdout = child.stdout.take();
                            let Some(stdout) = stdout else {
                                let _ = child.wait();
                                return Ok(Value::Num(-1.0));
                            };
                            self.in_pipes.insert(
                                cmd.clone(),
                                InPipe {
                                    child,
                                    source: InSource {
                                        reader: Box::new(stdout),
                                        buf: Vec::new(),
                                        eof: false,
                                    },
                                },
                            );
                        }
                        Err(_) => return Ok(Value::Num(-1.0)),
                    }
                }
                let rs_re = if rs.chars().count() > 1 {
                    Some(self.get_rs_regex(&rs)?)
                } else {
                    None
                };
                let result = {
                    let p = self.in_pipes.get_mut(&cmd).unwrap();
                    read_record(
                        p.source.reader.as_mut(),
                        &mut p.source.buf,
                        &mut p.source.eof,
                        &rs,
                        rs_re.as_ref(),
                    )
                };
                match result {
                    Err(_) => Ok(Value::Num(-1.0)),
                    Ok(None) => Ok(Value::Num(0.0)),
                    Ok(Some(rec)) => {
                        if let Some(v) = var {
                            self.write_lvalue(v, Value::input(rec))?;
                        } else {
                            self.set_record(rec)?;
                        }
                        Ok(Value::Num(1.0))
                    }
                }
            }
        }
    }

    // ---- user-defined functions -------------------------------------------

    fn call_user(&mut self, name: &str, args: &[Expr]) -> Result<Value, String> {
        if self.call_depth >= MAX_CALL_DEPTH {
            return Err("function call nesting too deep".into());
        }
        let params = {
            let f = self.funcs.get(name).ok_or_else(|| format!("function `{}' not defined", name))?;
            if args.len() > f.params.len() {
                return Err(format!(
                    "function `{}' called with {} arguments, but only {} parameters",
                    name,
                    args.len(),
                    f.params.len()
                ));
            }
            f.params.clone()
        };
        // Evaluate arguments; parameters that the function uses as arrays
        // receive array references (POSIX pass-by-reference for arrays).
        enum ArgVal {
            Val(Value),
            Arr(String),
        }
        let param_arrays: Vec<bool> = self
            .func_array_params
            .get(name)
            .cloned()
            .unwrap_or_else(|| vec![false; params.len()]);
        let mut vals: Vec<ArgVal> = Vec::with_capacity(args.len());
        for (i, a) in args.iter().enumerate() {
            let wants_array = param_arrays.get(i).copied().unwrap_or(false);
            // An existing array argument is always passed by reference; this
            // also supports functions that only inspect the parameter (for
            // example `length(a)` or `for (k in a)`).
            if let Expr::Var(n) = a {
                if self.is_array_name(n) {
                    let resolved = self.resolve_array_name(n);
                    vals.push(ArgVal::Arr(resolved));
                    continue;
                }
            }
            if wants_array {
                if let Expr::Var(n) = a {
                    if matches!(self.vars.get(n), Some(Var::Scalar(_))) {
                        return Err(format!("attempt to use scalar `{}' as an array", n));
                    }
                    // Untyped variable: it becomes an array in the caller.
                    self.vars.insert(n.clone(), Var::Array(HashMap::new()));
                    vals.push(ArgVal::Arr(n.clone()));
                    continue;
                }
                return Err(format!(
                    "function `{}': argument {} is not an array",
                    name,
                    i + 1
                ));
            }
            vals.push(ArgVal::Val(self.eval(a)?));
        }
        // Build frame.
        let mut frame = Frame {
            saved: Vec::new(),
            aliases: Vec::new(),
        };
        for (i, p) in params.iter().enumerate() {
            let old = self.vars.remove(p);
            frame.saved.push((p.clone(), old));
            match vals.get(i) {
                Some(ArgVal::Val(v)) => {
                    self.vars.insert(p.clone(), Var::Scalar(v.clone()));
                }
                Some(ArgVal::Arr(target)) => {
                    frame.aliases.push((p.clone(), target.clone()));
                }
                None => {
                    self.vars.insert(p.clone(), Var::Scalar(Value::uninit()));
                }
            }
        }
        self.frames.push(frame);
        self.call_depth += 1;
        let body = self.funcs.get(name).unwrap().body.clone();
        self.pending_return = None;
        let result = self.exec_stmts(&body);
        self.call_depth -= 1;
        let frame = self.frames.pop().unwrap();
        // Restore variables.
        for (name, old) in frame.saved.into_iter().rev() {
            match old {
                Some(v) => {
                    self.vars.insert(name, v);
                }
                None => {
                    self.vars.remove(&name);
                }
            }
        }
        match result {
            Ok(()) => Ok(self.pending_return.take().unwrap_or_else(Value::uninit)),
            Err(e) if e == SIG_RETURN => Ok(self.pending_return.take().unwrap_or_else(Value::uninit)),
            Err(e) if e == SIG_BREAK || e == SIG_CONTINUE => {
                Err("`break' or `continue' used outside a loop".into())
            }
            Err(e) => Err(e),
        }
    }

    // ---- statements -------------------------------------------------------

    fn exec_stmts(&mut self, stmts: &[Stmt]) -> Result<(), String> {
        for s in stmts {
            self.cur_line = s.line;
            self.exec_stmt(s)?;
        }
        Ok(())
    }

    fn exec_stmt(&mut self, s: &Stmt) -> Result<(), String> {
        self.cur_line = s.line;
        match &s.kind {
            StmtKind::Expr(e) => {
                self.eval(e)?;
                Ok(())
            }
            StmtKind::Print { args, redirect } => {
                if args.is_empty() {
                    self.print_default_record(redirect.as_ref())
                } else {
                    let mut vals = Vec::with_capacity(args.len());
                    for a in args {
                        vals.push(self.eval(a)?);
                    }
                    let ofmt = {
                        let f = self.get_str_var("OFMT");
                        if f.is_empty() { "%.6g".to_string() } else { f }
                    };
                    let ofs = self.get_str_var("OFS");
                    let ors = self.get_str_var("ORS");
                    let joined: Vec<String> = vals.iter().map(|v| v.to_str(&ofmt)).collect();
                    let text = format!("{}{}", joined.join(&ofs), ors);
                    self.emit(&text, redirect.as_ref())
                }
            }
            StmtKind::Printf { args, redirect } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(self.eval(a)?);
                }
                let cf = self.convfmt();
                let fmt = vals[0].to_str(&cf);
                let text = awk_sprintf(&fmt, &vals[1..], &cf);
                self.emit(&text, redirect.as_ref())
            }
            StmtKind::If { cond, then, else_ } => {
                if self.eval_bool(cond)? {
                    self.exec_stmt(then)
                } else if let Some(e) = else_ {
                    self.exec_stmt(e)
                } else {
                    Ok(())
                }
            }
            StmtKind::While { cond, body } => {
                while self.eval_bool(cond)? {
                    match self.exec_stmt(body) {
                        Ok(()) => {}
                        Err(e) if e == SIG_BREAK => break,
                        Err(e) if e == SIG_CONTINUE => continue,
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            }
            StmtKind::DoWhile { body, cond } => {
                loop {
                    match self.exec_stmt(body) {
                        Ok(()) => {}
                        Err(e) if e == SIG_BREAK => break,
                        Err(e) if e == SIG_CONTINUE => {}
                        Err(e) => return Err(e),
                    }
                    if !self.eval_bool(cond)? {
                        break;
                    }
                }
                Ok(())
            }
            StmtKind::For {
                init,
                cond,
                incr,
                body,
            } => {
                if let Some(i) = init {
                    self.exec_stmt(i)?;
                }
                loop {
                    if let Some(c) = cond {
                        if !self.eval_bool(c)? {
                            break;
                        }
                    }
                    match self.exec_stmt(body) {
                        Ok(()) => {}
                        Err(e) if e == SIG_BREAK => break,
                        Err(e) if e == SIG_CONTINUE => {}
                        Err(e) => return Err(e),
                    }
                    if let Some(inc) = incr {
                        self.eval(inc)?;
                    }
                }
                Ok(())
            }
            StmtKind::ForIn { var, array, body } => {
                let keys = self.array_keys(array)?;
                for k in keys {
                    self.set_var(var, Value::input(k))?;
                    match self.exec_stmt(body) {
                        Ok(()) => {}
                        Err(e) if e == SIG_BREAK => break,
                        Err(e) if e == SIG_CONTINUE => continue,
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            }
            StmtKind::Block(stmts) => self.exec_stmts(stmts),
            StmtKind::Break => Err(SIG_BREAK.into()),
            StmtKind::Continue => Err(SIG_CONTINUE.into()),
            StmtKind::Next => Err(SIG_NEXT.into()),
            StmtKind::NextFile => Err(SIG_NEXTFILE.into()),
            StmtKind::Exit(e) => {
                if let Some(x) = e {
                    let v = self.eval(x)?.to_num();
                    self.exit_code = if v.is_nan() { 0 } else { v as i32 };
                }
                Err(SIG_EXIT.into())
            }
            StmtKind::Return(e) => {
                let v = match e {
                    Some(x) => self.eval(x)?,
                    None => Value::uninit(),
                };
                self.pending_return = Some(v);
                Err(SIG_RETURN.into())
            }
            StmtKind::Delete { array, indices } => {
                match indices {
                    Some(idx) => {
                        let key = self.eval_keys(idx)?;
                        self.array_delete(array, &key)?;
                    }
                    None => self.array_clear(array)?,
                }
                Ok(())
            }
            StmtKind::Empty => Ok(()),
        }
    }

    // ---- rule matching / top-level run ------------------------------------

    fn pattern_matches(&mut self, e: &Expr) -> Result<bool, String> {
        if let Expr::Regex(p) = e {
            let re = self.get_regex(p)?;
            Ok(re.is_match(&self.record))
        } else {
            self.eval_bool(e)
        }
    }

    fn rule_matches(&mut self, rule: &Rule, ri: usize) -> Result<bool, String> {
        match &rule.pattern {
            None => Ok(true),
            Some(Pattern::Expr(e)) => self.pattern_matches(e),
            Some(Pattern::Range(p1, p2)) => {
                if self.range_active[ri] {
                    if self.pattern_matches(p2)? {
                        self.range_active[ri] = false;
                    }
                    Ok(true)
                } else if self.pattern_matches(p1)? {
                    self.range_active[ri] = true;
                    if self.pattern_matches(p2)? {
                        self.range_active[ri] = false;
                    }
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
        }
    }

    fn fatal(&mut self, msg: &str) {
        if msg.starts_with('\x00') {
            let pretty = if msg == SIG_NEXT {
                "`next' used outside an action"
            } else if msg == SIG_NEXTFILE {
                "`nextfile' used outside an action"
            } else if msg == SIG_RETURN {
                "`return' used outside a function"
            } else if msg == SIG_BREAK || msg == SIG_CONTINUE {
                "`break' or `continue' used outside a loop"
            } else {
                "unexpected control flow"
            };
            let _ = writeln!(self.err, "awk: {}", pretty);
        } else if self.cur_line > 0 {
            let _ = writeln!(self.err, "awk: {} (at source line {})", msg, self.cur_line);
        } else {
            let _ = writeln!(self.err, "awk: {}", msg);
        }
    }

    /// Execute the program and return the exit status (0, 1 for `exit`, 2 for
    /// syntax/runtime errors).
    pub fn run(&mut self, program: Program) -> i32 {
        for f in program.functions {
            self.funcs.insert(f.name.clone(), f);
        }
        self.func_array_params = analyze_array_params(&self.funcs);
        self.range_active = vec![false; program.rules.len()];

        let mut skip_main = false;

        // BEGIN blocks.
        for block in &program.begin {
            self.cur_line = 0;
            match self.exec_stmts(block) {
                Ok(()) => {}
                Err(e) if e == SIG_EXIT => {
                    skip_main = true;
                    break;
                }
                Err(e) if e == SIG_NEXT || e == SIG_NEXTFILE => {
                    self.fatal("`next' used in BEGIN action");
                    self.close_all();
                    return 2;
                }
                Err(e) => {
                    self.fatal(&e);
                    self.close_all();
                    return 2;
                }
            }
        }

        let need_input = !program.rules.is_empty() || !program.end.is_empty();
        if !skip_main && need_input {
            let rs = self.get_str_var("RS");
            'input: loop {
                self.cur_line = 0;
                let rec = match self.read_main_record(&rs) {
                    Ok(Some(r)) => r,
                    Ok(None) => break,
                    Err(e) => {
                        self.fatal(&e);
                        self.close_all();
                        return 2;
                    }
                };
                if let Err(e) = self.set_record(rec) {
                    self.fatal(&e);
                    self.close_all();
                    return 2;
                }
                for (ri, rule) in program.rules.iter().enumerate() {
                    self.cur_line = rule.line;
                    let matched = match self.rule_matches(rule, ri) {
                        Ok(m) => m,
                        Err(e) if e == SIG_EXIT => {
                            skip_main = true;
                            break;
                        }
                        Err(e) if e == SIG_NEXT => break,
                        Err(e) if e == SIG_NEXTFILE => {
                            self.nextfile_reset();
                            continue 'input;
                        }
                        Err(e) => {
                            self.fatal(&e);
                            self.close_all();
                            return 2;
                        }
                    };
                    if !matched {
                        continue;
                    }
                    let res = match &rule.action {
                        Some(stmts) => self.exec_stmts(stmts),
                        None => self.print_default_record(None),
                    };
                    match res {
                        Ok(()) => {}
                        Err(e) if e == SIG_NEXT => break,
                        Err(e) if e == SIG_NEXTFILE => {
                            self.nextfile_reset();
                            continue 'input;
                        }
                        Err(e) if e == SIG_EXIT => {
                            skip_main = true;
                            break;
                        }
                        Err(e) => {
                            self.fatal(&e);
                            self.close_all();
                            return 2;
                        }
                    }
                }
                if skip_main {
                    break;
                }
            }
        }
        let _ = skip_main;

        // END blocks.
        for block in &program.end {
            self.cur_line = 0;
            match self.exec_stmts(block) {
                Ok(()) => {}
                Err(e) if e == SIG_EXIT => break,
                Err(e) if e == SIG_NEXT || e == SIG_NEXTFILE => {
                    self.fatal("`next' used in END action");
                    self.close_all();
                    return 2;
                }
                Err(e) => {
                    self.fatal(&e);
                    self.close_all();
                    return 2;
                }
            }
        }

        self.close_all();
        self.exit_code
    }
}

// ---- regular-expression substitution for sub()/gsub() ----------------------

fn expand_awk_replacement(repl: &str, matched: &str) -> String {
    let mut out = String::with_capacity(repl.len());
    let mut chars = repl.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '&' => out.push_str(matched),
            '\\' => match chars.peek().copied() {
                Some('&') => {
                    chars.next();
                    out.push('&');
                }
                Some('\\') => {
                    chars.next();
                    out.push('\\');
                }
                Some(other) => {
                    chars.next();
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            },
            other => out.push(other),
        }
    }
    out
}

fn next_char_boundary(text: &str, pos: usize) -> usize {
    let mut n = pos + 1;
    while n < text.len() && !text.is_char_boundary(n) {
        n += 1;
    }
    n.min(text.len())
}

/// Apply `sub`/`gsub`. Returns the new string and the replacement count.
pub fn regex_substitute(text: &str, re: &Regex, repl: &str, global: bool) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut search_from = 0usize;
    let mut count = 0usize;
    let mut prev_nonempty_end: Option<usize> = None;
    while search_from <= text.len() {
        let Some(m) = re.find_at(text, search_from) else {
            break;
        };
        let s = m.start();
        let e = m.end();
        let empty = s == e;
        if empty && prev_nonempty_end == Some(s) {
            if s >= text.len() {
                break;
            }
            search_from = next_char_boundary(text, s);
            prev_nonempty_end = None;
            continue;
        }
        out.push_str(&text[last..s]);
        out.push_str(&expand_awk_replacement(repl, m.as_str()));
        count += 1;
        last = e;
        if !global {
            break;
        }
        if empty {
            if e >= text.len() {
                break;
            }
            search_from = next_char_boundary(text, e);
            prev_nonempty_end = None;
        } else {
            search_from = e;
            prev_nonempty_end = Some(e);
        }
    }
    out.push_str(&text[last..]);
    (out, count)
}

// ---- record reading -------------------------------------------------------

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > hay.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn read_next_line(reader: &mut dyn Read, buf: &mut Vec<u8>, eof: &mut bool) -> std::io::Result<Option<String>> {
    let mut tmp = [0u8; 64 * 1024];
    loop {
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&buf[..pos]).into_owned();
            buf.drain(..=pos);
            return Ok(Some(line));
        }
        if *eof {
            if buf.is_empty() {
                return Ok(None);
            }
            let line = String::from_utf8_lossy(buf).into_owned();
            buf.clear();
            return Ok(Some(line));
        }
        let n = reader.read(&mut tmp)?;
        if n == 0 {
            *eof = true;
        } else {
            buf.extend_from_slice(&tmp[..n]);
        }
    }
}

/// Read one record from `reader`, honouring the current value of RS.
pub fn read_record(
    reader: &mut dyn Read,
    buf: &mut Vec<u8>,
    eof: &mut bool,
    rs: &str,
    rs_re: Option<&Regex>,
) -> std::io::Result<Option<String>> {
    if rs.is_empty() {
        // Paragraph mode: records are separated by one or more blank lines.
        loop {
            match read_next_line(reader, buf, eof)? {
                None => return Ok(None),
                Some(l) if l.is_empty() => continue,
                Some(first) => {
                    let mut lines = vec![first];
                    loop {
                        match read_next_line(reader, buf, eof)? {
                            None => break,
                            Some(l) if l.is_empty() => break,
                            Some(l) => lines.push(l),
                        }
                    }
                    return Ok(Some(lines.join("\n")));
                }
            }
        }
    }
    let rs_chars: Vec<char> = rs.chars().collect();
    if rs_chars.len() == 1 {
        let delim = rs.as_bytes();
        let mut tmp = [0u8; 64 * 1024];
        loop {
            if let Some(pos) = find_subslice(buf, delim) {
                let rec = String::from_utf8_lossy(&buf[..pos]).into_owned();
                buf.drain(..pos + delim.len());
                return Ok(Some(rec));
            }
            if *eof {
                if buf.is_empty() {
                    return Ok(None);
                }
                let rec = String::from_utf8_lossy(buf).into_owned();
                buf.clear();
                return Ok(Some(rec));
            }
            let n = reader.read(&mut tmp)?;
            if n == 0 {
                *eof = true;
            } else {
                buf.extend_from_slice(&tmp[..n]);
            }
        }
    }
    // Multi-character RS (gawk regex extension): slurp the remaining input.
    if !*eof {
        let mut tmp = [0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut tmp)?;
            if n == 0 {
                *eof = true;
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
    }
    if buf.is_empty() {
        return Ok(None);
    }
    let s = String::from_utf8_lossy(buf).into_owned();
    let Some(re) = rs_re else {
        // Without a compiled regex (should not happen) treat RS literally.
        match s.find(rs) {
            Some(pos) => {
                let rec = s[..pos].to_string();
                buf.clear();
                buf.extend_from_slice(&s.as_bytes()[pos + rs.len()..]);
                return Ok(Some(rec));
            }
            None => {
                buf.clear();
                return Ok(Some(s));
            }
        }
    };
    match re.find(&s) {
        Some(m) => {
            let rec = s[..m.start()].to_string();
            let mut end = m.end();
            if end == m.start() {
                if end >= s.len() {
                    buf.clear();
                    return Ok(Some(rec));
                }
                // Empty separator: skip one character so progress is made.
                let mut n = end + 1;
                while n < s.len() && !s.is_char_boundary(n) {
                    n += 1;
                }
                end = n.min(s.len());
            }
            let rest = &s[end..];
            buf.clear();
            buf.extend_from_slice(rest.as_bytes());
            Ok(Some(rec))
        }
        None => {
            buf.clear();
            Ok(Some(s))
        }
    }
}

/// Parse `name=value` operands that awk treats as variable assignments.
fn parse_assignment_operand(s: &str) -> Option<(String, String)> {
    let eq = s.find('=')?;
    if eq == 0 {
        return None;
    }
    let name = &s[..eq];
    let mut chars = name.chars();
    let first = chars.next()?;
    if !(first.is_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some((name.to_string(), s[eq + 1..].to_string()))
}

/// Process backslash escapes in command-line values (-v, -F, assignments).
pub fn unescape_awk(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c != '\\' || i + 1 >= chars.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let n = chars[i + 1];
        i += 2;
        match n {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'b' => out.push('\x08'),
            'f' => out.push('\x0c'),
            'v' => out.push('\x0b'),
            'a' => out.push('\x07'),
            '\\' => out.push('\\'),
            '"' => out.push('"'),
            '/' => out.push('/'),
            '0'..='7' => {
                let mut val = n as u32 - '0' as u32;
                let mut k = 1;
                while k < 3 && i < chars.len() && ('0'..='7').contains(&chars[i]) {
                    val = val * 8 + (chars[i] as u32 - '0' as u32);
                    i += 1;
                    k += 1;
                }
                if let Some(ch) = char::from_u32(val & 0xff) {
                    out.push(ch);
                }
            }
            'x' => {
                let mut val = 0u32;
                let mut k = 0;
                while k < 2 && i < chars.len() {
                    if let Some(d) = chars[i].to_digit(16) {
                        val = val * 16 + d;
                        i += 1;
                        k += 1;
                    } else {
                        break;
                    }
                }
                if k == 0 {
                    out.push('x');
                } else if let Some(ch) = char::from_u32(val) {
                    out.push(ch);
                }
            }
            other => out.push(other),
        }
    }
    out
}


// ---- static analysis of which function parameters are used as arrays ------

fn analyze_array_params(funcs: &HashMap<String, Function>) -> HashMap<String, Vec<bool>> {
    let mut known: HashMap<String, Vec<bool>> = funcs
        .iter()
        .map(|(n, f)| (n.clone(), vec![false; f.params.len()]))
        .collect();
    for _ in 0..32 {
        let mut changed = false;
        for (name, f) in funcs {
            let mut flags = vec![false; f.params.len()];
            let mut aliases: HashMap<String, String> = HashMap::new();
            scan_stmts(&f.body, &f.params, funcs, &known, &mut flags, &mut aliases);
            if let Some(entry) = known.get_mut(name) {
                for (i, v) in flags.iter().enumerate() {
                    if *v && !entry[i] {
                        entry[i] = true;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    known
}

fn resolve_param(name: &str, aliases: &HashMap<String, String>) -> String {
    let mut cur = name.to_string();
    for _ in 0..16 {
        match aliases.get(&cur) {
            Some(next) if *next != cur => cur = next.clone(),
            _ => break,
        }
    }
    cur
}

fn mark_param(
    name: &str,
    params: &[String],
    flags: &mut [bool],
    aliases: &HashMap<String, String>,
) {
    let name = resolve_param(name, aliases);
    if let Some(i) = params.iter().position(|p| *p == name) {
        flags[i] = true;
    }
}

fn scan_stmts(
    stmts: &[Stmt],
    params: &[String],
    funcs: &HashMap<String, Function>,
    known: &HashMap<String, Vec<bool>>,
    flags: &mut [bool],
    aliases: &mut HashMap<String, String>,
) {
    for s in stmts {
        match &s.kind {
            StmtKind::Expr(e) => scan_expr(e, params, funcs, known, flags, aliases),
            StmtKind::Print { args, redirect } | StmtKind::Printf { args, redirect } => {
                for a in args {
                    scan_expr(a, params, funcs, known, flags, aliases);
                }
                if let Some((_, d)) = redirect {
                    scan_expr(d, params, funcs, known, flags, aliases);
                }
            }
            StmtKind::If { cond, then, else_ } => {
                scan_expr(cond, params, funcs, known, flags, aliases);
                scan_stmts(std::slice::from_ref(then), params, funcs, known, flags, aliases);
                if let Some(e) = else_ {
                    scan_stmts(std::slice::from_ref(e), params, funcs, known, flags, aliases);
                }
            }
            StmtKind::While { cond, body } => {
                scan_expr(cond, params, funcs, known, flags, aliases);
                scan_stmts(std::slice::from_ref(body), params, funcs, known, flags, aliases);
            }
            StmtKind::DoWhile { body, cond } => {
                scan_stmts(std::slice::from_ref(body), params, funcs, known, flags, aliases);
                scan_expr(cond, params, funcs, known, flags, aliases);
            }
            StmtKind::For {
                init,
                cond,
                incr,
                body,
            } => {
                if let Some(i) = init {
                    scan_stmts(std::slice::from_ref(i), params, funcs, known, flags, aliases);
                }
                if let Some(c) = cond {
                    scan_expr(c, params, funcs, known, flags, aliases);
                }
                if let Some(inc) = incr {
                    scan_expr(inc, params, funcs, known, flags, aliases);
                }
                scan_stmts(std::slice::from_ref(body), params, funcs, known, flags, aliases);
            }
            StmtKind::ForIn { var, array, body } => {
                let array = resolve_param(array, aliases);
                mark_param(&array, params, flags, aliases);
                // `var` may be an alias whose target is an array param? it is
                // assigned a scalar, so nothing to mark.
                let mut inner = aliases.clone();
                if params.contains(var) {
                    inner.remove(var);
                }
                scan_stmts(std::slice::from_ref(body), params, funcs, known, flags, &mut inner);
            }
            StmtKind::Block(b) => scan_stmts(b, params, funcs, known, flags, aliases),
            StmtKind::Exit(e) | StmtKind::Return(e) => {
                if let Some(x) = e {
                    scan_expr(x, params, funcs, known, flags, aliases);
                }
            }
            StmtKind::Delete { array, indices } => {
                let array = resolve_param(array, aliases);
                mark_param(&array, params, flags, aliases);
                if let Some(idx) = indices {
                    for i in idx {
                        scan_expr(i, params, funcs, known, flags, aliases);
                    }
                }
            }
            StmtKind::Break | StmtKind::Continue | StmtKind::Next | StmtKind::NextFile | StmtKind::Empty => {}
        }
    }
}

fn scan_expr(
    e: &Expr,
    params: &[String],
    funcs: &HashMap<String, Function>,
    known: &HashMap<String, Vec<bool>>,
    flags: &mut [bool],
    aliases: &mut HashMap<String, String>,
) {
    match e {
        Expr::Number(_) | Expr::Str(_) | Expr::Regex(_) | Expr::Var(_) => {}
        Expr::ArrayRef(name, idxs) => {
            let resolved = resolve_param(name, aliases);
            mark_param(&resolved, params, flags, aliases);
            for i in idxs {
                scan_expr(i, params, funcs, known, flags, aliases);
            }
        }
        Expr::Field(x) | Expr::Unary(_, x) => scan_expr(x, params, funcs, known, flags, aliases),
        Expr::Assign(l, _, r) | Expr::Binary(_, l, r) | Expr::Logical { left: l, right: r, .. } => {
            scan_expr(l, params, funcs, known, flags, aliases);
            scan_expr(r, params, funcs, known, flags, aliases);
            let _ = &l;
        }
        Expr::IncDec { target, .. } => scan_expr(target, params, funcs, known, flags, aliases),
        Expr::Ternary(c, t, f) => {
            scan_expr(c, params, funcs, known, flags, aliases);
            scan_expr(t, params, funcs, known, flags, aliases);
            scan_expr(f, params, funcs, known, flags, aliases);
        }
        Expr::Match { left, right, .. } => {
            scan_expr(left, params, funcs, known, flags, aliases);
            scan_expr(right, params, funcs, known, flags, aliases);
        }
        Expr::In { keys, array } => {
            let resolved = resolve_param(array, aliases);
            mark_param(&resolved, params, flags, aliases);
            for k in keys {
                scan_expr(k, params, funcs, known, flags, aliases);
            }
        }
        Expr::Tuple(xs) => {
            for x in xs {
                scan_expr(x, params, funcs, known, flags, aliases);
            }
        }
        Expr::Call(fname, args) => {
            if fname == "split" {
                if let Some(Expr::Var(n)) = args.get(1) {
                    let resolved = resolve_param(n, aliases);
                    mark_param(&resolved, params, flags, aliases);
                }
            }
            if let Expr::Var(n) = e {
                let _ = n;
            }
            if let Some(callee_arrays) = known.get(fname) {
                if let Some(callee) = funcs.get(fname) {
                    // Aliases for array parameters passed straight through.
                    for (i, a) in args.iter().enumerate() {
                        if callee_arrays.get(i).copied().unwrap_or(false) {
                            if let Expr::Var(n) = a {
                                let resolved = resolve_param(n, aliases);
                                mark_param(&resolved, params, flags, aliases);
                                if let Some(pi) = params.iter().position(|p| *p == resolved) {
                                    if let Some(param_name) = callee.params.get(i) {
                                        aliases.insert(param_name.clone(), params[pi].clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            for a in args {
                scan_expr(a, params, funcs, known, flags, aliases);
            }
        }
        Expr::Getline {
            var, source_expr, ..
        } => {
            if let Some(v) = var {
                scan_expr(v, params, funcs, known, flags, aliases);
            }
            if let Some(s) = source_expr {
                scan_expr(s, params, funcs, known, flags, aliases);
            }
        }
    }
}

/// Build a shell command invocation used by `system()`, pipes and print
/// redirection.
pub fn shell_command(cmd: &str) -> Command {
    #[cfg(windows)]
    {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmd);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(cmd);
        c
    }
}
