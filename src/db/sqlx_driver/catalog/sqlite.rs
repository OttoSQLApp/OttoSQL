//! SQLite's catalog: what a file says about its tables, columns, keys,
//! structure and schema, read through sqlx.

use std::collections::HashMap;

use sqlx::sqlite::SqlitePool;

use crate::db::Failure;
use crate::db::browse::{Column, Dialect, IndexColumns, TableInfo, TableRef, column};
use crate::db::catalog::{CardColumns, ColumnsAndKey, EveryColumn, Numbering};
use crate::db::check::Details;
use crate::db::relations::CardColumn;
use crate::db::routines::Object;
use crate::db::structure::{
    ColumnDef, Ddl, Dependent, ForeignKey, Index, IndexKind, Item, Reference, Structure, index_condition,
    names_table, names_used, sqlite_table, sqlite_trigger,
};

// ---- Tables ------------------------------------------------------------------

const TABLES: &str = "\
    SELECT name, type FROM sqlite_schema \
    WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name";

pub(super) async fn tables(pool: &SqlitePool) -> Result<Vec<TableInfo>, Failure> {
    Ok(sqlx::query_as::<_, (String, String)>(TABLES)
        .fetch_all(pool)
        .await
        .map_err(failed)?
        .into_iter()
        .map(|(name, kind)| TableInfo {
            label: name.clone(),
            table: TableRef { schema: None, name, is_view: kind == "view" },
            estimated_rows: None,
            materialized: false,
            dictionary: false,
            partition_of: None,
        })
        .collect())
}

// ---- Databases ---------------------------------------------------------------

/// SQLite's file is its one database.
pub(super) async fn databases() -> Result<Vec<String>, Failure> {
    Ok(Vec::new())
}

// ---- A table's columns and key -----------------------------------------------

pub(super) async fn columns_and_key(pool: &SqlitePool, table: &TableRef) -> Result<ColumnsAndKey, Failure> {
    // Those SQLite works out are `hidden` 2 or 3, and `table_info` leaves them out. A virtual
    // table's hidden ones, 1, are only for asking it things.
    let info = sqlx::query_as::<_, (String, String, i64, bool)>(
        "SELECT name, type, pk, hidden >= 2 FROM pragma_table_xinfo(?1) WHERE hidden <> 1 ORDER BY cid",
    )
    .bind(&table.name)
    .fetch_all(pool)
    .await
    .map_err(failed)?;
    let mut key: Vec<(i64, String, String)> = info
        .iter()
        .filter(|(_, _, pk, _)| *pk > 0)
        .map(|(name, type_name, pk, _)| (*pk, name.clone(), type_name.clone()))
        .collect();
    key.sort();
    let mut key: Vec<(String, String)> = key.into_iter().map(|(_, name, ty)| (name, ty)).collect();
    // A table without a declared key is a rowid table; rowid is its key, by a name no column has.
    if key.is_empty() && !table.is_view {
        let free = |name: &&str| !info.iter().any(|(column, ..)| column.eq_ignore_ascii_case(name));
        key.extend(["rowid", "_rowid_", "oid"].into_iter().find(free).map(|n| (n.into(), "INTEGER".into())));
    }
    let columns = info
        .into_iter()
        .map(|(name, type_name, _, generated)| Column { generated, ..column(name, type_name, false) })
        .collect();
    let indexes = indexes(pool, table, key.first().map(|(name, _)| name.as_str())).await?;
    Ok(ColumnsAndKey {
        columns,
        key,
        order: Vec::new(),
        apart: Vec::new(),
        indexes,
        fixed: None,
        no_delete: false,
    })
}

/// Each index's columns, with those SQLite puts at its end to find the row by. `row` is the
/// rowid's name. Those over part of the rows go last: only some filters can use them.
async fn indexes(
    pool: &SqlitePool,
    table: &TableRef,
    row: Option<&str>,
) -> Result<Vec<IndexColumns>, Failure> {
    let parts = sqlx::query_as::<_, (i64, i64, Option<String>, bool)>(
        "SELECT l.seq, x.cid, x.name, x.\"desc\" FROM pragma_index_list(?1) l, pragma_index_xinfo(l.name) x \
         ORDER BY l.partial, l.seq, x.seqno",
    )
    .bind(&table.name)
    .fetch_all(pool)
    .await
    .map_err(failed)?;
    Ok(parts
        .chunk_by(|a, b| a.0 == b.0)
        .map(|index| {
            let name = |cid: i64, name: &Option<String>| match cid {
                // The rowid, which a column can stand for.
                -1 => row.unwrap_or_default().to_owned(),
                _ => name.clone().unwrap_or_default(),
            };
            index.iter().map(|(_, cid, column, falls)| (name(*cid, column), *falls)).collect()
        })
        .collect())
}

