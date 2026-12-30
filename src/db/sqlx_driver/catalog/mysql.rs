//! MySQL's and MariaDB's catalog: what they say about their tables, columns,
//! keys, structure, routines and schema, read through sqlx.

use std::collections::{BTreeMap, HashMap};

use sqlx::mysql::{MySqlConnection, MySqlDatabaseError, MySqlPool, MySqlRow};
use sqlx::{AssertSqlSafe, Row as _};

use super::super::batch::{ask, filled, mysql_text};
use crate::db::browse::{
    Column, Dialect, Numbered, TableInfo, TableRef, column, is_mysql_binary, is_numeric,
};
use crate::db::catalog::{CardColumns, ColumnsAndKey, EveryColumn, Numbering};
use crate::db::check::Details;
use crate::db::relations::CardColumn;
use crate::db::routines::{
    Argument, ColumnUse, Kind, Object, Returns, Routine, Sequence, gone, grouped, mariadb_sequence_ddl,
    mariadb_sequence_type, mariadb_sequences_in, mysql_call, mysql_open_sql, same_account,
};
use crate::db::structure::{
    Check, ColumnDef, Ddl, Dependent, ForeignKey, Index, IndexKind, Item, MysqlIndex, Reference, Structure,
    Trigger, check_as_made, group_references, literal, mysql_line, names_used, one_line, size, table_s_check,
};
use crate::db::{Failure, Flavor};

// ---- Tables ------------------------------------------------------------------

const TABLES: &str = "\
    SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(table_type AS CHAR), \
           table_rows, CAST(DATABASE() AS CHAR) \
    FROM information_schema.tables \
    WHERE table_schema = COALESCE(DATABASE(), table_schema) \
      AND table_schema NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys') \
      AND table_type <> 'SEQUENCE' \
    ORDER BY table_schema, table_name";

pub(super) async fn tables(pool: &MySqlPool) -> Result<Vec<TableInfo>, Failure> {
    Ok(sqlx::query_as::<_, (String, String, String, Option<u64>, Option<String>)>(TABLES)
        .fetch_all(pool)
        .await
        .map_err(failed)?
        .into_iter()
        .map(|(schema, name, kind, estimate, current)| TableInfo {
            label: if current.as_deref() == Some(schema.as_str()) {
                name.clone()
            } else {
                format!("{schema}.{name}")
            },
            table: TableRef { schema: Some(schema), name, is_view: kind == "VIEW" },
            estimated_rows: estimate,
            materialized: false,
            dictionary: false,
            partition_of: None,
        })
        .collect())
}

// ---- Databases ---------------------------------------------------------------

/// The server's own databases, left out as the tables list leaves them out.
const DATABASES: &str = "\
    SELECT CAST(schema_name AS CHAR) FROM information_schema.schemata \
    WHERE schema_name NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys') \
    ORDER BY schema_name";

pub(super) async fn databases(pool: &MySqlPool) -> Result<Vec<String>, Failure> {
    sqlx::query_scalar(DATABASES).fetch_all(pool).await.map_err(failed)
}

// ---- A table's columns and key -----------------------------------------------

const TABLE_COLUMNS: &str = "\
    SELECT CAST(column_name AS CHAR), CAST(column_type AS CHAR), CAST(data_type AS CHAR), \
           CAST(extra AS CHAR) \
    FROM information_schema.columns \
    WHERE table_schema = ? AND table_name = ? ORDER BY ordinal_position";

/// "STORED GENERATED" and "VIRTUAL GENERATED"; "DEFAULT_GENERATED" is MySQL's for a default
/// that's an expression.
fn is_generated(extra: &str) -> bool {
    extra.contains("GENERATED") && !extra.contains("DEFAULT_GENERATED")
}

/// The key's columns, with no index named, then each index's: with D for one that goes from
/// high to low, and no name for an expression, or a column it has only the start of; and
/// whether no two rows can have the same there, for a unique index that's not of NULLs, which can.
const TABLE_KEY: &str = "\
    SELECT CAST(NULL AS CHAR) AS of_index, CAST(ordinal_position AS SIGNED) AS place, \
           CAST(column_name AS CHAR), CAST(NULL AS CHAR), 0 \
    FROM information_schema.key_column_usage \
    WHERE table_schema = ? AND table_name = ? AND constraint_name = 'PRIMARY' \
    UNION ALL \
    SELECT CAST(index_name AS CHAR), CAST(seq_in_index AS SIGNED), \
           IF(sub_part IS NULL, CAST(column_name AS CHAR), NULL), CAST(collation AS CHAR), \
           non_unique = 0 AND nullable <> 'YES' \
    FROM information_schema.statistics \
    WHERE table_schema = ? AND table_name = ? AND collation IS NOT NULL \
    ORDER BY of_index, place";

pub(super) async fn columns_and_key(
    pool: &MySqlPool,
    flavor: Flavor,
    table: &TableRef,
) -> Result<ColumnsAndKey, Failure> {
    columns_and_key_on(&mut *pool.acquire().await.map_err(failed)?, flavor, table).await
}

