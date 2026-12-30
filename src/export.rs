//! Rows as text to save or copy (proposal 22, design/import-export-screen.html):
//! CSV as spreadsheets read it, JSON, SQL INSERTs and Markdown. It knows nothing
//! of where the rows come from: they arrive one at a time, so a table of any size
//! is written as it's read.
//!
//! NULL is kept apart from empty text in every format: CSV writes empty text as
//! `""` when NULL is written as nothing.

pub(crate) mod lists;

use std::borrow::Cow;
use std::io::{self, Write};

pub use lists::Lists;

use crate::db::browse::{self, Dialect, Numbered};
use crate::db::dialect::unwrapped;
use crate::db::stored::{Stored, Whole};

/// INSERTs hold up to this many rows each.
pub const ROWS_PER_INSERT: usize = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv,
    Json,
    Sql,
    Markdown,
}

impl Format {
    pub const ALL: [Format; 4] = [Format::Csv, Format::Json, Format::Sql, Format::Markdown];

    pub fn name(self) -> &'static str {
        match self {
            Format::Csv => "CSV",
            Format::Json => "JSON",
            Format::Sql => "SQL",
            Format::Markdown => "Markdown",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Json => "json",
            Format::Sql => "sql",
            Format::Markdown => "md",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Separator {
    Comma,
    Tab,
    Semicolon,
}

impl Separator {
    pub const ALL: [Separator; 3] = [Separator::Comma, Separator::Tab, Separator::Semicolon];

    pub fn name(self) -> &'static str {
        match self {
            Separator::Comma => "Comma",
            Separator::Tab => "Tab",
            Separator::Semicolon => "Semicolon",
        }
    }

    fn char(self) -> char {
        match self {
            Separator::Comma => ',',
            Separator::Tab => '\t',
            Separator::Semicolon => ';',
        }
    }
}

/// How CSV writes NULL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NullAs {
    Nothing,
    Null,
    /// `\N`, as PostgreSQL's COPY and MySQL's LOAD DATA read it.
    BackslashN,
}

impl NullAs {
    pub const ALL: [NullAs; 3] = [NullAs::Nothing, NullAs::Null, NullAs::BackslashN];

    pub fn name(self) -> &'static str {
        match self {
            NullAs::Nothing => "Nothing",
            NullAs::Null => "NULL",
            NullAs::BackslashN => "\\N",
        }
    }

    fn text(self) -> &'static str {
        match self {
            NullAs::Nothing => "",
            NullAs::Null => "NULL",
            NullAs::BackslashN => "\\N",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonShape {
    /// One array of objects.
    Array,
    /// One object per line (JSON Lines).
    Lines,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    pub format: Format,
    pub separator: Separator,
    pub null_as: NullAs,
    /// CSV: a first row of the columns' names.
    pub header: bool,
    /// CSV: a byte-order mark and CRLF line ends, which Excel needs to read UTF-8.
    pub excel: bool,
    pub json: JsonShape,
    /// SQL: the table the INSERTs name, as it's to be written in them.
    pub into: String,
    /// SQL: what goes before the INSERTs, such as the table's CREATE TABLE. For a table it's
    /// written as it is by then ([`write`](crate::db::export::write)), whatever's here.
    pub create: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            format: Format::Csv,
            separator: Separator::Comma,
            null_as: NullAs::Nothing,
            header: true,
            excel: false,
            json: JsonShape::Array,
            into: String::new(),
            create: None,
        }
    }
}

/// What a column holds, for how its values are written: unquoted in JSON and
/// SQL when they're numbers, booleans or JSON, and binary as SQL can read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Number,
    Bool,
    Json,
    /// Read as hex: `0x…` (MySQL, SQLite) or `\x…` (PostgreSQL); on DuckDB as text, with
    /// `\xFF` for what can't be printed.
    Binary,
}