// ---- What a table's numbers come from ----------------------------------------

/// An AUTOINCREMENT never gives a number twice, the last row deleted or not, so where it's got
/// to goes with it, as `.dump` has it. Without one the next number is past the highest there.
pub(super) async fn numbering(pool: &SqlitePool, table: &TableRef) -> Result<Numbering, Failure> {
    // SQLite makes the list with the first table that has one.
    let listed: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_schema WHERE name = 'sqlite_sequence'")
        .fetch_one(pool)
        .await
        .map_err(failed)?;
    if listed == 0 {
        return Ok(Numbering::default());
    }
    let last: Option<i64> = sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = ?1")
        .bind(&table.name)
        .fetch_optional(pool)
        .await
        .map_err(failed)?;
    let name = Dialect::Sqlite.text_literal(&table.name);
    let go_on = last.map(|last| {
        format!(
            "DELETE FROM sqlite_sequence WHERE name = {name};\n\
             INSERT INTO sqlite_sequence (name, seq) VALUES ({name}, {last});"
        )
    });
    Ok(Numbering { make: Vec::new(), go_on: go_on.into_iter().collect() })
}

// ---- A table's structure -----------------------------------------------------

pub(super) async fn structure(pool: &SqlitePool, table: &TableRef) -> Result<Structure, Failure> {
    let name = &table.name;
    let create: String =
        sqlx::query_scalar("SELECT sql FROM sqlite_schema WHERE name = ?1 AND type IN ('table', 'view')")
            .bind(name)
            .fetch_one(pool)
            .await
            .map_err(failed)?;
    let raw_columns: Vec<(String, String, i64, Option<String>, i64, i64)> = sqlx::query_as(
        "SELECT name, type, \"notnull\", dflt_value, pk, hidden FROM pragma_table_xinfo(?1) ORDER BY cid",
    )
    .bind(name)
    .fetch_all(pool)
    .await
    .map_err(failed)?;
    let raw_triggers: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_schema WHERE type = 'trigger' AND tbl_name = ?1 ORDER BY name",
    )
    .bind(name)
    .fetch_all(pool)
    .await
    .map_err(failed)?;

    let mut s = Structure {
        columns: raw_columns
            .into_iter()
            .filter(|c| c.5 != 1)
            .map(|(name, type_name, not_null, default, pk, hidden)| ColumnDef {
                name,
                type_name,
                nullable: not_null == 0 && pk == 0,
                primary_key: pk > 0,
                default,
                automatic: (hidden >= 2).then_some("generated"),
                comment: None,
            })
            .collect(),
        source: "as written, from sqlite_schema",
        server: "SQLite",
        is_view: table.is_view,
        ..Default::default()
    };
    s.triggers = raw_triggers.iter().map(|(name, sql)| sqlite_trigger(name, sql, &s.columns)).collect();

    let mut index_sql = Vec::new();
    if !table.is_view {
        let enforced: i64 = sqlx::query_scalar("SELECT foreign_keys FROM pragma_foreign_keys")
            .fetch_one(pool)
            .await
            .map_err(failed)?;
        s.foreign_keys_enforced = Some(enforced == 1);
        let listed: Vec<(String, i64, String)> =
            sqlx::query_as("SELECT name, \"unique\", origin FROM pragma_index_list(?1)")
                .bind(name)
                .fetch_all(pool)
                .await
                .map_err(failed)?;
        for (index, unique, origin) in listed {
            let parts: Vec<(Option<String>, i64)> = sqlx::query_as(
                "SELECT name, \"desc\" FROM pragma_index_xinfo(?1) WHERE key = 1 ORDER BY seqno",
            )
            .bind(&index)
            .fetch_all(pool)
            .await
            .map_err(failed)?;
            let columns = parts
                .iter()
                .map(|(c, desc)| {
                    let c = c.clone().unwrap_or_else(|| "(expression)".into());
                    if *desc == 1 { format!("{c} DESC") } else { c }
                })
                .collect::<Vec<_>>()
                .join(", ");
            s.indexes.push(Index {
                name: index,
                columns,
                covers: parts.into_iter().filter_map(|(c, _)| c).collect(),
                unique: unique == 1,
                kind: match origin.as_str() {
                    "pk" => IndexKind::PrimaryKey,
                    "u" => IndexKind::UniqueKey,
                    _ => IndexKind::Index,
                },
                method: None,
                definition: None,
                condition: None,
            });
        }
        s.indexes.sort_by(|a, b| {
            (a.kind != IndexKind::PrimaryKey, &a.name).cmp(&(b.kind != IndexKind::PrimaryKey, &b.name))
        });
        index_sql = sqlx::query_as::<_, (String, String)>(
            "SELECT name, sql FROM sqlite_schema WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL ORDER BY name",
        )
        .bind(name)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
        for (index, sql) in &index_sql {
            if let Some(found) = s.indexes.iter_mut().find(|i| &i.name == index) {
                found.definition = Some(sql.clone());
                found.condition = index_condition(sql);
            }
        }
        // Views name their tables only in their SQL.
        let all_views: Vec<(String, String)> =
            sqlx::query_as("SELECT name, sql FROM sqlite_schema WHERE type = 'view' ORDER BY name")
                .fetch_all(pool)
                .await
                .map_err(failed)?;
        for (view, sql) in all_views {
            if view.eq_ignore_ascii_case(name) || !names_table(&sql, name) {
                continue;
            }
            s.views.push(Dependent {
                name: Dialect::Sqlite.quote(&view),
                label: view,
                uses: names_used(&sql, Dialect::Sqlite, &s.columns),
                definition: sql,
                materialized: false,
                into: None,
            });
        }

        let raw_fks: Vec<(i64, String, String, Option<String>, String, String)> = sqlx::query_as(
            "SELECT id, \"table\", \"from\", \"to\", on_update, on_delete FROM pragma_foreign_key_list(?1) ORDER BY id, seq",
        )
        .bind(name)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
        let mut ids = Vec::new();
        for (id, target, from, to, on_update, on_delete) in raw_fks {
            match ids.iter().position(|i| *i == id) {
                Some(k) => {
                    let fk: &mut ForeignKey = &mut s.foreign_keys[k];
                    fk.columns.push(from);
                    fk.target_columns.extend(to);
                }
                None => {
                    ids.push(id);
                    s.foreign_keys.push(ForeignKey {
                        name: None,
                        columns: vec![from],
                        target_label: target.clone(),
                        target: TableRef { schema: None, name: target, is_view: false },
                        target_columns: to.into_iter().collect(),
                        on_update,
                        on_delete,
                    });
                }
            }
        }
        // SQLite numbers keys from the last one written; list them as written.
        s.foreign_keys.reverse();
        // A key written without its target's columns points at that table's primary key.
        for fk in &mut s.foreign_keys {
            if fk.target_columns.is_empty() {
                fk.target_columns =
                    sqlx::query_scalar("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")
                        .bind(&fk.target.name)
                        .fetch_all(pool)
                        .await
                        .map_err(failed)?;
            }
        }
        let raw_refs: Vec<(String, i64, String, Option<String>, String)> = sqlx::query_as(
            "SELECT m.name, f.id, f.\"from\", f.\"to\", f.on_delete FROM sqlite_schema m \
             JOIN pragma_foreign_key_list(m.name) f \
             WHERE m.type = 'table' AND f.\"table\" = ?1 COLLATE NOCASE ORDER BY m.name, f.id, f.seq",
        )
        .bind(name)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
        // A key written without the columns it points at points at the primary key.
        let primary: Vec<String> =
            s.columns.iter().filter(|c| c.primary_key).map(|c| c.name.clone()).collect();
        let mut refs: Vec<(String, i64, Reference)> = Vec::new();
        for (table, id, column, to, rule) in raw_refs {
            match refs.last_mut() {
                Some(last) if last.0 == table && last.1 == id => {
                    last.2.columns.push(column);
                    last.2.refers_to.extend(to);
                }
                _ => refs.push((
                    table.clone(),
                    id,
                    Reference {
                        name: None,
                        label: table.clone(),
                        table: TableRef { schema: None, name: table, is_view: false },
                        columns: vec![column],
                        refers_to: to.into_iter().collect(),
                        on_delete: rule,
                    },
                )),
            }
        }
        s.referenced_by = refs
            .into_iter()
            .map(|(_, _, mut r)| {
                if r.refers_to.is_empty() {
                    r.refers_to = primary.clone();
                }
                r
            })
            .collect();
    }

    let create = create.replace("\r\n", "\n");
    if !table.is_view {
        s.create_sql = Some(create.clone());
    }
    let mut ddl = Ddl::default();
    if table.is_view {
        ddl.add(&format!("{};", create.trim_end()), &[]);
    } else {
        let parsed = sqlite_table(&create, &mut s);
        let lines: Vec<&str> = create.trim_end().split('\n').collect();
        let last = lines.len() - 1;
        for (i, line) in lines.iter().enumerate() {
            let items = parsed.get(i).cloned().unwrap_or_default();
            ddl.add(&format!("{line}{}", if i == last { ";" } else { "" }), &items);
        }
        for (index, sql) in &index_sql {
            let items: Vec<Item> =
                s.indexes.iter().position(|i| &i.name == index).map(Item::Index).into_iter().collect();
            ddl.add(&format!("{};", sql.trim_end()), &items);
        }
    }
    for (i, (_, sql)) in raw_triggers.iter().enumerate() {
        ddl.gap();
        ddl.add(
            &format!("{};", sql.replace("\r\n", "\n").trim_end().trim_end_matches(';')),
            &[Item::Trigger(i)],
        );
    }
    (s.ddl, s.lines) = ddl.finish();
    Ok(s)
}

