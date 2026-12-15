//! `sort` — sort lines of text files.
//!
//! Implements POSIX `sort` with the GNU extensions that scripts rely on:
//! `-n`, `-g`, `-h`, `-V`, `-f`, `-d`, `-i`, `-b`, `-s`, `-u`, `-c`/`-C`,
//! `-k KEYDEF` (including per-key options and character positions), `-t`,
//! `-o`, `-z` and `-m`.
//!
//! Design notes:
//!
//! * The whole input is read into memory before sorting; `-o FILE` may name
//!   one of the input files because inputs are fully consumed first. `-m` is
//!   accepted and sorts the combined input stably (a correct merge of
//!   already-sorted inputs, just without the streaming optimisation).
//! * Without `-t`, fields are separated by runs of blanks and, as in GNU
//!   sort, each field includes its leading blanks; `-b` ignores them. With
//!   `-t SEP`, fields are the substrings between exact occurrences of SEP and
//!   consecutive separators delimit empty fields.
//! * Character positions inside KEYDEF count Unicode scalar values (invalid
//!   UTF-8 bytes count as one position each).
//! * `-f` folds ASCII and Unicode case; `-d` keeps blanks and ASCII
//!   alphanumerics; `-i` keeps bytes that are not ASCII control characters.
//! * `-u` compares records with the full comparator (keys, then last-resort
//!   whole-line comparison unless `-s`), equivalent to `sort | uniq` on the
//!   sorted order.
//! * Every output record is terminated with the output delimiter, including a
//!   final input line that lacked one.
//! * `-R` (random sort) is not supported and is rejected with a usage error.

use std::cmp::Ordering;
use std::io::{Read, Write};
use std::path::PathBuf;

use wash_uucore::{parse_args, OptSpec, ParseConfig, ToolContext, ToolError, ToolResult};

