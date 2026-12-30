//! What DuckDB won't change of a table, and what it would change to its harm, said before
//! Commit. All of it tried on DuckDB 2.0.1 (26 Dec 2026), most of it by making random changes
//! and opening the file again after each commit as if the computer had stopped there.
//!
//! - **What a table is held by.** While it has an index of its own, or another table's key
//!   points at it, only its defaults and comments change, and only columns that take NULL are
//!   added to it. A trigger holds so the tables that what it does names, and no more than the
//!   name of the one it's on; it goes safely with anything. That another table's holds this one
//!   isn't known here, and is said when DuckDB refuses.
//! - **An index goes in a commit of its own.** Dropped along with a rename of its column or
//!   its table, it leaves a log DuckDB can't read: stopped before that's written into the
//!   file, the file doesn't open again. DuckDB takes such a commit without a word.
//! - **An index isn't built beside changed rows.** DuckDB refuses at best; with a column
//!   added too its engine fails, and every tab on the file with it.
//! - **A table with a foreign key keeps its name.** DuckDB renames it, and the table it points
//!   at goes on asking for the old one: rows can't be deleted from that, and once the file's
//!   been opened again, trying to makes the engine fail.
//!
//! The driver refuses the last three itself too, whatever got past here
//! ([`super::super::duckdb_driver`]).

use super::{Alter, Change, Trouble, mentions};
use crate::db::browse::{Dialect, TableRef};
use crate::db::duckdb_driver::takes_from;
use crate::db::structure::{Check, IndexKind, Structure};
use crate::editor::sql::{self, Kind};

/// What else the commit does to the table.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Beside {
    /// Rows changed, added or deleted.
    pub rows: bool,
    pub renamed: bool,
}

/// "a, b and c", or "a, b or c".
fn list(items: &[String], and: &str) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} {and} {last}", rest.join(", ")),
    }
}

/// The triggers that hold the table as an index would, as what they do names it, and all of
/// its own, which hold its name.
fn triggers(a: &Alter, table: &TableRef, s: &Structure) -> (Vec<String>, Vec<String>) {
    let own: Vec<_> = s.triggers.iter().filter(|t| !a.dropped_triggers.contains(&t.name)).collect();
    let named = |t: &&crate::db::structure::Trigger| format!("the trigger {}", t.name);
    let back = own.iter().copied().filter(|t| mentions(&t.action, &table.name));
    (back.map(|t| named(&t)).collect(), own.iter().map(named).collect())
}

/// The table's own indexes: those that stay, and those the changes drop, as they do one
/// that's changed.
fn indexes(a: &Alter, s: &Structure) -> (Vec<String>, Vec<String>) {
    let own = s.indexes.iter().filter(|i| i.kind == IndexKind::Index).map(|i| i.name.clone());
    let (going, staying): (Vec<_>, Vec<_>) = own.partition(|name| a.dropped_indexes.contains(name));
    let named = |names: Vec<String>| names.into_iter().map(|name| format!("the index {name}")).collect();
    (named(staying), named(going))
}

/// The other tables with a key pointing at this one, as the tables list names them.
fn pointing(table: &TableRef, s: &Structure) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for r in s.referenced_by.iter().filter(|r| r.table != *table) {
        if !found.contains(&r.label) {
            found.push(r.label.clone());
        }
    }
    found
}

/// What the changes do that DuckDB does only to a table nothing holds, in words, and the
/// first of them.
fn held_changes(a: &Alter) -> Option<(String, Change)> {
    let gone = |c: &String| a.dropped.contains(c);
    let mut did: Vec<(&str, Change)> = Vec::new();
    if let Some(c) = a.renamed.keys().find(|c| !gone(c)) {
        did.push(("rename a column", Change::Renamed(c.clone())));
    }
    if let Some(c) = a.retyped.keys().find(|c| !gone(c)) {
        did.push(("change a column's type", Change::Retyped(c.clone())));
    }
    if let Some(c) = a.nullable.keys().find(|c| !gone(c)) {
        did.push(("change whether a column takes NULL", Change::Nullable(c.clone())));
    }
    if let Some(c) = a.dropped.first() {
        did.push(("drop a column", Change::Dropped(c.clone())));
    }
    if let Some(c) = a.added.iter().find(|c| !c.nullable) {
        did.push(("add a NOT NULL column", Change::Added(c.id)));
    }
    let first = did.first()?.1.clone();
    let what: Vec<String> = did.into_iter().map(|(what, _)| what.to_owned()).collect();
    Some((list(&what, "or"), first))
}