// ---- Functions, procedures and sequences -------------------------------------

/// SQLite has none.
pub(super) async fn routines() -> Result<Vec<Object>, Failure> {
    Ok(Vec::new())
}

// ---- The cards in Relations --------------------------------------------------

pub(super) async fn card_columns(pool: &SqlitePool, tables: &[TableRef]) -> Result<CardColumns, Failure> {
    let mut out: CardColumns = HashMap::new();
    for (at, t) in tables.iter().enumerate() {
        let foreign: Vec<String> =
            sqlx::query_scalar("SELECT DISTINCT \"from\" FROM pragma_foreign_key_list(?1)")
                .bind(&t.name)
                .fetch_all(pool)
                .await
                .map_err(failed)?;
        let info: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT name, type, pk FROM pragma_table_xinfo(?1) WHERE hidden <> 1 ORDER BY cid",
        )
        .bind(&t.name)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
        let columns = info
            .into_iter()
            .map(|(name, type_name, pk)| CardColumn {
                foreign: foreign.contains(&name),
                name,
                type_name,
                key: pk > 0,
            })
            .collect();
        out.insert(at, columns);
    }
    Ok(out)
}

pub(super) async fn every_column(pool: &SqlitePool) -> Result<EveryColumn, Failure> {
    let mut all = EveryColumn::new();
    for table in tables(pool).await? {
        let name = table.table.name;
        let columns: Result<Vec<(String, String)>, _> =
            sqlx::query_as("SELECT name, type FROM pragma_table_xinfo(?1) WHERE hidden <> 1 ORDER BY cid")
                .bind(&name)
                .fetch_all(pool)
                .await;
        // A view on what's gone has none, which is no matter of the others'.
        if let Ok(columns) = columns {
            all.insert((None, name), columns);
        }
    }
    Ok(all)
}

