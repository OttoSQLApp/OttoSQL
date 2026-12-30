//! What a SQLite value is, which its column's type doesn't say: a column of any type can hold a
//! number, text or bytes. A file of SQL went by the column (until 2026-12-24), so what was
//! loaded back from it could be something else: bytes in a `TEXT` column as the letters
//! `0xAB`, the letters `0xAB` in a `BLOB` column as that byte, `true` in a `BOOLEAN` as 1.
//!
//! And what a number is where it's shown rounded: SQLite shows 15 digits of one with a
//! fraction, and MySQL 6 of a `FLOAT`, 1234570 for 1234567.8. What's copied or saved has it
//! all (since 2026-12-25).

use std::borrow::Cow;

use super::browse::{Column, Shape};
use super::bytes::{Form, Value};
use super::dialect::Dialect;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stored {
    Integer(i64),
    /// As it is, and not the 15 digits it shows as.
    Real(f64),
    /// MySQL's `FLOAT`, as it is, and not the 6 digits it shows as.
    Single(f32),
    Text,
    /// Text that isn't UTF-8, which shows as its bytes.
    Garbled,
    Bytes,
}

/// A value read whole, as a file has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Whole {
    pub text: String,
    /// What it is, where the column's type doesn't say.
    pub stored: Option<Stored>,
}

impl From<String> for Whole {
    fn from(text: String) -> Self {
        Whole { text, stored: None }
    }
}

impl std::ops::Deref for Whole {
    type Target = str;

    fn deref(&self) -> &str {
        &self.text
    }
}

impl Stored {
    /// What it's shown as: its bytes, unless it's text that can be.
    pub fn form(self) -> Form {
        match self {
            Stored::Bytes => Form::Bytes,
            Stored::Garbled => Form::Garbled,
            Stored::Integer(_) | Stored::Real(_) | Stored::Single(_) | Stored::Text => Form::Text,
        }
    }

    /// What a cell shows as `text`, as a file has it: the same, unless it's a number that text
    /// rounds, which is then written in as few digits as are it and no other.
    pub fn whole(self, text: &str) -> Cow<'_, str> {
        match self {
            Stored::Real(n) if n.is_finite() && is_rounded(n, text) => format!("{n:?}").into(),
            // Its few digits are a little more than it, which MySQL refuses as out of range.
            Stored::Single(n) if n.abs() == f32::MAX => format!("{:?}", f64::from(n)).into(),
            // MySQL has no point in a whole one.
            Stored::Single(n) if text.parse() != Ok(n) => {
                format!("{n:?}").trim_end_matches(".0").to_owned().into()
            }
            _ => text.into(),
        }
    }

    /// The number of SQLite's that's written as `text`; `None` for what isn't one.
    pub(super) fn of_number(text: &str) -> Option<Self> {
        let integer = text.parse().map(Stored::Integer);
        integer.ok().or_else(|| text.parse().ok().filter(|n: &f64| !n.is_nan()).map(Stored::Real))
    }

    /// The letter a page has for it: the first of SQLite's word for it, but for text that
    /// isn't UTF-8, which SQLite has no word for.
    pub(super) fn letter(self) -> u8 {
        match self {
            Stored::Integer(_) => b'i',
            Stored::Real(_) | Stored::Single(_) => b'r',
            Stored::Text => b't',
            Stored::Garbled => b'g',
            Stored::Bytes => b'b',
        }
    }

    /// What a value a page shows as `text` is, by its [`Self::letter`].
    fn read(letter: u8, text: &str) -> Option<Self> {
        match letter {
            b'i' => text.parse().ok().map(Stored::Integer),
            b'r' => text.parse().ok().map(Stored::Real),
            b't' => Some(Stored::Text),
            b'g' => Some(Stored::Garbled),
            b'b' => Some(Stored::Bytes),
            _ => None,
        }
    }

    /// The SQL that's this very value to SQLite, whose text a cell or a file has as `text`.
    /// `None` when that isn't whole.
    pub fn literal(self, text: &str) -> Option<String> {
        let d = Dialect::Sqlite;
        match self {
            Stored::Integer(n) => Some(n.to_string()),
            // There's no word for it, but what's too large to hold is it.
            Stored::Real(n) if n.is_infinite() => Some(if n > 0.0 { "9e999" } else { "-9e999" }.to_owned()),
            // As few digits as are it and no other, with a point or an exponent, so that it
            // isn't an integer. (Past 1e40 or so, or under 1e-40, SQLite can read any number of
            // them as the number next to it.)
            Stored::Real(n) => Some(format!("{n:?}")),
            Stored::Single(_) => Some(self.whole(text).into_owned()),
            Stored::Text => Some(d.text_literal(text)),
            Stored::Garbled | Stored::Bytes => d.cell_literal(self.form(), text),
        }
    }
}