/// What stops the changes staged on a table that exists.
pub fn troubles(a: &Alter, table: &TableRef, s: &Structure, beside: Beside) -> Vec<Trouble> {
    let mut out = Vec::new();
    if a.create.is_some() {
        return out;
    }
    let mut stop = |text: String, change: Option<Change>| out.push(Trouble { block: true, text, change });
    let (mut staying, going) = indexes(a, s);
    staying.extend(triggers(a, table, s).0);
    if let Some((what, first)) = held_changes(a) {
        let first = Some(first);
        let pointing = pointing(table, s);
        if !pointing.is_empty() {
            let has = if pointing.len() == 1 { "has" } else { "have" };
            stop(
                format!(
                    "DuckDB won't {what} in a table another one points at, and {} {has} a foreign key to it.",
                    list(&pointing, "and")
                ),
                first.clone(),
            );
        }
        if !staying.is_empty() {
            stop(
                format!(
                    "DuckDB won't {what} while the table has {}. Drop {} first and commit that, \
                     then change the column.",
                    list(&staying, "and"),
                    if staying.len() == 1 { "it" } else { "them" }
                ),
                first.clone(),
            );
        }
        if !going.is_empty() {
            stop(
                format!(
                    "DuckDB can't safely drop {} and {what} in one commit. Commit the drop on its own first.",
                    list(&going, "and")
                ),
                first,
            );
        }
    }
    if beside.renamed {
        // The rename runs last, after an index is built or dropped.
        if let Some(change) = a
            .new_indexes
            .first()
            .map(|i| Change::NewIndex(i.id))
            .or_else(|| a.dropped_indexes.first().map(|i| Change::DroppedIndex(i.clone())))
        {
            stop(
                "DuckDB can't rename the table in the same commit as this. Commit one, then the other."
                    .to_owned(),
                Some(change),
            );
        }
    }
    if beside.rows {
        // It checks NOT NULL by building the table's keys again.
        let what = a.new_indexes.first().map(|i| ("build an index", Change::NewIndex(i.id))).or_else(|| {
            let strict =
                |(c, allows): (&String, &bool)| (!allows && !a.dropped.contains(c)).then(|| c.clone());
            a.nullable.iter().find_map(strict).map(|c| ("make a column NOT NULL", Change::Nullable(c)))
        });
        if let Some((what, change)) = what {
            stop(
                format!(
                    "DuckDB can't {what} in the same commit as changed rows of the table. Commit one, then \
                     the other."
                ),
                Some(change),
            );
        }
    }
    for (text, change) in columns(a, s) {
        stop(text, Some(change));
    }
    out
}

/// What stops a change to a column that a key or a check is on, none of which DuckDB can
/// drop, nor change.
fn columns(a: &Alter, s: &Structure) -> Vec<(String, Change)> {
    let mut out = Vec::new();
    let in_key = |c: &String, kinds: &[IndexKind]| {
        s.indexes.iter().any(|i| kinds.contains(&i.kind) && i.covers.contains(c))
    };
    let keys = [IndexKind::PrimaryKey, IndexKind::UniqueKey];
    let checked = |c: &String| s.checks.iter().any(|k| mentions(&k.expression, c));
    let in_foreign = |c: &String| s.foreign_keys.iter().any(|k| k.columns.contains(c));
    let what_of = |c: &String| {
        if in_key(c, &[IndexKind::PrimaryKey]) {
            Some("the primary key")
        } else if in_key(c, &keys) {
            Some("a unique key")
        } else if in_foreign(c) {
            Some("a foreign key")
        } else {
            None
        }
    };
    for c in &a.dropped {
        let change = Change::Dropped(c.clone());
        // One on this column alone goes with it.
        let others = |k: &Check| s.columns.iter().any(|x| x.name != *c && mentions(&k.expression, &x.name));
        let shared = s.checks.iter().any(|k| mentions(&k.expression, c) && others(k));
        if let Some(what) = what_of(c).or(shared.then_some("a check with another column")) {
            out.push((format!("{c} is in {what}, which DuckDB can't drop, so it has to stay."), change));
            continue;
        }
        let after = s.columns.iter().skip_while(|x| x.name != *c).skip(1);
        if let Some(keyed) = after.map(|x| &x.name).find(|x| what_of(x).is_some()) {
            out.push((
                format!(
                    "DuckDB can't drop a column that comes before one in a key: {c} is before {keyed}, which \
                     is in {}.",
                    what_of(keyed).unwrap_or_default()
                ),
                change,
            ));
        }
    }
    for c in a.live_renames().into_keys().filter(|c| in_foreign(c)) {
        out.push((
            format!("{c} is in a foreign key, and DuckDB can't rename a column that is."),
            Change::Renamed(c),
        ));
    }
    for c in a.retyped.keys().filter(|c| !a.dropped.contains(*c)) {
        if let Some(what) = what_of(c).or(checked(c).then_some("a check")) {
            out.push((
                format!("{c} is in {what}, and DuckDB can't change the type of a column that is."),
                Change::Retyped(c.clone()),
            ));
        }
    }
    let generated = |c: &&String| s.columns.iter().any(|x| x.name == **c && x.automatic.is_some());
    let worked_out =
        |c: &String| format!("DuckDB works {c} out itself: it can be renamed or dropped, but not changed.");
    out.extend(a.retyped.keys().filter(generated).map(|c| (worked_out(c), Change::Retyped(c.clone()))));
    out.extend(a.nullable.keys().filter(generated).map(|c| (worked_out(c), Change::Nullable(c.clone()))));
    out
}