pub(in crate::db::sqlx_driver) async fn columns_and_key_on(
    conn: &mut MySqlConnection,
    flavor: Flavor,
    table: &TableRef,
) -> Result<ColumnsAndKey, Failure> {
    let schema = mysql_text(table.schema.as_deref().unwrap_or_default());
    let name = mysql_text(&table.name);
    let questions =
        [filled(TABLE_COLUMNS, &[&schema, &name]), filled(TABLE_KEY, &[&schema, &name, &schema, &name])];
    let mut answers = ask(conn, questions.join(";\n")).await;
    let columns = answers
        .read::<(String, String, String, String)>()
        .map_err(failed)?
        .into_iter()
        .map(|(name, column_type, data_type, extra)| {
            let binary = is_mysql_binary(&data_type);
            let vector = flavor == Flavor::Mariadb && data_type.eq_ignore_ascii_case("vector");
            Column {
                vector,
                generated: is_generated(&extra),
                not_in_star: extra.contains("INVISIBLE"),
                numbered: extra.contains("auto_increment").then_some(Numbered::ZeroIsNext),
                ..column(name, column_type, binary)
            }
        })
        .collect::<Vec<Column>>();
    type Part = (Option<String>, i64, Option<String>, Option<String>, i64);
    let parts: Vec<Part> = answers.read().map_err(failed)?;
    let (of_key, of_indexes): (Vec<Part>, Vec<Part>) = parts.into_iter().partition(|(i, ..)| i.is_none());
    let key = of_key
        .into_iter()
        .filter_map(|(_, _, name, ..)| name)
        .map(|name| {
            let type_name = columns.iter().find(|c| c.name == name).map(|c| c.type_name.clone());
            (name, type_name.unwrap_or_default())
        })
        .collect::<Vec<_>>();
    // The first index whose every column is there whole, and never NULL.
    let apart = of_indexes
        .chunk_by(|a, b| a.0 == b.0)
        .map(|index| index.iter().map(|(_, _, name, _, unique)| name.clone().filter(|_| *unique == 1)))
        .find_map(Iterator::collect::<Option<Vec<String>>>)
        .filter(|_| key.is_empty())
        .unwrap_or_default();
    let indexes = of_indexes
        .chunk_by(|a, b| a.0 == b.0)
        .map(|index| {
            let part =
                |(_, _, name, way, _): &Part| (name.clone().unwrap_or_default(), way.as_deref() == Some("D"));
            index.iter().map(part).collect()
        })
        .collect();
    Ok(ColumnsAndKey { columns, key, order: Vec::new(), apart, indexes, fixed: None, no_delete: false })
}

// ---- A table's structure -----------------------------------------------------

const STRUCTURE_COLUMNS: &str = "\
    SELECT CAST(column_name AS CHAR), CAST(column_type AS CHAR), CAST(is_nullable AS CHAR), \
           CAST(column_default AS CHAR), CAST(extra AS CHAR), CAST(column_comment AS CHAR) \
    FROM information_schema.columns WHERE table_schema = ? AND table_name = ? ORDER BY ordinal_position";

const STRUCTURE_INDEXES: &str = "\
    SELECT CAST(index_name AS CHAR), CAST(non_unique AS SIGNED), CAST(column_name AS CHAR), \
           CAST(collation AS CHAR), CAST(index_type AS CHAR), CAST(sub_part AS SIGNED), CAST(expression AS CHAR) \
    FROM information_schema.statistics WHERE table_schema = ? AND table_name = ? \
    ORDER BY index_name <> 'PRIMARY', index_name, seq_in_index";

/// MariaDB indexes no expressions, so it has no column for one.
fn structure_indexes(flavor: Flavor) -> String {
    match flavor {
        Flavor::Mysql => STRUCTURE_INDEXES.to_owned(),
        Flavor::Mariadb => STRUCTURE_INDEXES.replace("CAST(expression AS CHAR)", "CAST(NULL AS CHAR)"),
    }
}

const STRUCTURE_FOREIGN_KEYS: &str = "\
    SELECT CAST(k.constraint_name AS CHAR), CAST(k.column_name AS CHAR), \
           CAST(k.referenced_table_schema AS CHAR), CAST(k.referenced_table_name AS CHAR), \
           CAST(k.referenced_column_name AS CHAR), CAST(r.update_rule AS CHAR), CAST(r.delete_rule AS CHAR) \
    FROM information_schema.key_column_usage k JOIN information_schema.referential_constraints r \
      ON r.constraint_schema = k.constraint_schema AND r.constraint_name = k.constraint_name \
     AND r.table_name = k.table_name \
    WHERE k.table_schema = ? AND k.table_name = ? AND k.referenced_table_name IS NOT NULL \
    ORDER BY k.constraint_name, k.ordinal_position";

const STRUCTURE_REFERENCED_BY: &str = "\
    SELECT CAST(k.constraint_name AS CHAR), CAST(k.table_schema AS CHAR), CAST(k.table_name AS CHAR), \
           CAST(k.column_name AS CHAR), CAST(k.referenced_column_name AS CHAR), CAST(r.delete_rule AS CHAR) \
    FROM information_schema.key_column_usage k JOIN information_schema.referential_constraints r \
      ON r.constraint_schema = k.constraint_schema AND r.constraint_name = k.constraint_name \
     AND r.table_name = k.table_name \
    WHERE k.referenced_table_schema = ? AND k.referenced_table_name = ? \
    ORDER BY k.table_schema, k.table_name, k.constraint_name, k.ordinal_position";

const STRUCTURE_CHECKS: &str = "\
    SELECT CAST(c.constraint_name AS CHAR), CAST(c.check_clause AS CHAR) \
    FROM information_schema.table_constraints t JOIN information_schema.check_constraints c \
      ON c.constraint_schema = t.constraint_schema AND c.constraint_name = t.constraint_name \
    WHERE t.table_schema = ? AND t.table_name = ? AND t.constraint_type = 'CHECK' ORDER BY c.constraint_name";

