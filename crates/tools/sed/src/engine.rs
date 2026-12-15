//! sed execution engine: input reading, address matching, command execution.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::path::PathBuf;

use regex::bytes::Captures;
use wash_uucore::{resolve_cli_path, FileSystem};

use crate::script::{
    branch_target, Address, CmdKind, Command, CompiledRegex, ReplacementToken, Script, SubstCmd,
    TextCmd,
};

/// Description of one input source.
#[derive(Clone, Debug)]
pub struct InputSpec {
    pub display: String,
    /// `None` means standard input.
    pub path: Option<PathBuf>,
}

/// Execution options shared by stdout and in-place modes.
#[derive(Clone, Debug)]
pub struct ExecOptions {
    pub quiet: bool,
    pub separate: bool,
    pub zero: bool,
    pub list_width: usize,
    pub cwd: PathBuf,
}

#[derive(Debug, Clone)]
struct RawRecord {
    data: Vec<u8>,
    had_term: bool,
    file_idx: usize,
    filename: String,
}

#[derive(Debug, Clone)]
struct Record {
    data: Vec<u8>,
    had_term: bool,
    file_idx: usize,
    filename: String,
    last_overall: bool,
    last_in_file: bool,
}

enum CurStream {
    Stdin,
    File(Box<dyn Read + Send>),
}

enum ReadOutcome {
    Record(RawRecord),
    Eof,
    Error(String),
}

/// Streaming record reader with two-record lookahead so that `$` can be
/// answered exactly, even across multiple files.
struct RecordReader {
    specs: Vec<InputSpec>,
    next_idx: usize,
    cur: Option<CurStream>,
    cur_idx: usize,
    cur_name: String,
    leftover: Vec<u8>,
    ahead: VecDeque<RawRecord>,
    delim: u8,
}

impl RecordReader {
    fn new(specs: Vec<InputSpec>, delim: u8) -> Self {
        Self {
            specs,
            next_idx: 0,
            cur: None,
            cur_idx: 0,
            cur_name: String::new(),
            leftover: Vec::new(),
            ahead: VecDeque::new(),
            delim,
        }
    }

    fn next_raw(&mut self, stdin: &mut dyn Read, fs: &dyn FileSystem) -> ReadOutcome {
        let mut tmp = [0u8; 64 * 1024];
        loop {
            if self.cur.is_none() {
                if self.next_idx >= self.specs.len() {
                    return ReadOutcome::Eof;
                }
                let idx = self.next_idx;
                self.next_idx += 1;
                let spec = self.specs[idx].clone();
                self.cur_idx = idx;
                self.cur_name = spec.display.clone();
                self.leftover.clear();
                match spec.path {
                    None => self.cur = Some(CurStream::Stdin),
                    Some(path) => match fs.open_read(&path) {
                        Ok(f) => self.cur = Some(CurStream::File(f)),
                        Err(e) => {
                            self.cur = None;
                            return ReadOutcome::Error(format!(
                                "can't read {}: {}",
                                spec.display, e
                            ));
                        }
                    },
                }
            }
            // Try to satisfy the record from leftover bytes.
            if let Some(pos) = self.leftover.iter().position(|&b| b == self.delim) {
                let mut rec: Vec<u8> = self.leftover.drain(..=pos).collect();
                rec.pop();
                return ReadOutcome::Record(RawRecord {
                    data: rec,
                    had_term: true,
                    file_idx: self.cur_idx,
                    filename: self.cur_name.clone(),
                });
            }
            // Need more bytes.
            let res = match self.cur.as_mut() {
                Some(CurStream::Stdin) => stdin.read(&mut tmp),
                Some(CurStream::File(f)) => f.read(&mut tmp),
                None => continue,
            };
            match res {
                Ok(0) => {
                    if !self.leftover.is_empty() {
                        let rec = std::mem::take(&mut self.leftover);
                        return ReadOutcome::Record(RawRecord {
                            data: rec,
                            had_term: false,
                            file_idx: self.cur_idx,
                            filename: self.cur_name.clone(),
                        });
                    }
                    self.cur = None;
                    continue;
                }
                Ok(n) => self.leftover.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let name = self.cur_name.clone();
                    self.cur = None;
                    self.leftover.clear();
                    return ReadOutcome::Error(format!("can't read {}: {}", name, e));
                }
            }
        }
    }

    fn ensure_ahead(
        &mut self,
        n: usize,
        stdin: &mut dyn Read,
        fs: &dyn FileSystem,
        errors: &mut Vec<String>,
    ) {
        while self.ahead.len() < n {
            match self.next_raw(stdin, fs) {
                ReadOutcome::Record(r) => self.ahead.push_back(r),
                ReadOutcome::Eof => break,
                ReadOutcome::Error(msg) => errors.push(msg),
            }
        }
    }

    fn next(
        &mut self,
        stdin: &mut dyn Read,
        fs: &dyn FileSystem,
        errors: &mut Vec<String>,
    ) -> Option<Record> {
        self.ensure_ahead(2, stdin, fs, errors);
        let raw = self.ahead.pop_front()?;
        let last_overall = self.ahead.is_empty();
        let last_in_file = match self.ahead.front() {
            Some(next) => next.file_idx != raw.file_idx,
            None => true,
        };
        Some(Record {
            data: raw.data,
            had_term: raw.had_term,
            file_idx: raw.file_idx,
            filename: raw.filename,
            last_overall,
            last_in_file,
        })
    }
}

