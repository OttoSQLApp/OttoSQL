//! Bytes in a cell (design/binary-cells.html, decided 2026-12-24). Each database's show in its
//! own form, so what's copied from one can go in a query: `0xAB` on MySQL, `X'AB'` on SQLite,
//! `\xab` on PostgreSQL. DuckDB's show as DuckDB prints them, letters with `\xAB` for any other
//! byte, and are text to the app. They're typed in that form or, on any of them, as `0xAB`; anything
//! else is refused, where it used to be saved as the letters it's written in.

use std::ops::Deref;

use super::browse::{Column, Shape, is_mysql_binary};
use super::dialect::Dialect;
use super::stored::Stored;
use super::write;
use crate::editor::sql::{self, Kind};

/// A value as a cell has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Value {
    pub text: String,
    pub form: Form,
}

/// What a cell's text is of the value it shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// The value.
    Text,
    /// Its bytes, in the form the database's cells show them, and not those letters.
    Bytes,
    /// The bytes of text that isn't UTF-8, which only SQLite keeps: it can't be shown as text,
    /// but is still that to SQLite.
    Garbled,
    /// A number, which SQLite keeps as one whatever its column is for. What's typed, and what's
    /// read to be edited, is text, which its column makes a number or not; what's copied from
    /// another row is what that has: see [`Shape::copied`].
    Number,
}

impl From<String> for Value {
    fn from(text: String) -> Self {
        Value { text, form: Form::Text }
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl Deref for Value {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

/// What a cell holds, for how what's typed in it is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holds {
    /// NULL, or nothing yet.
    Nothing,
    Text,
    Bytes,
    /// Text shown as its bytes: see [`Form::Garbled`].
    Garbled,
}

impl From<Option<&Value>> for Holds {
    fn from(value: Option<&Value>) -> Self {
        match value.map(|value| value.form) {
            None => Holds::Nothing,
            Some(Form::Text | Form::Number) => Holds::Text,
            Some(Form::Bytes) => Holds::Bytes,
            Some(Form::Garbled) => Holds::Garbled,
        }
    }
}

/// How a column takes a value that a file has as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Takes {
    /// As that text, which the database reads as the column's type.
    Text,
    /// As that text without the spaces round it, which DuckDB doesn't read past in some types.
    Trimmed,
    /// As the bytes it's written as, in hex; and else as its letters.
    Bytes,
    /// As bits, 0, 1 or hex: MySQL's BIT.
    Bits,
}

impl Shape {
    /// What a fetched row's text in a column is. SQLite's bytes can be in a column of any
    /// type, so there it's by what the value is.
    pub fn form(&self, d: Dialect, row: &[Option<Box<str>>], col: usize) -> Form {
        let (Some(column), Some(Some(_))) = (self.columns.get(col), row.get(col)) else { return Form::Text };
        match d {
            Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => {
                d.column_form(column)
            }
            Dialect::Sqlite => self.stored(d, row, col).map_or(Form::Text, Stored::form),
        }
    }

    /// What a fetched row has in a column, for another row to have the same: a number whole,
    /// though a cell may show it rounded, and as a number.
    pub fn copied(&self, d: Dialect, row: &[Option<Box<str>>], col: usize) -> Option<Value> {
        let shown = row.get(col)?.as_deref()?;
        let stored = self.stored(d, row, col);
        let form = match stored {
            Some(Stored::Integer(_) | Stored::Real(_)) => Form::Number,
            _ => self.form(d, row, col),
        };
        Some(Value { text: stored.map_or(shown.into(), |stored| stored.whole(shown)).into_owned(), form })
    }
}

/// What's typed for DuckDB's bytes, as it prints them: `0xAB`, as on every database, or in its
/// own form, letters with any other byte as `\xAB`. Or why it's neither.
fn letters_of_bytes(name: &str, typed: &str) -> Result<String, String> {
    let written = typed.trim();
    let digits = written.strip_prefix("0x").or_else(|| written.strip_prefix("0X"));
    let bytes = match digits.filter(|d| d.bytes().all(|b| b.is_ascii_hexdigit())) {
        Some(digits) if digits.len().is_multiple_of(2) => unhex(digits),
        Some(digits) => return Err(half_a_byte(digits, |d| format!("0x{}", d.to_ascii_uppercase()))),
        None => letters_to_bytes(typed),
    };
    bytes.map(|bytes| letters(&bytes)).ok_or_else(|| {
        format!("{name} holds bytes. Type them as hex, such as 0xAB, or as letters with \\xAB among them.")
    })
}

/// Bytes as DuckDB prints them.
fn letters(bytes: &[u8]) -> String {
    let letter = |b: u8| (b' '..=b'~').contains(&b) && !matches!(b, b'\\' | b'\'' | b'"');
    bytes.iter().map(|&b| if letter(b) { char::from(b).to_string() } else { format!("\\x{b:02X}") }).collect()
}

/// The bytes DuckDB reads in text: `None` where it would refuse it.
fn letters_to_bytes(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let Some((&first, after)) = rest.split_first() {
        rest = after;
        match first {
            b'\\' => {
                let digits = std::str::from_utf8(after.strip_prefix(b"x")?.get(..2)?).ok()?;
                bytes.extend(unhex(digits)?);
                rest = &after[3..];
            }
            _ if first.is_ascii() => bytes.push(first),
            _ => return None,
        }
    }
    Some(bytes)
}

/// Hex that ends half-way through a byte.
fn half_a_byte(digits: &str, hex: impl Fn(&str) -> String) -> String {
    if digits.len() < 8 {
        format!("Bytes come in pairs of digits, such as {}.", hex(&format!("0{digits}")))
    } else {
        let there = crate::grid::thousands(digits.len() as u64);
        format!("Bytes come in pairs of digits, and there are {there} here.")
    }
}

/// Bytes as pairs of hex digits.
pub(super) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let digit = |half: u8| char::from(DIGITS[usize::from(half)]);
    bytes.iter().flat_map(|b| [digit(b >> 4), digit(b & 15)]).collect()
}