/// MariaDB's names are only the table's own (a column's check is named after
/// it), and its catalog says which table each is on. Which are a column's is read
/// from SHOW CREATE TABLE ([`table_s_check`]), as `level` came late, in 10.5.
const STRUCTURE_CHECKS_MARIADB: &str = "\
    SELECT CAST(constraint_name AS CHAR), CAST(check_clause AS CHAR) \
    FROM information_schema.check_constraints WHERE constraint_schema = ? AND table_name = ? \
    ORDER BY constraint_name";

const STRUCTURE_TRIGGERS: &str = "\
    SELECT CAST(trigger_name AS CHAR), CAST(action_timing AS CHAR), CAST(event_manipulation AS CHAR), \
           CAST(action_statement AS CHAR), CAST(definer AS CHAR), CAST(action_orientation AS CHAR) \
    FROM information_schema.triggers WHERE event_object_schema = ? AND event_object_table = ? \
    ORDER BY action_timing, event_manipulation, action_order";

/// Views that read the table (MySQL 8.0.13 and later), with their SQL.
const STRUCTURE_VIEWS: &str = "\
    SELECT CAST(u.view_schema AS CHAR), CAST(u.view_name AS CHAR), CAST(v.view_definition AS CHAR) \
    FROM information_schema.view_table_usage u JOIN information_schema.views v \
      ON v.table_schema = u.view_schema AND v.table_name = u.view_name \
    WHERE u.table_schema = ? AND u.table_name = ? ORDER BY 1, 2";

/// MariaDB has no VIEW_TABLE_USAGE, but keeps each view's SQL with every
/// table named in full: `shop`.`customers`. The name is passed so.
const STRUCTURE_VIEWS_MARIADB: &str = "\
    SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(view_definition AS CHAR) \
    FROM information_schema.views WHERE INSTR(view_definition, ?) > 0 ORDER BY 1, 2";

const STRUCTURE_TABLE: &str = "\
    SELECT CAST(engine AS CHAR), CAST(table_collation AS CHAR), CAST(data_length + index_length AS UNSIGNED) \
    FROM information_schema.tables WHERE table_schema = ? AND table_name = ?";