#[derive(Default, Clone, Copy)]
struct RangeState {
    active: bool,
    #[allow(dead_code)]
    start_line: u64,
    c_printed: bool,
}

struct RState {
    lines: Vec<Vec<u8>>,
    next: usize,
    loaded: bool,
}

enum CycleResult {
    Next,
    StopAll,
}

struct Runtime<'a> {
    script: &'a Script,
    opts: &'a ExecOptions,
    stdin: &'a mut dyn Read,
    fs: &'a dyn FileSystem,
    out: &'a mut dyn Write,
    err: &'a mut dyn Write,

    reader: RecordReader,
    pushed: Option<Record>,
    range_states: Vec<RangeState>,
    last_regex: Option<CompiledRegex>,
    writes: HashMap<String, Box<dyn Write + Send>>,
    r_states: HashMap<String, RState>,

    pattern: Vec<u8>,
    hold: Vec<u8>,
    had_term: bool,
    line_no: u64,
    cur_file_idx: usize,
    cur_filename: String,
    cur_last: bool,
    subst_made: bool,
    pending: Vec<Vec<u8>>,
    list_width: usize,

    exit_code: i32,
    input_error: bool,
    output_error: bool,
    stop: bool,
    delim: u8,
}

/// Run `script` over `inputs`, writing transformed output to `out`.
///
/// Returns the process exit code: 0 success, 1 runtime/write error, 2 when
/// an input file could not be read or a `q`/`Q` command supplied a code.
pub fn run_script(
    script: &Script,
    inputs: Vec<InputSpec>,
    opts: &ExecOptions,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
    fs: &dyn FileSystem,
) -> i32 {
    let delim = if opts.zero { 0u8 } else { b'\n' };
    let mut rt = Runtime {
        script,
        opts,
        stdin,
        fs,
        out,
        err,
        reader: RecordReader::new(inputs, delim),
        pushed: None,
        range_states: vec![RangeState::default(); script.commands.len()],
        last_regex: None,
        writes: HashMap::new(),
        r_states: HashMap::new(),
        pattern: Vec::new(),
        hold: Vec::new(),
        had_term: true,
        line_no: 0,
        cur_file_idx: usize::MAX,
        cur_filename: String::new(),
        cur_last: false,
        subst_made: false,
        pending: Vec::new(),
        list_width: opts.list_width,
        exit_code: 0,
        input_error: false,
        output_error: false,
        stop: false,
        delim,
    };
    rt.open_write_files();
    rt.run();
    let _ = rt.out.flush();
    rt.flush_write_files();
    if rt.output_error {
        return 1;
    }
    if rt.input_error {
        return 2;
    }
    rt.exit_code
}

impl<'a> Runtime<'a> {
    fn open_write_files(&mut self) {
        let mut names: Vec<String> = Vec::new();
        for cmd in &self.script.commands {
            match &cmd.kind {
                CmdKind::WriteFile { path, .. } => names.push(path.clone()),
                CmdKind::Subst(s) => {
                    if let Some(p) = &s.write_file {
                        names.push(p.clone());
                    }
                }
                _ => {}
            }
        }
        names.sort();
        names.dedup();
        for name in names {
            let path = resolve_cli_path(&self.opts.cwd.join(&name));
            match self.fs.open_write(&path, false, false, true) {
                Ok(w) => {
                    self.writes.insert(name, w);
                }
                Err(e) => {
                    let _ = writeln!(self.err, "sed: couldn't open file {}: {}", name, e);
                    self.output_error = true;
                }
            }
        }
    }

