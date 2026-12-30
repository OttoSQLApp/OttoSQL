//! What a DuckDB file says about itself, from DuckDB's own functions (`duckdb_tables()`
//! and the like). Each answer is read in one read-only transaction, so its parts agree.
//!
//! DuckDB keeps a table's whole CREATE TABLE, on one line; it's shown as DuckDB has it,
//! only laid out ([`laid_out`]), as some of what's in it, such as a collation, is said
//! nowhere else.

use std::collections::HashMap;

use duckdb::types::Value;
use futures_util::future::BoxFuture;

use super::DuckDriver;
use super::engine::Conn;
use super::read::{Trouble, as_name, parts};
use crate::db::Failure;
use crate::db::browse::{Column, RowKey, TableInfo, TableRef, column};
use crate::db::catalog::{CardColumns, Catalog, ColumnsAndKey, EveryColumn, Numbering};
use crate::db::check::Details;
use crate::db::dialect::{Dialect, short_enums};
use crate::db::relations::CardColumn;
use crate::db::routines::{
    Argument, ColumnUse, Kind, Object, Returns, Routine, Sequence, duckdb_call, gone, grouped,
};
use crate::db::structure::{
    Check, ColumnDef, Ddl, Dependent, ForeignKey, Index, IndexKind, Item, Reference, Structure, Trigger,
    literal, names_used, one_line, unwrapped,
};
use crate::db::write::Toll;
use crate::editor::sql::{self, Kind as Part, Token};

/// Where a table is unless it's put elsewhere, which its name then goes without.
const HOME: &str = "main";
const D: Dialect = Dialect::Duckdb;

impl Catalog for DuckDriver {
    fn tables(&self) -> BoxFuture<'_, Result<Vec<TableInfo>, Failure>> {
        self.told(tables)
    }

    /// A file is its one database.
    fn databases(&self) -> BoxFuture<'_, Result<Vec<String>, Failure>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn columns_and_key<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<ColumnsAndKey, Failure>> {
        let table = table.clone();
        self.told(move |conn| columns_and_key(conn, &table))
    }

    fn structure<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<Structure, Failure>> {
        let table = table.clone();
        self.told(move |conn| structure(conn, &table))
    }

    fn numbering<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<Numbering, Failure>> {
        let table = table.clone();
        self.told(move |conn| numbering(conn, &table))
    }

    fn routines(&self) -> BoxFuture<'_, Result<Vec<Object>, Failure>> {
        self.told(routines)
    }

    fn routine<'a>(&'a self, object: &'a Object) -> BoxFuture<'a, Result<Routine, Failure>> {
        let object = object.clone();
        self.told(move |conn| routine(conn, &object))
    }

    fn sequence<'a>(&'a self, object: &'a Object) -> BoxFuture<'a, Result<Sequence, Failure>> {
        let object = object.clone();
        self.told(move |conn| sequence(conn, &object))
    }

    /// Each is found by its key.
    fn toll<'a>(&'a self, _: &'a TableRef, _: &'a [RowKey]) -> BoxFuture<'a, Result<Toll, Failure>> {
        Box::pin(async { Ok(Toll::default()) })
    }

    fn card_columns<'a>(&'a self, tables: &'a [TableRef]) -> BoxFuture<'a, Result<CardColumns, Failure>> {
        let tables = tables.to_vec();
        self.told(move |conn| card_columns(conn, &tables))
    }

    fn every_column(&self) -> BoxFuture<'_, Result<EveryColumn, Failure>> {
        self.told(every_column)
    }

    fn server_version(&self) -> BoxFuture<'_, Result<String, Failure>> {
        self.told(server_version)
    }

    fn schema_details(&self) -> BoxFuture<'_, Result<Details, Failure>> {
        self.told(schema_details)
    }

    fn schema_mark(&self) -> BoxFuture<'_, Result<String, Failure>> {
        self.told(|conn| first(conn, SCHEMA_MARK))
    }
}

impl DuckDriver {
    /// What `read` finds, all of it as the file is at one moment.
    fn told<'a, T: Send + 'static>(
        &'a self,
        read: impl FnOnce(&Conn) -> Result<T, Trouble> + Send + 'static,
    ) -> BoxFuture<'a, Result<T, Failure>> {
        Box::pin(async move { self.work(None, true, read).await.map_err(Trouble::into_failure) })
    }
}

// ---- Rows as DuckDB gives them -----------------------------------------------

/// A row, each value as text; a list comes as JSON.
struct Told(Vec<Option<String>>);

impl Told {
    fn maybe(&mut self, at: usize) -> Option<String> {
        self.0.get_mut(at).and_then(Option::take)
    }

    fn text(&mut self, at: usize) -> String {
        self.maybe(at).unwrap_or_default()
    }

    fn yes(&mut self, at: usize) -> bool {
        self.maybe(at).as_deref() == Some("true")
    }

    fn number(&mut self, at: usize) -> Option<i64> {
        self.maybe(at)?.parse().ok()
    }

    fn list(&mut self, at: usize) -> Vec<Option<String>> {
        self.maybe(at).and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default()
    }

    fn names(&mut self, at: usize) -> Vec<String> {
        self.list(at).into_iter().map(Option::unwrap_or_default).collect()
    }
}

fn ask(conn: &Conn, sql: &str, params: &[&str]) -> Result<Vec<Told>, Trouble> {
    let params: Vec<Value> = params.iter().map(|p| Value::Text((*p).to_owned())).collect();
    Ok(conn.all(sql, &params)?.into_iter().map(Told).collect())
}