const SPECS: &[OptSpec] = &[
    OptSpec::flag("reverse", Some('r')),
    OptSpec::flag("numeric-sort", Some('n')),
    OptSpec::flag("general-numeric-sort", Some('g')),
    OptSpec::flag("human-numeric-sort", Some('h')),
    OptSpec::flag("version-sort", Some('V')),
    OptSpec::flag("ignore-case", Some('f')),
    OptSpec::flag("dictionary-order", Some('d')),
    OptSpec::flag("ignore-nonprinting", Some('i')),
    OptSpec::flag("ignore-leading-blanks", Some('b')),
    OptSpec::flag("unique", Some('u')),
    OptSpec::flag("stable", Some('s')),
    OptSpec::flag("merge", Some('m')),
    OptSpec::flag("check-short", Some('c')),
    OptSpec::flag("check-quiet-short", Some('C')),
    OptSpec::optional("check", None),
    OptSpec::value("output", Some('o')),
    OptSpec::value("field-separator", Some('t')),
    OptSpec::value("key", Some('k')),
    OptSpec::flag("zero-terminated", Some('z')),
    OptSpec::flag("random-sort", Some('R')),
    OptSpec::value("parallel", None),
    OptSpec::value("batch-size", None),
    OptSpec::value("temporary-directory", Some('T')),
    OptSpec::flag("help", None),
    OptSpec::flag("version", None),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum OrderingKind {
    #[default]
    Lexicographic,
    Numeric,
    GeneralNumeric,
    Human,
    Version,
}

#[derive(Debug, Clone, Copy, Default)]
struct SortOpts {
    reverse: bool,
    ordering: OrderingKind,
    ignore_case: bool,
    dictionary: bool,
    nonprinting: bool,
    ignore_blanks: bool,
    stable: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct KeyPatch {
    n: bool,
    g: bool,
    h: bool,
    v: bool,
    r: bool,
    f: bool,
    b: bool,
    d: bool,
    i: bool,
}

impl KeyPatch {
    fn union(self, other: KeyPatch) -> KeyPatch {
        KeyPatch {
            n: self.n || other.n,
            g: self.g || other.g,
            h: self.h || other.h,
            v: self.v || other.v,
            r: self.r || other.r,
            f: self.f || other.f,
            b: self.b || other.b,
            d: self.d || other.d,
            i: self.i || other.i,
        }
    }
}

#[derive(Debug, Clone)]
struct KeySpec {
    start_field: usize,
    start_char: usize,
    start_opts: KeyPatch,
    end_field: Option<usize>,
    end_char: Option<usize>,
    end_opts: KeyPatch,
}

#[derive(Debug, Clone, Copy, Default)]
struct EffOpts {
    ordering: OrderingKind,
    ignore_case: bool,
    dictionary: bool,
    nonprinting: bool,
    ignore_blanks: bool,
    reverse: bool,
}

impl SortOpts {
    fn to_eff(&self) -> EffOpts {
        EffOpts {
            ordering: self.ordering,
            ignore_case: self.ignore_case,
            dictionary: self.dictionary,
            nonprinting: self.nonprinting,
            ignore_blanks: self.ignore_blanks,
            reverse: self.reverse,
        }
    }
}

fn effective_for_key(global: &SortOpts, key: &KeySpec) -> EffOpts {
    let mut eff = global.to_eff();
    let patch = key.start_opts.union(key.end_opts);
    eff.reverse = global.reverse || patch.r;
    if patch.g {
        eff.ordering = OrderingKind::GeneralNumeric;
    } else if patch.h {
        eff.ordering = OrderingKind::Human;
    } else if patch.n {
        eff.ordering = OrderingKind::Numeric;
    } else if patch.v {
        eff.ordering = OrderingKind::Version;
    }
    eff.ignore_case |= patch.f;
    eff.ignore_blanks |= patch.b;
    eff.dictionary |= patch.d;
    eff.nonprinting |= patch.i;
    eff
}

struct Record {
    data: Vec<u8>,
    source_display: String,
    source_line: u64,
}

struct Config {
    sep: Option<Vec<u8>>,
    keys: Vec<KeySpec>,
    opts: SortOpts,
    check: Option<CheckMode>,
    unique: bool,
    output: Option<(String, PathBuf)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckMode {
    DiagnoseFirst,
    Quiet,
}

pub fn run(ctx: &mut ToolContext<'_>) -> ToolResult {
    let parsed = parse_args(&ctx.args, SPECS, ParseConfig::default())?;

    if parsed.has("help") {
        print_help(&mut *ctx.stdout)?;
        return Ok(());
    }
    if parsed.has("version") {
        writeln!(ctx.stdout, "sort (wash) {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }
    if parsed.has("random-sort") {
        return Err(ToolError::usage("random sort (-R/--random-sort) is not supported"));
    }

    // Ordering options are mutually exclusive.
    let ordering_count = [
        parsed.has("numeric-sort"),
        parsed.has("general-numeric-sort"),
        parsed.has("human-numeric-sort"),
        parsed.has("version-sort"),
    ]
    .iter()
    .filter(|b| **b)
    .count();
    if ordering_count > 1 {
        return Err(ToolError::usage(
            "options -n, -g, -h and -V are mutually exclusive",
        ));
    }
    let ordering = if parsed.has("general-numeric-sort") {
        OrderingKind::GeneralNumeric
    } else if parsed.has("numeric-sort") {
        OrderingKind::Numeric
    } else if parsed.has("human-numeric-sort") {
        OrderingKind::Human
    } else if parsed.has("version-sort") {
        OrderingKind::Version
    } else {
        OrderingKind::Lexicographic
    };

    let opts = SortOpts {
        reverse: parsed.has("reverse"),
        ordering,
        ignore_case: parsed.has("ignore-case"),
        dictionary: parsed.has("dictionary-order"),
        nonprinting: parsed.has("ignore-nonprinting"),
        ignore_blanks: parsed.has("ignore-leading-blanks"),
        stable: parsed.has("stable"),
    };

    let check = if parsed.has("check") {
        match parsed.value("check").map(|v| v.to_string_lossy().into_owned()) {
            None => Some(CheckMode::DiagnoseFirst),
            Some(v) if v == "diagnose-first" => Some(CheckMode::DiagnoseFirst),
            Some(v) if v == "quiet" => Some(CheckMode::Quiet),
            Some(v) => {
                return Err(ToolError::usage(format!(
                    "invalid argument '{}' for '--check'",
                    v
                )))
            }
        }
    } else if parsed.has("check-quiet-short") {
        Some(CheckMode::Quiet)
    } else if parsed.has("check-short") {
        Some(CheckMode::DiagnoseFirst)
    } else {
        None
    };

    // Field separator.
    let sep: Option<Vec<u8>> = match parsed.value("field-separator") {
        None => None,
        Some(v) => {
            let s = v.to_string_lossy();
            if s.is_empty() || s == "\\0" {
                Some(vec![0u8])
            } else {
                let mut chars = s.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => {
                        let mut buf = [0u8; 4];
                        Some(c.encode_utf8(&mut buf).as_bytes().to_vec())
                    }
                    _ => {
                        return Err(ToolError::usage(format!(
                            "multi-character tab '{}'",
                            s
                        )))
                    }
                }
            }
        }
    };

    // Keys.
    let mut keys = Vec::new();
    for raw in parsed.values("key") {
        let text = raw.to_string_lossy();
        match parse_keydef(&text) {
            Ok(k) => keys.push(k),
            Err(msg) => return Err(ToolError::usage(format!("invalid key '{}': {}", text, msg))),
        }
    }

    // Resolve output path before borrowing context fields.
    let output_spec: Option<(String, PathBuf)> = match parsed.value("output") {
        Some(v) if v == "-" => None,
        Some(v) => Some((v.to_string_lossy().into_owned(), ctx.path(v))),
        None => None,
    };

    let input_specs: Vec<(String, PathBuf)> = if parsed.operands.is_empty() {
        vec![("-".to_string(), PathBuf::from("-"))]
    } else {
        parsed
            .operands
            .iter()
            .map(|o| (o.to_string_lossy().into_owned(), ctx.path(o)))
            .collect()
    };

    let delimiter = if parsed.has("zero-terminated") { 0u8 } else { b'\n' };

    let config = Config {
        sep,
        keys,
        opts,
        check,
        unique: parsed.has("unique"),
        output: output_spec,
    };

    let fs = ctx.fs;
    let stdin = &mut *ctx.stdin;
    let stderr = &mut *ctx.stderr;

    // Read all inputs.
    let mut records: Vec<Record> = Vec::new();
    let mut had_error = false;
    for (display, path) in &input_specs {
        let data = if display == "-" {
            let mut buf = Vec::new();
            match stdin.read_to_end(&mut buf) {
                Ok(_) => buf,
                Err(e) => {
                    let _ = writeln!(stderr, "sort: -: {}", e);
                    had_error = true;
                    continue;
                }
            }
        } else {
            match fs.open_read(path) {
                Ok(mut f) => {
                    let mut buf = Vec::new();
                    if let Err(e) = f.read_to_end(&mut buf) {
                        let _ = writeln!(stderr, "sort: {}: {}", display, e);
                        had_error = true;
                        continue;
                    }
                    buf
                }
                Err(e) => {
                    let _ = writeln!(stderr, "sort: {}: {}", display, e);
                    had_error = true;
                    continue;
                }
            }
        };
        for (line_no, rec) in split_records(&data, delimiter).into_iter().enumerate() {
            records.push(Record {
                data: rec.to_vec(),
                source_display: display.clone(),
                source_line: (line_no + 1) as u64,
            });
        }
    }
    if had_error {
        // GNU sort reports open/read failures with exit status 2. It still
        // processes files it could read only in some modes; we fail fast with
        // the collected diagnostic.
        return Err(ToolError::reported(2));
    }

    // Check mode.
    if let Some(mode) = config.check {
        let mut disorder = false;
        for pair in records.windows(2) {
            if compare_records(&pair[0].data, &pair[1].data, &config) == Ordering::Greater {
                disorder = true;
                if mode == CheckMode::DiagnoseFirst {
                    let _ = writeln!(
                        stderr,
                        "sort: {}:{}: disorder: {}",
                        pair[1].source_display,
                        pair[1].source_line,
                        String::from_utf8_lossy(&pair[1].data)
                    );
                }
                break;
            }
        }
        if disorder {
            return Err(ToolError::reported(1));
        }
        return Ok(());
    }

    // Sort.
    records.sort_by(|a, b| compare_records(&a.data, &b.data, &config));

    if config.unique {
        let mut deduped: Vec<Record> = Vec::with_capacity(records.len());
        let mut iter = records.into_iter();
        if let Some(first) = iter.next() {
            deduped.push(first);
            for rec in iter {
                let last = deduped.last().unwrap();
                if compare_records(&last.data, &rec.data, &config) != Ordering::Equal {
                    deduped.push(rec);
                }
            }
        }
        records = deduped;
    }

    // Output.
    let mut out_buf: Vec<u8> = Vec::new();
    for rec in &records {
        out_buf.extend_from_slice(&rec.data);
        out_buf.push(delimiter);
    }

    match &config.output {
        Some((display, path)) => match fs.open_write(path, false, false, true) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(&out_buf).and_then(|_| f.flush()) {
                    let _ = writeln!(stderr, "sort: {}: {}", display, e);
                    return Err(ToolError::reported(2));
                }
            }
            Err(e) => {
                let _ = writeln!(stderr, "sort: {}: {}", display, e);
                return Err(ToolError::reported(2));
            }
        },
        None => {
            let stdout = &mut *ctx.stdout;
            stdout.write_all(&out_buf)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

/// Split `data` on `delim`. A trailing delimiter does not create an extra
/// record; empty input yields no records.
fn split_records(data: &[u8], delim: u8) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &b) in data.iter().enumerate() {
        if b == delim {
            out.push(&data[start..i]);
            start = i + 1;
        }
    }
    if start < data.len() {
        out.push(&data[start..]);
    }
    out
}

fn parse_keydef(text: &str) -> Result<KeySpec, String> {
    let (start_str, end_str) = match text.split_once(',') {
        Some((a, b)) => (a, Some(b)),
        None => (text, None),
    };
    let start = parse_key_part(start_str)?;
    let end = match end_str {
        Some(s) => Some(parse_key_part(s)?),
        None => None,
    };
    Ok(KeySpec {
        start_field: start.0,
        start_char: start.1.unwrap_or(1),
        start_opts: start.2,
        end_field: end.as_ref().map(|e| e.0),
        end_char: end.as_ref().and_then(|e| e.1),
        end_opts: end.map(|e| e.2).unwrap_or_default(),
    })
}

fn parse_key_part(s: &str) -> Result<(usize, Option<usize>, KeyPatch), String> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let fstart = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == fstart {
        return Err("invalid field specification".to_string());
    }
    let field: usize = s[fstart..i]
        .parse()
        .map_err(|_| "field number too large".to_string())?;
    if field == 0 {
        return Err("field number is zero".to_string());
    }
    let mut ch: Option<usize> = None;
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let cstart = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == cstart {
            return Err("invalid number after '.'".to_string());
        }
        let c: usize = s[cstart..i]
            .parse()
            .map_err(|_| "character position too large".to_string())?;
        if c == 0 {
            return Err("character position is zero".to_string());
        }
        ch = Some(c);
    }
    let mut patch = KeyPatch::default();
    while i < bytes.len() {
        match bytes[i] {
            b'n' => patch.n = true,
            b'g' => patch.g = true,
            b'h' => patch.h = true,
            b'V' => patch.v = true,
            b'r' => patch.r = true,
            b'f' => patch.f = true,
            b'b' => patch.b = true,
            b'd' => patch.d = true,
            b'i' => patch.i = true,
            other => {
                return Err(format!("invalid key option '{}'", other as char));
            }
        }
        i += 1;
    }
    Ok((field, ch, patch))
}

#[derive(Clone, Copy, Debug)]
struct Field {
    start: usize,
    end: usize,
}

fn is_blank(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

fn fields_of(line: &[u8], sep: Option<&[u8]>) -> Vec<Field> {
    match sep {
        Some(sep) if !sep.is_empty() => {
            let mut fields = Vec::new();
            let mut start = 0usize;
            let mut i = 0usize;
            while i + sep.len() <= line.len() {
                if &line[i..i + sep.len()] == sep {
                    fields.push(Field { start, end: i });
                    i += sep.len();
                    start = i;
                } else {
                    i += 1;
                }
            }
            fields.push(Field {
                start,
                end: line.len(),
            });
            fields
        }
        _ => {
            // Fields separated by runs of blanks; each field includes its
            // leading blanks, and trailing blanks belong to the last field.
            let len = line.len();
            let mut fields: Vec<Field> = Vec::new();
            let mut pos = 0usize;
            loop {
                let start = pos;
                let mut p = pos;
                while p < len && is_blank(line[p]) {
                    p += 1;
                }
                if p >= len {
                    if fields.is_empty() {
                        fields.push(Field { start: 0, end: len });
                    } else if let Some(last) = fields.last_mut() {
                        last.end = len;
                    }
                    break;
                }
                while p < len && !is_blank(line[p]) {
                    p += 1;
                }
                fields.push(Field { start, end: p });
                if p >= len {
                    break;
                }
                pos = p;
            }
            fields
        }
    }
}

/// UTF-8 character length at the start of `b`, or 1 for invalid bytes.
fn utf8_char_len(b: &[u8]) -> usize {
    let Some(&first) = b.first() else { return 0 };
    let n = match first {
        0x00..=0x7f => 1,
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    if n <= b.len() && std::str::from_utf8(&b[..n]).is_ok() {
        n
    } else {
        1
    }
}

/// Advance up to `count` characters from `pos`, never past `limit`.
fn advance_chars(line: &[u8], mut pos: usize, limit: usize, count: usize) -> usize {
    let limit = limit.min(line.len());
    for _ in 0..count {
        if pos >= limit {
            break;
        }
        pos = (pos + utf8_char_len(&line[pos..limit])).min(limit);
    }
    pos
}

fn key_range(line: &[u8], key: &KeySpec, sep: Option<&[u8]>, eff: &EffOpts) -> (usize, usize) {
    let fields = fields_of(line, sep);
    let n = fields.len();
    if key.start_field > n {
        return (line.len(), line.len());
    }
    let sf = fields[key.start_field - 1];
    // Character position is counted from the start of the field, ignoring
    // leading blanks only afterwards (GNU -b ignores leading blanks of key).
    let mut start = if key.start_char > 1 {
        advance_chars(line, sf.start, sf.end, key.start_char - 1)
    } else {
        sf.start
    };
    if eff.ignore_blanks {
        while start < sf.end && is_blank(line[start]) {
            start += 1;
        }
    }
    let end = match key.end_field {
        None => line.len(),
        Some(ef) => {
            if ef > n {
                line.len()
            } else {
                let f = fields[ef - 1];
                match key.end_char {
                    Some(c) => advance_chars(line, f.start, f.end, c),
                    None => f.end,
                }
            }
        }
    };
    let end = end.max(start).min(line.len());
    (start.min(line.len()), end)
}

fn compare_records(a: &[u8], b: &[u8], cfg: &Config) -> Ordering {
    for key in &cfg.keys {
        let eff = effective_for_key(&cfg.opts, key);
        let (sa, ea) = key_range(a, key, cfg.sep.as_deref(), &eff);
        let (sb, eb) = key_range(b, key, cfg.sep.as_deref(), &eff);
        let ord = compare_values(&a[sa..ea], &b[sb..eb], &eff);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    if !cfg.keys.is_empty() && cfg.opts.stable {
        return Ordering::Equal;
    }
    compare_values(a, b, &cfg.opts.to_eff())
}

fn compare_values(a: &[u8], b: &[u8], eff: &EffOpts) -> Ordering {
    let base = match eff.ordering {
        OrderingKind::GeneralNumeric => compare_general(parse_general(a), parse_general(b)),
        OrderingKind::Numeric => compare_f64(parse_numeric(a), parse_numeric(b)),
        OrderingKind::Human => compare_f64(parse_human(a), parse_human(b)),
        OrderingKind::Version => version_cmp(a, b),
        OrderingKind::Lexicographic => compare_lex(a, b, eff),
    };
    if eff.reverse {
        base.reverse()
    } else {
        base
    }
}

fn compare_f64(a: f64, b: f64) -> Ordering {
    match a.partial_cmp(&b) {
        Some(o) => o,
        None => match (a.is_nan(), b.is_nan()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            _ => Ordering::Equal,
        },
    }
}

fn compare_general(a: f64, b: f64) -> Ordering {
    // NaN sorts before every number, then -inf, finite values, +inf.
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => match a.partial_cmp(&b) {
            Some(o) => o,
            None => Ordering::Equal,
        },
    }
}

fn strip_leading_blanks(mut s: &[u8], ignore: bool) -> &[u8] {
    if ignore {
        while let Some((&first, rest)) = s.split_first() {
            if is_blank(first) {
                s = rest;
            } else {
                break;
            }
        }
    }
    s
}

fn compare_lex(a: &[u8], b: &[u8], eff: &EffOpts) -> Ordering {
    let ta = transform_lex(strip_leading_blanks(a, eff.ignore_blanks), eff);
    let tb = transform_lex(strip_leading_blanks(b, eff.ignore_blanks), eff);
    ta.cmp(&tb)
}

fn transform_lex(bytes: &[u8], eff: &EffOpts) -> Vec<u8> {
    let mut filtered: Vec<u8> = Vec::with_capacity(bytes.len());
    for &b in bytes {
        if eff.dictionary {
            if !(b.is_ascii_alphanumeric() || is_blank(b)) {
                continue;
            }
        }
        if eff.nonprinting && (b < 0x20 || b == 0x7f) {
            continue;
        }
        filtered.push(b);
    }
    if !eff.ignore_case {
        return filtered;
    }
    match std::str::from_utf8(&filtered) {
        Ok(s) => s.to_lowercase().into_bytes(),
        Err(_) => filtered.iter().map(|b| b.to_ascii_lowercase()).collect(),
    }
}

/// Parse the numeric prefix accepted by `-n`: optional sign, digits and an
/// optional fractional part (no exponent, matching GNU sort -n). Thousands
/// separators are not recognised. Returns 0.0 when no number is present.
fn parse_numeric(bytes: &[u8]) -> f64 {
    let mut i = 0usize;
    while i < bytes.len() && is_blank(bytes[i]) {
        i += 1;
    }
    let start = i;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let digits_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - digits_start;
    let mut frac_digits = 0usize;
    if i < bytes.len() && bytes[i] == b'.' {
        let dot = i;
        i += 1;
        let fstart = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - fstart;
        if int_digits == 0 && frac_digits == 0 {
            i = dot;
        }
    }
    if int_digits == 0 && frac_digits == 0 {
        return 0.0;
    }
    std::str::from_utf8(&bytes[start..i])
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0)
}

/// Parse the numeric prefix accepted by `-g`: sign, decimal number with an
/// optional exponent, or `inf`/`infinity`/`nan` (case-insensitive). Anything
/// unparseable yields 0.0 (or NaN for nan).
fn parse_general(bytes: &[u8]) -> f64 {
    let mut i = 0usize;
    while i < bytes.len() && is_blank(bytes[i]) {
        i += 1;
    }
    let start = i;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let rest = &bytes[i..];
    let lower: Vec<u8> = rest.iter().take(8).map(|b| b.to_ascii_lowercase()).collect();
    if lower.starts_with(b"nan") {
        let sign_neg = bytes.get(start) == Some(&b'-');
        return if sign_neg { -f64::NAN } else { f64::NAN };
    }
    for word in [b"infinity".as_slice(), b"inf".as_slice()] {
        if lower.starts_with(word) {
            let neg = bytes.get(start) == Some(&b'-');
            return if neg { f64::NEG_INFINITY } else { f64::INFINITY };
        }
    }
    let digits_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - digits_start;
    let mut frac_digits = 0usize;
    if i < bytes.len() && bytes[i] == b'.' {
        let dot = i;
        i += 1;
        let fstart = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - fstart;
        if int_digits == 0 && frac_digits == 0 {
            i = dot;
        }
    }
    if int_digits == 0 && frac_digits == 0 {
        return 0.0;
    }
    // Optional exponent.
    if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
        let mut j = i + 1;
        if j < bytes.len() && (bytes[j] == b'+' || bytes[j] == b'-') {
            j += 1;
        }
        let estart = j;
        while j < bytes.len() && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j > estart {
            i = j;
        }
    }
    std::str::from_utf8(&bytes[start..i])
        .ok()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0)
}

