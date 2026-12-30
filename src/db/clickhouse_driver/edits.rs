//! The SQL that changes a table's rows (reports/ClickHouse.md, "Editing rows").
//!
//! For each statement that changes rows the server goes through every piece of the table that has
//! one of them, writing what's changed again: a hundred of them took it a minute where one that
//! makes all hundred took 2.6 seconds (10 million rows, 29 Dec 2026). So there's one for the new
//! rows and one for the rest. A row is told from the others by where it's kept, which no two
//! share.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use super::made::Made;
use crate::db::browse::{CELL_CHARS, Column, Fixed, KeyPart, TableRef, is_cut};
use crate::db::dialect::{Dialect, unwrapped};
use crate::db::write::{Changed, Rows, Statement, Together};

const D: Dialect = Dialect::Clickhouse;

/// Where a row is kept: a piece of the table, and how far into it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) struct Address {
    pub part: String,
    pub offset: String,
}

impl Address {
    pub(super) fn of(key: &[KeyPart]) -> Option<Address> {
        let [KeyPart::Text(part), KeyPart::Text(offset)] = key else { return None };
        let number = !offset.is_empty() && offset.bytes().all(|b| b.is_ascii_digit());
        number.then(|| Address { part: part.clone(), offset: offset.clone() })
    }

    /// `('202612_1_8_2', 3)`
    pub(super) fn sql(&self) -> String {
        format!("({}, {})", D.text_literal(&self.part), self.offset)
    }
}

pub(super) const HERE: &str = "(_part, _part_offset)";

/// What makes them, as it's shown and, to the letter, as it's run.
pub(crate) fn statement(what: Together) -> Statement {
    let sql = match &what.rows {
        Rows::New(rows) => insert(&what, rows).join("\n"),
        Rows::Old(rows) => change(&what, rows),
    };
    let preview = format!("{sql};");
    Statement { sql, params: Vec::new(), preview, together: Some(Arc::new(what)) }
}

/// The INSERT for `rows`, a line for each: several have a line of their own after the first's.
pub(crate) fn insert_lines(what: &Together) -> Vec<String> {
    match &what.rows {
        Rows::New(rows) => {
            let mut lines = insert(what, rows);
            if let Some(last) = lines.last_mut() {
                last.push(';');
            }
            lines
        }
        Rows::Old(_) => Vec::new(),
    }
}

/// One INSERT, as a table keeps all of one or none of it. Those with fewer columns than the others
/// ask for the default of each they haven't.
fn insert(what: &Together, rows: &[Vec<(usize, Option<String>)>]) -> Vec<String> {
    let mut columns: BTreeSet<usize> = rows.iter().flatten().map(|(at, _)| *at).collect();
    if columns.is_empty() {
        // It has no word for a row that's all defaults.
        columns.extend(what.columns.iter().position(|c| !c.generated));
    }
    let names: Vec<String> = columns.iter().map(|at| D.quote(&what.columns[*at].name)).collect();
    let row = |values: &Vec<(usize, Option<String>)>| {
        let value = |at: &usize| match values.iter().find(|(column, _)| column == at) {
            Some((_, value)) => new_sql(&what.columns[*at], value.as_deref()),
            None => "DEFAULT".to_owned(),
        };
        format!("({})", columns.iter().map(value).collect::<Vec<_>>().join(", "))
    };
    let start = format!("INSERT INTO {} ({}) VALUES", D.qualified(&what.table), names.join(", "));
    match rows {
        [one] => vec![format!("{start} {}", row(one))],
        many => {
            let last = many.len().saturating_sub(1);
            let line = |(n, values)| {
                let comma = if n < last { "," } else { "" };
                let line = format!("  {}{comma}", row(values));
                if n == 0 { format!("{start}\n{line}") } else { line }
            };
            many.iter().enumerate().map(line).collect()
        }
    }
}

/// A value as a new row has it. A double is in quotes there: what reads an INSERT's values on 26.3
/// takes no notice of being told to be exact with one that isn't (479 of 3000 were wrong in the
/// last digit, 29 Dec 2026).
pub(super) fn new_sql(column: &Column, value: Option<&str>) -> String {
    match (value, number_kind(&column.type_name)) {
        (Some(text), Some(Number::Double)) => D.text_literal(text.trim()),
        _ => value_sql(column, value),
    }
}