fn first(conn: &Conn, sql: &str) -> Result<String, Trouble> {
    Ok(ask(conn, sql, &[])?.first_mut().map(|row| row.text(0)).unwrap_or_default())
}

fn schema_of(table: &TableRef) -> &str {
    table.schema.as_deref().unwrap_or(HOME)
}

fn label(schema: &str, name: &str) -> String {
    if schema == HOME { name.to_owned() } else { format!("{schema}.{name}") }
}

/// A name as DuckDB writes it in SQL: bare where it can be, without its home schema.
fn written(schema: &str, name: &str) -> String {
    if schema == HOME {
        D.identifier(name)
    } else {
        format!("{}.{}", D.identifier(schema), D.identifier(name))
    }
}

// ---- Tables ------------------------------------------------------------------

const TABLES: &str = "\
    SELECT schema_name, table_name, false, estimated_size FROM duckdb_tables() \
    WHERE database_name = current_database() AND NOT internal \
    UNION ALL \
    SELECT schema_name, view_name, true, NULL FROM duckdb_views() \
    WHERE database_name = current_database() AND NOT internal \
    ORDER BY schema_name <> 'main', schema_name, table_name";

pub(super) fn tables(conn: &Conn) -> Result<Vec<TableInfo>, Trouble> {
    let rows = ask(conn, TABLES, &[])?;
    Ok(rows
        .into_iter()
        .map(|mut row| {
            let (schema, name) = (row.text(0), row.text(1));
            TableInfo {
                label: label(&schema, &name),
                table: TableRef { schema: Some(schema), name, is_view: row.yes(2) },
                estimated_rows: row.number(3).and_then(|n| u64::try_from(n).ok()),
                materialized: false,
                dictionary: false,
                partition_of: None,
            }
        })
        .collect())
}

// ---- A table's columns and key -----------------------------------------------

const COLUMNS: &str = "\
    SELECT column_name, data_type, is_nullable, column_default, is_generated, comment FROM duckdb_columns() \
    WHERE database_name = current_database() AND schema_name = $1 AND table_name = $2 ORDER BY column_index";

const KEY: &str = "\
    SELECT CAST(to_json(constraint_column_names) AS VARCHAR) FROM duckdb_constraints() \
    WHERE database_name = current_database() AND schema_name = $1 AND table_name = $2 \
      AND constraint_type = 'PRIMARY KEY'";

/// Every table has a column, so one without any isn't there.
fn no_such(table: &TableRef) -> Trouble {
    let name = label(schema_of(table), &table.name);
    Failure::new(format!("{name} isn't there any more"), "Refresh (⌘R) reads the list again.").into()
}

fn columns_and_key(conn: &Conn, table: &TableRef) -> Result<ColumnsAndKey, Trouble> {
    let at = [schema_of(table), &table.name];
    let columns: Vec<Column> = ask(conn, COLUMNS, &at)?
        .into_iter()
        .map(|mut row| {
            let generated = row.yes(4);
            Column { generated, ..column(row.text(0), row.text(1), false) }
        })
        .collect();
    if columns.is_empty() {
        return Err(no_such(table));
    }
    let key = ask(conn, KEY, &at)?.first_mut().map(|row| row.names(0)).unwrap_or_default();
    let key: Vec<(String, String)> = key
        .into_iter()
        .filter_map(|name| columns.iter().find(|c| c.name == name))
        .map(|c| (c.name.clone(), c.type_name.clone()))
        .collect();
    // A row's address, unless a column goes by its name.
    let named = columns.iter().any(|c| c.name.eq_ignore_ascii_case("rowid"));
    let apart = if table.is_view || named || !key.is_empty() { Vec::new() } else { vec!["rowid".to_owned()] };
    // It never sorts from an index.
    Ok(ColumnsAndKey {
        columns,
        key,
        order: Vec::new(),
        apart,
        indexes: Vec::new(),
        fixed: None,
        no_delete: false,
    })
}

const SEQUENCES: &str = "\
    SELECT schema_name, sequence_name, sql FROM duckdb_sequences() \
    WHERE database_name = current_database() AND NOT temporary ORDER BY schema_name, sequence_name";

/// The sequences a table's defaults take from. DuckDB's own CREATE SEQUENCE starts one at its
/// next number, so there's nothing to set once the rows are in.
fn numbering(conn: &Conn, table: &TableRef) -> Result<Numbering, Trouble> {
    let columns = ask(conn, COLUMNS, &[schema_of(table), &table.name])?;
    let defaults: Vec<String> = columns.into_iter().filter_map(|mut row| row.maybe(3)).collect();
    let mut make = Vec::new();
    for mut row in ask(conn, SEQUENCES, &[])? {
        let (schema, name, create) = (row.text(0), row.text(1), row.text(2));
        if defaults.iter().any(|default| takes_from(default, &schema, &name)) {
            // Another table's file may have made it.
            make.push(create.replacen("CREATE SEQUENCE ", "CREATE SEQUENCE IF NOT EXISTS ", 1));
        }
    }
    Ok(Numbering { make, go_on: Vec::new() })
}

// ---- A table's structure -----------------------------------------------------

const RELATION: &str = "\
    SELECT sql, comment FROM duckdb_tables() \
    WHERE database_name = current_database() AND schema_name = $1 AND table_name = $2 \
    UNION ALL \
    SELECT sql, comment FROM duckdb_views() \
    WHERE database_name = current_database() AND schema_name = $1 AND view_name = $2";

