//! Filters and sorting over a table's rows (`docs/architecture.md`, section 7).
//!
//! - [`Filter`] parses a filter such as `status = DOWN and value > 500`: column predicates and
//!   text to find in the row, combined with `and`, `or`, `not` and parentheses.
//! - [`filter`] finds the records that match, reading the file in parts on several threads.
//! - [`sort`] orders rows by one column, numerically when every value is a number.
//! - [`RowOrder`] maps the rows of a view to records and back.
//!
//! Fields are found without copying ([`field_spans`], [`field_text`]), so a filter over
//! millions of rows allocates only for the few fields it compares.

use std::borrow::Cow;
use std::cmp::Ordering as Cmp;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use regex::Regex;

use crate::column_stats::{ColumnStats, Counter, Merger};
use crate::decode;
use crate::document::Snapshot;
use crate::lineset::LineSet;
use crate::table::{Dialect, Records, ScanProgress, threads};

/// Most rows sorted. Sorting needs about 12 bytes a row plus the keys.
pub const MAX_SORT_ROWS: u64 = 10_000_000;
/// Bytes of a value kept for sorting: values that agree this far keep their file order.
const SORT_KEY_BYTES: usize = 64;
/// Bytes read per part of a parallel pass.
const PART_BYTES: u64 = 16 << 20;

// ---- Fields ---------------------------------------------------------------------------------

/// Where each field of `record` is, as byte ranges with any quotes included. Agrees with
/// [`split`](crate::table::split): a quote opens a field only at its start, and a trailing CR
/// is not part of the last field.
pub fn field_spans(record: &str, d: &Dialect, out: &mut Vec<Range<usize>>) {
    field_spans_bytes(record.as_bytes(), d, out);
}

/// [`field_spans`] for a record that may not be UTF-8 (only ASCII delimiters and quotes are
/// looked at).
pub fn field_spans_bytes(record: &[u8], d: &Dialect, out: &mut Vec<Range<usize>>) {
    out.clear();
    let b = record.strip_suffix(b"\r").unwrap_or(record);
    let mut i = 0;
    loop {
        let start = i;
        if let Some(q) = d.quote
            && b.get(i) == Some(&q)
        {
            i += 1;
            loop {
                match memchr::memchr(q, &b[i..]) {
                    Some(p) if b.get(i + p + 1) == Some(&q) => i += p + 2,
                    Some(p) => {
                        i += p + 1;
                        break;
                    }
                    None => {
                        i = b.len();
                        break;
                    }
                }
            }
        }
        let end = memchr::memchr(d.delimiter, &b[i..]).map_or(b.len(), |p| i + p);
        out.push(start..end);
        if end >= b.len() {
            return;
        }
        i = end + 1;
        if i == b.len() {
            out.push(i..i);
            return;
        }
    }
}

/// A field's text, from a span of [`field_spans`]: quotes removed and doubled quotes made
/// single. Borrows when the field isn't quoted.
pub fn field_text<'a>(record: &'a str, span: Range<usize>, d: &Dialect) -> Cow<'a, str> {
    let raw = &record[span];
    let Some(q) = d.quote else {
        return Cow::Borrowed(raw);
    };
    let b = raw.as_bytes();
    if b.first() != Some(&q) {
        return Cow::Borrowed(raw);
    }
    let mut out = String::with_capacity(raw.len());
    let (mut i, mut from) = (1, 1);
    loop {
        match memchr::memchr(q, &b[i..]) {
            Some(p) => {
                out.push_str(&raw[from..i + p]);
                if b.get(i + p + 1) == Some(&q) {
                    out.push(char::from(q));
                    i += p + 2;
                    from = i;
                } else {
                    i += p + 1;
                    break;
                }
            }
            None => {
                out.push_str(&raw[from..]);
                i = b.len();
                break;
            }
        }
    }
    out.push_str(&raw[i..]);
    Cow::Owned(out)
}

/// A row's cells by column, for filters: found when first asked for.
pub trait Cells {
    /// The cell in `column`; empty when the row has none.
    fn cell(&mut self, column: usize) -> Cow<'_, str>;
}

/// One record's fields.
struct Fields<'a> {
    record: &'a str,
    d: &'a Dialect,
    spans: &'a mut Vec<Range<usize>>,
    ready: bool,
}

impl<'a> Fields<'a> {
    fn new(record: &'a str, d: &'a Dialect, spans: &'a mut Vec<Range<usize>>) -> Fields<'a> {
        Fields {
            record,
            d,
            spans,
            ready: false,
        }
    }

    fn get(&mut self, column: usize) -> Cow<'a, str> {
        if !self.ready {
            field_spans(self.record, self.d, self.spans);
            self.ready = true;
        }
        match self.spans.get(column) {
            Some(span) => field_text(self.record, span.clone(), self.d),
            None => Cow::Borrowed(""),
        }
    }
}

impl Cells for Fields<'_> {
    fn cell(&mut self, column: usize) -> Cow<'_, str> {
        self.get(column)
    }
}

// ---- Filters --------------------------------------------------------------------------------

/// A parsed filter.
#[derive(Clone, Debug)]
pub struct Filter {
    expr: Expr,
    text: String,
}

#[derive(Clone, Debug)]
enum Expr {
    All(Vec<Expr>),
    Any(Vec<Expr>),
    Not(Box<Expr>),
    /// Text to find anywhere in the row.
    Row(Regex),
    Field {
        column: usize,
        test: Test,
    },
}

#[derive(Clone, Debug)]
enum Test {
    Eq(Value),
    Ne(Value),
    Less(Value, bool),
    Greater(Value, bool),
    Matches(Regex),
    NotMatches(Regex),
}

#[derive(Clone, Debug)]
struct Value {
    text: String,
    number: Option<f64>,
}

impl Value {
    fn new(text: &str) -> Value {
        Value {
            text: text.trim().to_string(),
            number: number(text),
        }
    }
}

pub(crate) fn number(text: &str) -> Option<f64> {
    let t = text.trim();
    let first = *t.as_bytes().first()?;
    if !(first.is_ascii_digit() || matches!(first, b'-' | b'+' | b'.')) {
        return None;
    }
    t.parse::<f64>().ok().filter(|n| n.is_finite())
}

