//! What a server answers: its rows, as they come, and an error that comes after some of them.
//!
//! They come as TabSeparated with each column's name and type first, which gives each value as
//! ClickHouse prints it. Its status is sent before the first row, so a query that fails half way
//! has said "200 OK" by then: it puts the error after the rows, between marks it named at the
//! start. A raw `\r` is in those and never in a table's rows, where it's written `\r`.

use std::collections::VecDeque;

use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use hyper::{HeaderMap, Response, StatusCode};

use super::said::{Said, Trouble};
use super::words;
use crate::db::Failure;
use crate::db::browse::Row;

/// What's asked for when the SQL doesn't say `FORMAT` itself.
pub(super) const FORMAT: &str = "TabSeparatedWithNamesAndTypes";
/// The most that's read of an error, or of what something else answered.
const MOST_WORDS: usize = 1 << 20;
const MARK: &[u8] = b"__exception__\r\n";

/// An answer being read.
pub(super) struct Answer {
    body: Incoming,
    lines: Lines,
    shape: Shape,
    waiting: VecDeque<Part>,
    columns: Vec<String>,
    types: Vec<String>,
    written: u64,
    ended: bool,
}

/// What comes of an answer, a piece at a time.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Part {
    Row(Row),
    /// The rows from here on are about the ones before: their totals, or their extremes.
    About,
}

enum Shape {
    Table(Table),
    /// In a format the SQL asked for itself, such as JSON: its lines, as they are.
    Lines,
}

impl Answer {
    /// `sql`: what's being answered. `null`: how a missing value is written.
    pub(super) async fn begin(response: Response<Incoming>, sql: &str, null: &str) -> Result<Self, Trouble> {
        let (head, body) = response.into_parts();
        let said = |name: &str| head.headers.get(name).and_then(|v| v.to_str().ok());
        // A statement that gives no rows, such as a CREATE, has no format: the name every
        // question's given says it's ClickHouse all the same.
        if head.status != StatusCode::OK || said("x-clickhouse-query-id").is_none() {
            return Err(refusal(head.status, &head.headers, body).await);
        }
        let format = said("x-clickhouse-format").unwrap_or("Answer").to_owned();
        let table = format == FORMAT;
        let mut answer = Self {
            body,
            lines: Lines::marked(said("x-clickhouse-exception-tag"), table),
            shape: Shape::Lines,
            waiting: VecDeque::new(),
            columns: Vec::new(),
            types: Vec::new(),
            written: written(&head.headers),
            ended: false,
        };
        if !table {
            // Nothing at all is no column of nothing: `FORMAT Null`, or an INSERT.
            if let Some(line) = answer.line().await? {
                answer.columns = vec![format];
                answer.types = vec!["String".to_owned()];
                answer.waiting.push_back(Part::Row([Some(text(&line).into())].into()));
            }
            return Ok(answer);
        }
        let (Some(names), Some(types)) = (answer.line().await?, answer.line().await?) else {
            return Ok(answer);
        };
        let split =
            |line: &[u8]| line.split(|b| *b == b'\t').map(|v| text(&unescaped(v))).collect::<Vec<_>>();
        (answer.columns, answer.types) = (split(&names), split(&types));
        if answer.columns.len() != answer.types.len() {
            return Err(unreadable().into());
        }
        answer.shape = Shape::Table(Table::of(&answer.types, sql, null));
        Ok(answer)
    }

    pub(super) fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Each column's type, as the server names it.
    pub(super) fn types(&self) -> &[String] {
        &self.types
    }

    /// How many rows were written, tables that others are copied to by themselves included.
    pub(super) fn written(&self) -> u64 {
        self.written
    }