pub(super) async fn structure(
    pool: &MySqlPool,
    flavor: Flavor,
    table: &TableRef,
) -> Result<Structure, Failure> {
    let schema = table.schema.clone().unwrap_or_default();
    let name = table.name.clone();
    let q = |s: &str| Dialect::Mysql.quote(s);
    let show = if table.is_view { "SHOW CREATE VIEW" } else { "SHOW CREATE TABLE" };
    let about = [mysql_text(&schema), mysql_text(&name)];
    let about = |sql: &str| filled(sql, &[&about[0], &about[1]]);
    let mut questions = vec![
        format!("{show} {}", Dialect::Mysql.qualified(table)),
        about(STRUCTURE_COLUMNS),
        about(STRUCTURE_TRIGGERS),
    ];
    if !table.is_view {
        questions.extend([
            about(&structure_indexes(flavor)),
            about(STRUCTURE_FOREIGN_KEYS),
            about(STRUCTURE_REFERENCED_BY),
            about(if flavor == Flavor::Mariadb { STRUCTURE_CHECKS_MARIADB } else { STRUCTURE_CHECKS }),
            about(STRUCTURE_TABLE),
            // Last: a server too old for it stops there.
            match flavor {
                Flavor::Mysql => about(STRUCTURE_VIEWS),
                Flavor::Mariadb => {
                    filled(STRUCTURE_VIEWS_MARIADB, &[&mysql_text(&format!("{}.{}", q(&schema), q(&name)))])
                }
            },
        ]);
    }
    let mut answers = ask(&mut *pool.acquire().await.map_err(failed)?, questions.join(";\n")).await;
    let made = answers.rows().map_err(failed)?;
    let create = text_at(made.first().ok_or_else(|| failed(sqlx::Error::RowNotFound))?, 1)?;
    let raw_columns: Vec<(String, String, String, Option<String>, String, String)> =
        answers.read().map_err(failed)?;
    let raw_triggers: Vec<(String, String, String, String, String, String)> =
        answers.read().map_err(failed)?;
    let label = |nsp: &str, rel: &str| if nsp == schema { rel.to_owned() } else { format!("{nsp}.{rel}") };

    let columns: Vec<ColumnDef> = raw_columns
        .into_iter()
        .map(|(name, type_name, nullable, default, extra, comment)| {
            let expression = extra.contains("DEFAULT_GENERATED");
            ColumnDef {
                primary_key: false,
                default: match flavor {
                    // A literal default is listed bare; quote it unless it's a number.
                    Flavor::Mysql => default.map(|d| {
                        if expression || is_numeric(&type_name) || d == "NULL" { d } else { literal(&d) }
                    }),
                    // MariaDB lists it as SQL already, and no default as NULL, as MySQL's NULL is.
                    Flavor::Mariadb => default.filter(|d| d != "NULL"),
                },
                automatic: if extra.contains("auto_increment") {
                    Some("auto increment")
                } else if is_generated(&extra) {
                    Some("generated")
                } else {
                    None
                },
                nullable: nullable == "YES",
                comment: Some(comment).filter(|c| !c.is_empty()),
                name,
                type_name,
            }
        })
        .collect();
    let triggers: Vec<Trigger> = raw_triggers
        .iter()
        .map(|(trigger, timing, event, body, definer, orientation)| {
            let definer = match definer.rsplit_once('@') {
                Some((user, host)) => format!("{}@{}", q(user), q(host)),
                None => q(definer),
            };
            Trigger {
                name: trigger.clone(),
                timing: timing.clone(),
                events: event.clone(),
                each_row: orientation == "ROW",
                action: one_line(body),
                function: None,
                enabled: true,
                definition: format!(
                    "CREATE DEFINER={definer} TRIGGER {} {timing} {event} ON {} FOR EACH ROW {body}",
                    q(trigger),
                    q(&name)
                ),
                uses: names_used(body, Dialect::Mysql, &columns),
            }
        })
        .collect();
    let mut structure = Structure {
        columns,
        triggers,
        source: "from SHOW CREATE TABLE",
        server: flavor.name(),
        is_view: table.is_view,
        ..Default::default()
    };

    if !table.is_view {
        let raw_indexes: Vec<MysqlIndex> = answers.read().map_err(failed)?;
        let raw_fks: Vec<(String, String, String, String, String, String, String)> =
            answers.read().map_err(failed)?;
        let raw_refs: Vec<(String, String, String, String, String, String)> =
            answers.read().map_err(failed)?;
        let raw_checks: Vec<(String, String)> = answers.read().map_err(failed)?;
        let details: Vec<(Option<String>, Option<String>, Option<u64>)> = answers.read().map_err(failed)?;

        for (index, non_unique, column, collation, method, prefix, expression) in raw_indexes {
            let part = match (column.clone(), expression) {
                (Some(c), _) => match prefix {
                    Some(n) => format!("{c}({n})"),
                    None => c,
                },
                (None, Some(e)) => format!("({e})"),
                (None, None) => "?".to_owned(),
            };
            let part = if collation.as_deref() == Some("D") { format!("{part} DESC") } else { part };
            match structure.indexes.last_mut() {
                Some(last) if last.name == index => {
                    last.columns = format!("{}, {part}", last.columns);
                    last.covers.extend(column);
                }
                _ => structure.indexes.push(Index {
                    kind: if index == "PRIMARY" {
                        IndexKind::PrimaryKey
                    } else if non_unique == 0 {
                        IndexKind::UniqueKey
                    } else {
                        IndexKind::Index
                    },
                    name: index,
                    columns: part,
                    covers: column.into_iter().collect(),
                    unique: non_unique == 0,
                    method: Some(method),
                    definition: None,
                    condition: None,
                }),
            }
        }
        for (constraint, column, nsp, rel, target_column, on_update, on_delete) in raw_fks {
            match structure.foreign_keys.last_mut() {
                Some(last) if last.name.as_deref() == Some(&constraint) => {
                    last.columns.push(column);
                    last.target_columns.push(target_column);
                }
                _ => structure.foreign_keys.push(ForeignKey {
                    name: Some(constraint),
                    columns: vec![column],
                    target_label: label(&nsp, &rel),
                    target: TableRef { schema: Some(nsp), name: rel, is_view: false },
                    target_columns: vec![target_column],
                    on_update,
                    on_delete,
                }),
            }
        }
        let primary: Vec<String> = structure
            .indexes
            .iter()
            .filter(|i| i.kind == IndexKind::PrimaryKey)
            .flat_map(|i| i.covers.clone())
            .collect();
        for c in structure.columns.iter_mut().filter(|c| primary.contains(&c.name)) {
            c.primary_key = true;
        }
        structure.referenced_by =
            group_references(raw_refs.into_iter().map(|(constraint, nsp, rel, column, to, rule)| {
                Reference {
                    name: Some(constraint),
                    label: label(&nsp, &rel),
                    table: TableRef { schema: Some(nsp), name: rel, is_view: false },
                    columns: vec![column],
                    refers_to: vec![to],
                    on_delete: rule,
                }
            }));
        for (constraint, clause) in raw_checks {
            let clause = check_as_made(&create, &constraint).unwrap_or(clause);
            let named: Vec<&str> = clause.split('`').skip(1).step_by(2).collect();
            let column =
                named.first().filter(|first| named.iter().all(|n| n == *first)).map(|c| (*c).to_owned());
            // A column's may have the name of one of the table's, and even its text.
            let told = structure.checks.iter().any(|k| !k.in_column && k.name.as_ref() == Some(&constraint));
            let in_column =
                flavor == Flavor::Mariadb && (told || !table_s_check(&create, &constraint, &clause));
            structure.checks.push(Check { name: Some(constraint), expression: clause, column, in_column });
        }
        if let Some((engine, collation, bytes)) = details.into_iter().next() {
            structure.details = [engine, collation, bytes.map(size)].into_iter().flatten().collect();
        }
        // VIEW_TABLE_USAGE came with MySQL 8.0.13; before it, views go unseen.
        // Any other failure is reported, so a query gone wrong can't hide them.
        let views: Vec<(String, String, String)> = match answers.read() {
            Err(e) if unknown_table(&e) => Vec::new(),
            result => result.map_err(failed)?,
        };
        structure.views = views
            .into_iter()
            .map(|(nsp, view, sql)| Dependent {
                name: format!("{}.{}", q(&nsp), q(&view)),
                label: label(&nsp, &view),
                uses: names_used(&sql, Dialect::Mysql, &structure.columns),
                definition: String::new(),
                materialized: false,
                into: None,
            })
            .collect();
    } else {
        structure.source = "from SHOW CREATE VIEW";
    }

    let mut ddl = Ddl::default();
    let create = create.replace("\r\n", "\n");
    let last = create.lines().count().saturating_sub(1);
    for (i, line) in create.lines().enumerate() {
        let items = mysql_line(line, &structure);
        ddl.add(&format!("{line}{}", if i == last { ";" } else { "" }), &items);
    }
    if !structure.triggers.is_empty() {
        ddl.gap();
    }
    for (i, trigger) in structure.triggers.iter().enumerate() {
        ddl.add(&format!("{};", trigger.definition), &[Item::Trigger(i)]);
    }
    (structure.ddl, structure.lines) = ddl.finish();
    Ok(structure)
}