impl Filter {
    /// Parses `text` against these column names. See `docs/tables.md` for the syntax.
    pub fn parse(text: &str, names: &[String]) -> Result<Filter, String> {
        let tokens = tokenize(text)?;
        if tokens.is_empty() {
            return Err("The filter is empty.".into());
        }
        let mut p = Parser {
            text,
            tokens: &tokens,
            at: 0,
            names,
        };
        let expr = p.or()?;
        if p.at < tokens.len() {
            let t = &tokens[p.at];
            return Err(format!(
                "Unexpected \"{}\" at character {}.",
                &text[t.span.clone()],
                t.span.start + 1
            ));
        }
        Ok(Filter {
            expr,
            text: text.trim().to_string(),
        })
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether `record` (one record's text, its lines joined with `\n`) passes.
    pub fn matches(&self, record: &str, d: &Dialect, spans: &mut Vec<Range<usize>>) -> bool {
        let mut fields = Fields::new(record, d, spans);
        eval(&self.expr, record, &mut fields)
    }

    /// Whether a row passes: `text` is what text terms search, `cells` its cells.
    pub fn matches_cells(&self, text: &str, cells: &mut dyn Cells) -> bool {
        eval(&self.expr, text, cells)
    }

    /// The columns the filter compares.
    pub fn columns(&self) -> Vec<usize> {
        fn walk(e: &Expr, out: &mut Vec<usize>) {
            match e {
                Expr::All(v) | Expr::Any(v) => v.iter().for_each(|e| walk(e, out)),
                Expr::Not(e) => walk(e, out),
                Expr::Row(_) => {}
                Expr::Field { column, .. } => {
                    if !out.contains(column) {
                        out.push(*column);
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.expr, &mut out);
        out
    }

    /// Whether the filter searches the row's text.
    pub fn uses_text(&self) -> bool {
        fn walk(e: &Expr) -> bool {
            match e {
                Expr::All(v) | Expr::Any(v) => v.iter().any(walk),
                Expr::Not(e) => walk(e),
                Expr::Row(_) => true,
                Expr::Field { .. } => false,
            }
        }
        walk(&self.expr)
    }
}

fn eval(expr: &Expr, record: &str, cells: &mut dyn Cells) -> bool {
    match expr {
        Expr::All(all) => all.iter().all(|e| eval(e, record, cells)),
        Expr::Any(any) => any.iter().any(|e| eval(e, record, cells)),
        Expr::Not(e) => !eval(e, record, cells),
        Expr::Row(re) => re.is_match(record),
        Expr::Field { column, test } => {
            let cell = cells.cell(*column);
            match test {
                Test::Eq(v) => compare(&cell, v) == Some(Cmp::Equal),
                Test::Ne(v) => compare(&cell, v) != Some(Cmp::Equal),
                Test::Less(v, or_equal) => match compare(&cell, v) {
                    Some(Cmp::Less) => true,
                    Some(Cmp::Equal) => *or_equal,
                    _ => false,
                },
                Test::Greater(v, or_equal) => match compare(&cell, v) {
                    Some(Cmp::Greater) => true,
                    Some(Cmp::Equal) => *or_equal,
                    _ => false,
                },
                Test::Matches(re) => re.is_match(&cell),
                Test::NotMatches(re) => !re.is_match(&cell),
            }
        }
    }
}

/// A cell against a value: as numbers when the value is one (a cell that isn't can't
/// compare), otherwise as text. Spaces around the cell don't count.
fn compare(cell: &str, v: &Value) -> Option<Cmp> {
    let cell = cell.trim();
    match v.number {
        Some(n) => number(cell).and_then(|c| c.partial_cmp(&n)),
        None => Some(cell.cmp(v.text.as_str())),
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Word,
    Quoted(String),
    Op(&'static str),
    Open,
    Close,
    And,
    Or,
    Not,
}

#[derive(Clone, Debug)]
struct Token {
    tok: Tok,
    span: Range<usize>,
}

const OPS: [&str; 12] = [
    "==", "!=", "<>", "<=", ">=", "=~", "!~", "=", "<", ">", "~", "contains",
];

fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        let tok = if c == b'"' || c == b'\'' {
            let mut value = String::new();
            i += 1;
            loop {
                let Some(&ch) = b.get(i) else {
                    return Err(format!(
                        "The quote at character {} isn't closed.",
                        start + 1
                    ));
                };
                if ch == b'\\' && matches!(b.get(i + 1), Some(&n) if n == c || n == b'\\') {
                    value.push(char::from(b[i + 1]));
                    i += 2;
                } else if ch == c {
                    i += 1;
                    break;
                } else {
                    let len = utf8_len(ch);
                    value.push_str(&text[i..i + len]);
                    i += len;
                }
            }
            Tok::Quoted(value)
        } else if c == b'(' {
            i += 1;
            Tok::Open
        } else if c == b')' {
            i += 1;
            Tok::Close
        } else if text[i..].starts_with("&&") {
            i += 2;
            Tok::And
        } else if text[i..].starts_with("||") {
            i += 2;
            Tok::Or
        } else if let Some(op) = OPS[..11].iter().find(|op| text[i..].starts_with(**op)) {
            i += op.len();
            Tok::Op(op)
        } else {
            while i < b.len() && !ends_word(text, i) {
                i += utf8_len(b[i]);
            }
            match text[start..i].to_ascii_lowercase().as_str() {
                "and" => Tok::And,
                "or" => Tok::Or,
                "not" => Tok::Not,
                "contains" => Tok::Op("contains"),
                "matches" => Tok::Op("~"),
                _ => Tok::Word,
            }
        };
        out.push(Token {
            tok,
            span: start..i,
        });
    }
    Ok(out)
}

fn ends_word(text: &str, i: usize) -> bool {
    let rest = &text[i..];
    let c = rest.as_bytes()[0];
    c.is_ascii_whitespace()
        || matches!(c, b'(' | b')' | b'=' | b'<' | b'>' | b'~')
        || rest.starts_with("!=")
        || rest.starts_with("!~")
        || rest.starts_with("&&")
        || rest.starts_with("||")
}

fn utf8_len(first: u8) -> usize {
    match first {
        0xF0.. => 4,
        0xE0.. => 3,
        0xC0.. => 2,
        _ => 1,
    }
}

struct Parser<'a> {
    text: &'a str,
    tokens: &'a [Token],
    at: usize,
    names: &'a [String],
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.at).map(|t| &t.tok)
    }

    fn or(&mut self) -> Result<Expr, String> {
        let mut any = vec![self.and()?];
        while self.peek() == Some(&Tok::Or) {
            self.at += 1;
            any.push(self.and()?);
        }
        Ok(if any.len() == 1 {
            any.pop().unwrap()
        } else {
            Expr::Any(any)
        })
    }

    fn and(&mut self) -> Result<Expr, String> {
        let mut all = vec![self.not()?];
        while self.peek() == Some(&Tok::And) {
            self.at += 1;
            all.push(self.not()?);
        }
        Ok(if all.len() == 1 {
            all.pop().unwrap()
        } else {
            Expr::All(all)
        })
    }

    fn not(&mut self) -> Result<Expr, String> {
        if self.peek() == Some(&Tok::Not) {
            self.at += 1;
            return Ok(Expr::Not(Box::new(self.not()?)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, String> {
        let Some(token) = self.tokens.get(self.at) else {
            return Err("The filter ends where a condition should be.".into());
        };
        match &token.tok {
            Tok::Open => {
                // A group, unless it doesn't parse as one: then it's text, as in `(a|b)`.
                let save = self.at;
                self.at += 1;
                if let Ok(e) = self.or()
                    && self.peek() == Some(&Tok::Close)
                    && matches!(
                        self.tokens.get(self.at + 1).map(|t| &t.tok),
                        None | Some(Tok::And | Tok::Or | Tok::Close)
                    )
                {
                    self.at += 1;
                    return Ok(e);
                }
                self.at = save;
                self.text_term()
            }
            Tok::Word | Tok::Quoted(_)
                if matches!(
                    self.tokens.get(self.at + 1),
                    Some(Token {
                        tok: Tok::Op(_),
                        ..
                    })
                ) =>
            {
                self.predicate()
            }
            Tok::And | Tok::Or | Tok::Close => Err(format!(
                "A condition is missing before \"{}\" at character {}.",
                &self.text[token.span.clone()],
                token.span.start + 1
            )),
            Tok::Op(_) => Err(format!(
                "A column name is missing before \"{}\" at character {}.",
                &self.text[token.span.clone()],
                token.span.start + 1
            )),
            _ => self.text_term(),
        }
    }

    /// Tokens up to the next `and` or `or` (or a `)` that closes a group): the raw text they
    /// cover, or a single quoted string's content, and whether it was quoted.
    fn rest_of_term(&mut self) -> Option<(String, bool)> {
        let first = self.at;
        let mut depth = 0usize;
        while let Some(t) = self.tokens.get(self.at) {
            match t.tok {
                Tok::And | Tok::Or if depth == 0 => break,
                Tok::Open => depth += 1,
                Tok::Close if depth == 0 => break,
                Tok::Close => depth -= 1,
                _ => {}
            }
            self.at += 1;
        }
        let taken = &self.tokens[first..self.at];
        match taken {
            [] => None,
            [
                Token {
                    tok: Tok::Quoted(s),
                    ..
                },
            ] => Some((s.clone(), true)),
            _ => {
                let span = taken[0].span.start..taken[taken.len() - 1].span.end;
                Some((self.text[span].to_string(), false))
            }
        }
    }

    fn text_term(&mut self) -> Result<Expr, String> {
        let start = self.tokens[self.at].span.start;
        let Some((text, quoted)) = self.rest_of_term() else {
            return Err(format!("Expected a condition at character {}.", start + 1));
        };
        let pattern = if quoted {
            regex::escape(&text)
        } else {
            text.clone()
        };
        let re = Regex::new(&pattern).map_err(|e| bad_regex(&text, &e))?;
        Ok(Expr::Row(re))
    }

    fn predicate(&mut self) -> Result<Expr, String> {
        let name_token = &self.tokens[self.at];
        let name = match &name_token.tok {
            Tok::Quoted(s) => s.clone(),
            _ => self.text[name_token.span.clone()].to_string(),
        };
        let column = column(self.names, &name)?;
        let Tok::Op(op) = self.tokens[self.at + 1].tok else {
            unreachable!("checked by the caller")
        };
        self.at += 2;
        let Some((value, _)) = self.rest_of_term() else {
            return Err(format!("\"{name} {op}\" needs a value after it."));
        };
        let test = match op {
            "=" | "==" => Test::Eq(Value::new(&value)),
            "!=" | "<>" => Test::Ne(Value::new(&value)),
            "<" => Test::Less(Value::new(&value), false),
            "<=" => Test::Less(Value::new(&value), true),
            ">" => Test::Greater(Value::new(&value), false),
            ">=" => Test::Greater(Value::new(&value), true),
            "contains" => Test::Matches(
                Regex::new(&format!("(?i){}", regex::escape(&value)))
                    .map_err(|e| bad_regex(&value, &e))?,
            ),
            "~" | "=~" => Test::Matches(Regex::new(&value).map_err(|e| bad_regex(&value, &e))?),
            "!~" => Test::NotMatches(Regex::new(&value).map_err(|e| bad_regex(&value, &e))?),
            _ => unreachable!("every operator is handled"),
        };
        Ok(Expr::Field { column, test })
    }
}

fn bad_regex(pattern: &str, e: &regex::Error) -> String {
    let detail = match e {
        regex::Error::Syntax(s) => s.lines().last().unwrap_or("").trim().to_string(),
        other => other.to_string(),
    };
    format!(
        "\"{pattern}\" isn't a valid regular expression: {detail}. Put text in quotes to find it as written."
    )
}

/// `text` as one value in a filter: as it is when it's a plain word, otherwise in quotes.
pub fn quote(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/' | '@' | '+'))
        && !matches!(
            text.to_ascii_lowercase().as_str(),
            "and" | "or" | "not" | "contains" | "matches"
        );
    if plain {
        text.to_string()
    } else {
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// Whether a filter has an `or` outside any quotes, so that adding to it needs parentheses.
pub fn has_or(text: &str) -> bool {
    tokenize(text).is_ok_and(|t| t.iter().any(|t| t.tok == Tok::Or))
}

/// A column by name: exactly, then ignoring case, then `#N` for the N-th column.
pub fn column(names: &[String], name: &str) -> Result<usize, String> {
    if let Some(i) = names.iter().position(|n| n == name) {
        return Ok(i);
    }
    if let Some(i) = names.iter().position(|n| n.eq_ignore_ascii_case(name)) {
        return Ok(i);
    }
    if let Some(n) = name.strip_prefix('#').and_then(|n| n.parse::<usize>().ok())
        && (1..=names.len()).contains(&n)
    {
        return Ok(n - 1);
    }
    let mut list: Vec<&str> = names.iter().take(12).map(String::as_str).collect();
    if names.len() > 12 {
        list.push("…");
    }
    Err(format!(
        "There is no column \"{name}\". Columns: {}. Put text to find in the row in quotes.",
        list.join(", ")
    ))
}

// ---- Passes over the file -------------------------------------------------------------------

/// A part of a pass: records, and the bytes they occupy.
pub(crate) struct Part {
    pub(crate) records: Range<u64>,
    pub(crate) bytes: Range<u64>,
}

/// Splits records `from..to` into parts of about [`PART_BYTES`].
pub(crate) fn plan(
    snapshot: &Snapshot,
    records: &Records,
    from: u64,
    to: u64,
) -> io::Result<Vec<Part>> {
    let mut bounds = vec![from];
    let mut target = PART_BYTES;
    while target < records.bytes {
        if let Some(line) = snapshot.line_at_offset(target)? {
            let next = records.record_of_line(line) + 1;
            if next > *bounds.last().unwrap() && next < to {
                bounds.push(next);
            }
        }
        target += PART_BYTES;
    }
    bounds.push(to);
    let start_of = |record: u64| -> io::Result<u64> {
        if record >= records.len() {
            return Ok(records.bytes);
        }
        Ok(snapshot
            .line_start(records.first_line(record))?
            .unwrap_or(records.bytes))
    };
    let mut parts = Vec::with_capacity(bounds.len());
    let mut start = start_of(from)?;
    for w in bounds.windows(2) {
        if w[0] >= w[1] {
            continue;
        }
        let end = start_of(w[1])?;
        parts.push(Part {
            records: w[0]..w[1],
            bytes: start..end,
        });
        start = end;
    }
    Ok(parts)
}

/// Reads records `from..to` on several threads. Each part starts a state with `start`, which
/// `visit` updates with every record whose number `only` allows (all when `None`), its lines
/// joined with `\n`. Returns the states in file order.
#[allow(clippy::too_many_arguments)]
fn pass<S, F, G>(
    snapshot: &Snapshot,
    records: &Records,
    from: u64,
    to: u64,
    only: Option<&LineSet>,
    progress: &ScanProgress,
    cancel: &AtomicBool,
    start: F,
    visit: G,
) -> io::Result<Vec<S>>
where
    S: Send,
    F: Fn(&Range<u64>) -> S + Sync,
    G: Fn(&mut S, u64, &str) + Sync,
{
    pass_with(
        snapshot,
        records,
        from,
        to,
        only,
        progress,
        cancel,
        start,
        visit,
        |_, s| Some(s),
    )
}

/// [`pass`], handing each finished part's state to `done(part, state)` on its thread. Parts
/// are numbered from 0 in file order; the states `done` returns are kept.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pass_with<S, F, G, D>(
    snapshot: &Snapshot,
    records: &Records,
    from: u64,
    to: u64,
    only: Option<&LineSet>,
    progress: &ScanProgress,
    cancel: &AtomicBool,
    start: F,
    visit: G,
    done: D,
) -> io::Result<Vec<S>>
where
    S: Send,
    F: Fn(&Range<u64>) -> S + Sync,
    G: Fn(&mut S, u64, &str) + Sync,
    D: Fn(usize, S) -> Option<S> + Sync,
{
    let mut parts = plan(snapshot, records, from, to)?;
    if let Some(set) = only {
        parts.retain(|p| set.rank(p.records.start) < set.rank(p.records.end));
    }
    progress.total.store(
        parts.iter().map(|p| p.bytes.end - p.bytes.start).sum(),
        Ordering::Relaxed,
    );
    progress.bytes.store(0, Ordering::Relaxed);
    let encoding = snapshot.encoding();
    let bom = snapshot.detected.bom_len as u64;
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, S)>> = Mutex::default();
    let error: Mutex<Option<io::Error>> = Mutex::default();
    std::thread::scope(|s| {
        for _ in 0..threads().min(parts.len()) {
            s.spawn(|| {
                let mut buf = Vec::new();
                let mut joined = String::new();
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= parts.len() || cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let part = &parts[i];
                    let from_byte = if part.bytes.start == 0 {
                        bom.min(part.bytes.end)
                    } else {
                        part.bytes.start
                    };
                    if let Err(e) = read(snapshot, from_byte..part.bytes.end, &mut buf) {
                        error.lock().unwrap().get_or_insert(e);
                        return;
                    }
                    let mut state = start(&part.records);
                    let mut lines = buf.split(|&b| b == b'\n');
                    let mut line = records.first_line(part.records.start);
                    let continuation = &records.continuation;
                    let mut ci = continuation.partition_point(|&c| c <= line);
                    for record in part.records.clone() {
                        let mut end = line + 1;
                        while continuation.get(ci) == Some(&end) {
                            end += 1;
                            ci += 1;
                        }
                        let n = end - line;
                        line = end;
                        let wanted = only.is_none_or(|set| set.contains(record));
                        if n == 1 {
                            let Some(bytes) = lines.next() else { break };
                            if wanted {
                                let text = decode::decode_line(bytes, encoding);
                                visit(&mut state, record, &text);
                            }
                        } else {
                            joined.clear();
                            for k in 0..n {
                                let Some(bytes) = lines.next() else { break };
                                if wanted {
                                    if k > 0 {
                                        joined.push('\n');
                                    }
                                    joined.push_str(&decode::decode_line(bytes, encoding));
                                }
                            }
                            if wanted {
                                visit(&mut state, record, &joined);
                            }
                        }
                        if record % 65_536 == 0 && cancel.load(Ordering::Relaxed) {
                            return;
                        }
                    }
                    progress
                        .bytes
                        .fetch_add(part.bytes.end - part.bytes.start, Ordering::Relaxed);
                    if let Some(state) = done(i, state) {
                        results.lock().unwrap().push((i, state));
                    }
                }
            });
        }
    });
    if let Some(e) = error.into_inner().unwrap() {
        return Err(e);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
    }
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    Ok(results.into_iter().map(|(_, s)| s).collect())
}

fn read(snapshot: &Snapshot, range: Range<u64>, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.resize((range.end - range.start) as usize, 0);
    let mut got = 0;
    while got < buf.len() {
        let n = snapshot
            .source
            .read_uncached(range.start + got as u64, &mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    buf.truncate(got);
    // The last line's newline isn't part of it.
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    Ok(())
}

/// The data records (header excluded) that pass `filter`.
pub fn filter(
    snapshot: &Snapshot,
    records: &Records,
    d: &Dialect,
    filter: &Filter,
    progress: &ScanProgress,
    cancel: &AtomicBool,
) -> io::Result<LineSet> {
    let first = u64::from(d.header).min(records.len());
    let parts = pass(
        snapshot,
        records,
        first,
        records.len(),
        None,
        progress,
        cancel,
        |_| (LineSet::new(), Vec::new()),
        |(set, spans), record, text| {
            if filter.matches(text, d, spans) {
                set.push(record);
            }
        },
    )?;
    let mut all = LineSet::new();
    for (set, _) in parts {
        all.append(set);
    }
    Ok(all)
}

/// Filters and sorts one table's rows, wherever they come from. Rows are numbered as
/// [`Rows`] numbers them.
pub trait Engine: Send + Sync {
    /// The rows that pass.
    fn filter(
        &self,
        filter: &Filter,
        progress: &ScanProgress,
        cancel: &AtomicBool,
    ) -> io::Result<LineSet>;

    /// The order of `rows` by `key`: positions in `rows`.
    fn sort(
        &self,
        rows: &Rows,
        key: SortKey,
        progress: &ScanProgress,
        cancel: &AtomicBool,
    ) -> io::Result<Vec<u32>>;

    /// Statistics of `columns` over `rows`, each with up to `top` common values.
    fn stats(
        &self,
        rows: &Rows,
        columns: &[usize],
        top: usize,
        progress: &ScanProgress,
        cancel: &AtomicBool,
    ) -> io::Result<Vec<ColumnStats>>;
}

/// A CSV or TSV file's rows: records, header excluded.
pub struct CsvEngine {
    pub snapshot: Arc<Snapshot>,
    pub records: Arc<Records>,
    pub dialect: Dialect,
}

impl Engine for CsvEngine {
    fn filter(
        &self,
        f: &Filter,
        progress: &ScanProgress,
        cancel: &AtomicBool,
    ) -> io::Result<LineSet> {
        filter(
            &self.snapshot,
            &self.records,
            &self.dialect,
            f,
            progress,
            cancel,
        )
    }

    fn sort(
        &self,
        rows: &Rows,
        key: SortKey,
        progress: &ScanProgress,
        cancel: &AtomicBool,
    ) -> io::Result<Vec<u32>> {
        sort(
            &self.snapshot,
            &self.records,
            &self.dialect,
            rows,
            key,
            progress,
            cancel,
        )
    }

    fn stats(
        &self,
        rows: &Rows,
        columns: &[usize],
        top: usize,
        progress: &ScanProgress,
        cancel: &AtomicBool,
    ) -> io::Result<Vec<ColumnStats>> {
        stats(
            &self.snapshot,
            &self.records,
            &self.dialect,
            rows,
            columns,
            top,
            progress,
            cancel,
        )
    }
}

/// Statistics of `columns` over `rows`, each with up to `top` common values.
#[allow(clippy::too_many_arguments)]
pub fn stats(
    snapshot: &Snapshot,
    records: &Records,
    d: &Dialect,
    rows: &Rows,
    columns: &[usize],
    top: usize,
    progress: &ScanProgress,
    cancel: &AtomicBool,
) -> io::Result<Vec<ColumnStats>> {
    let (from, to) = rows.bounds();
    let only = match rows {
        Rows::All { .. } => None,
        Rows::Matching(set) => Some(set.as_ref()),
    };
    let merger = Mutex::new(Merger::new(columns.len()));
    pass_with(
        snapshot,
        records,
        from,
        to,
        only,
        progress,
        cancel,
        |_| (Counter::new(columns.len()), Vec::new()),
        |(counter, spans): &mut (Counter, Vec<Range<usize>>), _, text| {
            let mut fields = Fields::new(text, d, spans);
            for (k, &column) in columns.iter().enumerate() {
                counter.push(k, &fields.get(column));
            }
        },
        |part, (counter, _)| {
            merger.lock().unwrap().add(part, counter);
            None
        },
    )?;
    Ok(merger.into_inner().unwrap().finish(top))
}

// ---- Rows shown -----------------------------------------------------------------------------

/// The records a table shows, in file order: every data record, or a filter's matches.
#[derive(Clone, Debug)]
pub enum Rows {
    /// Records `first..end`.
    All {
        first: u64,
        end: u64,
    },
    Matching(Arc<LineSet>),
}

impl Default for Rows {
    fn default() -> Self {
        Rows::All { first: 0, end: 0 }
    }
}

impl Rows {
    pub fn len(&self) -> u64 {
        match self {
            Rows::All { first, end } => end - first,
            Rows::Matching(set) => set.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The record at `position`.
    pub fn nth(&self, position: u64) -> Option<u64> {
        match self {
            Rows::All { first, end } => (first + position < *end).then_some(first + position),
            Rows::Matching(set) => set.nth(position),
        }
    }

    /// Rows before `record`.
    pub fn rank(&self, record: u64) -> u64 {
        match self {
            Rows::All { first, end } => record.clamp(*first, *end) - first,
            Rows::Matching(set) => set.rank(record),
        }
    }

    pub fn contains(&self, record: u64) -> bool {
        match self {
            Rows::All { first, end } => (*first..*end).contains(&record),
            Rows::Matching(set) => set.contains(record),
        }
    }

    fn bounds(&self) -> (u64, u64) {
        match self {
            Rows::All { first, end } => (*first, *end),
            Rows::Matching(set) => (set.first().unwrap_or(0), set.last().map_or(0, |l| l + 1)),
        }
    }
}

/// A column to sort by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SortKey {
    pub column: usize,
    pub descending: bool,
}

/// The rows of a view, in order: [`Rows`], maybe sorted.
#[derive(Clone, Debug, Default)]
pub struct RowOrder {
    pub rows: Rows,
    /// Positions in `rows`, in sorted order.
    pub sorted: Option<(SortKey, Arc<Vec<u32>>)>,
}

impl RowOrder {
    pub fn new(rows: Rows) -> RowOrder {
        RowOrder { rows, sorted: None }
    }

    pub fn len(&self) -> u64 {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The record shown at row `row`.
    pub fn record(&self, row: u64) -> Option<u64> {
        match &self.sorted {
            Some((_, order)) => {
                let position = *order.get(usize::try_from(row).ok()?)?;
                self.rows.nth(u64::from(position))
            }
            None => self.rows.nth(row),
        }
    }

    /// The row showing `record`; when no row does, the nearest row after it (or the last) in
    /// file order, or none when sorted.
    pub fn row_of(&self, record: u64) -> Option<u64> {
        if self.is_empty() {
            return None;
        }
        let position = self.rows.rank(record);
        match &self.sorted {
            Some((_, order)) => {
                if !self.rows.contains(record) {
                    return None;
                }
                let position = u32::try_from(position).ok()?;
                order.iter().position(|&p| p == position).map(|r| r as u64)
            }
            None => Some(position.min(self.len() - 1)),
        }
    }

    pub fn sort_key(&self) -> Option<SortKey> {
        self.sorted.as_ref().map(|(k, _)| *k)
    }
}

// ---- Sorting --------------------------------------------------------------------------------

/// The order of `rows` sorted by `key`: positions in `rows`. Numbers sort as numbers when every
/// value in the column is one; otherwise text sorts by its first 64 bytes, ignoring ASCII case.
/// Empty values come last either way; equal values keep their file order.
pub fn sort(
    snapshot: &Snapshot,
    records: &Records,
    d: &Dialect,
    rows: &Rows,
    key: SortKey,
    progress: &ScanProgress,
    cancel: &AtomicBool,
) -> io::Result<Vec<u32>> {
    let n = rows.len();
    if n > MAX_SORT_ROWS {
        return Err(io::Error::other(format!(
            "Sorting is limited to {MAX_SORT_ROWS} rows; filter the table first."
        )));
    }
    let (from, to) = rows.bounds();
    let only = match rows {
        Rows::All { .. } => None,
        Rows::Matching(set) => Some(set.as_ref()),
    };
    let column = key.column;
    // Numbers first; on the first value that isn't one, stop and read text instead.
    let textual = AtomicBool::new(false);
    let numeric = pass(
        snapshot,
        records,
        from,
        to,
        only,
        progress,
        cancel,
        |_| (Vec::new(), Vec::new()),
        |(values, spans): &mut (Vec<f64>, Vec<Range<usize>>), _, text| {
            if textual.load(Ordering::Relaxed) {
                return;
            }
            let value = Fields::new(text, d, spans).get(column);
            let value = value.trim();
            if value.is_empty() {
                values.push(f64::NAN);
            } else if let Some(v) = number(value) {
                values.push(v);
            } else {
                textual.store(true, Ordering::Relaxed);
            }
        },
    )?;
    if !textual.load(Ordering::Relaxed) {
        let values: Vec<f64> = numeric.into_iter().flat_map(|(v, _)| v).collect();
        drop_check(values.len() as u64, n)?;
        return sort_values(&SortValues::Numbers(values), key.descending, cancel);
    }
    drop(numeric);
    let parts = pass(
        snapshot,
        records,
        from,
        to,
        only,
        progress,
        cancel,
        |_| (KeyBuilder::text_only(), Vec::new()),
        |(keys, spans): &mut (KeyBuilder, Vec<Range<usize>>), _, text| {
            keys.push(&Fields::new(text, d, spans).get(column));
        },
    )?;
    let mut keys = KeyBuilder::text_only();
    for (part, _) in parts {
        keys.append(part);
    }
    drop_check(keys.len() as u64, n)?;
    sort_values(&keys.finish()?, key.descending, cancel)
}

/// Sort keys: one value per row.
pub enum SortValues {
    /// NaN for an empty value.
    Numbers(Vec<f64>),
    /// Lowercased text, row `i` at `arena[starts[i]..starts[i + 1]]`.
    Text { arena: Vec<u8>, starts: Vec<u32> },
}

/// Collects sort keys in one pass: numbers while every value is one, and text.
pub struct KeyBuilder {
    numbers: Option<Vec<f64>>,
    arena: Vec<u8>,
    ends: Vec<u32>,
}

impl Default for KeyBuilder {
    fn default() -> Self {
        KeyBuilder {
            numbers: Some(Vec::new()),
            arena: Vec::new(),
            ends: Vec::new(),
        }
    }
}

impl KeyBuilder {
    /// A builder that keeps only text.
    pub fn text_only() -> KeyBuilder {
        KeyBuilder {
            numbers: None,
            ..KeyBuilder::default()
        }
    }

    pub fn push(&mut self, value: &str) {
        let value = value.trim();
        if let Some(numbers) = &mut self.numbers {
            if value.is_empty() {
                numbers.push(f64::NAN);
            } else if let Some(v) = number(value) {
                numbers.push(v);
            } else {
                self.numbers = None;
            }
        }
        push_text_key(&mut self.arena, value);
        self.ends.push(self.arena.len() as u32);
    }

    /// Adds the keys of the rows after this builder's.
    pub fn append(&mut self, other: KeyBuilder) {
        match (&mut self.numbers, other.numbers) {
            (Some(a), Some(b)) => a.extend(b),
            _ => self.numbers = None,
        }
        let base = self.arena.len() as u32;
        self.ends.extend(other.ends.iter().map(|e| base + e));
        self.arena.extend_from_slice(&other.arena);
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub fn finish(self) -> io::Result<SortValues> {
        if let Some(numbers) = self.numbers {
            return Ok(SortValues::Numbers(numbers));
        }
        if self.arena.len() > u32::MAX as usize {
            return Err(io::Error::other("The values are too long to sort."));
        }
        let mut starts = Vec::with_capacity(self.ends.len() + 1);
        starts.push(0);
        starts.extend(self.ends);
        Ok(SortValues::Text {
            arena: self.arena,
            starts,
        })
    }
}

fn push_text_key(arena: &mut Vec<u8>, value: &str) {
    let mut value = value.trim();
    if value.len() > SORT_KEY_BYTES {
        let mut cut = SORT_KEY_BYTES;
        while !value.is_char_boundary(cut) {
            cut -= 1;
        }
        value = &value[..cut];
    }
    arena.extend(value.bytes().map(|b| b.to_ascii_lowercase()));
}

/// The rows' order by their keys: positions, empty values last, ties in row order.
pub fn sort_values(
    values: &SortValues,
    descending: bool,
    cancel: &AtomicBool,
) -> io::Result<Vec<u32>> {
    let n = match values {
        SortValues::Numbers(v) => v.len(),
        SortValues::Text { starts, .. } => starts.len().saturating_sub(1),
    };
    if n as u64 > u64::from(u32::MAX) {
        return Err(io::Error::other("Too many rows to sort."));
    }
    let mut order: Vec<u32> = (0..n as u32).collect();
    let direction = |c: Cmp| if descending { c.reverse() } else { c };
    match values {
        SortValues::Numbers(values) => par_sort(&mut order, cancel, |&a, &b| {
            let (x, y) = (values[a as usize], values[b as usize]);
            match (x.is_nan(), y.is_nan()) {
                (true, true) => a.cmp(&b),
                (true, false) => Cmp::Greater,
                (false, true) => Cmp::Less,
                (false, false) => direction(x.total_cmp(&y)).then(a.cmp(&b)),
            }
        })?,
        SortValues::Text { arena, starts } => {
            let value =
                |p: u32| &arena[starts[p as usize] as usize..starts[p as usize + 1] as usize];
            par_sort(&mut order, cancel, |&a, &b| {
                let (x, y) = (value(a), value(b));
                match (x.is_empty(), y.is_empty()) {
                    (true, true) => a.cmp(&b),
                    (true, false) => Cmp::Greater,
                    (false, true) => Cmp::Less,
                    (false, false) => direction(x.cmp(y)).then(a.cmp(&b)),
                }
            })?
        }
    }
    Ok(order)
}

/// Every row should have given a value; fewer means the file changed under the pass.
fn drop_check(got: u64, want: u64) -> io::Result<()> {
    if got == want {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "Read {got} of {want} rows: the file changed. Sort again."
        )))
    }
}

/// Sorts on several threads: chunks sorted at once, then merged in pairs.
pub(crate) fn par_sort<F>(v: &mut Vec<u32>, cancel: &AtomicBool, cmp: F) -> io::Result<()>
where
    F: Fn(&u32, &u32) -> Cmp + Sync,
{
    let threads = threads();
    if v.len() < 200_000 || threads == 1 {
        v.sort_unstable_by(&cmp);
        return Ok(());
    }
    let mut width = v.len().div_ceil(threads);
    std::thread::scope(|s| {
        for chunk in v.chunks_mut(width) {
            let cmp = &cmp;
            s.spawn(move || chunk.sort_unstable_by(cmp));
        }
    });
    let mut buf = vec![0u32; v.len()];
    while width < v.len() {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        std::thread::scope(|s| {
            for (src, dst) in v.chunks(2 * width).zip(buf.chunks_mut(2 * width)) {
                let cmp = &cmp;
                s.spawn(move || merge(src, width.min(src.len()), dst, cmp));
            }
        });
        std::mem::swap(v, &mut buf);
        width *= 2;
    }
    Ok(())
}

fn merge<F: Fn(&u32, &u32) -> Cmp>(src: &[u32], mid: usize, dst: &mut [u32], cmp: &F) {
    let (left, right) = src.split_at(mid);
    let (mut i, mut j) = (0, 0);
    for out in dst.iter_mut() {
        let take_left =
            j >= right.len() || (i < left.len() && cmp(&left[i], &right[j]) != Cmp::Greater);
        if take_left {
            *out = left[i];
            i += 1;
        } else {
            *out = right[j];
            j += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{Document, DocumentOptions};
    use crate::table;
    use std::io::Write;
    use std::sync::Arc;

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn passes(filter: &str, names: &[String], record: &str) -> bool {
        let f = Filter::parse(filter, names).unwrap_or_else(|e| panic!("{filter}: {e}"));
        f.matches(record, &Dialect::default(), &mut Vec::new())
    }

    #[test]
    fn spans_agree_with_split() {
        let d = Dialect::default();
        let cases = [
            "",
            "a",
            "a,b,c",
            "a,,c,",
            "\"x,y\",z",
            "\"he said \"\"hi\"\"\",2",
            "\"open,never closed",
            "\"q\"tail,next",
            "a,b\r",
            "mid\"quote,x",
            "\"multi\nline\",3",
        ];
        let mut spans = Vec::new();
        let mut fields = Vec::new();
        for case in cases {
            table::split(case, &d, &mut fields);
            field_spans(case, &d, &mut spans);
            let got: Vec<String> = spans
                .iter()
                .map(|s| field_text(case, s.clone(), &d).into_owned())
                .collect();
            assert_eq!(got, fields, "{case:?}");
        }
    }

    proptest::proptest! {
        #[test]
        fn spans_agree_with_split_on_anything(text in "[a,\"\\r\\nb ]{0,40}") {
            let d = Dialect::default();
            let (mut spans, mut fields) = (Vec::new(), Vec::new());
            table::split(&text, &d, &mut fields);
            field_spans(&text, &d, &mut spans);
            let got: Vec<String> = spans
                .iter()
                .map(|s| field_text(&text, s.clone(), &d).into_owned())
                .collect();
            proptest::prop_assert_eq!(got, fields);
        }
    }

    #[test]
    fn filters_parse_and_match() {
        let cols = names(&["id", "status", "value", "comment", "when"]);
        let row = "7,DOWN,512.5,\"pending review, again\",2026-01-15T10:00:00Z";
        for (f, want) in [
            ("status = DOWN", true),
            ("status == down", false),
            ("STATUS = DOWN", true),
            ("status != DOWN", false),
            ("value > 500", true),
            ("value > 512.5", false),
            ("value >= 512.5", true),
            ("value < 1e3", true),
            ("id = 7.0", true),
            ("comment contains REVIEW", true),
            ("comment contains \"review, again\"", true),
            ("comment = pending review, again", true),
            ("comment ~ ^pend", true),
            ("comment !~ ^pend", false),
            ("comment matches again$", true),
            ("when > 2026-01-15T09", true),
            ("when < 2026-01-15T09", false),
            ("status = UP or value > 500", true),
            ("status = UP or value > 600", false),
            ("status = DOWN and not value > 600", true),
            ("not (status = DOWN or status = UP)", false),
            ("(status = UP or status = DOWN) and id = 7", true),
            ("DOWN", true),
            ("down", false),
            ("(?i)down", true),
            ("(DOWN|UP),512", true),
            ("\"512.5\"", true),
            ("\"5.2\"", false),
            ("5.2", true),
            ("#2 = DOWN", true),
            ("status = DOWN && value > 1 || id = 1", true),
            ("value > abc", false),
            ("value < abc", true),
            ("status < E", true),
        ] {
            assert_eq!(passes(f, &cols, row), want, "{f}");
        }
        // A number can't be compared with text.
        assert!(!passes("comment > 5", &cols, row));
        assert!(passes("comment != 5", &cols, row));
        // Missing fields are empty.
        assert!(passes("when = \"\"", &cols, "1,UP"));
    }

    #[test]
    fn quoted_values_read_back() {
        let cols = names(&["a b", "v"]);
        for value in [
            "plain",
            "two words",
            "say \"hi\"",
            "back\\slash",
            "and",
            "x=1",
            "",
        ] {
            let f = format!("{} = {}", quote("a b"), quote(value));
            let record = format!("{},1", table_quote(value));
            assert!(passes(&f, &cols, &record), "{f} on {record}");
        }
        assert!(has_or("a = 1 or b = 2"));
        assert!(!has_or("a = \"x or y\""));
    }

    /// A CSV field holding `value`.
    fn table_quote(value: &str) -> String {
        format!("\"{}\"", value.replace('"', "\"\""))
    }

    #[test]
    fn filter_errors_explain_themselves() {
        let cols = names(&["id", "status"]);
        for (f, needle) in [
            ("", "empty"),
            ("state = UP", "no column \"state\""),
            ("status =", "needs a value"),
            ("= UP", "column name is missing"),
            ("status = UP and", "ends where a condition"),
            ("\"open", "isn't closed"),
            ("status ~ [", "isn't a valid regular expression"),
            ("or x", "missing before \"or\""),
        ] {
            let err = Filter::parse(f, &cols).unwrap_err();
            assert!(err.contains(needle), "{f}: {err}");
        }
    }

    fn csv_file(rows: usize, quoted_every: usize) -> (tempfile::NamedTempFile, String) {
        let mut text = String::from("id,group,value,note\n");
        for i in 1..=rows {
            let note = if quoted_every > 0 && i % quoted_every == 0 {
                format!("\"line one\nline two, {i}\"")
            } else {
                format!("n{}", i % 13)
            };
            let value = if i % 17 == 0 {
                String::new()
            } else {
                format!("{}", (i * 7919) % 1000)
            };
            text.push_str(&format!("{i},g{},{value},{note}\n", i % 5));
        }
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(text.as_bytes()).unwrap();
        (f, text)
    }

    fn open(path: &std::path::Path) -> (Document, Arc<Snapshot>, Records) {
        let doc = Document::open(path, DocumentOptions::default(), Arc::new(|| {})).unwrap();
        while doc.status().indexing {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let snapshot = doc.snapshot();
        let len = snapshot.index.read().unwrap().scanned_to();
        let records = table::scan(
            &snapshot.source,
            len,
            &Dialect::default(),
            &ScanProgress::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        (doc, snapshot, records)
    }

    #[test]
    fn filter_and_sort_a_file() {
        let (file, _) = csv_file(50_000, 97);
        let (_doc, snapshot, records) = open(file.path());
        let d = Dialect::default();
        let cols = names(&["id", "group", "value", "note"]);
        let (p, c) = (ScanProgress::default(), AtomicBool::new(false));
        // Every row's fields, for checking.
        let all = table::read_rows(&snapshot, &records, &d, 1, records.len(), 1 << 20).unwrap();
        assert_eq!(all.len(), 50_000);
        let expect = |f: &dyn Fn(&table::Row) -> bool| -> Vec<u64> {
            all.iter().filter(|r| f(r)).map(|r| r.record).collect()
        };
        let got = |text: &str| -> Vec<u64> {
            let f = Filter::parse(text, &cols).unwrap();
            let set = filter(&snapshot, &records, &d, &f, &p, &c).unwrap();
            (0..set.len()).map(|i| set.nth(i).unwrap()).collect()
        };
        assert_eq!(
            got("group = g3 and value > 500"),
            expect(&|r| r.fields[1] == "g3" && r.fields[2].parse::<f64>().is_ok_and(|v| v > 500.0))
        );
        assert_eq!(
            got("note contains \"line two\""),
            expect(&|r| r.fields[3].contains("line two"))
        );
        assert_eq!(
            got("\"two, 970\""),
            expect(&|r| r.fields[3].contains("two, 970"))
        );
        assert_eq!(got("value = \"\""), expect(&|r| r.fields[2].is_empty()));

        // Sorting all rows by number: empties last, ties in file order.
        let rows = Rows::All {
            first: 1,
            end: records.len(),
        };
        let key = SortKey {
            column: 2,
            descending: false,
        };
        let order = sort(&snapshot, &records, &d, &rows, key, &p, &c).unwrap();
        let values: Vec<(Option<u64>, u64)> = order
            .iter()
            .map(|&pos| {
                let r = &all[pos as usize];
                (r.fields[2].parse().ok(), r.record)
            })
            .collect();
        let mut want = values.clone();
        want.sort_by_key(|&(v, rec)| (v.is_none(), v, rec));
        assert_eq!(values, want);

        // Descending text over a filter's matches.
        let f = Filter::parse("group = g1", &cols).unwrap();
        let set = Arc::new(filter(&snapshot, &records, &d, &f, &p, &c).unwrap());
        let rows = Rows::Matching(set.clone());
        let key = SortKey {
            column: 3,
            descending: true,
        };
        let order = sort(&snapshot, &records, &d, &rows, key, &p, &c).unwrap();
        assert_eq!(order.len() as u64, set.len());
        let notes: Vec<String> = order
            .iter()
            .map(|&pos| {
                let rec = set.nth(u64::from(pos)).unwrap();
                all[(rec - 1) as usize].fields[3].to_ascii_lowercase()
            })
            .collect();
        assert!(notes.windows(2).all(|w| w[0] >= w[1]), "descending");

        // The view's rows map to records and back.
        let view = RowOrder {
            rows,
            sorted: Some((key, Arc::new(order))),
        };
        for row in [0, 5, view.len() - 1] {
            let record = view.record(row).unwrap();
            assert_eq!(view.row_of(record), Some(row));
        }
        assert_eq!(view.row_of(set.nth(0).unwrap() + 1), None);
    }

    #[test]
    fn column_statistics_of_a_file() {
        let (file, _) = csv_file(20_000, 97);
        let (_doc, snapshot, records) = open(file.path());
        let d = Dialect::default();
        let cols = names(&["id", "group", "value", "note"]);
        let (p, c) = (ScanProgress::default(), AtomicBool::new(false));
        let all = table::read_rows(&snapshot, &records, &d, 1, records.len(), 1 << 20).unwrap();
        let rows = Rows::All {
            first: 1,
            end: records.len(),
        };
        let stats = stats(&snapshot, &records, &d, &rows, &[2, 1, 3], 3, &p, &c).unwrap();
        let values: Vec<f64> = all
            .iter()
            .filter_map(|r| r.fields[2].parse().ok())
            .collect();
        let v = &stats[0];
        assert_eq!(v.rows, 20_000);
        assert_eq!(v.empty, 20_000 / 17);
        assert!(v.numeric() && v.exact);
        assert_eq!(v.numbers, values.len() as u64);
        assert_eq!(v.min_number, values.iter().copied().reduce(f64::min));
        assert_eq!(v.max_number, values.iter().copied().reduce(f64::max));
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        assert!((v.mean.unwrap() - mean).abs() < 1e-9);
        let distinct: std::collections::HashSet<&str> = all
            .iter()
            .map(|r| r.fields[2].as_str())
            .filter(|f| !f.is_empty())
            .collect();
        assert_eq!(v.distinct, distinct.len() as u64);
        // Groups: five, 4,000 each, in text order when tied.
        let g = &stats[1];
        assert_eq!(g.distinct, 5);
        assert_eq!(
            g.top,
            vec![
                ("g0".into(), 4000),
                ("g1".into(), 4000),
                ("g2".into(), 4000)
            ]
        );
        assert_eq!(
            (g.min_text.as_deref(), g.max_text.as_deref()),
            (Some("g0"), Some("g4"))
        );
        assert!(!g.numeric());
        // Notes with a quoted newline are one value each.
        assert_eq!(stats[2].distinct, 13 + 20_000 / 97);

        // Over a filter's matches.
        let f = Filter::parse("group = g3", &cols).unwrap();
        let set = filter(&snapshot, &records, &d, &f, &p, &c).unwrap();
        let shown = Rows::Matching(Arc::new(set));
        let stats = stats_of(&snapshot, &records, &d, &shown, &[1], &p, &c);
        assert_eq!(stats.rows, 4000);
        assert_eq!(stats.top, vec![("g3".into(), 4000)]);
    }

    fn stats_of(
        snapshot: &Snapshot,
        records: &Records,
        d: &Dialect,
        rows: &Rows,
        columns: &[usize],
        p: &ScanProgress,
        c: &AtomicBool,
    ) -> ColumnStats {
        stats(snapshot, records, d, rows, columns, 10, p, c)
            .unwrap()
            .pop()
            .unwrap()
    }

    #[test]
    fn parallel_sort_matches_a_plain_one() {
        let n = 1_000_003u32;
        let keys: Vec<u32> = (0..n)
            .map(|i| i.wrapping_mul(2_654_435_761) % 1000)
            .collect();
        let mut order: Vec<u32> = (0..n).collect();
        let cmp = |a: &u32, b: &u32| keys[*a as usize].cmp(&keys[*b as usize]).then(a.cmp(b));
        par_sort(&mut order, &AtomicBool::new(false), cmp).unwrap();
        let mut want: Vec<u32> = (0..n).collect();
        want.sort_by(cmp);
        assert_eq!(order, want);
    }

    #[test]
    fn line_sets_append() {
        let mut a = LineSet::new();
        for l in [1, 5, 70_000] {
            a.push(l);
        }
        let mut b = LineSet::new();
        b.push(70_001);
        b.push_range(200_000..260_000);
        a.append(b);
        assert_eq!(a.len(), 4 + 60_000);
        assert_eq!(a.nth(3), Some(70_001));
        assert_eq!(a.nth(4), Some(200_000));
        assert_eq!(a.rank(250_000), 4 + 50_000);
    }
}