const CONSTRAINTS: &str = "\
    SELECT constraint_type, constraint_text, expression, CAST(to_json(constraint_column_names) AS VARCHAR), \
           constraint_name, CAST(to_json(referenced_column_names) AS VARCHAR) \
    FROM duckdb_constraints() \
    WHERE database_name = current_database() AND schema_name = $1 AND table_name = $2 \
      AND constraint_type <> 'NOT NULL' \
    ORDER BY constraint_index";

const INDEXES: &str = "\
    SELECT index_name, is_unique, sql FROM duckdb_indexes() \
    WHERE database_name = current_database() AND schema_name = $1 AND table_name = $2 ORDER BY index_name";

const TRIGGERS: &str = "\
    SELECT trigger_name, action_timing, event_manipulation, CAST(to_json(columns) AS VARCHAR), for_each, sql \
    FROM duckdb_triggers() \
    WHERE database_name = current_database() AND schema_name = $1 AND table_name = $2 ORDER BY trigger_name";

/// The keys that point at tables of this name, in any schema: which one, only their
/// text says.
const POINTING: &str = "\
    SELECT schema_name, table_name, constraint_text, CAST(to_json(constraint_column_names) AS VARCHAR), \
           CAST(to_json(referenced_column_names) AS VARCHAR) \
    FROM duckdb_constraints() \
    WHERE database_name = current_database() AND constraint_type = 'FOREIGN KEY' AND referenced_table = $1 \
    ORDER BY schema_name, table_name, constraint_index";

const VIEWS: &str = "\
    SELECT schema_name, view_name, sql FROM duckdb_views() \
    WHERE database_name = current_database() AND NOT internal ORDER BY schema_name, view_name";

fn structure(conn: &Conn, table: &TableRef) -> Result<Structure, Trouble> {
    let schema = schema_of(table);
    let at = [schema, table.name.as_str()];
    let relation = ask(conn, RELATION, &at)?.into_iter().next();
    let (create, comment) = relation.map(|mut r| (r.text(0), r.maybe(1))).ok_or_else(|| no_such(table))?;
    let key = ask(conn, KEY, &at)?.first_mut().map(|row| row.names(0)).unwrap_or_default();
    let columns: Vec<ColumnDef> = ask(conn, COLUMNS, &at)?
        .into_iter()
        .map(|mut row| {
            let (name, generated) = (row.text(0), row.yes(4));
            ColumnDef {
                primary_key: key.contains(&name),
                name,
                type_name: row.text(1),
                nullable: row.yes(2),
                default: row.maybe(3).filter(|_| !generated),
                automatic: generated.then_some("generated"),
                comment: row.maybe(5),
            }
        })
        .collect();
    let mut s = Structure {
        columns,
        source: "as DuckDB writes it",
        server: "DuckDB",
        is_view: table.is_view,
        ..Structure::default()
    };
    let relation = written(schema, &table.name);
    let mut ddl = Ddl::default();

    let own_triggers = ask(conn, TRIGGERS, &at)?;
    s.triggers = own_triggers.into_iter().map(|row| trigger(row, &s.columns)).collect();
    if table.is_view {
        let (head, query) = after_as(&create);
        ddl.add(head, &[]);
        ddl.add(query, &[]);
    } else {
        // What each constraint is, by its text, which is how the CREATE TABLE has it.
        let mut items: Vec<(String, Item)> = Vec::new();
        for mut row in ask(conn, CONSTRAINTS, &at)? {
            let (kind, text, names) = (row.text(0), row.text(1), row.names(3));
            let item = match kind.as_str() {
                "PRIMARY KEY" | "UNIQUE" => {
                    let primary = kind == "PRIMARY KEY";
                    let quoted: Vec<String> = names.iter().map(|n| D.identifier(n)).collect();
                    s.indexes.push(Index {
                        name: row.text(4),
                        columns: quoted.join(", "),
                        covers: names,
                        unique: true,
                        kind: if primary { IndexKind::PrimaryKey } else { IndexKind::UniqueKey },
                        method: None,
                        definition: None,
                        condition: None,
                    });
                    Item::Index(s.indexes.len() - 1)
                }
                "CHECK" => {
                    let column = if let [only] = names.as_slice() { Some(only.clone()) } else { None };
                    let expression = row.maybe(2).unwrap_or_else(|| text.clone());
                    // DuckDB forgets a check's name, and a key's, even one it was given.
                    s.checks.push(Check { name: None, expression, column, in_column: false });
                    Item::Check(s.checks.len() - 1)
                }
                _ => {
                    let (to_schema, to) = points_at(&text);
                    s.foreign_keys.push(ForeignKey {
                        name: None,
                        columns: names,
                        target_label: label(&to_schema, &to),
                        target: TableRef { schema: Some(to_schema), name: to, is_view: false },
                        target_columns: row.names(5),
                        // The only thing it does.
                        on_update: "NO ACTION".to_owned(),
                        on_delete: "NO ACTION".to_owned(),
                    });
                    Item::ForeignKey(s.foreign_keys.len() - 1)
                }
            };
            items.push((text, item));
        }
        let mut own = Vec::new();
        for mut row in ask(conn, INDEXES, &at)? {
            let (name, unique, def) = (row.text(0), row.yes(1), row.text(2));
            let (columns, covers) = index_columns(&def);
            own.push(s.indexes.len());
            s.indexes.push(Index {
                name,
                columns,
                covers,
                unique,
                kind: IndexKind::Index,
                method: None,
                definition: Some(def.trim_end().trim_end_matches(';').to_owned()),
                condition: None,
            });
        }
        for (line, defines) in laid_out(&create, &s, &items) {
            ddl.add(&line, &defines);
        }
        if !own.is_empty() {
            ddl.gap();
        }
        for i in own {
            let def = s.indexes[i].definition.clone().unwrap_or_default();
            ddl.add(&format!("{def};"), &[Item::Index(i)]);
        }

        let pointing = ask(conn, POINTING, &[&table.name])?;
        s.referenced_by = pointing
            .into_iter()
            .filter_map(|mut row| {
                let (from_schema, from, text) = (row.text(0), row.text(1), row.text(2));
                (points_at(&text).0 == schema).then(|| Reference {
                    name: None,
                    label: label(&from_schema, &from),
                    table: TableRef { schema: Some(from_schema), name: from, is_view: false },
                    columns: row.names(3),
                    refers_to: row.names(4),
                    on_delete: "NO ACTION".to_owned(),
                })
            })
            .collect();
    }
    for mut row in ask(conn, VIEWS, &[])? {
        let (view_schema, view, def) = (row.text(0), row.text(1), row.text(2));
        let itself = view_schema == schema && view == table.name;
        if itself || !names(&def, schema, &table.name) {
            continue;
        }
        s.views.push(Dependent {
            name: D.in_schema(Some(&view_schema), &view),
            label: label(&view_schema, &view),
            uses: names_used(&def, D, &s.columns),
            definition: def.trim_end().trim_end_matches(';').to_owned(),
            materialized: false,
            into: None,
        });
    }

    let what = if s.is_view { "VIEW" } else { "TABLE" };
    let comments: Vec<(String, Vec<Item>)> = comment
        .iter()
        .map(|c| (format!("COMMENT ON {what} {relation} IS {};", literal(c)), Vec::new()))
        .chain(s.columns.iter().enumerate().filter_map(|(i, c)| {
            let (name, comment) = (D.identifier(&c.name), literal(c.comment.as_ref()?));
            Some((format!("COMMENT ON COLUMN {relation}.{name} IS {comment};"), vec![Item::Column(i)]))
        }))
        .collect();
    if !comments.is_empty() {
        ddl.gap();
    }
    for (line, defines) in comments {
        ddl.add(&line, &defines);
    }
    if !s.triggers.is_empty() {
        ddl.gap();
    }
    for (i, t) in s.triggers.iter().enumerate() {
        ddl.add(&format!("{};", t.definition), &[Item::Trigger(i)]);
    }
    (s.ddl, s.lines) = ddl.finish();
    Ok(s)
}