/// A value as it's written for its column, in what changes a row or looks for one.
pub(super) fn value_sql(column: &Column, value: Option<&str>) -> String {
    let Some(text) = value else { return "NULL".to_owned() };
    let bare = match number_kind(&column.type_name) {
        Some(Number::Whole) => D.bare_number(text).then(|| text.to_owned()),
        Some(Number::Double) => double(text),
        None => None,
    };
    // One that can't be read as what the column holds is refused before it's sent, and shown as
    // it was typed until then.
    bare.or_else(|| Made::of(&column.type_name).literal(text)).unwrap_or_else(|| D.text_literal(text))
}

enum Number {
    Whole,
    Double,
}

/// What kind of number a column holds, if it's one that's written bare. Not a decimal, which
/// would be a double first.
fn number_kind(type_name: &str) -> Option<Number> {
    let t = unwrapped(type_name);
    let is = |kinds: &[&str]| kinds.iter().any(|kind| t.starts_with(kind));
    if is(&["Interval"]) {
        None
    } else if is(&["Int", "UInt"]) {
        Some(Number::Whole)
    } else {
        is(&["Float", "BFloat"]).then_some(Number::Double)
    }
}

/// A double as a change has it: never in quotes, as it reads those with none of the settings it
/// was sent with, on 26.3 one in six of them wrong in the last digit. It reads one with hundreds
/// of digits wrong too, and right with an exponent. `None` for what's no number, or infinite.
fn double(text: &str) -> Option<String> {
    let number: f64 = text.parse().ok()?;
    if !number.is_finite() {
        return None;
    }
    let short = text.len() <= 25 && (text.contains(['.', 'e', 'E']) || D.bare_number(text));
    Some(if short { text.to_owned() } else { format!("{number:e}") })
}

/// The one statement that makes them all. What the table is sorted by is said too, so that a
/// person can tell which rows it's about; where each is kept is what finds it.
fn change(what: &Together, rows: &[Changed]) -> String {
    let table = D.qualified(&what.table);
    let found = which(what, rows);
    let gone: Vec<&Changed> = rows.iter().filter(|row| row.to.is_none()).collect();
    if gone.len() == rows.len() {
        return if what.deletes {
            format!("DELETE FROM {table} WHERE {found}")
        } else {
            format!("ALTER TABLE {table} UPDATE _row_exists = 0 WHERE {found}")
        };
    }
    let set = |at: usize, value: &str| format!("{} = {value}", D.quote(&what.columns[at].name));
    if let (true, Some(to)) = (rows.iter().all(|row| row.to == rows[0].to), &rows[0].to) {
        // The same for each, as for one alone.
        let one = |(at, value): &(usize, Option<String>)| {
            set(*at, &value_sql(&what.columns[*at], value.as_deref()))
        };
        let all: Vec<String> = to.iter().map(one).collect();
        return format!("ALTER TABLE {table} UPDATE {} WHERE {found}", all.join(", "));
    }
    let columns: BTreeSet<usize> =
        rows.iter().filter_map(|r| r.to.as_ref()).flatten().map(|(at, _)| *at).collect();
    let mut all: Vec<String> = columns
        .iter()
        .map(|at| {
            // What each value goes to, in the order of the first row that has it.
            let mut each: Vec<(String, Vec<&Changed>)> = Vec::new();
            let mut seen: HashMap<Option<&str>, usize> = HashMap::new();
            for row in rows {
                let to = row.to.iter().flatten().find(|(column, _)| column == at);
                let Some((_, value)) = to else { continue };
                let n = *seen.entry(value.as_deref()).or_insert_with(|| {
                    each.push((value_sql(&what.columns[*at], value.as_deref()), Vec::new()));
                    each.len() - 1
                });
                each[n].1.push(row);
            }
            let each: String = each.iter().map(|(value, of)| format!("{}, {value}, ", those(of))).collect();
            set(*at, &format!("multiIf({each}{})", D.quote(&what.columns[*at].name)))
        })
        .collect();
    if !gone.is_empty() {
        all.push(format!("_row_exists = multiIf({}, 0, _row_exists)", those(&gone)));
    }
    format!("ALTER TABLE {table} UPDATE\n  {}\nWHERE {found}", all.join(",\n  "))
}

/// That a row is one of these. However many they are it's looked up once, where a condition for
/// each would be gone through for every row there is.
fn those(rows: &[&Changed]) -> String {
    match rows {
        [row] => format!("{HERE} = {}", place(row)),
        rows => format!("{HERE} IN ({})", rows.iter().map(|row| place(row)).collect::<Vec<_>>().join(", ")),
    }
}