/// The letter for a number shown as another. What it is follows the letters: see [`Said`].
const ROUNDED: u8 = b'R';

/// Whether `text`, which SQLite shows a number as, is another.
fn is_rounded(n: f64, text: &str) -> bool {
    text.parse::<f64>().map(f64::to_bits) != Ok(n.to_bits())
}

/// What a row of a page of SQLite's says of its values, after them: a [`Stored::letter`] for
/// each of its columns and then of its key, and then, a space before each, the numbers in the
/// columns that were rounded.
#[derive(Default)]
pub(super) struct Said {
    pub letters: Vec<u8>,
    numbers: String,
}

impl Said {
    pub fn of(letters: Option<String>) -> Self {
        Self { letters: letters.unwrap_or_default().into_bytes(), numbers: String::new() }
    }

    /// Whether a column has a number with a fraction, which might be rounded.
    pub fn is_real(&self, col: usize) -> bool {
        self.letters.get(col) == Some(&b'r')
    }

    /// Keeps the number a column shows as `text`, where that's rounded. In the columns' order.
    pub fn keep(&mut self, col: usize, n: f64, text: &str) {
        if let Some(letter) = self.letters.get_mut(col).filter(|_| is_rounded(n, text)) {
            *letter = ROUNDED;
            self.numbers.push_str(&format!(" {n:?}"));
        }
    }

    pub fn text(self) -> Option<Box<str>> {
        // A letter each.
        let letters = String::from_utf8(self.letters).ok()?;
        Some((letters + &self.numbers).into_boxed_str())
    }
}

impl Shape {
    /// What a fetched row has in a column, as the row itself says after its key; `None` for
    /// NULL, and where the column's type and its text say it. See [`Dialect::says_stored`].
    pub fn stored(&self, d: Dialect, row: &[Option<Box<str>>], col: usize) -> Option<Stored> {
        let column = self.columns.get(col)?;
        let text = row.get(col)?.as_deref()?;
        match d {
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => None,
            Dialect::Mysql => {
                let before = self.columns[..col].iter().filter(|c| d.rounds(c)).count();
                let number = d.rounds(column).then(|| self.said(row)?.split(' ').nth(before))??;
                number.parse().ok().map(Stored::Single)
            }
            Dialect::Sqlite => match self.letter(row, col)? {
                ROUNDED => {
                    let said = self.said(row)?;
                    let before = said.bytes().take(col).filter(|letter| *letter == ROUNDED).count();
                    said.split(' ').nth(1 + before)?.parse().ok().map(Stored::Real)
                }
                letter => Stored::read(letter, text),
            },
        }
    }

    /// What a row says of its values, after them and its key.
    fn said<'r>(&self, row: &'r [Option<Box<str>>]) -> Option<&'r str> {
        row.get(self.columns.len() + self.key.len())?.as_deref()
    }

    /// A value's [`Stored::letter`], which a page of SQLite's has after the row's key, for
    /// each of its columns and then of its key.
    pub(super) fn letter(&self, row: &[Option<Box<str>>], at: usize) -> Option<u8> {
        self.said(row)?.as_bytes().get(at).copied()
    }

    /// What a value staged for a column will be once it's committed, where the column's type
    /// doesn't say. Text in a column of numbers is left to its type, which turns it into one.
    pub fn stored_once_committed(&self, d: Dialect, value: &Value, col: usize) -> Option<Stored> {
        match d {
            Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => return None,
            Dialect::Sqlite => {}
        }
        match (value.form, self.columns.get(col)?) {
            (Form::Bytes, _) => Some(Stored::Bytes),
            (Form::Garbled, _) => Some(Stored::Garbled),
            // Copied from a row that has it in this column, which leaves it as it is.
            (Form::Number, _) => Stored::of_number(&value.text),
            (Form::Text, column) if column.numeric => None,
            (Form::Text, _) => Some(Stored::Text),
        }
    }
}