// ---- The schema as the AI is told it -----------------------------------------

pub(super) async fn server_version(pool: &SqlitePool) -> Result<String, Failure> {
    sqlx::query_scalar("SELECT 'SQLite ' || sqlite_version()").fetch_one(pool).await.map_err(failed)
}

pub(super) async fn schema_details(pool: &SqlitePool) -> Result<Details, Failure> {
    // SQLite keeps each table's CREATE statement, which says it all.
    let rows = sqlx::query_as::<_, (String, Option<String>, String)>(
        "SELECT tbl_name, sql, type FROM sqlite_schema \
     WHERE name NOT LIKE 'sqlite_%' AND sql IS NOT NULL \
     ORDER BY CASE type WHEN 'table' THEN 0 WHEN 'view' THEN 1 WHEN 'index' THEN 2 ELSE 3 END, name",
    )
    .fetch_all(pool)
    .await
    .map_err(failed)?;
    let mut details = Details::default();
    for (table, sql, _) in rows {
        if let Some(sql) = sql {
            details.add((String::new(), table), sql);
        }
    }
    Ok(details)
}

// A count SQLite moves on with every change to its schema.
pub(super) async fn schema_mark(pool: &SqlitePool) -> Result<String, Failure> {
    sqlx::query_scalar::<_, i64>("PRAGMA schema_version")
        .fetch_one(pool)
        .await
        .map(|v| v.to_string())
        .map_err(failed)
}

fn failed(err: sqlx::Error) -> Failure {
    Failure::of(&err)
}