    fn flush_write_files(&mut self) {
        for w in self.writes.values_mut() {
            if w.flush().is_err() {
                self.output_error = true;
            }
        }
    }

    fn report_errors(&mut self, errors: Vec<String>) {
        for e in errors {
            let _ = writeln!(self.err, "sed: {}", e);
            self.input_error = true;
        }
    }

    fn next_record(&mut self) -> Option<Record> {
        if let Some(r) = self.pushed.take() {
            return Some(r);
        }
        let mut errors = Vec::new();
        let rec = self.reader.next(self.stdin, self.fs, &mut errors);
        self.report_errors(errors);
        rec
    }

    /// Next record for `n`/`N`. In separate mode a command must not cross a
    /// file boundary; the foreign record is pushed back for the next cycle.
    fn next_record_for_command(&mut self) -> Option<Record> {
        let rec = self.next_record()?;
        if self.opts.separate && rec.file_idx != self.cur_file_idx {
            self.pushed = Some(rec);
            return None;
        }
        Some(rec)
    }

    fn advance_line_meta(&mut self, rec: &Record) {
        if self.opts.separate && rec.file_idx != self.cur_file_idx {
            self.line_no = 1;
        } else {
            self.line_no += 1;
        }
        self.cur_file_idx = rec.file_idx;
        self.cur_filename = rec.filename.clone();
        self.cur_last = if self.opts.separate {
            rec.last_in_file
        } else {
            rec.last_overall
        };
    }

    fn install_record(&mut self, rec: Record) {
        self.advance_line_meta(&rec);
        self.pattern = rec.data;
        self.had_term = rec.had_term;
    }

    fn run(&mut self) {
        loop {
            if self.stop {
                break;
            }
            let Some(rec) = self.next_record() else {
                break;
            };
            self.install_record(rec);
            self.subst_made = false;
            match self.run_cycle() {
                CycleResult::Next => {}
                CycleResult::StopAll => {
                    self.stop = true;
                }
            }
        }
    }

    // ---- address evaluation ------------------------------------------------

    fn get_regex(&mut self, slot: &Option<CompiledRegex>) -> Result<CompiledRegex, String> {
        match slot {
            Some(re) => {
                self.last_regex = Some(re.clone());
                Ok(re.clone())
            }
            None => self
                .last_regex
                .clone()
                .ok_or_else(|| "no previous regular expression".to_string()),
        }
    }

    fn eval_address(&mut self, addr: &Address) -> Result<bool, String> {
        match addr {
            Address::Line(n) => Ok(self.line_no == *n),
            Address::Last => Ok(self.cur_last),
            Address::Regex(slot) => {
                let re = self.get_regex(slot)?;
                Ok(re.regex.is_match(&self.pattern))
            }
            Address::Step(first, step) => {
                if *step == 0 {
                    return Ok(false);
                }
                Ok(self.line_no >= *first && (self.line_no - *first) % *step == 0)
            }
            Address::Plus(_) | Address::Tilde(_) => Ok(false),
        }
    }

    /// Evaluate a command's address range (updating range state) and apply
    /// negation. Returns true if the command should execute on this line.
    fn command_selected(&mut self, cmd: &Command, pc: usize) -> bool {
        let result = self.command_range_selected(cmd, pc);
        match result {
            Ok(sel) => sel != cmd.negate,
            Err(msg) => {
                let _ = writeln!(self.err, "sed: {}", msg);
                self.exit_code = 1;
                false
            }
        }
    }