/// SHOW CREATE's text, which some servers send as binary.
fn text_at(row: &MySqlRow, i: usize) -> Result<String, Failure> {
    row.try_get::<String, _>(i)
        .or_else(|_| row.try_get::<Vec<u8>, _>(i).map(|b| String::from_utf8_lossy(&b).into_owned()))
        .map_err(failed)
}

/// MySQL's "Unknown table ... in information_schema" (1109): a catalog table
/// the server is too old to have.
fn unknown_table(err: &sqlx::Error) -> bool {
    err.as_database_error()
        .and_then(|db| db.try_downcast_ref::<MySqlDatabaseError>())
        .is_some_and(|my| my.number() == 1109)
}

// ---- Functions, procedures and sequences -------------------------------------

const ROUTINES: &str = "\
    SELECT CAST(ROUTINE_SCHEMA AS CHAR), CAST(ROUTINE_NAME AS CHAR), CAST(ROUTINE_TYPE AS CHAR), \
           CAST(DATABASE() AS CHAR) \
    FROM information_schema.ROUTINES \
    WHERE ROUTINE_SCHEMA = COALESCE(DATABASE(), ROUTINE_SCHEMA) \
      AND ROUTINE_SCHEMA NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys') \
      AND ROUTINE_TYPE IN ('FUNCTION', 'PROCEDURE') \
    ORDER BY ROUTINE_SCHEMA, ROUTINE_NAME";

/// MariaDB's sequences, which its catalog lists among the tables.
const ROUTINES_SEQUENCES_MARIADB: &str = "\
    SELECT CAST(TABLE_SCHEMA AS CHAR), CAST(TABLE_NAME AS CHAR), 'SEQUENCE', CAST(DATABASE() AS CHAR) \
    FROM information_schema.TABLES \
    WHERE TABLE_TYPE = 'SEQUENCE' AND TABLE_SCHEMA = COALESCE(DATABASE(), TABLE_SCHEMA) \
      AND TABLE_SCHEMA NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys') \
    ORDER BY TABLE_SCHEMA, TABLE_NAME";

pub(super) async fn routines(pool: &MySqlPool, flavor: Flavor) -> Result<Vec<Object>, Failure> {
    let mut rows: Vec<(String, String, String, Option<String>)> =
        sqlx::query_as(ROUTINES).fetch_all(pool).await.map_err(failed)?;
    if flavor == Flavor::Mariadb {
        rows.extend(
            sqlx::query_as::<_, (String, String, String, Option<String>)>(ROUTINES_SEQUENCES_MARIADB)
                .fetch_all(pool)
                .await
                .map_err(failed)?,
        );
    }
    Ok(rows
        .into_iter()
        .map(|(schema, name, kind, current)| Object {
            kind: match kind.to_ascii_uppercase().as_str() {
                "PROCEDURE" => Kind::Procedure,
                "SEQUENCE" => Kind::Sequence,
                _ => Kind::Function,
            },
            label: if current.as_deref() == Some(schema.as_str()) {
                name.clone()
            } else {
                format!("{schema}.{name}")
            },
            overload: None,
            schema,
            name,
            oid: None,
            for_triggers: false,
        })
        .collect())
}

const ROUTINE: &str = "\
    SELECT CAST(DTD_IDENTIFIER AS CHAR), CAST(IS_DETERMINISTIC AS CHAR), CAST(SQL_DATA_ACCESS AS CHAR), \
           CAST(SECURITY_TYPE AS CHAR), CAST(DEFINER AS CHAR), CAST(ROUTINE_COMMENT AS CHAR), \
           CAST(CURRENT_USER() AS CHAR) \
    FROM information_schema.ROUTINES \
    WHERE ROUTINE_SCHEMA = ? AND ROUTINE_NAME = ? AND ROUTINE_TYPE = ?";

const ROUTINE_PARAMETERS: &str = "\
    SELECT CAST(ORDINAL_POSITION AS SIGNED), CAST(PARAMETER_MODE AS CHAR), CAST(PARAMETER_NAME AS CHAR), \
           CAST(DTD_IDENTIFIER AS CHAR) \
    FROM information_schema.PARAMETERS \
    WHERE SPECIFIC_SCHEMA = ? AND SPECIFIC_NAME = ? AND ROUTINE_TYPE = ? AND ORDINAL_POSITION > 0 \
    ORDER BY ORDINAL_POSITION";