impl Kind {
    /// From the column's type as the database names it; `binary` when it's
    /// known to be read as hex.
    pub fn of(type_name: &str, binary: bool) -> Kind {
        let t = unwrapped(type_name).to_ascii_lowercase();
        // Not what an enum's values or a tuple's parts are called.
        let name = t.split('(').next().unwrap_or_default();
        if binary || name.contains("blob") || name.contains("binary") || t == "bytea" {
            Kind::Binary
        } else if t == "bool" || t == "boolean" {
            Kind::Bool
        } else if name == "json" || t == "jsonb" {
            Kind::Json
        } else if browse::is_numeric(type_name) {
            Kind::Number
        } else {
            Kind::Text
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub kind: Kind,
    /// Worked out by the database, which takes no value for it: INSERTs leave it out.
    pub generated: bool,
    /// Numbered by the database, which has to be told to take these numbers.
    pub numbered: Option<Numbered>,
    /// ClickHouse's lists, maps and tuples, which JSON has too.
    pub lists: Option<Lists>,
}

impl Column {
    pub fn new(name: impl Into<String>, kind: Kind) -> Self {
        Column { name: name.into(), kind, generated: false, numbered: None, lists: None }
    }

    /// One of a type, as the database names it; `binary` as [`Kind::of`] has it.
    pub fn of(name: impl Into<String>, type_name: &str, binary: bool) -> Self {
        Column { lists: Lists::of(type_name), ..Column::new(name, Kind::of(type_name, binary)) }
    }

    /// A table's columns, for writing its rows.
    pub fn of_table(shape: &browse::Shape) -> Vec<Column> {
        let column = |c: &browse::Column| Column {
            generated: c.generated,
            numbered: c.numbered,
            ..Column::of(&c.name, &c.type_name, c.is_binary())
        };
        shape.columns.iter().map(column).collect()
    }
}

/// A value to write.
pub trait Field {
    fn text(&self) -> &str;

    /// What it is, where its column's type doesn't say.
    fn stored(&self) -> Option<Stored> {
        None
    }

    /// Its text, but for a number that rounds, which is written whole.
    fn whole(&self) -> Cow<'_, str> {
        self.stored().map_or(self.text().into(), |stored| stored.whole(self.text()))
    }
}

impl<T: AsRef<str> + ?Sized> Field for T {
    fn text(&self) -> &str {
        self.as_ref()
    }
}

impl Field for Whole {
    fn text(&self) -> &str {
        &self.text
    }

    fn stored(&self) -> Option<Stored> {
        self.stored
    }
}

/// Writes rows in a format as they come. [`finish`](Self::finish) writes the end.
pub struct Writer<W: Write> {
    out: W,
    options: Options,
    dialect: Dialect,
    columns: Vec<Column>,
    rows: u64,
    /// SQL: the rows in the INSERT being written.
    in_insert: usize,
    /// SQL: MySQL's settings are changed for the rows, and have to be put back ([`TAKES_ZEROS`]).
    takes_zeros: bool,
}

/// Has MySQL and MariaDB take zeros as they are: a 0 where they number the rows themselves,
/// and dates such as 0000-00-00, which their usual settings refuse. The rest stays as strict
/// as it was. TRADITIONAL is a name for several, the dates' among them.
const TAKES_ZEROS: &str = "\
    SET @old_sql_mode = @@sql_mode, sql_mode = CONCAT(REPLACE(REPLACE(REPLACE(@@sql_mode, \
    'TRADITIONAL', ''), 'NO_ZERO_IN_DATE', ''), 'NO_ZERO_DATE', ''), ',NO_AUTO_VALUE_ON_ZERO');\n";
const AS_THEY_WERE: &str = "SET sql_mode = @old_sql_mode;\n";

/// Whether text starts as a date with a month or day of 00, which only MySQL has.
fn is_zero_date(text: &str) -> bool {
    let shape = |i: usize, c: u8| if i == 4 || i == 7 { c == b'-' } else { c.is_ascii_digit() };
    text.as_bytes().get(..10).is_some_and(|date| {
        date.iter().enumerate().all(|(i, c)| shape(i, *c)) && (&date[5..7] == b"00" || &date[8..] == b"00")
    })
}

impl<W: Write> Writer<W> {
    /// Starts the text: the header row, the array's bracket, the CREATE TABLE.
    pub fn new(mut out: W, options: Options, dialect: Dialect, columns: Vec<Column>) -> io::Result<Self> {
        let mut takes_zeros = false;
        match options.format {
            Format::Csv => {
                if options.excel {
                    out.write_all("\u{feff}".as_bytes())?;
                }
                if options.header {
                    let names: Vec<String> = columns.iter().map(|c| csv_field(&c.name, &options)).collect();
                    out.write_all(names.join(&options.separator.char().to_string()).as_bytes())?;
                    out.write_all(line_end(&options).as_bytes())?;
                }
            }
            Format::Json => {}
            Format::Sql => {
                if let Some(create) = &options.create {
                    // A column's default can be such a date too.
                    takes_zeros = dialect == Dialect::Mysql
                        && create.match_indices('\'').any(|(i, _)| is_zero_date(&create[i + 1..]));
                    if takes_zeros {
                        out.write_all(TAKES_ZEROS.as_bytes())?;
                    }
                    out.write_all(create.trim_end().as_bytes())?;
                    out.write_all(b"\n\n")?;
                }
            }
            Format::Markdown => {
                let names: Vec<String> = columns.iter().map(|c| markdown_cell(&c.name)).collect();
                writeln!(out, "| {} |", names.join(" | "))?;
                let rules: Vec<&str> =
                    columns.iter().map(|c| if c.kind == Kind::Number { "---:" } else { "---" }).collect();
                writeln!(out, "|{}|", rules.join("|"))?;
            }
        }
        Ok(Self { out, options, dialect, columns, rows: 0, in_insert: 0, takes_zeros })
    }