    fn command_range_selected(&mut self, cmd: &Command, pc: usize) -> Result<bool, String> {
        let Some(a1) = &cmd.addr1 else {
            return Ok(true);
        };
        let Some(a2) = &cmd.addr2 else {
            return self.eval_address(a1);
        };
        let mut st = self.range_states[pc];
        if st.active {
            let selected = true;
            let end_now = self.range_end_matches(a2, st.start_line)?;
            if end_now {
                st.active = false;
            }
            self.range_states[pc] = st;
            return Ok(selected);
        }
        // Not currently in a range.
        if let Address::Line(0) = a1 {
            if self.line_no != 1 {
                return Ok(false);
            }
            // GNU `0,/re/`: the range starts "before" line 1 and the end
            // regex is tested against line 1 as well.
            let end_now = self.range_end_matches(a2, 1)?;
            st.active = !end_now;
            st.start_line = 1;
            st.c_printed = false;
            self.range_states[pc] = st;
            return Ok(true);
        }
        if !self.eval_address(a1)? {
            return Ok(false);
        }
        // Range starts on this line.
        st.start_line = self.line_no;
        st.c_printed = false;
        let end_now = match a2 {
            Address::Line(n) => *n <= self.line_no,
            Address::Last => self.cur_last,
            Address::Regex(_) => false, // not tested against the starting line
            Address::Plus(n) => *n == 0,
            Address::Tilde(n) => *n > 0 && self.line_no % *n == 0,
            Address::Step(_, _) => false,
        };
        st.active = !end_now;
        self.range_states[pc] = st;
        Ok(true)
    }

    /// Does the second address of a range match the current line?
    fn range_end_matches(&mut self, a2: &Address, start_line: u64) -> Result<bool, String> {
        match a2 {
            Address::Line(n) => Ok(self.line_no >= *n),
            Address::Last => Ok(self.cur_last),
            Address::Regex(slot) => self.eval_address(&Address::Regex(slot.clone())),
            Address::Plus(n) => Ok(self.line_no >= start_line.saturating_add(*n)),
            Address::Tilde(n) => Ok(*n > 0 && self.line_no % *n == 0),
            Address::Step(_, _) => Ok(false),
        }
    }

    // ---- output helpers ----------------------------------------------------

    /// Write raw bytes to the output stream. Returns `true` on failure.
    fn out_write(&mut self, data: &[u8]) -> bool {
        match self.out.write_all(data) {
            Ok(()) => false,
            Err(e) => {
                if e.kind() != io::ErrorKind::BrokenPipe {
                    let _ = writeln!(self.err, "sed: couldn't write: {}", e);
                }
                self.output_error = true;
                true
            }
        }
    }

    /// Print the pattern space with its preserved line terminator.
    /// Returns `true` on failure.
    fn print_pattern(&mut self) -> bool {
        let mut buf = Vec::with_capacity(self.pattern.len() + 1);
        buf.extend_from_slice(&self.pattern);
        if self.had_term {
            buf.push(self.delim);
        }
        self.out_write(&buf)
    }