/// Where a row was read from. One that never was is nowhere.
fn place(row: &Changed) -> String {
    Address::of(&row.key).map_or_else(|| "('', 0)".to_owned(), |at| at.sql())
}

/// Which rows a statement is about.
fn which(what: &Together, rows: &[Changed]) -> String {
    let keys = sayable(what, rows);
    let value = |row: &Changed, at: usize| value_sql(&what.columns[at], known(row, at));
    if let [row] = rows {
        let key = |at: &usize| format!("{} = {}", D.quote(&what.columns[*at].name), value(row, *at));
        let mut all: Vec<String> = keys.iter().map(key).collect();
        all.push(match Address::of(&row.key) {
            Some(at) => format!("_part = {} AND _part_offset = {}", D.text_literal(&at.part), at.offset),
            None => "false".to_owned(),
        });
        return all.join(" AND ");
    }
    let here = format!("{HERE} IN ({})", rows.iter().map(place).collect::<Vec<_>>().join(", "));
    let one = |row: &Changed| {
        let values: Vec<String> = keys.iter().map(|at| value(row, *at)).collect();
        if values.len() == 1 { values.concat() } else { format!("({})", values.join(", ")) }
    };
    let mut said: Vec<String> = Vec::new();
    for row in rows {
        let one = one(row);
        if !said.contains(&one) {
            said.push(one);
        }
    }
    let names: Vec<String> = keys.iter().map(|at| D.quote(&what.columns[*at].name)).collect();
    match names.as_slice() {
        [] => here,
        [name] => format!("{name} IN ({})\n  AND {here}", said.join(", ")),
        names => format!("({}) IN ({})\n  AND {here}", names.join(", "), said.join(", ")),
    }
}

/// What a cell of the row showed, where there was something in it.
fn known(row: &Changed, at: usize) -> Option<&str> {
    row.was.get(at)?.as_ref()?.as_deref()
}

/// The columns of the sorting key that can be compared with the text of a cell in every one of
/// the rows. Not a double, whose text needn't be all of it, nor what a cell only had part of; nor
/// a time, as an hour comes twice when the clocks go back, and its text is only one of them.
fn sayable(what: &Together, rows: &[Changed]) -> Vec<usize> {
    let plain = |at: &usize| {
        let Some(column) = what.columns.get(*at) else { return false };
        let t = unwrapped(&column.type_name);
        let name = t.split('(').next().unwrap_or(t);
        let kind = name.starts_with("Int")
            || name.starts_with("UInt")
            || name.starts_with("Decimal")
            || matches!(name, "String" | "Date" | "Date32" | "UUID" | "Bool" | "Enum8" | "Enum16" | "IPv4");
        kind && rows.iter().all(|row| known(row, *at).is_some_and(whole))
    };
    let sorted = |at: &usize| what.columns[*at].fixed == Some(Fixed::Sorted);
    (0..what.columns.len()).filter(sorted).filter(plain).collect()
}

/// Whether text is all of what's in a cell, to the letter. A byte that's no letter is shown as
/// `\xFF`, as are those four letters.
fn whole(text: &str) -> bool {
    !is_cut(text) && !text.contains("\\x") && !text.contains('\0')
}

/// A row's own values, compared with what its cells showed: every column that was read whole or
/// in part. Not one with a byte that's no letter, which can't be written: whoever looks through
/// what's found sees whether that's the same.
pub(super) fn like(columns: &[Column], row: &Changed) -> String {
    let same = |(column, was): (&Column, &Option<Option<String>>)| {
        let name = D.quote(&column.name);
        match was.as_ref()? {
            None => Some(format!("{name} IS NULL")),
            Some(text) if text.contains("\\x") || text.contains('\0') => None,
            Some(text) => Some(format!("{} = {}", shown(column), D.text_literal(text))),
        }
    };
    let all: Vec<String> = columns.iter().zip(&row.was).filter_map(same).collect();
    if all.is_empty() { "false".to_owned() } else { all.join(" AND ") }
}

/// A column as a cell shows it.
pub(super) fn shown(column: &Column) -> String {
    D.column_preview(column, CELL_CHARS + 1)
}

/// A row by what its table is sorted by, for the server to find the place without reading the
/// rest. `None` where that can't be said.
pub(super) fn near(what: &Together, row: &Changed) -> Option<String> {
    let keys = sayable(what, std::slice::from_ref(row));
    let say = |at: &usize| {
        format!("{} = {}", D.quote(&what.columns[*at].name), value_sql(&what.columns[*at], known(row, *at)))
    };
    (!keys.is_empty()).then(|| keys.iter().map(say).collect::<Vec<_>>().join(" AND "))
}