pub(super) async fn routine(pool: &MySqlPool, object: &Object) -> Result<Routine, Failure> {
    let kind = if object.kind == Kind::Procedure { "PROCEDURE" } else { "FUNCTION" };
    type Facts = (Option<String>, String, String, String, String, String, String);
    let row: Option<Facts> = sqlx::query_as(ROUTINE)
        .bind(&object.schema)
        .bind(&object.name)
        .bind(kind)
        .fetch_optional(pool)
        .await
        .map_err(failed)?;
    let Some((result, deterministic, data, security, definer, comment, current)) = row else {
        return Err(Failure::new(
            format!("{} isn't there any more", object.title()),
            "Refresh (⌘R) reads the list again.",
        ));
    };
    let raw: Vec<(i64, Option<String>, Option<String>, String)> = sqlx::query_as(ROUTINE_PARAMETERS)
        .bind(&object.schema)
        .bind(&object.name)
        .bind(kind)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
    let args: Vec<Argument> = raw
        .into_iter()
        .map(|(_, mode, name, type_name)| Argument {
            name: name.unwrap_or_default(),
            type_name,
            mode: match mode.as_deref() {
                Some("OUT") => "OUT",
                Some("INOUT") => "INOUT",
                _ => "IN",
            },
            default: None,
        })
        .collect();
    let target = TableRef { schema: Some(object.schema.clone()), name: object.name.clone(), is_view: false };
    let show = format!("SHOW CREATE {kind} {}", Dialect::Mysql.qualified(&target));
    let row = sqlx::query(AssertSqlSafe(show)).fetch_one(pool).await.map_err(failed)?;
    // NULL where this account may not see the body.
    let definition = optional_text(&row, 2);
    let mut facts = vec![
        ("Deterministic", if deterministic.eq_ignore_ascii_case("YES") { "yes" } else { "no" }.to_owned()),
        ("SQL data", data.to_lowercase()),
        ("Security", security.to_lowercase()),
        ("Definer", definer.clone()),
    ];
    if !comment.is_empty() {
        facts.push(("Comment", comment));
    }
    let open_sql = definition.as_deref().map(|d| {
        let note = (security.eq_ignore_ascii_case("DEFINER") && !same_account(&definer, &current))
            .then_some((definer.as_str(), current.as_str()));
        mysql_open_sql(object, d, note)
    });
    let returns = match (object.kind, result) {
        (Kind::Function, Some(result)) => Returns::Type(result),
        _ => Returns::Nothing,
    };
    let call = Some(mysql_call(object, &args));
    Ok(Routine {
        language: None,
        volatility: None,
        args,
        returns,
        facts,
        used_by: Vec::new(),
        definition,
        source: if object.kind == Kind::Procedure {
            "from SHOW CREATE PROCEDURE"
        } else {
            "from SHOW CREATE FUNCTION"
        },
        open_sql,
        call,
    })
}

/// What a MariaDB sequence holds: one row, read from the sequence itself.
const SEQUENCE_VALUES: &str = "\
    SELECT CAST(next_not_cached_value AS CHAR), CAST(minimum_value AS CHAR), CAST(maximum_value AS CHAR), \
           CAST(start_value AS CHAR), CAST(increment AS CHAR), CAST(cache_size AS CHAR), \
           CAST(cycle_option AS CHAR) \
    FROM ";

/// Columns whose default takes the sequence's values: MariaDB writes such a
/// default `nextval(`db`.`seq`)`.
const SEQUENCE_USERS: &str = "\
    SELECT CAST(c.TABLE_SCHEMA AS CHAR), CAST(c.TABLE_NAME AS CHAR), CAST(c.COLUMN_NAME AS CHAR), \
           CAST(c.COLUMN_DEFAULT AS CHAR), CAST(t.TABLE_TYPE AS CHAR), CAST(DATABASE() AS CHAR) \
    FROM information_schema.COLUMNS c JOIN information_schema.TABLES t \
      ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
    WHERE INSTR(c.COLUMN_DEFAULT, ?) > 0 \
    ORDER BY c.TABLE_SCHEMA, c.TABLE_NAME, c.ORDINAL_POSITION";

/// The defaults of a table's columns that take a sequence's values.
const SEQUENCES_OF: &str = "\
    SELECT CAST(column_default AS CHAR) FROM information_schema.columns \
    WHERE table_schema = ? AND table_name = ? AND column_default LIKE '%nextval(%' ORDER BY ordinal_position";

/// MariaDB's sequences that a table's defaults name. Others may take from them too, so each is
/// made only where it isn't there; SETVAL never sets one back.
pub(super) async fn numbering(pool: &MySqlPool, table: &TableRef) -> Result<Numbering, Failure> {
    let home = table.schema.clone().unwrap_or_default();
    let defaults: Vec<String> = sqlx::query_scalar(SEQUENCES_OF)
        .bind(&home)
        .bind(&table.name)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
    let mut names: Vec<(String, String)> = Vec::new();
    for named in defaults.iter().flat_map(|default| mariadb_sequences_in(default)) {
        if !names.contains(&named) {
            names.push(named);
        }
    }
    let mut all = Numbering::default();
    for (schema, sequence) in names {
        let from = Dialect::Mysql.in_schema(Some(&schema), &sequence);
        let row = sqlx::query(AssertSqlSafe(format!("SHOW CREATE SEQUENCE {from}")))
            .fetch_one(pool)
            .await
            .map_err(failed)?;
        let next: String = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT CAST(next_not_cached_value AS CHAR) FROM {from}"
        )))
        .fetch_one(pool)
        .await
        .map_err(failed)?;
        // Where the table is, it's found without saying so.
        let name = Dialect::Mysql.in_schema((schema != home).then_some(schema.as_str()), &sequence);
        let create = mariadb_sequence_ddl(&optional_text(&row, 1).unwrap_or_default());
        let quoted = format!("CREATE SEQUENCE {}", Dialect::Mysql.quote(&sequence));
        let clauses = create.strip_prefix(&quoted).unwrap_or(";");
        all.make.push(format!("CREATE SEQUENCE IF NOT EXISTS {name}{clauses}"));
        all.go_on.push(format!("SELECT SETVAL({name}, {next}, 0);"));
    }
    Ok(all)
}