    /// Flush queued `a`/`r`/`R` output. Returns `true` on failure.
    fn flush_pending(&mut self) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        let pending = std::mem::take(&mut self.pending);
        for p in pending {
            if self.out_write(&p) {
                return true;
            }
        }
        false
    }

    fn write_to_named_file(&mut self, path: &str, data: &[u8], first_only: bool) -> bool {
        let slice = if first_only {
            match data.iter().position(|&b| b == b'\n') {
                Some(pos) => &data[..pos],
                None => data,
            }
        } else {
            data
        };
        if let Some(w) = self.writes.get_mut(path) {
            let res = w
                .write_all(slice)
                .and_then(|_| w.write_all(&[self.delim]));
            if res.is_err() {
                self.output_error = true;
                return false;
            }
            true
        } else {
            false
        }
    }

    // ---- command execution -------------------------------------------------

    fn run_cycle(&mut self) -> CycleResult {
        // Copy the immutable script reference so commands can be borrowed
        // while `self` is mutably borrowed below.
        let script: &'a Script = self.script;
        let commands: &'a [Command] = &script.commands;
        let mut pc = 0usize;
        let mut deleted = false;

        while pc < commands.len() {
            let cmd = &commands[pc];
            if !self.command_selected(cmd, pc) {
                if let CmdKind::BlockStart { end } = cmd.kind {
                    pc = end.max(pc + 1);
                } else {
                    pc += 1;
                }
                continue;
            }
            match &cmd.kind {
                CmdKind::BlockStart { .. } | CmdKind::Label(_) | CmdKind::Version => {
                    pc += 1;
                }
                CmdKind::Subst(s) => {
                    match self.exec_subst(s) {
                        Ok(()) => {}
                        Err(msg) => {
                            let _ = writeln!(self.err, "sed: {}", msg);
                            self.exit_code = 1;
                        }
                    }
                    if self.output_error {
                        return CycleResult::StopAll;
                    }
                    pc += 1;
                }
                CmdKind::Transliterate(map) => {
                    self.transliterate(map);
                    pc += 1;
                }
                CmdKind::Delete => {
                    deleted = true;
                    break;
                }
                CmdKind::DeleteFirst => {
                    if let Some(pos) = self.pattern.iter().position(|&b| b == b'\n') {
                        self.pattern.drain(..=pos);
                        pc = 0;
                        continue;
                    } else {
                        deleted = true;
                        break;
                    }
                }
                CmdKind::Print => {
                    if self.print_pattern() {
                        return CycleResult::StopAll;
                    }
                    pc += 1;
                }
                CmdKind::PrintFirst => {
                    let end = self
                        .pattern
                        .iter()
                        .position(|&b| b == b'\n')
                        .unwrap_or(self.pattern.len());
                    let mut first = self.pattern[..end].to_vec();
                    if end < self.pattern.len() || self.had_term {
                        first.push(b'\n');
                    }
                    if self.out_write(&first) {
                        return CycleResult::StopAll;
                    }
                    pc += 1;
                }
                CmdKind::Next => {
                    if !self.opts.quiet && self.print_pattern() {
                        return CycleResult::StopAll;
                    }
                    if self.flush_pending() {
                        return CycleResult::StopAll;
                    }
                    match self.next_record_for_command() {
                        Some(rec) => {
                            self.install_record(rec);
                            self.subst_made = false;
                            pc += 1;
                        }
                        None => return CycleResult::StopAll,
                    }
                }
                CmdKind::AppendNext => {
                    match self.next_record_for_command() {
                        Some(rec) => {
                            self.advance_line_meta(&rec);
                            self.pattern.push(b'\n');
                            self.pattern.extend_from_slice(&rec.data);
                            self.had_term = rec.had_term;
                            self.subst_made = false;
                            pc += 1;
                        }
                        None => {
                            // GNU: print pattern space (unless -n) and exit.
                            if !self.opts.quiet && self.print_pattern() {
                                return CycleResult::StopAll;
                            }
                            if self.flush_pending() {
                                return CycleResult::StopAll;
                            }
                            return CycleResult::StopAll;
                        }
                    }
                }
                CmdKind::Hold => {
                    self.hold = self.pattern.clone();
                    pc += 1;
                }
                CmdKind::HoldAppend => {
                    self.hold.push(b'\n');
                    self.hold.extend_from_slice(&self.pattern);
                    pc += 1;
                }
                CmdKind::Get => {
                    self.pattern = self.hold.clone();
                    pc += 1;
                }
                CmdKind::GetAppend => {
                    self.pattern.push(b'\n');
                    self.pattern.extend_from_slice(&self.hold);
                    pc += 1;
                }
                CmdKind::Exchange => {
                    std::mem::swap(&mut self.pattern, &mut self.hold);
                    pc += 1;
                }
                CmdKind::LineNumber => {
                    let line = format!("{}\n", self.line_no);
                    if self.out_write(line.as_bytes()) {
                        return CycleResult::StopAll;
                    }
                    pc += 1;
                }
                CmdKind::List(width_opt) => {
                    let width = width_opt.unwrap_or(self.list_width);
                    let rendered = format_list(&self.pattern, width);
                    if self.out_write(rendered.as_bytes()) {
                        return CycleResult::StopAll;
                    }
                    pc += 1;
                }
                CmdKind::Clear => {
                    self.pattern.clear();
                    pc += 1;
                }
                CmdKind::Filename => {
                    let name = format!("{}\n", self.cur_filename);
                    if self.out_write(name.as_bytes()) {
                        return CycleResult::StopAll;
                    }
                    pc += 1;
                }
                CmdKind::ReadFile(name) => {
                    let path = resolve_cli_path(&self.opts.cwd.join(name));
                    if let Ok(mut f) = self.fs.open_read(&path) {
                        let mut data = Vec::new();
                        if f.read_to_end(&mut data).is_ok() && !data.is_empty() {
                            self.pending.push(data);
                        }
                    }
                    pc += 1;
                }
                CmdKind::ReadLine(name) => {
                    let line = self.r_next_line(name);
                    if let Some(mut line) = line {
                        line.push(b'\n');
                        self.pending.push(line);
                    }
                    pc += 1;
                }
                CmdKind::WriteFile { path, first_only } => {
                    let data = std::mem::take(&mut self.pattern);
                    let ok = self.write_to_named_file(path, &data, *first_only);
                    self.pattern = data;
                    if !ok && self.output_error {
                        return CycleResult::StopAll;
                    }
                    pc += 1;
                }
                CmdKind::Text(t) => match t {
                    TextCmd::Append(text) => {
                        let mut buf = text.clone();
                        buf.push(b'\n');
                        self.pending.push(buf);
                        pc += 1;
                    }
                    TextCmd::Insert(text) => {
                        let mut buf = text.clone();
                        buf.push(b'\n');
                        if self.out_write(&buf) {
                            return CycleResult::StopAll;
                        }
                        pc += 1;
                    }
                    TextCmd::Change(text) => {
                        let should_print = if cmd.addr2.is_none() {
                            true
                        } else if self.range_states[pc].c_printed {
                            false
                        } else {
                            self.range_states[pc].c_printed = true;
                            true
                        };
                        if should_print {
                            let mut buf = text.clone();
                            buf.push(b'\n');
                            if self.out_write(&buf) {
                                return CycleResult::StopAll;
                            }
                        }
                        deleted = true;
                        break;
                    }
                },
                CmdKind::Branch(label) => {
                    pc = branch_target(label, commands.len()).unwrap_or(commands.len());
                }
                CmdKind::Test(label) => {
                    if self.subst_made {
                        self.subst_made = false;
                        pc = branch_target(label, commands.len()).unwrap_or(commands.len());
                    } else {
                        pc += 1;
                    }
                }
                CmdKind::TestNot(label) => {
                    if !self.subst_made {
                        pc = branch_target(label, commands.len()).unwrap_or(commands.len());
                    } else {
                        pc += 1;
                    }
                }
                CmdKind::Quit { print, code } => {
                    if *print && !self.opts.quiet && self.print_pattern() {
                        return CycleResult::StopAll;
                    }
                    if self.flush_pending() {
                        return CycleResult::StopAll;
                    }
                    if let Some(c) = code {
                        self.exit_code = *c;
                    }
                    return CycleResult::StopAll;
                }
            }
        }

        // End of script (or `d`/`c`): auto-print and flush queued output.
        if !deleted && !self.opts.quiet && self.print_pattern() {
            return CycleResult::StopAll;
        }
        if self.flush_pending() {
            return CycleResult::StopAll;
        }
        CycleResult::Next
    }

    fn transliterate(&mut self, map: &[(char, char)]) {
        let text = String::from_utf8_lossy(&self.pattern);
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            match map.iter().find(|(from, _)| *from == c) {
                Some((_, to)) => out.push(*to),
                None => out.push(c),
            }
        }
        self.pattern = out.into_bytes();
    }

    fn r_next_line(&mut self, name: &str) -> Option<Vec<u8>> {
        let st = self.r_states.entry(name.to_string()).or_insert_with(|| RState {
            lines: Vec::new(),
            next: 0,
            loaded: false,
        });
        if !st.loaded {
            st.loaded = true;
            let path = resolve_cli_path(&self.opts.cwd.join(name));
            if let Ok(mut f) = self.fs.open_read(&path) {
                let mut data = Vec::new();
                if f.read_to_end(&mut data).is_ok() {
                    // Split into lines, keeping no terminators.
                    let mut rest = &data[..];
                    while !rest.is_empty() {
                        match rest.iter().position(|&b| b == b'\n') {
                            Some(pos) => {
                                st.lines.push(rest[..pos].to_vec());
                                rest = &rest[pos + 1..];
                            }
                            None => {
                                st.lines.push(rest.to_vec());
                                rest = &[];
                            }
                        }
                    }
                }
            }
        }
        if st.next < st.lines.len() {
            let line = st.lines[st.next].clone();
            st.next += 1;
            Some(line)
        } else {
            None
        }
    }

    fn exec_subst(&mut self, s: &SubstCmd) -> Result<(), String> {
        let re = self.get_regex(&s.regex)?;
        let (new_pattern, count) =
            apply_substitution(&self.pattern, &re, &s.replacement, s.global, s.nth);
        if count == 0 {
            return Ok(());
        }
        self.pattern = new_pattern;
        self.subst_made = true;
        if s.print && self.print_pattern() {
            return Ok(());
        }
        if let Some(path) = &s.write_file {
            let data = std::mem::take(&mut self.pattern);
            self.write_to_named_file(path, &data, false);
            self.pattern = data;
        }
        Ok(())
    }
}