/// The bytes pairs of hex digits are.
fn unhex(digits: &str) -> Option<Vec<u8>> {
    digits.as_bytes().chunks(2).map(|b| u8::from_str_radix(std::str::from_utf8(b).ok()?, 16).ok()).collect()
}

impl Dialect {
    /// What a value shows as where its column's type says it, as on all but SQLite.
    pub(super) fn column_form(self, c: &Column) -> Form {
        if self.column_of_bytes(c) { Form::Bytes } else { Form::Text }
    }

    /// Whether a column is for bytes, by its type. On SQLite that's only what it was declared
    /// for: a cell can hold text there, or bytes in a column for text. DuckDB's bytes show as
    /// text it takes back ([`Self::shows_bytes_as_letters`]).
    pub fn column_of_bytes(self, c: &Column) -> bool {
        match self {
            Dialect::Mysql => c.binary,
            Dialect::Postgres | Dialect::Sqlite => self.takes(&c.type_name) == Takes::Bytes,
            // ClickHouse's String is text and bytes both, and it never says which.
            Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// How a column of a type takes what a file has for it.
    pub fn takes(self, type_name: &str) -> Takes {
        let t = type_name.trim().to_ascii_lowercase();
        let word = t.split(['(', ' ']).next().unwrap_or_default();
        let bytes = match self {
            Dialect::Postgres => t == "bytea",
            Dialect::Mysql if word == "bit" => return Takes::Bits,
            Dialect::Mysql => is_mysql_binary(word),
            Dialect::Sqlite => t.contains("blob") || t.contains("binary"),
            Dialect::Duckdb if t == "boolean" || t == "uuid" || t.starts_with("time") => {
                return Takes::Trimmed;
            }
            Dialect::Duckdb => t == "blob",
            Dialect::Clickhouse => false,
        };
        if bytes { Takes::Bytes } else { Takes::Text }
    }

    /// Whether a file's value is in one of the forms bytes are written in, if not all of it
    /// can be: `0xABC` is half a byte short.
    pub fn is_hex(self, value: &str) -> bool {
        self.digits(value).is_some()
    }

    /// The bytes or bits a file's value is to a column, in the form a cell shows them: one form
    /// however it's written. `None` when it goes in as text.
    pub fn file_bytes(self, takes: Takes, value: &str) -> Option<String> {
        match takes {
            Takes::Text | Takes::Trimmed => None,
            Takes::Bytes => match (self.digits(value), self) {
                (Some(digits), Dialect::Duckdb) if digits.len().is_multiple_of(2) => {
                    unhex(&digits).map(|bytes| letters(&bytes))
                }
                (Some(digits), _) if digits.len().is_multiple_of(2) => Some(self.shown_bytes(&digits)),
                (None, Dialect::Duckdb) => letters_to_bytes(value).map(|bytes| letters(&bytes)),
                (_, _) => None,
            },
            Takes::Bits => self.bits(value),
        }
    }

    /// Whether a file's value can go in a column of bytes. `hex`: others in its column are
    /// written as hex, so one that isn't is a mistake rather than its letters.
    pub fn reads_as_bytes(self, value: &str, hex: bool) -> bool {
        match self {
            _ if hex => self.digits(value).is_some_and(|digits| digits.len().is_multiple_of(2)),
            // It doesn't take every letter for a byte.
            Dialect::Duckdb => self.file_bytes(Takes::Bytes, value).is_some(),
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Clickhouse => true,
        }
    }

    /// A file's value as the text its column has it as: bytes in the one form, however they're
    /// written.
    pub fn file_text(self, takes: Takes, value: &str) -> String {
        match takes {
            Takes::Trimmed => value.trim().to_owned(),
            Takes::Text | Takes::Bytes | Takes::Bits => {
                self.file_bytes(takes, value).unwrap_or_else(|| value.to_owned())
            }
        }
    }

    /// A file's value as the SQL that puts it in a column.
    pub fn file_literal(self, takes: Takes, value: &str) -> String {
        match self.file_bytes(takes, value) {
            Some(bytes) => self.cell_bytes_literal(&bytes).unwrap_or_else(|| self.text_literal(&bytes)),
            None => write::literal(self, Some(&self.file_text(takes, value)), false),
        }
    }

    /// Whether a filter on a column has its bytes as a literal: `body = X'AB'`.
    pub fn filters_bytes(self, c: &Column) -> bool {
        match self {
            Dialect::Mysql | Dialect::Sqlite => self.column_of_bytes(c),
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// Bytes, given as pairs of hex digits, as a cell shows them.
    pub fn shown_bytes(self, hex: &str) -> String {
        match self {
            Dialect::Postgres => format!("\\x{}", hex.to_ascii_lowercase()),
            Dialect::Mysql => format!("0x{}", hex.to_ascii_uppercase()),
            Dialect::Sqlite | Dialect::Clickhouse => format!("X'{}'", hex.to_ascii_uppercase()),
            Dialect::Duckdb => {
                let bytes = hex.as_bytes().chunks(2);
                bytes.map(|b| format!("\\x{}", String::from_utf8_lossy(b).to_ascii_uppercase())).collect()
            }
        }
    }

    /// The hex digits of bytes written `0xAB` or as this database shows them, whatever white
    /// space is among them; `None` for anything else.
    fn digits(self, written: &str) -> Option<String> {
        let written = written.trim();
        let after = |start: &str| {
            written.get(..start.len()).filter(|s| s.eq_ignore_ascii_case(start)).map(|s| &written[s.len()..])
        };
        let inside = after("0x").or_else(|| match self {
            Dialect::Postgres => written.strip_prefix("\\x"),
            Dialect::Sqlite => after("x'")?.strip_suffix('\''),
            Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => None,
        })?;
        let digits: String = inside.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        digits.bytes().all(|b| b.is_ascii_hexdigit()).then_some(digits)
    }

    /// Bytes as a cell of theirs shows them, as the literal that's those bytes; `None` where
    /// they go in as text, as PostgreSQL's `\x…` does, and for anything else.
    pub fn cell_bytes_literal(self, shown: &str) -> Option<String> {
        match self {
            Dialect::Mysql => self.shown_bytes_literal(shown),
            Dialect::Sqlite => {
                self.digits(shown).filter(|d| d.len().is_multiple_of(2)).and_then(|d| self.bytes_literal(&d))
            }
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => None,
        }
    }

    /// What a cell shows as bytes, as the SQL that's the value: see [`Self::cell_bytes_literal`].
    /// `None` for what shows as itself.
    pub fn cell_literal(self, form: Form, shown: &str) -> Option<String> {
        match form {
            Form::Text => None,
            Form::Bytes => self.cell_bytes_literal(shown),
            Form::Garbled => Some(format!("CAST({} AS TEXT)", self.cell_bytes_literal(shown)?)),
            Form::Number => match self {
                Dialect::Sqlite => Stored::of_number(shown)?.literal(shown),
                Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => None,
            },
        }
    }

    /// Bytes as a cell shows them, as files have them: SQLite's go out as `0x…`. `None` where
    /// they're the same, and for anything else.
    pub fn exported_bytes(self, shown: &str) -> Option<String> {
        match self {
            Dialect::Sqlite if !shown.starts_with("0x") => {
                self.digits(shown).map(|digits| format!("0x{digits}"))
            }
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => {
                None
            }
        }
    }

    /// Bytes as DuckDB prints them, for a CSV file: letters that would be read back as hex,
    /// `0xAB`, have the first as its byte, `\x30xAB`, which is the same to DuckDB. `None` for
    /// any others, and on the other databases, whose files have hex.
    pub fn csv_letters(self, shown: &str) -> Option<String> {
        match self {
            Dialect::Duckdb if self.is_hex(shown) => {
                let (before, after) = shown.split_once('0')?;
                Some(format!("{before}\\x30{after}"))
            }
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => {
                None
            }
        }
    }

    /// Why `typed` can't go in over `was`, which has bytes that are no letters and that stay in
    /// it: ClickHouse keeps text and bytes in the same columns, and a cell shows such a byte as
    /// `\xFF`. Saved, it would be those four letters.
    pub fn loses_bytes(self, c: &Column, was: Option<&str>, typed: &str) -> Option<String> {
        match self {
            Dialect::Clickhouse => {
                let lost = |text: &str| {
                    let hex = |rest: &str| {
                        rest.as_bytes().get(..2).is_some_and(|b| b.iter().all(u8::is_ascii_hexdigit))
                    };
                    text.split("\\x").skip(1).any(hex)
                };
                (was.is_some_and(lost) && lost(typed)).then(|| {
                    format!(
                        "{} has bytes here that aren't text, and would get the letters \\x… for them. Type all \
                         of it anew, or use a SQL tab.",
                        c.name
                    )
                })
            }
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => None,
        }
    }

    /// What's typed in a cell of `c`, as it will be kept; or why it can't go in.
    pub fn typed(self, c: &Column, holds: Holds, typed: &str) -> Result<Value, String> {
        if self.shows_bytes_as_letters(c) {
            return letters_of_bytes(&c.name, typed).map(Value::from);
        }
        let for_bytes = self.column_of_bytes(c);
        let only_bytes = match (self, holds) {
            (Dialect::Sqlite, Holds::Bytes) => true,
            // Its text stays text, unless it's bytes that are typed in a column for them.
            (Dialect::Sqlite, Holds::Text) => false,
            // Shown as bytes, it can be put right as those or as text; what begins as bytes
            // and isn't would be saved as those letters.
            (Dialect::Sqlite, Holds::Garbled) => {
                let start = typed.trim_start().get(..2).unwrap_or_default();
                if !start.eq_ignore_ascii_case("x'") && !start.eq_ignore_ascii_case("0x") {
                    return Ok(typed.into());
                }
                true
            }
            _ => for_bytes,
        };
        if !for_bytes && !only_bytes {
            // The others refuse what doesn't fit. ClickHouse makes something else of it.
            let misfit = match self {
                Dialect::Clickhouse => super::clickhouse_driver::made::misfit(&c.name, &c.type_name, typed),
                Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => None,
            };
            return misfit.map_or_else(|| Ok(typed.into()), Err);
        }
        let name = &c.name;
        let digits = self.digits(typed);
        // As they're asked for: in the form any of them takes, or PostgreSQL's own.
        let hex = |digits: &str| match self {
            Dialect::Postgres => self.shown_bytes(digits),
            Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => {
                format!("0x{}", digits.to_ascii_uppercase())
            }
        };
        if self.is_bits(c) {
            return match self.bits(typed) {
                Some(text) => Ok(Value { text, form: Form::Bytes }),
                None => Err(format!("{name} holds bits. Type 0, 1, or hex, such as 0x1F.")),
            };
        }
        match digits {
            Some(digits) if digits.len().is_multiple_of(2) => {
                let form = if holds == Holds::Garbled { Form::Garbled } else { Form::Bytes };
                // It's text still, and in bytes that are text it shows as that.
                if form == Form::Garbled
                    && let Some(text) = unhex(&digits).and_then(|bytes| String::from_utf8(bytes).ok())
                {
                    return Ok(text.into());
                }
                Ok(Value { text: self.shown_bytes(&digits), form })
            }
            _ if !only_bytes => Ok(typed.into()),
            Some(digits) => Err(half_a_byte(&digits, hex)),
            None => Err(if typed.trim().is_empty() {
                format!("{name} holds bytes. Type {} for an empty value.", hex(""))
            } else {
                format!("{name} holds bytes. Type them as hex, such as {}.", hex("AB"))
            }),
        }
    }

    /// DuckDB's BLOB, whose cells are what DuckDB prints: letters as they are, any other byte
    /// as `\xAB`. It's text to the app, which DuckDB reads as those bytes.
    fn shows_bytes_as_letters(self, c: &Column) -> bool {
        match self {
            Dialect::Duckdb => c.type_name.trim().eq_ignore_ascii_case("blob"),
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Clickhouse => false,
        }
    }

    /// Whether each of a column's values has a type of its own, which its text doesn't tell:
    /// DuckDB's UNION and VARIANT, ClickHouse's Variant and Dynamic, or a list or struct with one
    /// in it. Written back as text, the number 5 would be the text 5, and look the same.
    pub fn mixes_types(self, type_name: &str) -> bool {
        match self {
            Dialect::Duckdb | Dialect::Clickhouse => {}
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => return false,
        }
        let tokens: Vec<_> = sql::tokens(type_name, self)
            .into_iter()
            .filter(|t| t.kind != Kind::Space)
            .map(|t| &type_name[t.range])
            .collect();
        tokens.iter().enumerate().any(|(at, word)| {
            let next = tokens.get(at + 1).copied();
            // Either may be the name of a field too, which has its type after it.
            (word.eq_ignore_ascii_case("union") && next == Some("("))
                || (word.eq_ignore_ascii_case("variant")
                    && next.is_none_or(|next| matches!(next, "," | ")" | "[" | "[]")))
        })
    }

    /// Bits written as 0, 1 or hex, as MySQL's cells show them: in as few digits as it takes,
    /// so that 5 is `0x5`.
    fn bits(self, written: &str) -> Option<String> {
        let bare = Some(written.trim()).filter(|t| matches!(*t, "0" | "1")).map(str::to_owned);
        let digits = bare.or_else(|| self.digits(written)).filter(|d| !d.is_empty())?;
        let least = digits.trim_start_matches('0').to_ascii_uppercase();
        Some(format!("0x{}", if least.is_empty() { "0" } else { &least }))
    }

    /// MySQL's BIT, whose value is a number to people, and bytes to it.
    fn is_bits(self, c: &Column) -> bool {
        match self {
            Dialect::Mysql => self.takes(&c.type_name) == Takes::Bits,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// How many bytes a cell's text is, given how many characters long it is.
    pub fn byte_count(self, chars: u64) -> u64 {
        let round = match self {
            Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => 2,
            Dialect::Sqlite => 3,
        };
        // Rounded up, as a BIT has an odd digit.
        chars.saturating_sub(round).div_ceil(2)
    }

    /// A value whole, for the larger editor: what to select for how many characters it is as a
    /// cell shows it, and for its first `n`. Bytes are counted without being written out, as
    /// MySQL makes NULL of hex longer than it sends in one go. SQLite's says what it is too, and
    /// how many bytes, as its text needn't be text: see [`Self::column_preview`].
    pub fn whole_value(self, c: &Column, n: usize) -> String {
        let q = self.quote(&c.name);
        match self {
            Dialect::Mysql if c.binary => {
                format!("2 + 2 * LENGTH({q}), CONCAT('0x', HEX(LEFT({q}, {})))", n / 2)
            }
            Dialect::Sqlite => format!(
                "CASE typeof({q}) WHEN 'blob' THEN 3 + 2 * length({q}) ELSE length({q}) END, {}, \
                 typeof({q}), octet_length({q})",
                self.column_preview(c, n)
            ),
            Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => {
                let text = self.column_text(c);
                format!("{}, {}", self.text_length(&text), self.text_prefix(&text, n))
            }
        }
    }

    /// The first `n` characters of SQLite's `X'…'` for a blob, so that one cut short lacks its
    /// closing quote. Only the bytes that takes are written out.
    pub(super) fn blob_prefix(self, q: &str, n: usize) -> String {
        format!("substr('X''' || hex(substr({q}, 1, {})) || '''', 1, {n})", n / 2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Dialect; 5] =
        [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse];

    fn column(type_name: &str) -> Column {
        Column::for_tests("body", type_name, false)
    }

    /// A column for bytes on each database that has cells to type them in.
    fn for_bytes() -> [(Dialect, Column); 3] {
        [
            (Dialect::Postgres, column("bytea")),
            (Dialect::Mysql, column("blob").in_bytes()),
            (Dialect::Sqlite, column("BLOB")),
        ]
    }

    fn bytes(text: &str) -> Result<Value, String> {
        Ok(Value { text: text.into(), form: Form::Bytes })
    }

    fn text(text: &str) -> Result<Value, String> {
        Ok(text.into())
    }

    #[test]
    fn a_column_takes_a_file_s_values_by_its_type() {
        for (d, type_name, takes) in [
            (Dialect::Postgres, "bytea", Takes::Bytes),
            (Dialect::Postgres, "bytea[]", Takes::Text),
            (Dialect::Postgres, "bit(3)", Takes::Text),
            (Dialect::Postgres, "text", Takes::Text),
            (Dialect::Mysql, "blob", Takes::Bytes),
            (Dialect::Mysql, "longblob", Takes::Bytes),
            (Dialect::Mysql, "BINARY(16)", Takes::Bytes),
            (Dialect::Mysql, "varbinary(20)", Takes::Bytes),
            (Dialect::Mysql, "point", Takes::Bytes),
            (Dialect::Mysql, "bit(1)", Takes::Bits),
            (Dialect::Mysql, "BIT", Takes::Bits),
            (Dialect::Mysql, "enum('blob','bit')", Takes::Text),
            (Dialect::Mysql, "varchar(20)", Takes::Text),
            (Dialect::Sqlite, "BLOB", Takes::Bytes),
            (Dialect::Sqlite, "varbinary(20)", Takes::Bytes),
            (Dialect::Sqlite, "BIT", Takes::Text),
            (Dialect::Sqlite, "TEXT", Takes::Text),
            (Dialect::Sqlite, "", Takes::Text),
            (Dialect::Duckdb, "BLOB", Takes::Bytes),
            (Dialect::Duckdb, "BLOB[]", Takes::Text),
            (Dialect::Duckdb, "BIT", Takes::Text),
            (Dialect::Duckdb, "VARCHAR", Takes::Text),
            (Dialect::Duckdb, "BOOLEAN", Takes::Trimmed),
            (Dialect::Duckdb, "UUID", Takes::Trimmed),
            (Dialect::Duckdb, "TIMESTAMP WITH TIME ZONE", Takes::Trimmed),
            (Dialect::Duckdb, "TIME", Takes::Trimmed),
            (Dialect::Postgres, "boolean", Takes::Text),
        ] {
            assert_eq!(d.takes(type_name), takes, "{d:?} {type_name}");
        }
    }

    #[test]
    fn a_file_s_hex_goes_in_as_its_bytes_and_the_rest_as_text() {
        for (value, sql) in [
            ("0xDEADbeef", ["'\\xdeadbeef'", "0xDEADBEEF", "X'DEADBEEF'"]),
            ("0x", ["'\\x'", "''", "X''"]),
            // A file from any of them goes in any other.
            ("\\xAB", ["'\\xab'", "'\\\\xAB'", "'\\xAB'"]),
            ("X'AB'", ["'X''AB'''", "'X''AB'''", "X'AB'"]),
            ("hello", ["'hello'"; 3]),
            ("0xABC", ["'0xABC'"; 3]),
            ("0xAB, or so", ["'0xAB, or so'"; 3]),
            ("0x'; DROP TABLE t; --", ["'0x''; DROP TABLE t; --'"; 3]),
            ("12", ["'12'"; 3]),
            ("", ["''"; 3]),
        ] {
            for ((d, _), sql) in for_bytes().into_iter().zip(sql) {
                assert_eq!(d.file_literal(Takes::Bytes, value), sql, "{d:?} {value:?}");
                // Only a column for bytes takes them so.
                assert_eq!(d.file_literal(Takes::Text, value), d.text_literal(value), "{d:?} {value:?}");
            }
        }
        // DuckDB's are letters, in the one form however they're written.
        let duck = Dialect::Duckdb;
        for (value, sql) in [
            ("0xDEADbeef", r"'\xDE\xAD\xBE\xEF'"),
            ("0x6162", "'ab'"),
            ("0x", "''"),
            ("", "''"),
            ("hello", "'hello'"),
            (r"\xAB\x00c", r"'\xAB\x00c'"),
            (r"\x61\xabcd", r"'a\xABcd'"),
            ("it's", r"'it\x27s'"),
            // Not bytes, which is DuckDB's to say.
            ("0xABC", "'0xABC'"),
            ("é", "'é'"),
        ] {
            assert_eq!(duck.file_literal(Takes::Bytes, value), sql, "{value:?}");
            assert_eq!(duck.file_literal(Takes::Text, value), duck.text_literal(value), "{value:?}");
        }
        assert_eq!(duck.file_literal(Takes::Trimmed, " true\n"), "'true'");
        let my = Dialect::Mysql;
        for (value, sql) in
            [("0", "0x00"), ("1", "0x01"), (" 1 ", "0x01"), ("0x5", "0x05"), ("0x0ABC", "0x0ABC")]
        {
            assert_eq!(my.file_literal(Takes::Bits, value), sql, "{value:?}");
        }
        assert!(my.is_hex("0xABC") && my.is_hex("0x") && !my.is_hex("0xAG") && !my.is_hex("AB"));
    }

    /// What DuckDB prints of its bytes is what a file has, but for letters that would be read
    /// back as hex.
    #[test]
    fn letters_that_look_like_hex_go_out_as_letters() {
        let duck = Dialect::Duckdb;
        for (shown, written) in [("0xAB", r"\x30xAB"), ("0XABC", r"\x30XABC"), (" 0x", r" \x30x")] {
            assert_eq!(duck.csv_letters(shown).as_deref(), Some(written));
            // The same bytes, read by us or by DuckDB.
            let read = duck.file_bytes(Takes::Bytes, written).unwrap();
            assert_eq!(read, shown, "as it was, not a byte");
        }
        for as_it_is in ["", "hello", r"\xAB", "0xAB, or so", "0xAG", "00xAB"] {
            assert_eq!(duck.csv_letters(as_it_is), None, "{as_it_is:?}");
        }
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite] {
            assert_eq!(d.csv_letters("0xAB"), None, "{d:?}");
        }
    }

    #[test]
    fn a_copied_number_goes_in_as_itself() {
        let number = |d: Dialect, shown| d.cell_literal(Form::Number, shown);
        for (shown, sql) in [
            ("5", Some("5")),
            ("-9223372036854775808", Some("-9223372036854775808")),
            ("5.0", Some("5.0")),
            ("0.30000000000000004", Some("0.30000000000000004")),
            ("1.0e+300", Some("1e300")),
            ("Inf", Some("9e999")),
            ("-Inf", Some("-9e999")),
            // Never what isn't one, whatever it says it is.
            ("5; DROP TABLE t", None),
            ("1 OR 1", None),
            ("NaN", None),
            ("", None),
        ] {
            assert_eq!(number(Dialect::Sqlite, shown).as_deref(), sql, "{shown}");
            // The others' columns make a number of it.
            for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Duckdb] {
                assert_eq!(number(d, shown), None, "{d:?} {shown}");
            }
        }
    }

    #[test]
    fn bytes_show_in_each_database_s_own_form() {
        assert_eq!(
            ALL.map(|d| d.shown_bytes("DEad")),
            ["\\xdead", "0xDEAD", "X'DEAD'", "\\xDE\\xAD", "X'DEAD'"]
        );
        assert_eq!(ALL.map(|d| d.shown_bytes("")), ["\\x", "0x", "X''", "", "X''"]);
    }

    #[test]
    fn hex_typed_in_a_cell_is_its_bytes() {
        for (d, c) in for_bytes() {
            for holds in [Holds::Nothing, Holds::Bytes] {
                for typed in ["0xAB", "0xab", "0XaB", "  0xAB\n", "0xA B", "0x\nAB"] {
                    assert_eq!(d.typed(&c, holds, typed), bytes(&d.shown_bytes("AB")), "{d:?} {typed:?}");
                }
                assert_eq!(d.typed(&c, holds, "0x"), bytes(&d.shown_bytes("")), "{d:?}");
                // What a cell shows goes back in as it was.
                for hex in ["", "00", "DEADBEEF"] {
                    let shown = d.shown_bytes(hex);
                    assert_eq!(d.typed(&c, holds, &shown), bytes(&shown), "{d:?} {shown}");
                }
            }
        }
        // And only its own.
        let [(pg, bytea), (my, blob), (lite, loose)] = for_bytes();
        for (d, c, not) in
            [(pg, &bytea, "X'AB'"), (my, &blob, "X'AB'"), (my, &blob, "\\xab"), (lite, &loose, "\\xab")]
        {
            assert!(d.typed(c, Holds::Nothing, not).is_err(), "{d:?} {not}");
        }
        assert_eq!(lite.typed(&loose, Holds::Bytes, "x'ab'"), bytes("X'AB'"));
    }

    #[test]
    fn what_isn_t_hex_is_refused_and_says_why() {
        let why = |d: Dialect, c: &Column, typed: &str| d.typed(c, Holds::Bytes, typed).unwrap_err();
        for (d, c) in for_bytes() {
            let (such_as, odd) =
                if d == Dialect::Postgres { ("\\xab", "\\x0abc") } else { ("0xAB", "0x0ABC") };
            let said = format!("body holds bytes. Type them as hex, such as {such_as}.");
            for typed in
                ["hello", "AB", "1", "0xAG", "0xAB;", "0xé", "é", "0", "x", "X'", "'0xAB'", "0x0xAB", "0x-1"]
            {
                assert_eq!(why(d, &c, typed), said, "{d:?} {typed:?}");
            }
            assert!(why(d, &c, "").ends_with("for an empty value."), "{d:?}");
            assert!(why(d, &c, "  ").ends_with("for an empty value."), "{d:?}");
            // Never padded, which would shift every byte after.
            let pair = format!("Bytes come in pairs of digits, such as {odd}.");
            assert_eq!(why(d, &c, "0xABC"), pair);
            let long = format!("0x{}", "A".repeat(1001));
            assert_eq!(why(d, &c, &long), "Bytes come in pairs of digits, and there are 1,001 here.");
        }
    }

    #[test]
    fn a_bit_takes_a_flag_or_hex_and_shows_as_mysql_has_it() {
        let c = column("bit(8)").in_bytes();
        let typed = |typed: &str| Dialect::Mysql.typed(&c, Holds::Bytes, typed);
        for (as_typed, shown) in [
            ("1", "0x1"),
            ("0", "0x0"),
            ("0x1", "0x1"),
            ("0x01", "0x1"),
            ("0x00", "0x0"),
            ("0x5", "0x5"),
            ("0xabc", "0xABC"),
        ] {
            assert_eq!(typed(as_typed), bytes(shown), "{as_typed}");
        }
        // Ten, or two? Other apps take it for binary digits.
        for not in ["10", "", "0x", "yes", "true", "b'1'", "-1"] {
            assert_eq!(typed(not).unwrap_err(), "body holds bits. Type 0, 1, or hex, such as 0x1F.", "{not}");
        }
    }

    /// A SQLite cell can hold either, whatever its column's type.
    #[test]
    fn sqlite_s_text_stays_text() {
        let d = Dialect::Sqlite;
        let (words, blob, any) = (column("TEXT"), column("BLOB"), column(""));
        for typed in ["hello", "0xAB", "X'AB'", ""] {
            for holds in [Holds::Nothing, Holds::Text] {
                assert_eq!(d.typed(&words, holds, typed), text(typed));
                assert_eq!(d.typed(&any, holds, typed), text(typed));
            }
        }
        // Text in a column for bytes, till bytes are typed there.
        assert_eq!(d.typed(&blob, Holds::Text, "hello"), text("hello"));
        assert_eq!(d.typed(&blob, Holds::Text, "0xABC"), text("0xABC"));
        assert_eq!(d.typed(&blob, Holds::Text, "0xAB"), bytes("X'AB'"));
        assert!(d.typed(&blob, Holds::Nothing, "hello").is_err());
        // Bytes in a column for text.
        for c in [&words, &any] {
            assert_eq!(d.typed(c, Holds::Bytes, "0xAB"), bytes("X'AB'"));
            assert!(d.typed(c, Holds::Bytes, "hello").is_err());
        }
    }

    #[test]
    fn other_columns_take_what_s_typed() {
        for d in ALL {
            for type_name in ["text", "bytea[]", "bit(4)", "uuid", "json"] {
                for typed in ["0xAB", "hello", "\\xab", ""] {
                    assert_eq!(
                        d.typed(&column(type_name), Holds::Text, typed),
                        text(typed),
                        "{d:?} {type_name}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_cell_s_bytes_go_in_as_a_literal() {
        assert_eq!(
            ALL.map(|d| d.cell_bytes_literal(&d.shown_bytes("DEAD"))),
            [None, Some("0xDEAD".into()), Some("X'DEAD'".into()), None, None]
        );
        assert_eq!(
            ALL.map(|d| d.cell_bytes_literal(&d.shown_bytes(""))),
            [None, Some("''".into()), Some("X''".into()), None, None]
        );
        assert_eq!(Dialect::Mysql.cell_bytes_literal("0x5").as_deref(), Some("0x05"));
        for d in ALL {
            for not in ["hello", "X'AB", "X'ABC'", "X'AB' OR 1", "0xAB OR 1", "X'AB''", "0x'", ""] {
                assert_eq!(d.cell_bytes_literal(not), None, "{d:?} {not}");
            }
        }
    }

    #[test]
    fn sqlite_s_bytes_go_out_as_they_did() {
        assert_eq!(ALL.map(|d| d.exported_bytes("X'AB'")), [None, None, Some("0xAB".into()), None, None]);
        for same in ["0xAB", "hello", "X'AB", "X'AG'", ""] {
            assert_eq!(Dialect::Sqlite.exported_bytes(same), None, "{same}");
        }
    }

    #[test]
    fn a_row_says_which_of_its_values_are_bytes() {
        let shape = |type_name: &str| Shape {
            columns: vec![column(type_name), column("text")],
            key: vec![],
            order: Vec::new(),
            apart: Vec::new(),
            indexes: Vec::new(),
            rows: 1,
            rows_exact: true,
            size: None,
            read_only: None,
            no_delete: false,
        };
        let row = |values: &[Option<&str>]| -> crate::db::browse::Row {
            values.iter().map(|v| v.map(Into::into)).collect()
        };
        let lite = row(&[Some("X'AB'"), Some("X'AB'"), Some("bt")]);
        assert_eq!(shape("TEXT").form(Dialect::Sqlite, &lite, 0), Form::Bytes);
        assert_eq!(shape("BLOB").form(Dialect::Sqlite, &lite, 1), Form::Text, "letters");
        assert_eq!(
            shape("BLOB").form(Dialect::Sqlite, &row(&[Some("X'AB'"), None]), 0),
            Form::Text,
            "not said"
        );
        assert_eq!(shape("BLOB").form(Dialect::Sqlite, &row(&[None, None, Some("nn")]), 0), Form::Text);
        assert_eq!(shape("BLOB").form(Dialect::Sqlite, &lite, 2), Form::Text, "no such column");
        let pg = row(&[Some("\\xab"), Some("\\xab")]);
        assert_eq!(shape("bytea").form(Dialect::Postgres, &pg, 0), Form::Bytes);
        assert_eq!(shape("bytea").form(Dialect::Postgres, &pg, 1), Form::Text);
    }

    #[test]
    fn hex_is_two_digits_a_byte() {
        assert_eq!(hex(&[0, 9, 10, 0xAB, 0xFF]), "00090AABFF");
        assert_eq!(hex(&[]), "");
    }

    #[test]
    fn sizes_are_counted_from_what_shows() {
        for (d, _) in for_bytes() {
            for size in [0_usize, 1, 4, 1000] {
                let chars = d.shown_bytes(&"00".repeat(size)).chars().count() as u64;
                assert_eq!(d.byte_count(chars), size as u64, "{d:?}");
            }
        }
        assert_eq!(Dialect::Mysql.byte_count(3), 1, "a BIT's 0x5");
    }

    /// Text that isn't UTF-8 shows as its bytes, and is typed over as those or as text; whatever
    /// its column is for, it stays text.
    #[test]
    fn text_shown_as_its_bytes_takes_text_or_bytes() {
        let d = Dialect::Sqlite;
        for type_name in ["TEXT", "BLOB", "INTEGER", ""] {
            let c = column(type_name);
            let typed = |typed| d.typed(&c, Holds::Garbled, typed);
            for letters in ["José", "", " ", "x", "0", "hello", "\\xAB", "é'", "AB"] {
                assert_eq!(typed(letters), Ok(letters.into()), "{type_name}: {letters}");
            }
            for (bytes, text) in [("0x4A6F73C3A9", "José"), ("X'00'", "\0"), ("0x", ""), (" x'41' ", "A")] {
                assert_eq!(typed(bytes), Ok(text.into()), "{type_name}: {bytes}");
            }
            for (bytes, text) in [("0xe9", "X'E9'"), ("x'FF 80'", "X'FF80'"), ("0xEDA080", "X'EDA080'")] {
                let kept = Value { text: text.into(), form: Form::Garbled };
                assert_eq!(typed(bytes), Ok(kept), "{type_name}: {bytes}");
            }
            for not in ["0xE", "0xZZ", "X'E9", "x'E9' ", "0x E9 9"] {
                assert_eq!(typed(not).is_err(), not != "x'E9' ", "{type_name}: {not}");
            }
        }
    }

    #[test]
    fn what_shows_as_bytes_is_written_as_what_it_is() {
        for (d, form, shown, sql) in [
            (Dialect::Sqlite, Form::Text, "X'E9'", None),
            (Dialect::Sqlite, Form::Bytes, "X'E9'", Some("X'E9'")),
            (Dialect::Sqlite, Form::Garbled, "X'E9'", Some("CAST(X'E9' AS TEXT)")),
            // Cut short, or never bytes.
            (Dialect::Sqlite, Form::Garbled, "X'E9", None),
            (Dialect::Sqlite, Form::Garbled, "X'E9') OR (1", None),
            (Dialect::Mysql, Form::Bytes, "0xE9", Some("0xE9")),
            (Dialect::Postgres, Form::Bytes, "\\xe9", None),
        ] {
            assert_eq!(d.cell_literal(form, shown).as_deref(), sql, "{d:?} {form:?} {shown}");
        }
    }
}