pub(super) async fn sequence(pool: &MySqlPool, object: &Object) -> Result<Sequence, Failure> {
    let target = TableRef { schema: Some(object.schema.clone()), name: object.name.clone(), is_view: false };
    let name = Dialect::Mysql.qualified(&target);
    let no_such_table = |err: sqlx::Error| match &err {
        sqlx::Error::Database(db) if db.code().as_deref() == Some("42S02") => gone(object),
        _ => failed(err),
    };
    let row = sqlx::query(AssertSqlSafe(format!("SHOW CREATE SEQUENCE {name}")))
        .fetch_one(pool)
        .await
        .map_err(no_such_table)?;
    let create = optional_text(&row, 1).unwrap_or_default();
    type Values = (String, String, String, String, String, String, String);
    let (next, min, max, start, step, cache, cycles): Values =
        sqlx::query_as(AssertSqlSafe(format!("{SEQUENCE_VALUES}{name}")))
            .fetch_one(pool)
            .await
            .map_err(no_such_table)?;
    let users: Vec<(String, String, String, String, String, Option<String>)> = sqlx::query_as(SEQUENCE_USERS)
        .bind(format!("nextval({name})"))
        .fetch_all(pool)
        .await
        .map_err(failed)?;

    let type_name = mariadb_sequence_type(&create);
    let n = |v: &str| v.parse().map_or_else(|_| v.to_owned(), grouped);
    // The server hands out a cache's worth at a time and notes where the next
    // lot starts, so the next value is known only where nothing is cached.
    let cached = cache.parse::<i64>().map_or(true, |c| c > 1);
    let (next, next_fact) = if cached {
        (None, ("Next not cached", n(&next)))
    } else {
        (next.parse().ok(), ("Next value", n(&next)))
    };
    let facts = vec![
        ("Type", type_name.clone()),
        next_fact,
        ("Starts at", n(&start)),
        ("Step", n(&step)),
        ("Least", n(&min)),
        ("Greatest", n(&max)),
        ("Cache", n(&cache)),
        ("Cycles", if cycles == "1" { "yes" } else { "no" }.to_owned()),
    ];
    let used_by = users
        .into_iter()
        .map(|(schema, table, column, default, kind, current)| ColumnUse {
            label: if current.as_deref() == Some(schema.as_str()) {
                format!("{table}.{column}")
            } else {
                format!("{schema}.{table}.{column}")
            },
            table: TableRef { schema: Some(schema), name: table, is_view: kind == "VIEW" },
            default,
        })
        .collect();
    Ok(Sequence {
        type_name,
        next,
        facts,
        used_by,
        ddl: mariadb_sequence_ddl(&create),
        source: "from SHOW CREATE SEQUENCE",
    })
}

fn optional_text(row: &MySqlRow, i: usize) -> Option<String> {
    row.try_get::<Option<String>, _>(i).ok().flatten().or_else(|| {
        row.try_get::<Option<Vec<u8>>, _>(i).ok().flatten().map(|b| String::from_utf8_lossy(&b).into_owned())
    })
}

// ---- The cards in Relations --------------------------------------------------

const RELATIONS_COLUMNS: &str = "\
    SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(column_name AS CHAR), \
           CAST(column_type AS CHAR) \
    FROM information_schema.columns";

const RELATIONS_COLUMNS_END: &str = "ORDER BY table_schema, table_name, ordinal_position";

/// The columns in a primary or foreign key, which says which by what it points at.
const RELATIONS_KEYS: &str = "\
    SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(column_name AS CHAR), \
           CAST(constraint_name AS CHAR), CAST(referenced_table_name AS CHAR) \
    FROM information_schema.key_column_usage";

const RELATIONS_KEYS_END: &str = "AND (constraint_name = 'PRIMARY' OR referenced_table_name IS NOT NULL)";

pub(super) async fn card_columns(pool: &MySqlPool, tables: &[TableRef]) -> Result<CardColumns, Failure> {
    let mut out: CardColumns = HashMap::new();
    let pairs = vec!["(?, ?)"; tables.len()].join(", ");
    let place = |schema: &str, name: &str| {
        tables.iter().position(|t| t.schema.as_deref() == Some(schema) && t.name == name)
    };
    let mut keys: HashMap<(usize, String), (bool, bool)> = HashMap::new();
    let sql = format!("{RELATIONS_KEYS} WHERE (table_schema, table_name) IN ({pairs}) {RELATIONS_KEYS_END}");
    let mut query = sqlx::query_as::<_, (String, String, String, String, Option<String>)>(AssertSqlSafe(sql));
    for t in tables {
        query = query.bind(t.schema.clone().unwrap_or_default()).bind(t.name.clone());
    }
    for (schema, table, column, constraint, points_at) in query.fetch_all(pool).await.map_err(failed)? {
        if let Some(at) = place(&schema, &table) {
            let flags = keys.entry((at, column)).or_default();
            flags.0 |= constraint == "PRIMARY";
            flags.1 |= points_at.is_some();
        }
    }
    let sql =
        format!("{RELATIONS_COLUMNS} WHERE (table_schema, table_name) IN ({pairs}) {RELATIONS_COLUMNS_END}");
    let mut query = sqlx::query_as::<_, (String, String, String, String)>(AssertSqlSafe(sql));
    for t in tables {
        query = query.bind(t.schema.clone().unwrap_or_default()).bind(t.name.clone());
    }
    for (schema, table, name, type_name) in query.fetch_all(pool).await.map_err(failed)? {
        if let Some(at) = place(&schema, &table) {
            let (key, foreign) = keys.get(&(at, name.clone())).copied().unwrap_or_default();
            out.entry(at).or_default().push(CardColumn { name, type_name, key, foreign });
        }
    }
    Ok(out)
}

// ---- The schema as the AI is told it -----------------------------------------