// ---- substitution ---------------------------------------------------------

fn next_char(data: &[u8], pos: usize) -> usize {
    if pos >= data.len() {
        return data.len();
    }
    let b = data[pos];
    let len = if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else if b >> 3 == 0b11110 {
        4
    } else {
        1
    };
    (pos + len).min(data.len())
}

fn expand_replacement(
    out: &mut Vec<u8>,
    rep: &[ReplacementToken],
    caps: &Captures<'_>,
) {
    for tok in rep {
        match tok {
            ReplacementToken::Literal(bytes) => out.extend_from_slice(bytes),
            ReplacementToken::WholeMatch => {
                if let Some(m) = caps.get(0) {
                    out.extend_from_slice(m.as_bytes());
                }
            }
            ReplacementToken::Group(n) => {
                if let Some(m) = caps.get(*n) {
                    out.extend_from_slice(m.as_bytes());
                }
            }
        }
    }
}

/// Apply an `s` command to `data`, returning the new text and the number of
/// replacements made.
///
/// The GNU empty-match rule is implemented: an empty match immediately after
/// a non-empty match is not replaced; an empty match elsewhere is replaced
/// and the scan advances by one character.
pub fn apply_substitution(
    data: &[u8],
    re: &CompiledRegex,
    rep: &[ReplacementToken],
    global: bool,
    nth: Option<usize>,
) -> (Vec<u8>, usize) {
    let mut out: Vec<u8> = Vec::with_capacity(data.len());
    let mut last = 0usize;
    let mut count = 0usize;
    let mut occurrences = 0usize;
    let mut search_from = 0usize;
    let mut prev_nonempty_end: Option<usize> = None;

    loop {
        if search_from > data.len() {
            break;
        }
        let Some(caps) = re.regex.captures_at(data, search_from) else {
            break;
        };
        let Some(m) = caps.get(0) else { break };
        let (s, e) = (m.start(), m.end());
        let empty = s == e;

        if empty && prev_nonempty_end == Some(s) {
            if s >= data.len() {
                break;
            }
            search_from = next_char(data, s);
            prev_nonempty_end = None;
            continue;
        }

        occurrences += 1;
        let replace_this = match nth {
            None => true,
            Some(n) => {
                if global {
                    occurrences >= n
                } else {
                    occurrences == n
                }
            }
        };

        if replace_this {
            out.extend_from_slice(&data[last..s]);
            expand_replacement(&mut out, rep, &caps);
            count += 1;
            last = e;
            if !global && count == nth.unwrap_or(1) {
                break;
            }
        }

        if empty {
            if e >= data.len() {
                break;
            }
            search_from = next_char(data, e);
            prev_nonempty_end = None;
        } else {
            search_from = e;
            prev_nonempty_end = Some(e);
        }
    }
    out.extend_from_slice(&data[last..]);
    (out, count)
}