/// Why a table can't be renamed, with what's staged on it already; `None` when it can.
pub fn rename_stopped(a: Option<&Alter>, table: &TableRef, label: &str, s: &Structure) -> Option<String> {
    let none = Alter::default();
    let a = a.unwrap_or(&none);
    if !s.foreign_keys.is_empty() {
        let to: Vec<String> = s.foreign_keys.iter().map(|k| k.target_label.clone()).collect();
        return Some(format!(
            "{label} has a foreign key to {}. DuckDB would rename it, but then {} fails, so {label} has to keep \
             its name.",
            list(&to, "and"),
            if to.len() == 1 { "that table" } else { "each of those" }
        ));
    }
    let pointing = pointing(table, s);
    if !pointing.is_empty() {
        let has = if pointing.len() == 1 { "has" } else { "have" };
        return Some(format!(
            "{} {has} a key pointing at it, and DuckDB won't rename a table a key points at.",
            list(&pointing, "and")
        ));
    }
    let (mut staying, going) = indexes(a, s);
    staying.extend(triggers(a, table, s).1);
    if !staying.is_empty() {
        return Some(format!(
            "DuckDB won't rename a table while it has {}. Drop {} first and commit that, then rename it.",
            list(&staying, "and"),
            if staying.len() == 1 { "it" } else { "them" }
        ));
    }
    if !going.is_empty() || !a.new_indexes.is_empty() {
        let staged = if going.is_empty() { "its new index".to_owned() } else { list(&going, "and") };
        return Some(format!(
            "DuckDB can't rename it in the same commit as the change staged to {staged}. Commit that first."
        ));
    }
    None
}

/// A type by the one name DuckDB gives it: a foreign key's two sides have to have the same.
pub(super) fn type_named(type_name: &str) -> String {
    let t = type_name.trim().to_ascii_uppercase();
    let (base, rest) = match t.find('(') {
        Some(at) => (t[..at].trim_end().to_owned(), t[at..].replace(' ', "")),
        None => (t, String::new()),
    };
    let base = match base.as_str() {
        "INT" | "INT4" | "INT32" | "SIGNED" => "INTEGER",
        "INT8" | "INT64" | "LONG" => "BIGINT",
        "INT2" | "INT16" | "SHORT" => "SMALLINT",
        "INT1" => "TINYINT",
        "INT128" => "HUGEINT",
        "FLOAT8" => "DOUBLE",
        "FLOAT4" | "REAL" => "FLOAT",
        "NUMERIC" | "DEC" => "DECIMAL",
        // Its length is forgotten.
        "VARCHAR" | "TEXT" | "STRING" | "CHAR" | "BPCHAR" | "NVARCHAR" => return "VARCHAR".to_owned(),
        other => other,
    };
    match (base, rest.as_str()) {
        // What it takes one that says nothing for.
        ("DECIMAL", "") => "DECIMAL(18,3)".to_owned(),
        _ => format!("{base}{rest}"),
    }
}

/// A text type's length, which DuckDB takes no notice of.
pub(super) fn ignored_length(type_name: &str) -> Option<String> {
    let t = type_name.trim();
    (t.ends_with(')') && t.contains('(') && type_named(t) == "VARCHAR").then(|| t.to_owned())
}

/// The sequence a new table's column is numbered from, as PostgreSQL would name it.
pub(super) fn sequence_for(table: &TableRef, column: &str) -> TableRef {
    TableRef { name: format!("{}_{column}_seq", table.name), ..table.clone() }
}

/// A default that takes the next number from a sequence.
pub(super) fn next_from(sequence: &TableRef, write: &dyn Fn(&str) -> String) -> String {
    let name = super::table_written(Dialect::Duckdb, sequence, write);
    format!("nextval('{}')", name.replace('\'', "''"))
}