impl Dialect {
    /// Whether a column's numbers are rounded as they're made text: MySQL's `FLOAT`, but for
    /// one told how many digits it has.
    pub(super) fn rounds(self, c: &Column) -> bool {
        match self {
            Dialect::Mysql => {
                let t = c.type_name.trim().to_ascii_lowercase();
                t.split(' ').next() == Some("float")
            }
            // SQLite's say so themselves, whatever their column: see [`Said`].
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// A number of a column that [`Self::rounds`], whole: as MySQL has it once it's a double.
    pub(super) fn unrounded(self, c: &Column) -> String {
        self.as_text(&format!("{} + 0e0", self.quote(&c.name)))
    }

    /// An expression with what each value is, where the column's type and its text don't say:
    /// on SQLite a letter for each column, in groups, as it takes a chain of a thousand at
    /// most; on MySQL the numbers in the columns that round them, a space between.
    pub fn says_stored(self, columns: &[Column]) -> Option<String> {
        match self {
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => return None,
            Dialect::Mysql => {
                let number = |c: &Column| format!("IFNULL({}, '-')", self.unrounded(c));
                let numbers: Vec<String> = columns.iter().filter(|c| self.rounds(c)).map(number).collect();
                return (!numbers.is_empty()).then(|| format!("CONCAT_WS(' ', {})", numbers.join(", ")));
            }
            Dialect::Sqlite => {}
        }
        let says = |c: &Column| format!("substr(typeof({}), 1, 1)", self.quote(&c.name));
        let groups: Vec<String> = columns
            .chunks(100)
            .map(|group| format!("({})", group.iter().map(says).collect::<Vec<_>>().join(" || ")))
            .collect();
        (!groups.is_empty()).then(|| groups.join(" || "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_written_as_what_it_is() {
        for (stored, text, sql) in [
            (Stored::Integer(5), "5", "5"),
            (Stored::Integer(i64::MIN), "-9223372036854775808", "-9223372036854775808"),
            (Stored::Real(5.0), "5.0", "5.0"),
            (Stored::Real(0.1), "0.1", "0.1"),
            (Stored::Real(19.99), "19.99", "19.99"),
            // Shown as 0.3, which is another number.
            (Stored::Real(0.1 + 0.2), "0.3", "0.30000000000000004"),
            (Stored::Real(1e300), "1.0e+300", "1e300"),
            (Stored::Real(f64::INFINITY), "Inf", "9e999"),
            (Stored::Real(f64::NEG_INFINITY), "-Inf", "-9e999"),
            (Stored::Text, "true", "'true'"),
            (Stored::Text, "5", "'5'"),
            (Stored::Text, "0xAB", "'0xAB'"),
            (Stored::Text, "it's", "'it''s'"),
            (Stored::Text, "", "''"),
            (Stored::Text, "a\0b", "CAST(X'610062' AS TEXT)"),
            (Stored::Garbled, "0xFF80", "CAST(X'FF80' AS TEXT)"),
            (Stored::Garbled, "X'FF80'", "CAST(X'FF80' AS TEXT)"),
            (Stored::Bytes, "0xAB", "X'AB'"),
            (Stored::Bytes, "X'AB'", "X'AB'"),
            (Stored::Bytes, "0x", "X''"),
        ] {
            assert_eq!(stored.literal(text).as_deref(), Some(sql), "{stored:?} {text:?}");
        }
        // Cut short, it's no longer those bytes.
        for cut in ["0xABC", "0xAB…", "X'AB", "hello"] {
            assert_eq!(Stored::Bytes.literal(cut), None, "{cut}");
            assert_eq!(Stored::Garbled.literal(cut), None, "{cut}");
        }
    }

    #[test]
    fn only_a_rounded_number_is_written_another_way() {
        for (stored, shown, whole) in [
            (Stored::Integer(5), "5", "5"),
            (Stored::Real(5.0), "5.0", "5.0"),
            (Stored::Real(1e300), "1.0e+300", "1.0e+300"),
            (Stored::Real(1e-5), "1.0e-05", "1.0e-05"),
            (Stored::Real(0.1 + 0.2), "0.3", "0.30000000000000004"),
            (Stored::Real(12345678901234567.0), "1.23456789012346e+16", "1.2345678901234568e16"),
            (Stored::Real(-1234567.8901234567), "-1234567.89012346", "-1234567.8901234567"),
            (Stored::Real(f64::INFINITY), "Inf", "Inf"),
            (Stored::Single(1.5), "1.5", "1.5"),
            (Stored::Single(0.1), "0.1", "0.1"),
            (Stored::Single(1234567.8), "1234570", "1234567.8"),
            (Stored::Single(16777216.0), "16777200", "16777216"),
            (Stored::Single(-0.000012345678), "-1.23457e-5", "-1.2345678e-5"),
            (Stored::Single(1.5), "0000000001.5", "0000000001.5"),
            (Stored::Single(f32::MAX), "3.40282e38", "3.4028234663852886e38"),
            (Stored::Single(f32::MIN), "-3.40282e38", "-3.4028234663852886e38"),
            (Stored::Text, "0.3", "0.3"),
            (Stored::Bytes, "X'AB'", "X'AB'"),
        ] {
            assert_eq!(stored.whole(shown), whole, "{stored:?} {shown}");
        }
        assert_eq!(Stored::Single(1234567.8).literal("1234570").as_deref(), Some("1234567.8"));
    }

    fn row(values: &[&str]) -> Vec<Option<Box<str>>> {
        values.iter().map(|v| (*v != "NULL").then(|| (*v).into())).collect()
    }

    fn shape(types: &[&str]) -> Shape {
        let columns = types.iter().map(|t| Column::for_tests("c", t, true)).collect();
        Shape {
            columns,
            key: Vec::new(),
            order: Vec::new(),
            apart: Vec::new(),
            indexes: Vec::new(),
            rows: 1,
            rows_exact: true,
            size: None,
            read_only: None,
            no_delete: false,
        }
    }

    #[test]
    fn sqlite_s_rows_keep_the_numbers_they_show_rounded() {
        let numbers = [(0, 0.1 + 0.2, "0.3"), (2, 1.5, "1.5"), (4, 2.0 / 3.0, "0.666666666666667")];
        let mut said = Said::of(Some("rirnrt".into()));
        for (col, n, shown) in numbers {
            assert!(said.is_real(col));
            said.keep(col, n, shown);
        }
        assert!(!said.is_real(1) && !said.is_real(3) && !said.is_real(5) && !said.is_real(6));
        let said = said.text().unwrap();
        assert_eq!(&*said, "RirnRt 0.30000000000000004 0.6666666666666666");
        let shape = shape(&["REAL"; 6]);
        let row = row(&["0.3", "7", "1.5", "NULL", "0.666666666666667", "R", &said]);
        let stored: Vec<_> = (0..7).map(|col| shape.stored(Dialect::Sqlite, &row, col)).collect();
        let real = |n| Some(Stored::Real(n));
        assert_eq!(
            stored,
            [
                real(0.1 + 0.2),
                Some(Stored::Integer(7)),
                real(1.5),
                None,
                real(2.0 / 3.0),
                Some(Stored::Text),
                None
            ]
        );
    }

    #[test]
    fn mysql_s_rows_keep_their_floats() {
        let shape = shape(&["float", "int", "float(10,2)", "FLOAT unsigned", "double", "float"]);
        let says = Dialect::Mysql.says_stored(&shape.columns).unwrap();
        assert_eq!(says.matches("IFNULL(CAST(`c` + 0e0 AS CHAR").count(), 3, "{says}");
        let row = row(&["1234570", "7", "1.25", "NULL", "0.1", "0.1", "1234567.75 - 0.10000000149011612"]);
        let stored: Vec<_> = (0..7).map(|col| shape.stored(Dialect::Mysql, &row, col)).collect();
        let single = |n| Some(Stored::Single(n));
        assert_eq!(stored, [single(1234567.8), None, None, None, None, single(0.1), None]);
        // The other databases' show whole.
        for d in [Dialect::Postgres, Dialect::Duckdb] {
            assert_eq!(d.says_stored(&shape.columns), None);
            assert_eq!(shape.stored(d, &row, 0), None);
        }
    }

    #[test]
    fn a_letter_says_what_a_shown_value_is() {
        for (letter, shown, stored) in [
            (b'i', "-5", Stored::Integer(-5)),
            (b'r', "1.5", Stored::Real(1.5)),
            (b'r', "1.0e+300", Stored::Real(1e300)),
            (b'r', "Inf", Stored::Real(f64::INFINITY)),
            (b'r', "-Inf", Stored::Real(f64::NEG_INFINITY)),
            (b't', "5", Stored::Text),
            (b'g', "X'E9'", Stored::Garbled),
            (b'b', "X'AB'", Stored::Bytes),
        ] {
            assert_eq!(Stored::read(letter, shown), Some(stored));
            assert_eq!(stored.letter(), letter);
        }
        assert_eq!(Stored::read(b'n', ""), None);
        assert_eq!(Stored::read(b'i', "x"), None);
    }

    /// SQLite refuses an expression a thousand deep, and a table can have two thousand columns.
    #[test]
    fn what_says_it_is_never_deep() {
        let columns = vec![Column::for_tests("body", "BLOB", false); 1990];
        let says = Dialect::Sqlite.says_stored(&columns).unwrap();
        assert_eq!(says.matches("typeof").count(), 1990);
        assert_eq!(says.split(") || (").map(|group| group.matches(" || ").count()).max(), Some(99));
        assert_eq!(Dialect::Sqlite.says_stored(&[]), None);
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Duckdb] {
            assert_eq!(d.says_stored(&columns), None);
        }
    }
}