    pub(super) async fn next(&mut self) -> Result<Option<Part>, Trouble> {
        loop {
            if let Some(part) = self.waiting.pop_front() {
                return Ok(Some(part));
            }
            if self.ended {
                return Ok(None);
            }
            let line = self.line().await?;
            self.ended = line.is_none();
            match (&mut self.shape, line) {
                (Shape::Table(table), Some(line)) => table.take(line, &mut self.waiting)?,
                (Shape::Table(table), None) => table.end(&mut self.waiting)?,
                (Shape::Lines, Some(line)) => {
                    self.waiting.push_back(Part::Row([Some(text(&line).into())].into()));
                }
                (Shape::Lines, None) => {}
            }
        }
    }

    /// The next line, without its end. A failure is one here, whenever it comes.
    async fn line(&mut self) -> Result<Option<Vec<u8>>, Trouble> {
        loop {
            match self.lines.next() {
                Next::Line(line) => return Ok(Some(line)),
                Next::End => return Ok(None),
                Next::Failed => {
                    // All it has to say, unless the connection ends first: what came counts.
                    while self.lines.held() < MOST_WORDS && matches!(self.piece().await, Ok(true)) {}
                    return Err(Trouble::Said(self.lines.failure()));
                }
                Next::More => {
                    if !self.piece().await? {
                        self.lines.end();
                    }
                }
            }
        }
    }

    /// Whether there was more. One that breaks off is never taken for a whole one.
    async fn piece(&mut self) -> Result<bool, Trouble> {
        match self.body.frame().await {
            None => Ok(false),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    self.lines.add(&data);
                }
                Ok(true)
            }
            Some(Err(why)) => Err(Trouble::part_way(&why)),
        }
    }
}

fn unreadable() -> Failure {
    Failure::plain("The server's answer couldn't be read.")
}

/// Why there are no rows, when that's known from the start.
async fn refusal(status: StatusCode, headers: &HeaderMap, mut body: Incoming) -> Trouble {
    let mut all = Vec::new();
    // What came counts, if it breaks off.
    while all.len() < MOST_WORDS
        && let Some(Ok(frame)) = body.frame().await
    {
        if let Ok(data) = frame.into_data() {
            all.extend_from_slice(&data);
        }
    }
    let words = text(&all);
    // A server set up to can put it inside the format that was asked for.
    let said =
        words.find("Code: ").filter(|at| *at == 0 || headers.contains_key("x-clickhouse-exception-code"));
    match said.and_then(|at| Said::read(&words[at..])) {
        Some(said) => Trouble::Said(said),
        None if headers.contains_key("x-clickhouse-exception-code") => Trouble::Said(Said::unread(&words)),
        None => Trouble::Stranger { status: Some(status.as_u16()), text: words },
    }
}

/// `X-ClickHouse-Summary: {"read_rows":"0",…,"written_rows":"3",…}`
fn written(headers: &HeaderMap) -> u64 {
    let summary = headers.get("x-clickhouse-summary").and_then(|v| v.to_str().ok()).unwrap_or_default();
    let summary: serde_json::Value = serde_json::from_str(summary).unwrap_or_default();
    match &summary["written_rows"] {
        serde_json::Value::String(rows) => rows.parse().unwrap_or(0),
        rows => rows.as_u64().unwrap_or(0),
    }
}

// ---- Lines --------------------------------------------------------------------------

/// What's come, a line at a time, wherever the pieces it came in were cut.
#[derive(Default)]
struct Lines {
    held: Vec<u8>,
    /// Where the next line starts, and how far its end has been looked for.
    from: usize,
    seen: usize,
    /// What follows a line that ends in a raw `\r` when the query failed there; `None` when
    /// it can't be told from what the SQL asked for.
    mark: Option<Vec<u8>>,
    /// Whether they're a table's, which a login can be set up to end with `\r` too.
    table: bool,
    over: bool,
}

enum Next {
    Line(Vec<u8>),
    /// The query failed here: the rest is why.
    Failed,
    More,
    End,
}