fn trigger(mut row: Told, columns: &[ColumnDef]) -> Trigger {
    let (name, timing, event, of) = (row.text(0), row.text(1), row.text(2), row.names(3));
    let (each, def) = (row.text(4), row.text(5));
    let def = def.trim_end().trim_end_matches(';').to_owned();
    // "… FOR EACH STATEMENT UPDATE …": what it does comes after.
    let action = def.split_once(&format!(" FOR EACH {each} ")).map_or(def.as_str(), |(_, action)| action);
    Trigger {
        name,
        timing,
        events: if of.is_empty() { event } else { format!("{event} OF {}", of.join(", ")) },
        each_row: each.eq_ignore_ascii_case("ROW"),
        action: one_line(action),
        function: None,
        enabled: true,
        uses: names_used(&def, D, columns),
        definition: def,
    }
}

// ---- Reading DuckDB's own SQL ------------------------------------------------

/// A name without its quotes.
fn unquoted(name: &str) -> String {
    let kind = if name.starts_with('"') { Part::Quoted } else { Part::Word };
    as_name(name, kind).unwrap_or_default()
}

/// "CREATE VIEW v AS" and the query after it.
fn after_as(create: &str) -> (&str, &str) {
    let mut depth = 0;
    for t in parts(create) {
        match &create[t.range.clone()] {
            "(" => depth += 1,
            ")" => depth -= 1,
            word if depth == 0 && word.eq_ignore_ascii_case("AS") => {
                return (&create[..t.range.end], create[t.range.end..].trim());
            }
            _ => {}
        }
    }
    (create, "")
}

/// The first brackets in `sql` from the word `after` on, or from its start: what's before
/// them, each thing between their commas, and what's after.
fn bracketed<'a>(sql: &'a str, after: Option<&str>) -> Option<(&'a str, Vec<&'a str>, &'a str)> {
    let parts = parts(sql);
    let text = |t: &Token| &sql[t.range.clone()];
    let from = match after {
        Some(word) => parts.iter().position(|t| text(t).eq_ignore_ascii_case(word))?,
        None => 0,
    };
    let open = from + parts[from..].iter().position(|t| text(t) == "(")?;
    let mut depth = 0;
    let mut start = parts[open].range.end;
    let mut found = Vec::new();
    for t in &parts[open..] {
        match text(t) {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth -= 1;
                if depth == 0 {
                    found.push(sql[start..t.range.start].trim());
                    return Some((sql[..parts[open].range.start].trim_end(), found, &sql[t.range.end..]));
                }
            }
            "," if depth == 1 => {
                found.push(sql[start..t.range.start].trim());
                start = t.range.end;
            }
            _ => {}
        }
    }
    None
}