/// Parse a human-readable size (`-h`): a decimal number with an optional
/// suffix K, M, G, T, P, E, Z, Y (1024-based, case-insensitive).
fn parse_human(bytes: &[u8]) -> f64 {
    let mut i = 0usize;
    while i < bytes.len() && is_blank(bytes[i]) {
        i += 1;
    }
    let num_start = i;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let dstart = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_digits = i - dstart;
    let mut frac_digits = 0usize;
    if i < bytes.len() && bytes[i] == b'.' {
        let dot = i;
        i += 1;
        let fs = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        frac_digits = i - fs;
        if int_digits == 0 && frac_digits == 0 {
            i = dot;
        }
    }
    if int_digits == 0 && frac_digits == 0 {
        return 0.0;
    }
    let number: f64 = std::str::from_utf8(&bytes[num_start..i])
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0);
    let exp = match bytes.get(i).copied().map(|b| b.to_ascii_uppercase()) {
        Some(b'K') => 1,
        Some(b'M') => 2,
        Some(b'G') => 3,
        Some(b'T') => 4,
        Some(b'P') => 5,
        Some(b'E') => 6,
        Some(b'Z') => 7,
        Some(b'Y') => 8,
        _ => 0,
    };
    number * 1024f64.powi(exp)
}

fn trim_zeros(digits: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < digits.len() && digits[i] == b'0' {
        i += 1;
    }
    &digits[i..]
}