// ---- `l` command ----------------------------------------------------------

/// Render a pattern space the way sed's `l` command does.
pub fn format_list(pattern: &[u8], width: usize) -> String {
    let mut units: Vec<String> = Vec::new();
    for &b in pattern {
        match b {
            b'\\' => units.push("\\\\".into()),
            0x07 => units.push("\\a".into()),
            0x08 => units.push("\\b".into()),
            0x0c => units.push("\\f".into()),
            b'\n' => units.push("\\n".into()),
            b'\r' => units.push("\\r".into()),
            b'\t' => units.push("\\t".into()),
            0x0b => units.push("\\v".into()),
            0x20..=0x7e => units.push((b as char).to_string()),
            other => units.push(format!("\\{:03o}", other)),
        }
    }
    units.push("$".into());
    if width == 0 {
        let mut s = String::new();
        for u in &units {
            s.push_str(u);
        }
        s.push('\n');
        return s;
    }
    let limit = width.saturating_sub(1).max(1);
    let mut out = String::new();
    let mut col = 0usize;
    let mut i = 0usize;
    while i < units.len() {
        let u = &units[i];
        let ulen = u.chars().count();
        if col > 0 && col + ulen > limit {
            out.push_str("\\\n");
            col = 0;
        }
        // A single escape unit longer than the limit is emitted whole.
        out.push_str(u);
        col += ulen;
        i += 1;
    }
    out.push('\n');
    out
}