/// A CREATE TABLE as DuckDB keeps it, a line for each column and constraint, with what each
/// line defines: its columns come first, in order, and a constraint is known by its text.
fn laid_out(create: &str, s: &Structure, constraints: &[(String, Item)]) -> Vec<(String, Vec<Item>)> {
    let Some((head, inside, rest)) = bracketed(create, None).filter(|(_, i, _)| i.len() >= s.columns.len())
    else {
        return vec![(create.to_owned(), Vec::new())];
    };
    let mut lines = vec![(format!("{head} ("), Vec::new())];
    let last = inside.len().saturating_sub(1);
    // The columns of an item, when it's one a lone column carries in its own line.
    let alone = |item: &Item| match item {
        Item::Index(i) if s.indexes[*i].covers.len() == 1 => Some(&s.indexes[*i].covers[0]),
        Item::ForeignKey(i) if s.foreign_keys[*i].columns.len() == 1 => Some(&s.foreign_keys[*i].columns[0]),
        Item::Check(i) => s.checks[*i].column.as_ref(),
        _ => None,
    };
    let mut told: Vec<Item> = Vec::new();
    let as_lines: Vec<(usize, Vec<Item>)> = inside
        .iter()
        .enumerate()
        .skip(s.columns.len())
        .map(|(at, text)| {
            let item = constraints
                .iter()
                .find(|(its, item)| its == text && !told.contains(item))
                .map(|(_, item)| *item);
            told.extend(item);
            let column = item.as_ref().and_then(alone);
            let column = column.and_then(|name| s.columns.iter().position(|c| c.name == *name));
            (at, item.into_iter().chain(column.map(Item::Column)).collect())
        })
        .collect();
    let in_columns = constraints.iter().map(|(_, item)| *item).filter(|item| !told.contains(item));
    let in_columns: Vec<Item> = in_columns.collect();
    for (at, text) in inside.iter().enumerate() {
        let defines = match s.columns.get(at) {
            Some(column) => {
                let its = in_columns.iter().filter(|item| alone(item) == Some(&column.name));
                std::iter::once(Item::Column(at)).chain(its.copied()).collect()
            }
            None => as_lines.iter().find(|(line, _)| *line == at).map(|(_, i)| i.clone()).unwrap_or_default(),
        };
        lines.push((format!("    {text}{}", if at < last { "," } else { "" }), defines));
    }
    lines.push((format!("){rest}"), Vec::new()));
    lines
}

/// An index's columns as its CREATE INDEX has them, and those that are only a column's name.
fn index_columns(def: &str) -> (String, Vec<String>) {
    let Some((_, inside, _)) = bracketed(def, Some("ON")) else { return Default::default() };
    // DuckDB puts brackets of its own round an expression.
    let inside: Vec<&str> = inside.into_iter().map(unwrapped).collect();
    let covers = inside
        .iter()
        .filter(|part| {
            matches!(parts(part).as_slice(), [one] if matches!(one.kind, Part::Word | Part::Keyword | Part::Quoted))
        })
        .map(|part| unquoted(part))
        .collect();
    (inside.join(", "), covers)
}

/// The schema and table a foreign key's text points at: `… REFERENCES app.child(id)`.
/// One in the home schema is written without it.
fn points_at(text: &str) -> (String, String) {
    let parts = parts(text);
    let word = |t: &Token| &text[t.range.clone()];
    let after = parts.iter().position(|t| word(t).eq_ignore_ascii_case("REFERENCES")).map_or(0, |i| i + 1);
    let mut names: Vec<String> = parts[after..]
        .iter()
        .map(word)
        .take_while(|w| *w != "(")
        .filter(|w| *w != ".")
        .map(unquoted)
        .collect();
    let table = names.pop().unwrap_or_default();
    (names.pop().unwrap_or_else(|| HOME.to_owned()), table)
}

/// Whether `sql` names this table: by its name alone when it's in the home schema, and
/// not one of the same name elsewhere. DuckDB keeps no list of what a view reads.
fn names(sql: &str, schema: &str, table: &str) -> bool {
    let parts = parts(sql);
    let name = |at: usize| as_name(&sql[parts[at].range.clone()], parts[at].kind);
    (0..parts.len()).any(|at| {
        if !name(at).is_some_and(|n| n.eq_ignore_ascii_case(table)) {
            return false;
        }
        if at >= 2 && &sql[parts[at - 1].range.clone()] == "." {
            return name(at - 2).is_some_and(|n| n.eq_ignore_ascii_case(schema));
        }
        schema == HOME
    })
}

// ---- Macros and sequences ----------------------------------------------------

/// Its macros, which are DuckDB's functions, one row for each way of calling them, then
/// its sequences.
const ROUTINES: &str = "\
    SELECT schema_name, function_name, 'macro' AS kind, \
           CAST(to_json(parameters) AS VARCHAR) AS args, function_oid AS oid \
    FROM duckdb_functions() \
    WHERE database_name = current_database() AND NOT internal AND function_type IN ('macro', 'table_macro') \
    UNION ALL \
    SELECT schema_name, sequence_name, 'sequence', NULL, sequence_oid FROM duckdb_sequences() \
    WHERE database_name = current_database() AND NOT temporary \
    ORDER BY schema_name <> 'main', schema_name, function_name, args";

/// "(a, b)": what tells one way of calling a macro from another.
fn called_with(args: &[String]) -> String {
    format!("({})", args.join(", "))
}