impl Lines {
    /// `tag`: what the server named this answer's marks, so that nothing in the data can be
    /// taken for one. In a table nothing could be anyway, if something on the way lost the tag.
    fn marked(tag: Option<&str>, table: bool) -> Self {
        let mark = match tag {
            Some(tag) => Some([MARK, tag.as_bytes(), b"\r\n"].concat()),
            None => table.then(|| MARK.to_vec()),
        };
        Self { mark, table, ..Self::default() }
    }

    fn add(&mut self, piece: &[u8]) {
        self.held.drain(..self.from);
        self.seen -= self.from;
        self.from = 0;
        self.held.extend_from_slice(piece);
    }

    fn end(&mut self) {
        self.over = true;
    }

    fn held(&self) -> usize {
        self.held.len() - self.from
    }

    fn next(&mut self) -> Next {
        let Some(end) = self.held[self.seen..].iter().position(|b| *b == b'\n').map(|at| self.seen + at)
        else {
            self.seen = self.held.len();
            return match self.over {
                false => Next::More,
                true if self.held() == 0 => Next::End,
                true => {
                    let last = self.held[self.from..].to_vec();
                    self.from = self.held.len();
                    Next::Line(last)
                }
            };
        };
        let line = &self.held[self.from..end];
        if let (Some(mark), true) = (&self.mark, line.ends_with(b"\r")) {
            let after = &self.held[end + 1..];
            if after.starts_with(mark) {
                self.from = end + 1;
                self.seen = self.from;
                return Next::Failed;
            }
            if !self.over && mark.starts_with(after) {
                // This line again, once what's after it is known.
                self.seen = end;
                return Next::More;
            }
        }
        let line = line.strip_suffix(b"\r").filter(|_| self.table).unwrap_or(line).to_vec();
        self.from = end + 1;
        self.seen = self.from;
        Next::Line(line)
    }

    /// Why the query failed, from what follows [`Next::Failed`]: the mark, its tag, the words,
    /// then how long they were, the tag and the mark again. The end may never have come.
    fn failure(&self) -> Said {
        let rest = self.held[self.from..].strip_prefix(MARK).unwrap_or(&self.held[self.from..]);
        let rest = text(rest);
        let (tag, words) = rest.split_once("\r\n").unwrap_or(("", &rest));
        let end = words.rfind(&format!(" {tag}\r\n")).and_then(|at| words[..at].rfind('\n'));
        let words = &words[..end.unwrap_or(words.len())];
        Said::read(words).unwrap_or_else(|| Said::unread(words))
    }
}

// ---- Rows ---------------------------------------------------------------------------

/// How a table's lines are read.
struct Table {
    columns: Vec<Written>,
    null: Vec<u8>,
    /// One column whose value can be nothing: an empty line is a row of it.
    lone: bool,
    /// Its last two lines, for when they're an empty one and the totals.
    last: Option<VecDeque<Vec<u8>>>,
}

/// How a column's values are written.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Written {
    /// With `\t` for a tab, and so on.
    Escaped,
    /// As it's shown, the text inside it in quotes and escaped already: a list.
    AsShown,
    /// Either, by what each is.
    Either,
}

impl Written {
    fn of(kind: &str) -> Self {
        let starts = |with: &[&str]| with.iter().any(|w| kind.starts_with(w));
        if starts(&["Array(", "Tuple(", "Map(", "Nested("]) {
            Written::AsShown
        } else if starts(&["Variant("]) {
            Written::Either
        } else {
            Written::Escaped
        }
    }
}

/// `LowCardinality(Nullable(String))` is written as its `String` is.
fn bare(kind: &str) -> &str {
    let inside = |name: &str| kind.strip_prefix(name)?.strip_prefix('(')?.strip_suffix(')');
    if let Some(inner) = inside("Nullable").or_else(|| inside("LowCardinality")) {
        return bare(inner);
    }
    // `SimpleAggregateFunction(anyLast, String)`
    match inside("SimpleAggregateFunction").and_then(|i| i.split_once(", ")) {
        Some((_, inner)) => bare(inner),
        None => kind,
    }
}