/// MySQL keeps no version of its schema to read, so this sums a checksum of
/// each table, column, index column and foreign key `schema_text` would read.
const SCHEMA_MARK: &str = "\
    SELECT CAST(CONCAT_WS(' ', \
      (SELECT CONCAT(COUNT(*), ':', COALESCE(SUM(CRC32(CONCAT_WS(',', table_schema, table_name, column_name, \
                     column_type, is_nullable, column_key))), 0)) \
         FROM information_schema.columns WHERE table_schema = COALESCE(DATABASE(), table_schema) \
           AND table_schema NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys')), \
      (SELECT CONCAT(COUNT(*), ':', COALESCE(SUM(CRC32(CONCAT_WS(',', table_schema, table_name, index_name, \
                     column_name, seq_in_index, non_unique))), 0)) \
         FROM information_schema.statistics WHERE table_schema = COALESCE(DATABASE(), table_schema) \
           AND table_schema NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys')), \
      (SELECT CONCAT(COUNT(*), ':', COALESCE(SUM(CRC32(CONCAT_WS(',', table_schema, table_name, constraint_name, \
                     column_name, referenced_table_name, referenced_column_name))), 0)) \
         FROM information_schema.key_column_usage \
         WHERE referenced_table_name IS NOT NULL AND table_schema = COALESCE(DATABASE(), table_schema) \
           AND table_schema NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys')), \
      (SELECT CONCAT(COUNT(*), ':', COALESCE(SUM(CRC32(CONCAT_WS(',', table_schema, table_name, table_type))), 0)) \
         FROM information_schema.tables WHERE table_schema = COALESCE(DATABASE(), table_schema) \
           AND table_schema NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys'))) AS CHAR)";

const SCHEMA_COLUMNS: &str = "\
    SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(column_name AS CHAR), \
           CAST(column_type AS CHAR), CAST(is_nullable AS CHAR), CAST(column_key AS CHAR) \
    FROM information_schema.columns \
    WHERE table_schema = COALESCE(DATABASE(), table_schema) \
      AND table_schema NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys') \
    ORDER BY table_schema, table_name, ordinal_position";

const SCHEMA_FOREIGN: &str = "\
    SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(column_name AS CHAR), \
           CAST(referenced_table_name AS CHAR), CAST(referenced_column_name AS CHAR) \
    FROM information_schema.key_column_usage \
    WHERE referenced_table_name IS NOT NULL AND table_schema = COALESCE(DATABASE(), table_schema) \
      AND table_schema NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys') \
    ORDER BY table_schema, table_name, constraint_name, ordinal_position";

const SCHEMA_INDEXES: &str = "\
    SELECT CAST(table_schema AS CHAR), CAST(table_name AS CHAR), CAST(index_name AS CHAR), \
           CAST(MAX(non_unique) AS SIGNED), \
           CAST(GROUP_CONCAT(column_name ORDER BY seq_in_index SEPARATOR ', ') AS CHAR) \
    FROM information_schema.statistics \
    WHERE index_name <> 'PRIMARY' AND table_schema = COALESCE(DATABASE(), table_schema) \
      AND table_schema NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys') \
    GROUP BY table_schema, table_name, index_name \
    ORDER BY table_schema, table_name, index_name";

pub(super) async fn server_version(pool: &MySqlPool, flavor: &Flavor) -> Result<String, Failure> {
    sqlx::query_scalar("SELECT CAST(CONCAT(?, ' ', VERSION()) AS CHAR)")
        .bind(flavor.name())
        .fetch_one(pool)
        .await
        .map_err(failed)
}

pub(super) async fn every_column(pool: &MySqlPool) -> Result<EveryColumn, Failure> {
    let rows = sqlx::query_as::<_, (String, String, String, String, String, String)>(SCHEMA_COLUMNS);
    let mut all = EveryColumn::new();
    for (schema, table, name, type_name, ..) in rows.fetch_all(pool).await.map_err(failed)? {
        all.entry((Some(schema), table)).or_default().push((name, type_name));
    }
    Ok(all)
}

pub(super) async fn schema_details(pool: &MySqlPool) -> Result<Details, Failure> {
    let columns = sqlx::query_as::<_, (String, String, String, String, String, String)>(SCHEMA_COLUMNS)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
    let foreign = sqlx::query_as::<_, (String, String, String, String, String)>(SCHEMA_FOREIGN)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
    let indexes = sqlx::query_as::<_, (String, String, String, i64, String)>(SCHEMA_INDEXES)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
    let mut details = Details::default();
    let mut keys: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for (schema, table, column, type_name, nullable, key) in columns {
        let null = if nullable == "NO" { " not null" } else { "" };
        if key == "PRI" {
            keys.entry((schema.clone(), table.clone())).or_default().push(column.clone());
        }
        details.add((schema, table), format!("{column} {type_name}{null}"));
    }
    for (table, columns) in keys {
        details.add(table, format!("primary key ({})", columns.join(", ")));
    }
    for (schema, table, column, target, target_column) in foreign {
        details.add((schema, table), format!("foreign key ({column}) references {target}({target_column})"));
    }
    for (schema, table, name, non_unique, columns) in indexes {
        let unique = if non_unique == 0 { "unique " } else { "" };
        details.add((schema, table), format!("{unique}index {name} ({columns})"));
    }
    Ok(details)
}

pub(super) async fn schema_mark(pool: &MySqlPool) -> Result<String, Failure> {
    sqlx::query_scalar(SCHEMA_MARK).fetch_one(pool).await.map_err(failed)
}

fn failed(err: sqlx::Error) -> Failure {
    Failure::of(&err)
}