fn routines(conn: &Conn) -> Result<Vec<Object>, Trouble> {
    let mut list: Vec<Object> = ask(conn, ROUTINES, &[])?
        .into_iter()
        .map(|mut row| {
            let (schema, name, kind) = (row.text(0), row.text(1), row.text(2));
            let kind = if kind == "sequence" { Kind::Sequence } else { Kind::Function };
            Object {
                overload: (kind == Kind::Function).then(|| called_with(&row.names(3))),
                label: label(&schema, &name),
                oid: row.number(4),
                for_triggers: false,
                kind,
                schema,
                name,
            }
        })
        .collect();
    // Its arguments only where they tell two of one name apart, which are one macro.
    let mut ways = HashMap::new();
    for o in list.iter().filter(|o| o.kind == Kind::Function) {
        *ways.entry(o.oid).or_insert(0) += 1;
    }
    for o in list.iter_mut().filter(|o| o.kind == Kind::Function) {
        if ways[&o.oid] < 2 {
            o.overload = None;
        }
    }
    Ok(list)
}

const ROUTINE: &str = "\
    SELECT function_type, CAST(to_json(parameters) AS VARCHAR), CAST(to_json(parameter_types) AS VARCHAR), \
           macro_definition, comment \
    FROM duckdb_functions() \
    WHERE database_name = current_database() AND NOT internal \
      AND schema_name = $1 AND function_name = $2 AND function_type IN ('macro', 'table_macro')";

fn routine(conn: &Conn, object: &Object) -> Result<Routine, Trouble> {
    struct Way {
        args: Vec<Argument>,
        body: String,
    }
    let rows = ask(conn, ROUTINE, &[&object.schema, &object.name])?;
    let mut table = false;
    let mut comment = None;
    let mut ways: Vec<Way> = rows
        .into_iter()
        .map(|mut row| {
            table = row.text(0) == "table_macro";
            let (names, types, body) = (row.names(1), row.list(2), row.text(3));
            comment = row.maybe(4);
            let types =
                types.into_iter().map(Option::unwrap_or_default).chain(std::iter::repeat(String::new()));
            let args = names
                .into_iter()
                .zip(types)
                .map(|(name, type_name)| Argument { name, type_name, mode: "IN", default: None })
                .collect();
            Way { args, body }
        })
        .collect();
    // What its catalog leaves out, DuckDB says when the macro is called wrongly.
    let most = ways.iter().map(|w| w.args.len()).max().unwrap_or_default();
    let signatures = signatures(conn, object, table, most + 1);
    let complete = signatures.len() == ways.len();
    for (way, signature) in ways.iter_mut().zip(&signatures).filter(|_| complete) {
        for (arg, given) in way.args.iter_mut().zip(signature) {
            arg.default = given.split_once(" := ").map(|(_, default)| default.to_owned());
        }
    }
    let several = ways.len() > 1;
    let written_as = |way: &Way| {
        let args: Vec<String> = way
            .args
            .iter()
            .map(|a| {
                let mut text = D.identifier(&a.name);
                if !a.type_name.is_empty() {
                    text.push_str(&format!(" {}", a.type_name));
                }
                if let Some(default) = &a.default {
                    text.push_str(&format!(" := {default}"));
                }
                text
            })
            .collect();
        let args = args.join(", ");
        match (table, several) {
            (false, _) => format!("({args}) AS\n    {}", way.body),
            (true, false) => format!("({args}) AS TABLE\n    {}", way.body),
            // Only in brackets can another way come after a query.
            (true, true) => format!("({args}) AS TABLE (\n    {}\n)", way.body),
        }
    };
    let all: Vec<String> = ways.iter().map(written_as).collect();
    let name = written(&object.schema, &object.name);
    let definition = format!("CREATE OR REPLACE MACRO {name}{};", all.join(",\n"));

    let its = ways.iter().position(|w| {
        let names: Vec<String> = w.args.iter().map(|a| a.name.clone()).collect();
        object.overload.as_ref().is_none_or(|o| *o == called_with(&names))
    });
    let Way { args, .. } = its.map(|i| ways.swap_remove(i)).ok_or_else(|| gone(object))?;
    let mut facts = vec![("Kind", if table { "table macro" } else { "macro" }.to_owned())];
    if let Some(comment) = comment.filter(|c| !c.is_empty()) {
        facts.push(("Comment", comment));
    }
    Ok(Routine {
        language: None,
        volatility: None,
        call: Some(duckdb_call(object, &args, table)),
        returns: if table { Returns::Table(Vec::new()) } else { Returns::Nothing },
        args,
        facts,
        used_by: Vec::new(),
        // Without the defaults it would lose them where it's run again.
        open_sql: complete.then(|| format!("{definition}\n")),
        definition: Some(definition),
        source: if complete { "rebuilt from duckdb_functions" } else { "rebuilt, without its defaults" },
    })
}

/// Each way of calling a macro, as DuckDB writes its arguments: `a`, `b INTEGER := 1`.
/// Its catalog leaves out the defaults, but called with `too_many` arguments, which
/// runs nothing, it answers with every way there is; on a connection aside, as a failure
/// ends a transaction. None, when that can't be read.
fn signatures(conn: &Conn, object: &Object, table: bool, too_many: usize) -> Vec<Vec<String>> {
    let Ok(aside) = conn.engine().connect() else { return Vec::new() };
    let nulls = vec!["NULL"; too_many].join(", ");
    let from = if table { "* FROM " } else { "" };
    let call = format!("SELECT {from}{}({nulls})", D.in_schema(Some(&object.schema), &object.name));
    let Err(Trouble::DuckDb(said)) = aside.all(&call, &[]) else { return Vec::new() };
    let Some((_, candidates)) = said.message.split_once("Candidate macros:") else { return Vec::new() };
    candidates
        .split("\n\t")
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| bracketed(line, None))
        .map(|(_, args, _)| args.into_iter().filter(|a| !a.is_empty()).map(str::to_owned).collect())
        .collect()
}