/// Whether a value of this type can be written as nothing at all. Any that isn't known to
/// always have something can.
fn can_be_empty(kind: &str) -> bool {
    const NEVER: &[&str] = &[
        "Int", "UInt", "Float", "BFloat", "Decimal", "Date", "Time", "Bool", "UUID", "IPv4", "IPv6",
        "Array(", "Tuple(", "Map(", "Nested(", "Interval", "Nothing",
    ];
    !NEVER.iter().any(|never| kind.starts_with(never))
}

impl Table {
    fn of(types: &[String], sql: &str, null: &str) -> Self {
        let lone = matches!(types, [one] if can_be_empty(bare(one)));
        Self {
            columns: types.iter().map(|t| Written::of(bare(t))).collect(),
            null: null.as_bytes().to_vec(),
            lone,
            last: (lone && words::has_totals(sql)).then(VecDeque::new),
        }
    }

    fn take(&mut self, line: Vec<u8>, into: &mut VecDeque<Part>) -> Result<(), Trouble> {
        let line = match &mut self.last {
            Some(last) => {
                last.push_back(line);
                match last.len() {
                    3.. => last.pop_front().unwrap_or_default(),
                    _ => return Ok(()),
                }
            }
            None => line,
        };
        into.push_back(if line.is_empty() && !self.lone { Part::About } else { Part::Row(self.row(&line)?) });
        Ok(())
    }

    fn end(&mut self, into: &mut VecDeque<Part>) -> Result<(), Trouble> {
        let last = self.last.take().unwrap_or_default();
        let totals = last.len() == 2 && last[0].is_empty();
        for (at, line) in last.iter().enumerate() {
            into.push_back(if totals && at == 0 { Part::About } else { Part::Row(self.row(line)?) });
        }
        Ok(())
    }

    fn row(&self, line: &[u8]) -> Result<Row, Trouble> {
        let mut row = Vec::with_capacity(self.columns.len());
        for field in line.split(|b| *b == b'\t') {
            let how = self.columns.get(row.len()).ok_or_else(unreadable)?;
            row.push((field != self.null).then(|| self.value(field, *how).into_boxed_str()));
        }
        if row.len() != self.columns.len() {
            return Err(unreadable().into());
        }
        Ok(row.into())
    }

    fn value(&self, field: &[u8], how: Written) -> String {
        match how {
            Written::AsShown => text(field),
            // A quote is escaped but for where it's a list's own.
            Written::Either if bare_quote(field) => text(field),
            Written::Either | Written::Escaped => text(&unescaped(field)),
        }
    }
}

fn bare_quote(field: &[u8]) -> bool {
    let mut bytes = field.iter();
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' => _ = bytes.next(),
            b'\'' => return true,
            _ => {}
        }
    }
    false
}

/// `a\tb` as a tab between them.
fn unescaped(field: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if !field.contains(&b'\\') {
        return field.into();
    }
    let mut out = Vec::with_capacity(field.len());
    let mut bytes = field.iter().copied();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        match bytes.next() {
            Some(b'0') => out.push(0),
            Some(b'a') => out.push(7),
            Some(b'b') => out.push(8),
            Some(b't') => out.push(b'\t'),
            Some(b'n') => out.push(b'\n'),
            Some(b'v') => out.push(11),
            Some(b'f') => out.push(12),
            Some(b'r') => out.push(b'\r'),
            Some(other @ (b'\\' | b'\'')) => out.push(other),
            Some(other) => out.extend([b'\\', other]),
            None => out.push(b'\\'),
        }
    }
    out.into()
}

/// Bytes as text. A String here can be any bytes: those that aren't text are shown as `\xFF`.
fn text(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(bytes.len() * 2);
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02X}"));
        }
    }
    out
}