    pub fn row<V: Field>(&mut self, values: &[Option<V>]) -> io::Result<()> {
        let field = |i: usize| values.get(i).and_then(|v| v.as_ref());
        let value = |i: usize| field(i).map(Field::whole);
        let o = &self.options;
        match o.format {
            Format::Csv => {
                let fields: Vec<String> = (0..self.columns.len())
                    .map(|i| match value(i) {
                        None => o.null_as.text().to_owned(),
                        Some(v) if self.columns[i].kind == Kind::Binary => {
                            csv_field(self.dialect.csv_letters(&v).as_deref().unwrap_or(&v), o)
                        }
                        Some(v) => csv_field(&v, o),
                    })
                    .collect();
                self.out.write_all(fields.join(&o.separator.char().to_string()).as_bytes())?;
                self.out.write_all(line_end(o).as_bytes())?;
            }
            Format::Json => {
                let fields: Vec<String> = self
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("{}: {}", json_string(&c.name), json_value(field(i), c)))
                    .collect();
                let object = format!("{{{}}}", fields.join(", "));
                match o.json {
                    JsonShape::Array => {
                        let before = if self.rows == 0 { "[\n  " } else { ",\n  " };
                        write!(self.out, "{before}{object}")?;
                    }
                    JsonShape::Lines => writeln!(self.out, "{object}")?,
                }
            }
            Format::Sql => {
                let zeros = !self.takes_zeros && self.has_zeros(values);
                if self.in_insert == ROWS_PER_INSERT || (zeros && self.in_insert > 0) {
                    self.out.write_all(b";\n")?;
                    self.in_insert = 0;
                }
                if zeros {
                    self.out.write_all(TAKES_ZEROS.as_bytes())?;
                    self.takes_zeros = true;
                }
                if self.in_insert == 0 {
                    let names: Vec<String> = self
                        .columns
                        .iter()
                        .filter(|c| !c.generated)
                        .map(|c| self.dialect.quote(&c.name))
                        .collect();
                    let own_numbers = self.columns.iter().any(|c| c.numbered == Some(Numbered::Overriding));
                    let overriding = if own_numbers { "OVERRIDING SYSTEM VALUE " } else { "" };
                    writeln!(
                        self.out,
                        "INSERT INTO {} ({}) {overriding}VALUES",
                        self.options.into,
                        names.join(", ")
                    )?;
                } else {
                    self.out.write_all(b",\n")?;
                }
                let literals: Vec<String> = self
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| !c.generated)
                    .map(|(i, c)| sql_literal(self.dialect, field(i), c.kind))
                    .collect();
                write!(self.out, "  ({})", literals.join(", "))?;
                self.in_insert += 1;
            }
            Format::Markdown => {
                let cells: Vec<String> = (0..self.columns.len())
                    .map(|i| value(i).map(|v| markdown_cell(&v)).unwrap_or_default())
                    .collect();
                writeln!(self.out, "| {} |", cells.join(" | "))?;
            }
        }
        self.rows += 1;
        Ok(())
    }

    /// Whether the row has a zero MySQL doesn't take as it is.
    fn has_zeros<V: Field>(&self, values: &[Option<V>]) -> bool {
        let zero = |column: &Column, value: &V| match column.numbered {
            Some(Numbered::ZeroIsNext) => value.text().parse() == Ok(0.0),
            _ => column.kind == Kind::Text && is_zero_date(value.text()),
        };
        self.dialect == Dialect::Mysql
            && self
                .columns
                .iter()
                .zip(values)
                .any(|(column, value)| !column.generated && value.as_ref().is_some_and(|v| zero(column, v)))
    }

    /// SQL: ends the rows, with the settings as they were.
    fn end_rows(&mut self) -> io::Result<()> {
        if self.in_insert > 0 {
            self.out.write_all(b";\n")?;
            self.in_insert = 0;
        }
        if std::mem::take(&mut self.takes_zeros) {
            self.out.write_all(AS_THEY_WERE.as_bytes())?;
        }
        Ok(())
    }

    /// SQL: statements that go after the rows.
    pub fn after(&mut self, sql: &str) -> io::Result<()> {
        let blank = self.rows > 0 || self.takes_zeros;
        self.end_rows()?;
        if blank {
            self.out.write_all(b"\n")?;
        }
        self.out.write_all(sql.trim_end().as_bytes())?;
        self.out.write_all(b"\n")
    }

    /// Ends the text, and hands back what it was written to.
    pub fn finish(mut self) -> io::Result<W> {
        match self.options.format {
            Format::Json if self.options.json == JsonShape::Array => {
                self.out.write_all(if self.rows == 0 { b"[]\n" } else { b"\n]\n" })?;
            }
            Format::Sql => self.end_rows()?,
            _ => {}
        }
        self.out.flush()?;
        Ok(self.out)
    }
}