/// The sequences a table's columns are numbered from that are named after it, as one made with
/// a table here is. They stay when it goes, unless they're dropped too.
pub fn own_sequences(table: &TableRef, s: &Structure) -> Vec<TableRef> {
    let schema = table.schema.as_deref().or(Dialect::Duckdb.home_schema()).unwrap_or_default();
    s.columns
        .iter()
        .filter_map(|c| {
            let sequence = sequence_for(table, &c.name);
            takes_from(c.default.as_deref()?, schema, &sequence.name).then_some(sequence)
        })
        .collect()
}

/// Whether a default is a value as it stands, and not one worked out: what's asked of the
/// database to see if it fits a new type.
pub(super) fn is_plain(default: &str) -> bool {
    let tokens = sql::tokens(default, Dialect::Duckdb);
    let said: Vec<_> = tokens.iter().filter(|t| super::significant(t)).collect();
    matches!(said.as_slice(), [t] if matches!(t.kind, Kind::Str | Kind::Number))
}

/// The query that says how many values a new type changes, and one of them: the values there
/// are, how many read differently, and an example. A value that doesn't convert fails it.
pub(super) fn type_probe(column: &str, from: &str, to: &str, table: &str) -> String {
    let text = |sql: &str| format!("CAST({sql} AS VARCHAR)");
    let new = format!("CAST({column} AS {to})");
    let (floats, numbers) = (
        |t: &str| matches!(type_named(t).as_str(), "DOUBLE" | "FLOAT"),
        |t: &str| matches!(super::kind_of(t), super::TypeKind::Int | super::TypeKind::Number),
    );
    let differs = match (numbers(from) && numbers(to), floats(from)) {
        (false, _) => format!("{} IS DISTINCT FROM {}", text(&new), text(column)),
        // A FLOAT's 0.1 is 0.10000000149011612 as a DOUBLE, though it's the same number: what
        // it reads as is what's compared, as a number, for 2.0 and 2.
        (true, true) => {
            format!("CAST({} AS DOUBLE) IS DISTINCT FROM CAST({} AS DOUBLE)", text(&new), text(column))
        }
        // Back to what it was: a whole number of more digits than a DOUBLE has comes back
        // another one.
        (true, false) => format!("TRY_CAST({new} AS {from}) IS DISTINCT FROM {column}"),
    };
    format!(
        "SELECT count({column}), count(*) FILTER (WHERE {differs}), \
         min({} || ' → ' || {}) FILTER (WHERE {differs}), 0, NULL FROM {table}",
        text(column),
        text(&new)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_type_has_one_name() {
        for (typed, name) in [
            ("int", "INTEGER"),
            ("Int4", "INTEGER"),
            ("int8", "BIGINT"),
            ("real", "FLOAT"),
            ("float8", "DOUBLE"),
            ("text", "VARCHAR"),
            ("varchar(20)", "VARCHAR"),
            ("numeric", "DECIMAL(18,3)"),
            ("decimal( 10, 2 )", "DECIMAL(10,2)"),
            ("numeric (10,2)", "DECIMAL(10,2)"),
            ("uuid", "UUID"),
            ("timestamp with time zone", "TIMESTAMP WITH TIME ZONE"),
        ] {
            assert_eq!(type_named(typed), name, "{typed}");
        }
        assert_eq!(ignored_length(" varchar(20) ").as_deref(), Some("varchar(20)"));
        for kept in ["varchar", "decimal(10,2)", "text"] {
            assert_eq!(ignored_length(kept), None, "{kept}");
        }
    }

    /// Only a value that stands by itself is asked about: anything else would be run.
    #[test]
    fn a_plain_default_is_one_value() {
        for plain in ["'none'", "5", "2.5", " 'it''s' "] {
            assert!(is_plain(plain), "{plain}");
        }
        for worked_out in ["now()", "nextval('a')", "1 + 1", "'a' || 'b'", "NULL", "", "-- 5"] {
            assert!(!is_plain(worked_out), "{worked_out}");
        }
    }

    /// A sequence's name is a name inside a text: quoted as the one, then as the other.
    #[test]
    fn a_sequence_is_named_inside_a_text() {
        let table = |schema: &str, name: &str| TableRef {
            schema: Some(schema.into()),
            name: name.into(),
            is_view: false,
        };
        let quote = |n: &str| Dialect::Duckdb.quote(n);
        let of = |t: &TableRef| next_from(&sequence_for(t, "id"), &quote);
        assert_eq!(of(&table("main", "bills")), r#"nextval('"main"."bills_id_seq"')"#);
        assert_eq!(of(&table("it's", r#"a"b"#)), r#"nextval('"it''s"."a""b_id_seq"')"#);
    }
}