/// The columns a page reads, and where each row is, for a look at some of them.
pub(super) fn look(what: &Together, which: &str) -> String {
    let columns: Vec<String> = what.columns.iter().map(shown).collect();
    let table: &TableRef = &what.table;
    let all: Vec<String> = ["toString(_part)".to_owned(), "toString(_part_offset)".to_owned()]
        .into_iter()
        .chain(columns)
        .enumerate()
        .map(|(n, column)| format!("{column} AS ottosql_{n}"))
        .collect();
    format!("SELECT {} FROM {} WHERE {which}", all.join(", "), D.qualified(table))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, t: &str) -> Column {
        Column::for_tests(name, t, number_kind(t).is_some())
    }

    fn table(rows: Rows, deletes: bool) -> Together {
        let id = Column { fixed: Some(Fixed::Sorted), ..column("id", "UInt64") };
        let columns = vec![id, column("name", "String"), column("price", "Nullable(Decimal(9, 2))")];
        Together {
            table: TableRef { schema: None, name: "t".into(), is_view: false },
            columns,
            rows,
            deletes,
        }
    }

    /// A row of `id` in a piece, and what it becomes: `None` for one that goes.
    fn row(part: &str, offset: u32, id: &str, to: Option<&[(usize, Option<&str>)]>) -> Changed {
        let values =
            |to: &[(usize, Option<&str>)]| to.iter().map(|(at, v)| (*at, v.map(str::to_owned))).collect();
        Changed {
            name: format!("row {id}"),
            key: vec![KeyPart::Text(part.into()), KeyPart::Text(offset.to_string())],
            was: vec![Some(Some(id.to_owned())), Some(Some("was".into())), Some(None)],
            to: to.map(values),
        }
    }

    fn sql(rows: Vec<Changed>) -> String {
        let made = statement(table(Rows::Old(rows), true));
        assert_eq!(made.preview, format!("{};", made.sql), "what's shown is what's run");
        assert!(made.params.is_empty());
        made.sql
    }

    /// One row's is as anyone would write it. Several share one that goes by where each is.
    #[test]
    fn one_statement_makes_every_change() {
        let one = row("all_1_1_0", 4, "7", Some(&[(1, Some("it's")), (2, None)]));
        assert_eq!(
            sql(vec![one.clone()]),
            "ALTER TABLE `t` UPDATE `name` = 'it''s', `price` = NULL WHERE `id` = 7 \
             AND _part = 'all_1_1_0' AND _part_offset = 4"
        );
        let gone = row("all_1_1_0", 5, "8", None);
        assert_eq!(
            sql(vec![gone.clone()]),
            "DELETE FROM `t` WHERE `id` = 8 AND _part = 'all_1_1_0' AND _part_offset = 5"
        );
        // The same in every one needs no word on which gets what.
        let same = |offset, id| row("all_1_1_0", offset, id, Some(&[(1, Some("x"))]));
        assert_eq!(
            sql(vec![same(1, "2"), same(2, "3")]),
            "ALTER TABLE `t` UPDATE `name` = 'x' WHERE `id` IN (2, 3)\n  AND (_part, _part_offset) IN \
             (('all_1_1_0', 1), ('all_1_1_0', 2))"
        );
        // Those that get the same value are said together, and a value that's said once is once.
        let other = row("all_2_2_0", 0, "9", Some(&[(2, Some("1.5"))]));
        assert_eq!(
            sql(vec![same(1, "2"), one, same(2, "2"), other, gone]),
            "ALTER TABLE `t` UPDATE\n  \
             `name` = multiIf((_part, _part_offset) IN (('all_1_1_0', 1), ('all_1_1_0', 2)), 'x', \
             (_part, _part_offset) = ('all_1_1_0', 4), 'it''s', `name`),\n  \
             `price` = multiIf((_part, _part_offset) = ('all_1_1_0', 4), NULL, \
             (_part, _part_offset) = ('all_2_2_0', 0), '1.5', `price`),\n  \
             _row_exists = multiIf((_part, _part_offset) = ('all_1_1_0', 5), 0, _row_exists)\n\
             WHERE `id` IN (2, 7, 9, 8)\n  AND (_part, _part_offset) IN (('all_1_1_0', 1), ('all_1_1_0', 4), \
             ('all_1_1_0', 2), ('all_2_2_0', 0), ('all_1_1_0', 5))"
        );
    }

    /// A DELETE is refused by a table with its rows in a second order.
    #[test]
    fn a_row_goes_without_a_delete_where_there_can_t_be_one() {
        let gone = statement(table(Rows::Old(vec![row("all_1_1_0", 5, "8", None)]), false)).sql;
        assert_eq!(
            gone,
            "ALTER TABLE `t` UPDATE _row_exists = 0 WHERE `id` = 8 AND _part = 'all_1_1_0' AND _part_offset = 5"
        );
    }

    /// A row that was never read is nowhere: a statement for it changes nothing.
    #[test]
    fn a_row_with_no_address_is_no_row() {
        for key in [vec![], vec![KeyPart::Text("a".into()), KeyPart::Text("1 OR 1".into())]] {
            let lost = Changed { key, ..row("", 0, "8", Some(&[(1, Some("x"))])) };
            assert_eq!(sql(vec![lost]), "ALTER TABLE `t` UPDATE `name` = 'x' WHERE `id` = 8 AND false");
        }
    }

    /// Only what's surely all of a value, as SQL reads it back, is compared with.
    #[test]
    fn what_a_row_is_sorted_by_is_said_where_it_can_be() {
        let mut odd = row("all_1_1_0", 5, "8", Some(&[(1, Some("x"))]));
        for (t, was, said) in [
            ("UInt64", Some("8"), true),
            ("String", Some("a"), true),
            ("String", Some("caf\\xE9"), false),
            ("String", None, false),
            ("Date", Some("2026-12-01"), true),
            // An hour that's there twice when the clocks go back.
            ("DateTime", Some("2026-10-25 02:30:00"), false),
            ("Float64", Some("0.1"), false),
        ] {
            odd.was[0] = Some(was.map(str::to_owned));
            let mut what = table(Rows::Old(vec![odd.clone()]), true);
            what.columns[0].type_name = t.into();
            assert_eq!(statement(what).sql.contains("`id` ="), said, "{t} {was:?}");
        }
    }

    #[test]
    fn new_rows_are_one_insert_with_a_line_for_each() {
        let given =
            |all: &[(usize, Option<&str>)]| all.iter().map(|(at, v)| (*at, v.map(str::to_owned))).collect();
        let rows =
            vec![given(&[(0, Some("1")), (1, Some("a"))]), given(&[(0, Some("2")), (2, None)]), vec![]];
        let what = table(Rows::New(rows.clone()), true);
        let lines = insert_lines(&what);
        assert_eq!(
            lines,
            [
                "INSERT INTO `t` (`id`, `name`, `price`) VALUES\n  (1, 'a', DEFAULT),",
                "  (2, DEFAULT, NULL),",
                "  (DEFAULT, DEFAULT, DEFAULT);",
            ]
        );
        assert_eq!(statement(what).preview, lines.join("\n"));
        let one = statement(table(Rows::New(vec![rows[0].clone()]), true));
        assert_eq!(one.preview, "INSERT INTO `t` (`id`, `name`) VALUES (1, 'a');");
        // One that's all defaults has to name a column.
        let one = statement(table(Rows::New(vec![vec![]]), true));
        assert_eq!(one.preview, "INSERT INTO `t` (`id`) VALUES (DEFAULT);");
    }

    /// Each is written as what reads it takes it exactly: see [`double`] and [`new_sql`].
    #[test]
    fn a_number_is_written_as_its_statement_reads_it() {
        for (t, text, changed, new) in [
            ("UInt64", "8", "8", "8"),
            ("UInt64", "18446744073709551615", "'18446744073709551615'", "'18446744073709551615'"),
            ("Float64", "39.9", "39.9", "'39.9'"),
            ("Nullable(Float64)", "1e300", "1e300", "'1e300'"),
            ("Float64", "nan", "'nan'", "'nan'"),
            ("Float64", "1e999", "'1e999'", "'1e999'"),
            ("Float64", "100000000000000000000000000", "1e26", "'100000000000000000000000000'"),
            ("Float64", "9007199254740993", "9007199254740993", "'9007199254740993'"),
            ("Decimal(9, 2)", "1.14", "'1.14'", "'1.14'"),
            ("IntervalDay", "3", "'3'", "'3'"),
            ("String", "39.9", "'39.9'", "'39.9'"),
        ] {
            let column = column("v", t);
            assert_eq!(value_sql(&column, Some(text)), changed, "{t} {text}");
            assert_eq!(new_sql(&column, Some(text)), new, "{t} {text}");
            assert_eq!([value_sql(&column, None), new_sql(&column, None)], ["NULL", "NULL"]);
        }
    }
}