/// Some rows, whole, as text: what Copy as puts on the clipboard.
pub fn to_text<V: Field>(
    options: &Options,
    dialect: Dialect,
    columns: &[Column],
    rows: &[Vec<Option<V>>],
) -> String {
    let written = Writer::new(Vec::new(), options.clone(), dialect, columns.to_vec()).and_then(|mut w| {
        for row in rows {
            w.row(row)?;
        }
        w.finish()
    });
    // Writing to memory can't fail.
    String::from_utf8(written.unwrap_or_default()).unwrap_or_default()
}

fn line_end(o: &Options) -> &'static str {
    if o.excel { "\r\n" } else { "\n" }
}

/// A value as a CSV field (RFC 4180): quoted when it holds the separator, a
/// quote or a line break, or would read as NULL.
fn csv_field(value: &str, o: &Options) -> String {
    let needs =
        value.contains(o.separator.char()) || value.contains(['"', '\n', '\r']) || value == o.null_as.text();
    if needs { format!("\"{}\"", value.replace('"', "\"\"")) } else { value.to_owned() }
}

pub(crate) fn json_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_owned())
}

/// A value as JSON: as what it is where that's known, and else by its column's kind.
fn json_value<V: Field + ?Sized>(value: Option<&V>, column: &Column) -> String {
    let Some(value) = value else { return "null".to_owned() };
    let v = &*value.whole();
    if let Some(list) = column.lists.as_ref().and_then(|lists| lists.json(v)) {
        return list;
    }
    let kind = column.kind;
    let kind = match value.stored() {
        // Text in a column of numbers is still text.
        Some(Stored::Text) if kind == Kind::Number => Kind::Text,
        // SQLite's true and false are 1 and 0.
        Some(Stored::Integer(0 | 1)) if kind == Kind::Bool => Kind::Bool,
        Some(Stored::Integer(_) | Stored::Real(_) | Stored::Single(_)) => Kind::Number,
        _ => kind,
    };
    match kind {
        Kind::Number if json_number(v) => v.to_owned(),
        // As DuckDB prints a DECIMAL that's all fraction.
        Kind::Number if json_number(&v.replacen('.', "0.", 1)) => v.replacen('.', "0.", 1),
        Kind::Bool => match v {
            "true" | "t" | "1" => "true".to_owned(),
            "false" | "f" | "0" => "false".to_owned(),
            _ => json_string(v),
        },
        // JSON text, kept as it is but on one line. A line break in JSON can only
        // be space between its parts: in a string it would have to be escaped.
        Kind::Json if serde_json::from_str::<serde::de::IgnoredAny>(v).is_ok() => {
            v.replace(['\n', '\r'], " ")
        }
        _ => json_string(v),
    }
}

/// Whether text is a number as JSON writes one: no `+`, no leading zeros, no NaN.
pub(crate) fn json_number(text: &str) -> bool {
    let rest = text.strip_prefix('-').unwrap_or(text);
    let (int, rest) = rest.split_at(rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len()));
    if int.is_empty() || (int.len() > 1 && int.starts_with('0')) {
        return false;
    }
    let rest = match rest.strip_prefix('.') {
        Some(fraction) => {
            let digits = fraction.find(|c: char| !c.is_ascii_digit()).unwrap_or(fraction.len());
            if digits == 0 {
                return false;
            }
            &fraction[digits..]
        }
        None => rest,
    };
    match rest.strip_prefix(['e', 'E']) {
        Some(exponent) => {
            let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
        }
        None => rest.is_empty(),
    }
}