const SEQUENCE: &str = "\
    SELECT start_value, min_value, max_value, increment_by, cycle, last_value, sql, comment \
    FROM duckdb_sequences() \
    WHERE database_name = current_database() AND schema_name = $1 AND sequence_name = $2 AND NOT temporary";

const NUMBERED: &str = "\
    SELECT schema_name, table_name, column_name, column_default FROM duckdb_columns() \
    WHERE database_name = current_database() AND NOT internal AND contains(lower(column_default), 'nextval') \
    ORDER BY schema_name, table_name, column_index";

fn sequence(conn: &Conn, object: &Object) -> Result<Sequence, Trouble> {
    let row = ask(conn, SEQUENCE, &[&object.schema, &object.name])?.into_iter().next();
    let mut row = row.ok_or_else(|| gone(object))?;
    let number = |row: &mut Told, at| row.number(at).unwrap_or_default();
    let (start, min, max) = (number(&mut row, 0), number(&mut row, 1), number(&mut row, 2));
    let (step, cycles, last) = (number(&mut row, 3), row.yes(4), row.number(5));
    let (create, comment) = (row.text(6), row.maybe(7));
    let next = match last {
        // Not yet given any: it starts where it starts.
        None => Some(start),
        Some(last) => match last.checked_add(step).filter(|n| (min..=max).contains(n)) {
            Some(next) => Some(next),
            None => cycles.then_some(if step > 0 { min } else { max }),
        },
    };
    let mut facts = vec![
        ("Type", "BIGINT".to_owned()),
        ("Next value", next.map_or_else(|| "none left".to_owned(), grouped)),
        ("Step", grouped(step)),
        ("Least", grouped(min)),
        ("Greatest", grouped(max)),
        ("Cycles", if cycles { "yes" } else { "no" }.to_owned()),
    ];
    if let Some(comment) = comment.filter(|c| !c.is_empty()) {
        facts.push(("Comment", comment));
    }
    let used_by = ask(conn, NUMBERED, &[])?
        .into_iter()
        .filter_map(|mut row| {
            let (schema, table, column, default) = (row.text(0), row.text(1), row.text(2), row.text(3));
            takes_from(&default, &object.schema, &object.name).then(|| ColumnUse {
                label: format!("{}.{column}", label(&schema, &table)),
                table: TableRef { schema: Some(schema), name: table, is_view: false },
                default,
            })
        })
        .collect();
    Ok(Sequence {
        type_name: "BIGINT".to_owned(),
        next,
        facts,
        used_by,
        ddl: sequence_lines(&create),
        source: "as DuckDB writes it",
    })
}

/// Whether a default is `nextval('…')` of this sequence, which is named in a string.
pub(in crate::db) fn takes_from(default: &str, schema: &str, name: &str) -> bool {
    sql::tokens(default, D).iter().filter(|t| t.kind == Part::Str).any(|t| {
        let inner = default[t.range.clone()].trim_matches('\'').replace("''", "'");
        let named: Vec<String> = parts(&inner)
            .iter()
            .map(|p| &inner[p.range.clone()])
            .filter(|p| *p != ".")
            .map(unquoted)
            .collect();
        match named.as_slice() {
            [.., its_schema, its] => its_schema == schema && its == name,
            [its] => schema == HOME && its == name,
            [] => false,
        }
    })
}

/// DuckDB's CREATE SEQUENCE, a clause to a line.
fn sequence_lines(create: &str) -> String {
    let mut out = String::with_capacity(create.len() + 32);
    let mut from = 0;
    let mut before = "";
    for t in parts(create) {
        let word = &create[t.range.clone()];
        let starts = ["INCREMENT", "MINVALUE", "MAXVALUE", "START", "CYCLE", "NO"].contains(&word);
        if starts && before != "NO" {
            out.push_str(create[from..t.range.start].trim_end());
            out.push_str("\n    ");
            from = t.range.start;
        }
        before = word;
    }
    out.push_str(&create[from..]);
    out
}

// ---- The cards in Relations --------------------------------------------------

const ALL_COLUMNS: &str = "\
    SELECT schema_name, table_name, column_name, data_type, is_nullable FROM duckdb_columns() \
    WHERE database_name = current_database() AND NOT internal ORDER BY schema_name, table_name, column_index";

const ALL_KEYS: &str = "\
    SELECT schema_name, table_name, constraint_type, CAST(to_json(constraint_column_names) AS VARCHAR), \
           constraint_text \
    FROM duckdb_constraints() \
    WHERE database_name = current_database() AND constraint_type IN ('PRIMARY KEY', 'UNIQUE', 'FOREIGN KEY') \
    ORDER BY schema_name, table_name, constraint_index";

fn every_column(conn: &Conn) -> Result<EveryColumn, Trouble> {
    let mut all = EveryColumn::new();
    for mut row in ask(conn, ALL_COLUMNS, &[])? {
        let table = (Some(row.text(0)), row.text(1));
        all.entry(table).or_default().push((row.text(2), row.text(3)));
    }
    Ok(all)
}