/// Natural version comparison in the spirit of GNU `strverscmp`: digit runs
/// compare numerically, `~` sorts before everything (including end of
/// string), and other bytes compare lexicographically.
fn version_cmp(a: &[u8], b: &[u8]) -> Ordering {
    let mut i = 0usize;
    let mut j = 0usize;
    loop {
        let ca = a.get(i).copied();
        let cb = b.get(j).copied();
        if ca == Some(b'~') || cb == Some(b'~') {
            return match (ca == Some(b'~'), cb == Some(b'~')) {
                (true, true) => {
                    i += 1;
                    j += 1;
                    continue;
                }
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                _ => unreachable!(),
            };
        }
        let da = ca.is_some_and(|c| c.is_ascii_digit());
        let db = cb.is_some_and(|c| c.is_ascii_digit());
        if da && db {
            let si = i;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            let sj = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let ra = &a[si..i];
            let rb = &b[sj..j];
            let ta = trim_zeros(ra);
            let tb = trim_zeros(rb);
            match ta.len().cmp(&tb.len()) {
                Ordering::Equal => match ta.cmp(tb) {
                    Ordering::Equal => {
                        // Same numeric value: fewer leading zeros sort first.
                        if ra.len() != rb.len() {
                            return ra.len().cmp(&rb.len());
                        }
                    }
                    other => return other,
                },
                other => return other,
            }
            continue;
        }
        match (ca, cb) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                i += 1;
                j += 1;
            }
        }
    }
}