/// Whether text can go into SQL unquoted as a number: digits, a point, an exponent.
fn sql_number(text: &str) -> bool {
    let rest = text.strip_prefix(['-', '+']).unwrap_or(text);
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(at) => (&rest[..at], Some(&rest[at + 1..])),
        None => (rest, None),
    };
    let mut parts = mantissa.splitn(2, '.');
    let whole = parts.next().unwrap_or_default();
    let fraction = parts.next().unwrap_or_default();
    let digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    let exponent_ok = exponent.is_none_or(|e| {
        let e = e.strip_prefix(['-', '+']).unwrap_or(e);
        !e.is_empty() && digits(e)
    });
    !(whole.is_empty() && fraction.is_empty()) && digits(whole) && digits(fraction) && exponent_ok
}

/// A value as SQL: as what it is where that's known, and else by its column's kind.
fn sql_literal<V: Field + ?Sized>(d: Dialect, value: Option<&V>, kind: Kind) -> String {
    let Some(value) = value else { return "NULL".to_owned() };
    let v = value.text();
    if let Some(literal) = value.stored().and_then(|stored| stored.literal(v)) {
        return literal;
    }
    let text = || crate::db::write::literal(d, Some(v), false);
    match kind {
        Kind::Number if sql_number(v) && d.bare_number(v) => v.to_owned(),
        Kind::Bool => match v {
            "true" | "t" => "TRUE".to_owned(),
            "false" | "f" => "FALSE".to_owned(),
            _ if sql_number(v) => v.to_owned(),
            _ => text(),
        },
        // As bytes where the database has a literal for them; PostgreSQL's \x… goes in as text.
        Kind::Binary => d.shown_bytes_literal(v).unwrap_or_else(text),
        _ => text(),
    }
}