fn card_columns(conn: &Conn, tables: &[TableRef]) -> Result<CardColumns, Trouble> {
    let mut keys: HashMap<(String, String), (Vec<String>, Vec<String>)> = HashMap::new();
    for mut row in ask(conn, ALL_KEYS, &[])? {
        let (its_primary, its_foreign) = keys.entry((row.text(0), row.text(1))).or_default();
        match row.text(2).as_str() {
            "PRIMARY KEY" => its_primary.extend(row.names(3)),
            "FOREIGN KEY" => its_foreign.extend(row.names(3)),
            _ => {}
        }
    }
    let mut out: CardColumns = HashMap::new();
    for mut row in ask(conn, ALL_COLUMNS, &[])? {
        let table = (row.text(0), row.text(1));
        let (name, type_name) = (row.text(2), D.type_label(&row.text(3)));
        let its = keys.get(&table);
        let card = CardColumn {
            key: its.is_some_and(|(primary, _)| primary.contains(&name)),
            foreign: its.is_some_and(|(_, foreign)| foreign.contains(&name)),
            name,
            type_name,
        };
        for (at, t) in tables.iter().enumerate() {
            if schema_of(t) == table.0 && t.name == table.1 {
                out.entry(at).or_default().push(card.clone());
            }
        }
    }
    Ok(out)
}

// ---- The schema as the AI is told it -----------------------------------------

fn server_version(conn: &Conn) -> Result<String, Trouble> {
    first(conn, "SELECT 'DuckDB ' || ltrim(version(), 'v')")
}

const ALL_INDEXES: &str = "\
    SELECT schema_name, table_name, sql FROM duckdb_indexes() WHERE database_name = current_database() \
    ORDER BY schema_name, table_name, index_name";

fn schema_details(conn: &Conn) -> Result<Details, Trouble> {
    let mut details = Details::default();
    for mut row in ask(conn, ALL_COLUMNS, &[])? {
        let null = if row.yes(4) { "" } else { " not null" };
        let line = format!("{} {}{null}", row.text(2), short_enums(&row.text(3)));
        details.add((row.text(0), row.text(1)), line);
    }
    for mut row in ask(conn, ALL_KEYS, &[])? {
        details.add((row.text(0), row.text(1)), row.text(4));
    }
    for mut row in ask(conn, ALL_INDEXES, &[])? {
        let line = row.text(2).trim_end_matches(';').to_owned();
        details.add((row.text(0), row.text(1)), line);
    }
    Ok(details)
}

/// Every table, view and index as DuckDB writes it, which has all that
/// [`schema_details`] tells, put into one short mark.
const SCHEMA_MARK: &str = "\
    SELECT md5(coalesce(string_agg(written, chr(10) ORDER BY written), '')) FROM ( \
        SELECT schema_name || chr(9) || sql AS written FROM duckdb_tables() \
        WHERE database_name = current_database() AND NOT internal \
        UNION ALL \
        SELECT schema_name || chr(9) || sql FROM duckdb_views() \
        WHERE database_name = current_database() AND NOT internal \
        UNION ALL \
        SELECT schema_name || chr(9) || sql FROM duckdb_indexes() \
        WHERE database_name = current_database() \
    )";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_foreign_key_points_at_is_read_from_its_text() {
        let at = |text: &str| {
            let (schema, table) = points_at(text);
            format!("{schema}|{table}")
        };
        assert_eq!(at("FOREIGN KEY (plan) REFERENCES \"plans\"(id)"), "main|plans");
        assert_eq!(at("FOREIGN KEY (up) REFERENCES app.child(id)"), "app|child");
        assert_eq!(
            at("FOREIGN KEY (\"references\") REFERENCES \"a.b\".\"c\"\"d (e)\"(id, x)"),
            "a.b|c\"d (e)"
        );
    }

    #[test]
    fn an_index_s_columns_are_read_whatever_their_names() {
        let of = |def: &str| index_columns(def);
        assert_eq!(
            of("CREATE INDEX i ON t(seen, plan);"),
            ("seen, plan".into(), vec!["seen".into(), "plan".into()])
        );
        assert_eq!(
            of("CREATE UNIQUE INDEX i ON \"on (x)\"(\"a,b\", \"c)d\");"),
            ("\"a,b\", \"c)d\"".into(), vec!["a,b".into(), "c)d".into()])
        );
        // An expression, with a column beside it.
        assert_eq!(
            of("CREATE INDEX i ON t((lower(\"Full Name\")), ((up + 1)), id);"),
            ("lower(\"Full Name\"), (up + 1), id".into(), vec!["id".into()])
        );
    }

    #[test]
    fn a_table_is_named_only_where_it_s_the_one() {
        let view = "CREATE VIEW v AS SELECT id FROM \"plans\" AS p, app.orders WHERE (p.\"x y\" = 'people');";
        assert!(names(view, "main", "plans") && names(view, "main", "Plans"));
        assert!(names(view, "app", "orders"));
        assert!(!names(view, "main", "orders"), "that's another schema's");
        assert!(!names(view, "app", "plans"), "that's the home schema's");
        assert!(!names(view, "main", "people"), "that's text");
    }

    #[test]
    fn a_default_s_sequence_is_read_from_its_string() {
        assert!(takes_from("nextval('s2')", "main", "s2"));
        assert!(takes_from("(1000 + nextval('app.\"odd s\"'))", "app", "odd s"));
        assert!(!takes_from("nextval('s2')", "app", "s2"));
        assert!(!takes_from("nextval('s22')", "main", "s2"));
    }

    #[test]
    fn a_sequence_has_a_clause_to_a_line() {
        assert_eq!(
            sequence_lines("CREATE SEQUENCE start INCREMENT BY 2 MINVALUE 1 MAXVALUE 100 START 9 NO CYCLE;"),
            "CREATE SEQUENCE start\n    INCREMENT BY 2\n    MINVALUE 1\n    MAXVALUE 100\n    START 9\n    NO CYCLE;"
        );
    }
}