fn print_help(w: &mut dyn Write) -> std::io::Result<()> {
    write!(
        w,
        "Usage: sort [OPTION]... [FILE]...\n\
         or:  sort [OPTION]... --files0-from=F\n\
Write sorted concatenation of all FILE(s) to standard output.\n\n\
With no FILE, or when FILE is -, read standard input.\n\n\
Ordering options:\n\n\
  -b, --ignore-leading-blanks  ignore leading blanks\n\
  -d, --dictionary-order      consider only blanks and alphanumeric characters\n\
  -f, --ignore-case           fold lower case to upper case characters\n\
  -g, --general-numeric-sort  compare according to general numerical value\n\
  -h, --human-numeric-sort    compare human readable numbers (e.g., 2K 1G)\n\
  -i, --ignore-nonprinting    consider only printable characters\n\
  -n, --numeric-sort          compare according to string numerical value\n\
  -V, --version-sort          natural sort of (version) numbers within text\n\
  -r, --reverse               reverse the result of comparisons\n\n\
Other options:\n\n\
  -c, --check                 check for sorted input; do not sort\n\
  -C, --check=quiet           like -c, but do not report first bad line\n\
  -k, --key=KEYDEF            sort via a key; KEYDEF gives location and type\n\
  -m, --merge                 merge already sorted files; do not sort\n\
  -o, --output=FILE           write result to FILE instead of standard output\n\
  -s, --stable                stabilize sort by disabling last-resort comparison\n\
  -t, --field-separator=SEP   use SEP instead of non-blank to blank transition\n\
  -T, --temporary-directory=DIR  use DIR for temporaries (accepted, ignored)\n\
  -u, --unique                output only the first of an equal run\n\
  -z, --zero-terminated       line delimiter is NUL, not newline\n\
      --help                  display this help and exit\n\
      --version               output version information and exit\n\n\
KEYDEF is F[.C][OPTS][,F[.C][OPTS]] for start and stop position, where F is a\n\
field number and C a character position in the field; both are origin 1, and\n\
the stop position defaults to the line's end. If neither -t nor -b is in\n\
effect, characters in a field are counted from the beginning of the preceding\n\
whitespace. OPTS is one or more single-letter ordering options [bdfgiMhnRrV],\n\
which override global ordering options for that key.\n"
    )
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use wash_uucore::{run_tool, RealFs, EXIT_USAGE};

    fn invoke(args: &[&str], stdin: &[u8]) -> (i32, Vec<u8>, Vec<u8>) {
        let osargs: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut sin: &[u8] = stdin;
        let mut sout = Vec::new();
        let mut serr = Vec::new();
        let fs = RealFs;
        let cwd = std::env::current_dir().unwrap();
        let code = run_tool(
            "sort",
            &osargs,
            &mut sin,
            &mut sout,
            &mut serr,
            &fs,
            &cwd,
            crate::run,
        );
        let dbg = format!("{:?}", code);
        let n = dbg
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .next()
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        (n, sout, serr)
    }

    #[test]
    fn default_lexicographic() {
        let (c, out, _) = invoke(&[], b"banana\napple\ncherry\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"apple\nbanana\ncherry\n");
    }

    #[test]
    fn final_unterminated_line_gets_terminator() {
        let (_, out, _) = invoke(&[], b"b\na");
        assert_eq!(out, b"a\nb\n");
        let (_, out, _) = invoke(&[], b"");
        assert_eq!(out, b"");
        let (_, out, _) = invoke(&[], b"\n\n");
        assert_eq!(out, b"\n\n");
    }

    #[test]
    fn reverse_order() {
        let (_, out, _) = invoke(&["-r"], b"a\nc\nb\n");
        assert_eq!(out, b"c\nb\na\n");
    }

    #[test]
    fn numeric_sort() {
        let (_, out, _) = invoke(&["-n"], b"10\n2\n-3\n1.5\n0\n");
        assert_eq!(out, b"-3\n0\n1.5\n2\n10\n");
        // Without -n it's lexicographic.
        let (_, out, _) = invoke(&[], b"10\n2\n");
        assert_eq!(out, b"10\n2\n");
        // Leading blanks and plus sign.
        let (_, out, _) = invoke(&["-n"], b"  3\n+2\n1\n");
        assert_eq!(out, b"1\n+2\n  3\n");
    }

    #[test]
    fn general_numeric_sort() {
        let (_, out, _) = invoke(&["-g"], b"1e3\n500\ninf\n-inf\nNaN\n-2.5e1\n");
        assert_eq!(out, b"NaN\n-inf\n-2.5e1\n500\n1e3\ninf\n");
    }

    #[test]
    fn human_numeric_sort() {
        let (_, out, _) = invoke(&["-h"], b"1G\n2M\n1K\n900\n2G\n");
        assert_eq!(out, b"900\n1K\n2M\n1G\n2G\n");
        let (_, out, _) = invoke(&["-h"], b"1.5K\n1K\n");
        assert_eq!(out, b"1K\n1.5K\n");
    }

    #[test]
    fn version_sort() {
        let (_, out, _) = invoke(&["-V"], b"file10\nfile2\nfile1\n");
        assert_eq!(out, b"file1\nfile2\nfile10\n");
        let (_, out, _) = invoke(&["-V"], b"v1.10\nv1.9\nv1.2\n");
        assert_eq!(out, b"v1.2\nv1.9\nv1.10\n");
        // '~' sorts before everything, including end of string.
        let (_, out, _) = invoke(&["-V"], b"a\na~\nb\n");
        assert_eq!(out, b"a~\na\nb\n");
    }

    #[test]
    fn ignore_case_and_dictionary_and_nonprinting() {
        let (_, out, _) = invoke(&["-f"], b"b\nA\na\nB\n");
        assert_eq!(out, b"A\na\nb\nB\n");
        let (_, out, _) = invoke(&["-d"], b"a-b\na b\nab\na_b\n");
        assert_eq!(out, b"a b\na-b\nab\na_b\n");
        let (_, out, _) = invoke(&["-i"], b"\x01b\na\n\x01a\n");
        assert_eq!(out, b"a\n\x01a\n\x01b\n");
    }

    #[test]
    fn ignore_leading_blanks() {
        let (_, out, _) = invoke(&["-b"], b"  b\n a\n   c\n");
        assert_eq!(out, b" a\n  b\n   c\n");
    }

    #[test]
    fn key_field_selection() {
        let input = b"b 2\nc 10\na 1\n";
        let (_, out, _) = invoke(&["-k", "2,2n"], input);
        assert_eq!(out, b"a 1\nb 2\nc 10\n");
        // Default key comparison is lexicographic.
        let (_, out, _) = invoke(&["-k", "2,2"], input);
        assert_eq!(out, b"a 1\nc 10\nb 2\n");
        // First field as key.
        let (_, out, _) = invoke(&["-k", "1,1"], input);
        assert_eq!(out, b"a 1\nb 2\nc 10\n");
    }

    #[test]
    fn key_character_offsets() {
        let input = b"x1a\ny0b\nz2c\n";
        // Second character of field 1.
        let (_, out, _) = invoke(&["-k", "1.2,1.2"], input);
        assert_eq!(out, b"y0b\nx1a\nz2c\n");
        // From char 2 through char 2 of field 1, numeric.
        let (_, out, _) = invoke(&["-k", "1.2,1.2n"], input);
        assert_eq!(out, b"y0b\nx1a\nz2c\n");
    }

    #[test]
    fn key_per_key_options_and_reverse() {
        let input = b"a 2\nb 1\nc 2\n";
        let (_, out, _) = invoke(&["-k", "2,2n", "-k", "1,1r"], input);
        assert_eq!(out, b"b 1\nc 2\na 2\n");
        // Global reverse applies too.
        let (_, out, _) = invoke(&["-r", "-k", "2,2n"], input);
        assert_eq!(out, b"c 2\na 2\nb 1\n");
    }

    #[test]
    fn key_with_field_separator() {
        let input = b"x:10:a\ny:2:b\nz:2:c\n";
        let (_, out, _) = invoke(&["-t:", "-k2,2n"], input);
        assert_eq!(out, b"y:2:b\nz:2:c\nx:10:a\n");
        // Without -t the key is the whole line when no separator matches.
        let (_, out, _) = invoke(&["-t,", "-k2,2n"], b"a,5\nb,3\n");
        assert_eq!(out, b"b,3\na,5\n");
        // Consecutive separators create empty fields.
        let (_, out, _) = invoke(&["-t,", "-k2,2"], b"a,,b\nb,a,c\n");
        assert_eq!(out, b"a,,b\nb,a,c\n");
    }

    #[test]
    fn multiple_keys_with_separator() {
        let input = b"b,2\na,2\nb,1\n";
        let (_, out, _) = invoke(&["-t,", "-k1,1", "-k2,2n"], input);
        assert_eq!(out, b"a,2\nb,1\nb,2\n");
    }

    #[test]
    fn key_ignore_blanks() {
        let input = b"x  2\nx 10\n";
        let (_, out, _) = invoke(&["-k2,2n"], input);
        assert_eq!(out, b"x  2\nx 10\n");
        let (_, out, _) = invoke(&["-k2,2bn"], input);
        assert_eq!(out, b"x  2\nx 10\n");
        // Without -b the second field of the first line starts with more
        // blanks and therefore sorts before " aa"; -b skips them.
        let (_, out, _) = invoke(&["-k2,2"], b"x   z\nx aa\n");
        assert_eq!(out, b"x   z\nx aa\n");
        let (_, out, _) = invoke(&["-k2,2b"], b"x   z\nx aa\n");
        assert_eq!(out, b"x aa\nx   z\n");
    }

    #[test]
    fn unique_option() {
        let (_, out, _) = invoke(&["-u"], b"b\na\nb\na\n");
        assert_eq!(out, b"a\nb\n");
        // -u with a key dedupes by key (stable keeps first).
        let (_, out, _) = invoke(&["-s", "-k", "1,1", "-u"], b"x 1\nx 2\ny 3\n");
        assert_eq!(out, b"x 1\ny 3\n");
        // Without -s the last-resort comparison distinguishes x 1 and x 2.
        let (_, out, _) = invoke(&["-k", "1,1", "-u"], b"x 1\nx 2\ny 3\n");
        assert_eq!(out, b"x 1\nx 2\ny 3\n");
    }

    #[test]
    fn stable_option() {
        let input = b"a 2\na 1\nb 0\n";
        let (_, out, _) = invoke(&["-s", "-k", "1,1"], input);
        assert_eq!(out, b"a 2\na 1\nb 0\n");
        // Without -s the last-resort comparison orders whole lines.
        let (_, out, _) = invoke(&["-k", "1,1"], input);
        assert_eq!(out, b"a 1\na 2\nb 0\n");
    }

    #[test]
    fn check_mode() {
        let (c, out, err) = invoke(&["-c"], b"a\nb\nc\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"");
        assert!(err.is_empty());

        let (c, out, err) = invoke(&["-c"], b"a\nc\nb\n");
        assert_eq!(c, 1);
        assert_eq!(out, b"");
        let msg = String::from_utf8_lossy(&err);
        assert!(msg.contains("sort: -:3: disorder: b"), "{}", msg);

        let (c, _, err) = invoke(&["-C"], b"a\nc\nb\n");
        assert_eq!(c, 1);
        assert!(err.is_empty());

        // -c respects sort options.
        let (c, _, _) = invoke(&["-c", "-n"], b"2\n10\n");
        assert_eq!(c, 0);
        let (c, _, _) = invoke(&["-c", "-n"], b"10\n2\n");
        assert_eq!(c, 1);
    }

    #[test]
    fn zero_terminated() {
        let (c, out, _) = invoke(&["-z"], b"b\0a\0c\0");
        assert_eq!(c, 0);
        assert_eq!(out, b"a\0b\0c\0");
        let (_, out, _) = invoke(&["-z", "-r"], b"b\0a\0");
        assert_eq!(out, b"b\0a\0");
    }

    #[test]
    fn output_file_and_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("data.txt");
        let out_file = dir.path().join("sorted.txt");
        std::fs::write(&f, b"c\na\nb\n").unwrap();
        let (c, out, _) = invoke(
            &["-o", out_file.to_str().unwrap(), f.to_str().unwrap()],
            b"",
        );
        assert_eq!(c, 0);
        assert_eq!(out, b"");
        assert_eq!(std::fs::read(&out_file).unwrap(), b"a\nb\nc\n");
        // In-place sort.
        let (c, _, _) = invoke(&["-o", f.to_str().unwrap(), f.to_str().unwrap()], b"");
        assert_eq!(c, 0);
        assert_eq!(std::fs::read(&f).unwrap(), b"a\nb\nc\n");
        // -o - writes to stdout.
        let (c, out, _) = invoke(&["-o", "-"], b"b\na\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"a\nb\n");
    }

    #[test]
    fn multiple_files_and_stdin() {
        let dir = tempfile::tempdir().unwrap();
        let f1 = dir.path().join("one.txt");
        let f2 = dir.path().join("two.txt");
        std::fs::write(&f1, b"d\nb\n").unwrap();
        std::fs::write(&f2, b"c\na\n").unwrap();
        let (c, out, _) = invoke(&[f1.to_str().unwrap(), f2.to_str().unwrap()], b"");
        assert_eq!(c, 0);
        assert_eq!(out, b"a\nb\nc\nd\n");
        let (c, out, _) = invoke(&["-", f2.to_str().unwrap()], b"z\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"a\nc\nz\n");
        // Missing file exits 2 with a diagnostic.
        let missing = dir.path().join("missing.txt");
        let (c, _, err) = invoke(&[missing.to_str().unwrap()], b"");
        assert_eq!(c, 2);
        assert!(String::from_utf8_lossy(&err).contains("missing.txt"));
    }

    #[test]
    fn merge_accepted() {
        let (c, out, _) = invoke(&["-m"], b"a\nc\nb\nd\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"a\nb\nc\nd\n");
    }

    #[test]
    fn usage_errors() {
        let (c, _, err) = invoke(&["-n", "-g"], b"");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("mutually exclusive"));
        let (c, _, err) = invoke(&["-k", "abc"], b"");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("invalid key"));
        let (c, _, err) = invoke(&["-k", "0"], b"");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("invalid key"));
        let (c, _, err) = invoke(&["-k", "1.0"], b"");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("invalid key"));
        let (c, _, err) = invoke(&["-t", "ab"], b"");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("multi-character tab"));
        let (c, _, err) = invoke(&["-R"], b"");
        assert_eq!(c, EXIT_USAGE);
        assert!(String::from_utf8_lossy(&err).contains("not supported"));
    }

    #[test]
    fn invalid_utf8_is_binary_safe() {
        let (c, out, _) = invoke(&[], b"\xff\n\x00b\na\n");
        assert_eq!(c, 0);
        assert_eq!(out, b"\x00b\na\n\xff\n");
    }

    #[test]
    fn help_and_version() {
        let (c, out, _) = invoke(&["--help"], b"");
        assert_eq!(c, 0);
        assert!(String::from_utf8_lossy(&out).contains("Usage: sort"));
        let (c, out, _) = invoke(&["--version"], b"");
        assert_eq!(c, 0);
        assert!(String::from_utf8_lossy(&out).contains("sort (wash)"));
    }
}