/// A value in a Markdown table cell: a pipe escaped, a line break as `<br>`.
fn markdown_cell(value: &str) -> String {
    value.replace('|', "\\|").replace("\r\n", "<br>").replace(['\n', '\r'], "<br>")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns() -> Vec<Column> {
        vec![
            Column::new("id", Kind::Number),
            Column::new("name", Kind::Text),
            Column::new("country", Kind::Text),
        ]
    }

    fn rows() -> Vec<Vec<Option<&'static str>>> {
        vec![
            vec![Some("1"), Some("Grace Hopper"), Some("US")],
            vec![Some("3"), Some("Lovelace, Ada"), None],
            vec![Some("4"), Some("Say \"hi\"\nthere"), Some("")],
        ]
    }

    fn text(options: Options) -> String {
        to_text(&options, Dialect::Postgres, &columns(), &rows())
    }

    #[test]
    fn csv_quotes_what_it_must_and_keeps_null_apart_from_empty() {
        assert_eq!(
            text(Options::default()),
            "id,name,country\n1,Grace Hopper,US\n3,\"Lovelace, Ada\",\n4,\"Say \"\"hi\"\"\nthere\",\"\"\n"
        );
        let tabs =
            Options { separator: Separator::Tab, null_as: NullAs::Null, header: false, ..Default::default() };
        assert_eq!(
            text(tabs),
            "1\tGrace Hopper\tUS\n3\tLovelace, Ada\tNULL\n4\t\"Say \"\"hi\"\"\nthere\"\t\n"
        );
        // A value that reads as the NULL marker is quoted, so it doesn't.
        let marked = Options { null_as: NullAs::BackslashN, header: false, ..Default::default() };
        let out = to_text(&marked, Dialect::Postgres, &columns()[..1], &[vec![Some("\\N")], vec![None]]);
        assert_eq!(out, "\"\\N\"\n\\N\n");
    }

    #[test]
    fn csv_for_excel_has_a_byte_order_mark_and_crlf() {
        let out = text(Options { excel: true, ..Default::default() });
        assert!(out.starts_with("\u{feff}id,name,country\r\n1,Grace Hopper,US\r\n"), "{out:?}");
    }

    /// `id`, numbered as `numbered` says, a day, and a column the database works out.
    fn numbered(numbered: Numbered) -> Vec<Column> {
        vec![
            Column { numbered: Some(numbered), ..Column::new("id", Kind::Number) },
            Column::new("day", Kind::Text),
            Column { generated: true, ..Column::new("year", Kind::Number) },
        ]
    }

    #[test]
    fn inserts_say_they_bring_their_own_numbers_where_postgresql_asks() {
        let options = Options { format: Format::Sql, into: "t".into(), ..Default::default() };
        let rows = [vec![Some("0"), Some("0000-00-00"), Some("0")]];
        assert_eq!(
            to_text(&options, Dialect::Postgres, &numbered(Numbered::Overriding), &rows),
            "INSERT INTO t (\"id\", \"day\") OVERRIDING SYSTEM VALUE VALUES\n  (0, '0000-00-00');\n"
        );
    }

    #[test]
    fn mysql_is_told_to_take_zeros_from_the_first_one_on_and_put_back_after() {
        let options = Options { format: Format::Sql, into: "t".into(), ..Default::default() };
        let columns = numbered(Numbered::ZeroIsNext);
        let write =
            |options: &Options, rows: &[Vec<Option<&str>>]| to_text(options, Dialect::Mysql, &columns, rows);
        let insert = "INSERT INTO t (`id`, `day`) VALUES\n";
        // None: a 0 the database works out is left out anyway.
        let plain = vec![Some("1"), Some("2026-12-26"), Some("0")];
        assert_eq!(write(&options, std::slice::from_ref(&plain)), format!("{insert}  (1, '2026-12-26');\n"));
        for zero in [
            vec![Some("0"), None, None],
            vec![Some("2"), Some("0000-00-00"), None],
            vec![Some("2"), Some("2026-00-10 10:00:00"), None],
            vec![Some("2"), Some("2026-10-00"), None],
        ] {
            let text = write(&options, &[plain.clone(), zero.clone(), zero.clone()]);
            let parts: Vec<&str> = text.split(insert).collect();
            assert_eq!(parts.len(), 3, "{text}");
            assert_eq!(parts[1], format!("  (1, '2026-12-26');\n{TAKES_ZEROS}"), "{text}");
            assert!(parts[2].ends_with(&format!(";\n{AS_THEY_WERE}")), "{text}");
        }
        // A default of such a date needs it from the start, rows or not.
        let day = "CREATE TABLE t (day date DEFAULT '0000-00-00');";
        let create = Options { create: Some(day.into()), ..options.clone() };
        assert_eq!(write(&create, &[]), format!("{TAKES_ZEROS}{day}\n\n{AS_THEY_WERE}"));
        // Text that only looks like a number or a date isn't one.
        for text in ["0000-00", "2026-01-01", "12:00-00-00", "ünü0-00-00"] {
            assert!(!is_zero_date(text), "{text}");
        }
    }

    #[test]
    fn what_goes_after_the_rows_is_past_the_settings_put_back() {
        let options = Options { format: Format::Sql, into: "t".into(), ..Default::default() };
        let mut out =
            Writer::new(Vec::new(), options, Dialect::Mysql, numbered(Numbered::ZeroIsNext)).unwrap();
        out.row(&[Some("0"), None, None]).unwrap();
        out.after("CREATE TRIGGER x;\n").unwrap();
        let text = String::from_utf8(out.finish().unwrap()).unwrap();
        assert!(text.ends_with(&format!("  (0, NULL);\n{AS_THEY_WERE}\nCREATE TRIGGER x;\n")), "{text}");
    }

    #[test]
    fn json_writes_numbers_booleans_and_json_as_themselves() {
        let columns = vec![
            Column::new("id", Kind::Number),
            Column::new("paid", Kind::Bool),
            Column::new("tags", Kind::Json),
            Column::new("price", Kind::Number),
            Column::new("note", Kind::Text),
        ];
        let rows = vec![
            vec![Some("1"), Some("true"), Some("{\"b\": 1,\n \"a\": [2]}"), Some("499.00"), Some("ok")],
            vec![Some("2"), Some("f"), Some("not json"), Some("NaN"), None],
        ];
        let array = to_text(
            &Options { format: Format::Json, ..Default::default() },
            Dialect::Postgres,
            &columns,
            &rows,
        );
        assert_eq!(
            array,
            "[\n  {\"id\": 1, \"paid\": true, \"tags\": {\"b\": 1,  \"a\": [2]}, \"price\": 499.00, \"note\": \"ok\"},\n  \
             {\"id\": 2, \"paid\": false, \"tags\": \"not json\", \"price\": \"NaN\", \"note\": null}\n]\n"
        );
        let lines = Options { format: Format::Json, json: JsonShape::Lines, ..Default::default() };
        let out = to_text(&lines, Dialect::Postgres, &columns, &rows);
        assert_eq!(out.lines().count(), 2, "{out}");
        for line in out.lines() {
            serde_json::from_str::<serde_json::Value>(line).unwrap();
        }
        let none: Vec<Vec<Option<&str>>> = Vec::new();
        assert_eq!(
            to_text(
                &Options { format: Format::Json, ..Default::default() },
                Dialect::Postgres,
                &columns,
                &none
            ),
            "[]\n"
        );
    }

    /// SQLite's columns don't say what's in them, but each value does.
    #[test]
    fn json_writes_a_value_as_what_it_is() {
        use Kind::{Binary, Bool, Json, Number, Text};
        let inf = f64::INFINITY;
        for (kind, stored, text, json) in [
            // What a query works out has no type.
            (Text, Stored::Integer(2), "2", "2"),
            (Text, Stored::Integer(i64::MIN), "-9223372036854775808", "-9223372036854775808"),
            (Text, Stored::Real(1.5), "1.5", "1.5"),
            (Text, Stored::Real(1e300), "1.0e+300", "1.0e+300"),
            (Text, Stored::Real(0.1 + 0.2), "0.3", "0.30000000000000004"),
            (Text, Stored::Real(inf), "Inf", "\"Inf\""),
            (Text, Stored::Real(-inf), "-Inf", "\"-Inf\""),
            (Text, Stored::Text, "2", "\"2\""),
            (Binary, Stored::Integer(2), "2", "2"),
            (Number, Stored::Integer(2), "2", "2"),
            (Number, Stored::Text, "2", "\"2\""),
            (Number, Stored::Text, "two", "\"two\""),
            (Number, Stored::Bytes, "0x02", "\"0x02\""),
            (Number, Stored::Garbled, "0xFF", "\"0xFF\""),
            (Number, Stored::Single(1234567.8), "1234570", "1234567.8"),
            (Bool, Stored::Integer(1), "1", "true"),
            (Bool, Stored::Integer(0), "0", "false"),
            (Bool, Stored::Integer(5), "5", "5"),
            (Bool, Stored::Real(0.5), "0.5", "0.5"),
            (Bool, Stored::Text, "true", "true"),
            (Bool, Stored::Text, "maybe", "\"maybe\""),
            (Json, Stored::Integer(5), "5", "5"),
            (Json, Stored::Text, "[1]", "[1]"),
            (Json, Stored::Text, "[1", "\"[1\""),
        ] {
            let value = Whole { text: text.into(), stored: Some(stored) };
            assert_eq!(json_value(Some(&value), &Column::new("c", kind)), json, "{stored:?} in {kind:?}");
            serde_json::from_str::<serde_json::Value>(json).unwrap();
        }
        assert_eq!(json_value(None::<&Whole>, &Column::new("c", Number)), "null");
    }

    #[test]
    fn json_numbers_are_only_what_json_allows() {
        for good in ["0", "-1", "499.00", "1e5", "2.5E-3"] {
            assert!(json_number(good), "{good}");
        }
        for bad in ["", "+1", "007", "1.", ".5", "NaN", "Infinity", "1e", "0x1F", "1,200"] {
            assert!(!json_number(bad), "{bad}");
        }
        // Without its zero, as DuckDB prints one that's all fraction, it's given one.
        for (value, json) in
            [(".5", "0.5"), ("-.25", "-0.25"), ("+.5", "\"+.5\""), ("1.", "\"1.\""), (".", "\".\"")]
        {
            assert_eq!(json_value(Some(value), &Column::new("c", Kind::Number)), json);
        }
    }

    #[test]
    fn sql_writes_inserts_of_up_to_500_rows() {
        let options =
            Options { format: Format::Sql, into: "\"public\".\"customers\"".into(), ..Default::default() };
        assert_eq!(
            text(options.clone()),
            "INSERT INTO \"public\".\"customers\" (\"id\", \"name\", \"country\") VALUES\n  \
             (1, 'Grace Hopper', 'US'),\n  (3, 'Lovelace, Ada', NULL),\n  (4, 'Say \"hi\"\nthere', '');\n"
        );
        let many: Vec<Vec<Option<String>>> =
            (0..1001).map(|i| vec![Some(i.to_string()), Some("x".into()), None]).collect();
        let out = to_text(&options, Dialect::Postgres, &columns(), &many);
        assert_eq!(out.matches("INSERT INTO").count(), 3);
        assert_eq!(out.matches(";\n").count(), 3);
        let create = Options { create: Some("CREATE TABLE customers (id int);".into()), ..options };
        assert!(text(create).starts_with("CREATE TABLE customers (id int);\n\nINSERT INTO"));
    }

    #[test]
    fn sql_literals_follow_each_database() {
        assert_eq!(sql_literal(Dialect::Mysql, Some("it's a \\ path"), Kind::Text), "'it''s a \\\\ path'");
        assert_eq!(sql_literal(Dialect::Postgres, Some("it's a \\ path"), Kind::Text), "'it''s a \\ path'");
        assert_eq!(sql_literal(Dialect::Mysql, Some("0x00FF"), Kind::Binary), "0x00FF");
        assert_eq!(sql_literal(Dialect::Sqlite, Some("0x00FF"), Kind::Binary), "X'00FF'");
        // MySQL writes a BIT in as few digits as it takes; bytes come in twos, so elsewhere
        // an odd number of them is text.
        for (bit, sql) in [("0x5", "0x05"), ("0x0", "0x00"), ("0xABC", "0x0ABC"), ("0xAB", "0xAB")] {
            assert_eq!(sql_literal(Dialect::Mysql, Some(bit), Kind::Binary), sql);
        }
        // No bytes at all, which the letters 0x aren't.
        assert_eq!(sql_literal(Dialect::Mysql, Some("0x"), Kind::Binary), "''");
        assert_eq!(sql_literal(Dialect::Sqlite, Some("0x"), Kind::Binary), "X''");
        assert_eq!(sql_literal(Dialect::Postgres, Some("\\x"), Kind::Binary), "'\\x'");
        assert_eq!(sql_literal(Dialect::Mysql, Some("0x"), Kind::Text), "'0x'");
        for text in ["0xG", "5"] {
            assert_eq!(sql_literal(Dialect::Mysql, Some(text), Kind::Binary), format!("'{text}'"));
        }
        assert_eq!(sql_literal(Dialect::Sqlite, Some("0x5"), Kind::Binary), "'0x5'");
        assert_eq!(sql_literal(Dialect::Postgres, Some("\\x00ff"), Kind::Binary), "'\\x00ff'");
        assert_eq!(sql_literal(Dialect::Postgres, Some("NaN"), Kind::Number), "'NaN'");
        assert_eq!(sql_literal(Dialect::Postgres, Some("-1.5e3"), Kind::Number), "-1.5e3");
        assert_eq!(sql_literal(Dialect::Postgres, Some("t"), Kind::Bool), "TRUE");
        assert_eq!(sql_literal(Dialect::Sqlite, Some("1"), Kind::Bool), "1");
        assert_eq!(sql_literal(Dialect::Postgres, Some("1"), Kind::Text), "'1'");
        let duck = |v, kind| sql_literal(Dialect::Duckdb, Some(v), kind);
        assert_eq!(duck("0x00FF", Kind::Binary), "'0x00FF'", "letters, there");
        assert_eq!(duck("\\x00a", Kind::Binary), "'\\x00a'");
        let long = "9".repeat(39);
        assert_eq!(sql_literal(Dialect::Duckdb, Some(&long), Kind::Number), format!("'{long}'"));
        assert_eq!(duck("inf", Kind::Number), "'inf'");
        assert_eq!(duck("true", Kind::Bool), "TRUE");
    }

    #[test]
    fn markdown_aligns_numbers_and_escapes_pipes_and_breaks() {
        assert_eq!(
            text(Options { format: Format::Markdown, ..Default::default() }),
            "| id | name | country |\n|---:|---|---|\n| 1 | Grace Hopper | US |\n| 3 | Lovelace, Ada |  |\n\
             | 4 | Say \"hi\"<br>there |  |\n"
        );
        assert_eq!(markdown_cell("a|b\r\nc"), "a\\|b<br>c");
    }

    #[test]
    fn kinds_come_from_type_names() {
        for (t, kind) in [
            ("integer", Kind::Number),
            ("INT4", Kind::Number),
            ("numeric(12,2)", Kind::Number),
            ("bool", Kind::Bool),
            ("jsonb", Kind::Json),
            ("JSON", Kind::Json),
            ("bytea", Kind::Binary),
            ("VARBINARY", Kind::Binary),
            ("BLOB", Kind::Binary),
            ("text", Kind::Text),
            ("timestamptz", Kind::Text),
            ("", Kind::Text),
            // An enum's own words aren't its type.
            ("enum('blob','binary')", Kind::Text),
            // ClickHouse's.
            ("Int32", Kind::Number),
            ("Nullable(UInt64)", Kind::Number),
            ("LowCardinality(Nullable(Float64))", Kind::Number),
            ("Decimal(9, 2)", Kind::Number),
            ("Nullable(Bool)", Kind::Bool),
            ("JSON(max_dynamic_paths=8, a UInt8)", Kind::Json),
            ("LowCardinality(String)", Kind::Text),
            ("Array(UInt8)", Kind::Text),
            ("Tuple(blob String, n Int8)", Kind::Text),
            ("IPv4", Kind::Text),
        ] {
            assert_eq!(Kind::of(t, false), kind, "{t}");
        }
        assert_eq!(Kind::of("bit(1)", true), Kind::Binary);
    }
}
