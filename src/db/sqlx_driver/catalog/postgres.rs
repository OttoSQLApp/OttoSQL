//! PostgreSQL's catalog: what it says about its tables, columns, keys,
//! structure, routines and schema, read through sqlx.

use std::collections::HashMap;

use sqlx::postgres::{PgConnection, PgExecutor, PgPool};

use super::super::batch::{ask, postgres_text};
use crate::db::Failure;
use crate::db::browse::{Column, Dialect, Numbered, TableInfo, TableRef, column};
use crate::db::catalog::{CardColumns, ColumnsAndKey, EveryColumn, Numbering};
use crate::db::check::Details;
use crate::db::relations::CardColumn;
use crate::db::routines::{
    self, Argument, ColumnUse, Kind, Object, Returns, Routine, Sequence, gone, grouped, identity_options,
    postgres_call, sequence_ddl,
};
use crate::db::structure::{
    Check, ColumnDef, Ddl, Dependent, ForeignKey, Index, IndexKind, Item, PgColumn, PgConstraint,
    PgReference, PgTrigger, Reference, Structure, Trigger, finish_pg, group_references, index_columns,
    index_condition, literal, names_used, pg_action, pg_trigger_kind,
};

// ---- Tables ------------------------------------------------------------------

/// A table that only inherits from another isn't a partition: that one's kind is 'r'.
const TABLES: &str = "\
    SELECT n.nspname::text, c.relname::text, c.relkind::text, c.reltuples::bigint, \
           pn.nspname::text, p.relname::text \
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
    LEFT JOIN (pg_inherits i JOIN pg_class p ON p.oid = i.inhparent AND p.relkind = 'p' \
               JOIN pg_namespace pn ON pn.oid = p.relnamespace) ON i.inhrelid = c.oid \
    WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') \
      AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
      AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%' \
    ORDER BY n.nspname <> 'public', n.nspname, c.relname";

pub(super) async fn tables(pool: &PgPool) -> Result<Vec<TableInfo>, Failure> {
    type Table = (String, String, String, i64, Option<String>, Option<String>);
    Ok(sqlx::query_as::<_, Table>(TABLES)
        .fetch_all(pool)
        .await
        .map_err(failed)?
        .into_iter()
        .map(|(schema, name, kind, estimate, of_schema, of)| TableInfo {
            label: if schema == "public" { name.clone() } else { format!("{schema}.{name}") },
            materialized: kind == "m",
            table: TableRef { schema: Some(schema), name, is_view: kind == "v" || kind == "m" },
            // reltuples is -1 until the table has been analysed.
            estimated_rows: u64::try_from(estimate).ok(),
            dictionary: false,
            partition_of: of.map(|name| TableRef { schema: of_schema, name, is_view: false }),
        })
        .collect())
}

// ---- Databases ---------------------------------------------------------------

const DATABASES: &str = "\
    SELECT datname::text FROM pg_database \
    WHERE datallowconn AND NOT datistemplate AND has_database_privilege(datname, 'CONNECT') \
    ORDER BY datname";

pub(super) async fn databases(pool: &PgPool) -> Result<Vec<String>, Failure> {
    sqlx::query_scalar(DATABASES).fetch_all(pool).await.map_err(failed)
}

// ---- A table's columns and key -----------------------------------------------

/// Older servers have no `attgenerated` (before 12) or `attidentity` (10), which this way are
/// only missing.
const TABLE_COLUMNS: &str = "\
    SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), \
           COALESCE(to_json(a)->>'attgenerated', '') <> '', COALESCE(to_json(a)->>'attidentity', '') = 'a' \
    FROM pg_attribute a \
    WHERE a.attrelid = $1::regclass AND a.attnum > 0 AND NOT a.attisdropped \
    ORDER BY a.attnum";

const TABLE_KEY: &str = "\
    SELECT a.attname::text, format_type(a.atttypid, a.atttypmod) \
    FROM pg_index i JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
    WHERE i.indrelid = $1::regclass AND i.indisprimary \
    ORDER BY array_position(i.indkey::int2[], a.attnum)";

/// Whether its rows have an address of their own: not a view's, nor another server's.
const TABLE_STORED: &str = "SELECT relkind IN ('r', 'p', 'm') FROM pg_class WHERE oid = $1::regclass";

/// `questions` about `table`, their `$1`, to ask in one trip.
fn about(table: &TableRef, questions: &[&str]) -> String {
    questions.join(";\n").replace("$1", &postgres_text(&Dialect::Postgres.qualified(table)))
}

pub(super) async fn columns_and_key(pool: &PgPool, table: &TableRef) -> Result<ColumnsAndKey, Failure> {
    columns_and_key_on(&mut *pool.acquire().await.map_err(failed)?, table).await
}

pub(in crate::db::sqlx_driver) async fn columns_and_key_on(
    conn: &mut PgConnection,
    table: &TableRef,
) -> Result<ColumnsAndKey, Failure> {
    let mut answers = ask(conn, about(table, &[TABLE_COLUMNS, TABLE_KEY, TABLE_STORED])).await;
    let columns = answers
        .read::<(String, String, bool, bool)>()
        .map_err(failed)?
        .into_iter()
        .map(|(name, type_name, generated, always)| Column {
            generated,
            numbered: always.then_some(Numbered::Overriding),
            ..column(name, type_name, false)
        })
        .collect();
    let key: Vec<(String, String)> = answers.read().map_err(failed)?;
    let stored = answers.read::<(bool,)>().map_err(failed)?.first().is_some_and(|(stored,)| *stored);
    // Where it is in its table, which for a partitioned one is one of many.
    let apart: &[&str] = if stored && key.is_empty() { &["tableoid", "ctid"] } else { &[] };
    let apart = apart.iter().map(|&name| name.to_owned()).collect();
    // It sorts from an index whichever way the key goes: only rows that tie are left to sort.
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

// ---- What a table's numbers come from ----------------------------------------

/// The sequences behind its identity columns, and those its defaults name; which of these a
/// column owns, as a serial's does; and each one's last value, where the user may read it: as
/// pg_sequences has it, which reads every sequence there is, and fails if one goes meanwhile.
const NUMBER_SOURCES: &str = "\
    SELECT a.attname::text, quote_ident(a.attname), \
           a.atttypid IN ('int2'::regtype, 'int4'::regtype, 'int8'::regtype), \
           CASE WHEN t.identity THEN 'i' WHEN o.objid IS NOT NULL THEN 'o' ELSE 'u' END, \
           format('%I.%I', n.nspname, c.relname), format_type(s.seqtypid, NULL), \
           s.seqstart, s.seqincrement, s.seqmin, s.seqmax, s.seqcache, s.seqcycle, \
           CASE WHEN has_sequence_privilege(c.oid, 'SELECT, USAGE') THEN pg_sequence_last_value(c.oid) END, \
           has_sequence_privilege(c.oid, 'SELECT, USAGE') \
    FROM (SELECT d.objid AS seq, d.refobjsubid AS num, true AS identity FROM pg_depend d \
          WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass \
            AND d.refobjid = $1::regclass AND d.deptype = 'i' \
          UNION \
          SELECT d.refobjid, ad.adnum, false FROM pg_attrdef ad \
          JOIN pg_depend d ON d.classid = 'pg_attrdef'::regclass AND d.objid = ad.oid \
           AND d.refclassid = 'pg_class'::regclass WHERE ad.adrelid = $1::regclass) t \
    JOIN pg_sequence s ON s.seqrelid = t.seq JOIN pg_class c ON c.oid = t.seq \
    JOIN pg_namespace n ON n.oid = c.relnamespace \
    JOIN pg_attribute a ON a.attrelid = $1::regclass AND a.attnum = t.num \
    LEFT JOIN pg_depend o ON o.classid = 'pg_class'::regclass AND o.objid = t.seq \
     AND o.refclassid = 'pg_class'::regclass AND o.refobjid = $1::regclass AND o.refobjsubid = t.num \
     AND o.deptype = 'a' \
    ORDER BY a.attnum, 5";

/// A sequence a column takes its numbers from.
struct NumberSource {
    column: String,
    quoted: String,
    /// The column holds whole numbers, so the highest of them stands in for the last given.
    whole_numbers: bool,
    takes: Takes,
    /// Qualified, quoted where need be.
    name: String,
    type_name: String,
    start: i64,
    step: i64,
    min: i64,
    max: i64,
    cache: i64,
    cycles: bool,
    /// `None` when it hasn't given any, or `last_known` is false.
    last: Option<i64>,
    last_known: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Takes {
    /// The column's own, made and dropped with it.
    Identity,
    /// The column owns it: a serial's.
    Owned,
    /// One the default only names, which others may take from too.
    Named,
}

async fn number_sources(executor: impl PgExecutor<'_>, table: &str) -> Result<Vec<NumberSource>, Failure> {
    type Row =
        (String, String, bool, String, String, String, i64, i64, i64, i64, i64, bool, Option<i64>, bool);
    let rows: Vec<Row> =
        sqlx::query_as(NUMBER_SOURCES).bind(table).fetch_all(executor).await.map_err(failed)?;
    let source = |r: Row| NumberSource {
        column: r.0,
        quoted: r.1,
        whole_numbers: r.2,
        takes: match r.3.as_str() {
            "i" => Takes::Identity,
            "o" => Takes::Owned,
            _ => Takes::Named,
        },
        name: r.4,
        type_name: r.5,
        start: r.6,
        step: r.7,
        min: r.8,
        max: r.9,
        cache: r.10,
        cycles: r.11,
        last: r.12,
        last_known: r.13,
    };
    Ok(rows.into_iter().map(source).collect())
}

pub(super) async fn numbering(pool: &PgPool, table: &TableRef) -> Result<Numbering, Failure> {
    let name = |name: &str| Dialect::Postgres.identifier(name);
    // Bare where it can be, as its CREATE TABLE has it.
    let named = match &table.schema {
        Some(schema) => format!("{}.{}", name(schema), name(&table.name)),
        None => name(&table.name),
    };
    Ok(numbering_of(&named, &number_sources(pool, &named).await?))
}

/// As pg_dump has it: a serial's sequence made first, then given to its column, and each set to
/// its last value once the rows are in. One that others may use too is made only where it isn't
/// there yet, and never set back.
fn numbering_of(table: &str, sources: &[NumberSource]) -> Numbering {
    let mut all = Numbering::default();
    let mut seen: Vec<&str> = Vec::new();
    for s in sources {
        if seen.contains(&s.name.as_str()) {
            continue;
        }
        seen.push(&s.name);
        let make =
            |name: &str| sequence_ddl(name, &s.type_name, s.start, s.step, s.min, s.max, s.cache, s.cycles);
        match s.takes {
            Takes::Identity => {}
            Takes::Owned => {
                all.make.push(make(&s.name));
                all.go_on.push(format!("ALTER SEQUENCE {} OWNED BY {table}.{};", s.name, s.quoted));
            }
            Takes::Named => all.make.push(make(&format!("IF NOT EXISTS {}", s.name))),
        }
        let up = s.step > 0;
        let last = match s.last {
            Some(last) => last.to_string(),
            // It hasn't given any: it starts where it was made to.
            None if s.last_known => continue,
            // May not be read, as when only the tables were granted: then what's in the column.
            None if s.whole_numbers => {
                format!("(SELECT {}({}) FROM {table})", if up { "max" } else { "min" }, s.quoted)
            }
            None => continue,
        };
        let sequence = literal(&s.name);
        all.go_on.push(match s.takes {
            Takes::Identity => format!(
                "SELECT setval(pg_get_serial_sequence({}, {}), {last});",
                literal(table),
                literal(&s.column)
            ),
            Takes::Owned => format!("SELECT setval({sequence}, {last});"),
            Takes::Named => {
                let further = if up { "GREATEST" } else { "LEAST" };
                format!("SELECT setval({sequence}, {further}({last}, last_value)) FROM {};", s.name)
            }
        });
    }
    all
}

// ---- A table's structure -----------------------------------------------------

const STRUCTURE_RELATION: &str = "\
    SELECT format('%I.%I', n.nspname, c.relname), c.relkind::text, c.relpersistence::text, \
           obj_description(c.oid, 'pg_class'), pg_size_pretty(pg_total_relation_size(c.oid)), \
           CASE WHEN c.relkind IN ('v', 'm') THEN pg_get_viewdef(c.oid, true) END \
    FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.oid = $1::regclass";

const STRUCTURE_COLUMNS: &str = "\
    SELECT a.attname::text, quote_ident(a.attname), format_type(a.atttypid, a.atttypmod), NOT a.attnotnull, \
           pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, a.attgenerated::text, \
           col_description(a.attrelid, a.attnum) \
    FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
    WHERE a.attrelid = $1::regclass AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum";

/// What the foreign key `$key` was made with, where PostgreSQL made it from another: the table
/// it's on (`conrelid`) or the one it points at (`confrelid`). A key to a table in partitions
/// has one more for each of them, and a table's partitions each have its keys.
macro_rules! made_with {
    ($key:literal, $table:literal) => {
        concat!(
            "(WITH RECURSIVE up (parent, made_with) AS (SELECT ",
            $key,
            ".conparentid, ",
            $key,
            ".",
            $table,
            " UNION ALL SELECT o.conparentid, o.",
            $table,
            " FROM up JOIN pg_constraint o ON o.oid = up.parent) SELECT made_with FROM up WHERE parent = 0)"
        )
    };
}

/// Keys, unique and exclusion constraints, checks and foreign keys, in the order
/// CREATE TABLE lists them. NOT NULL constraints (PostgreSQL 18) stay on their columns.
/// A key to a table in partitions is listed once, not again for each of them.
const STRUCTURE_CONSTRAINTS: &str = concat!(
    "\
    SELECT c.conname::text, quote_ident(c.conname), c.contype::text, pg_get_constraintdef(c.oid), \
           ARRAY(SELECT a.attname::text FROM unnest(c.conkey) WITH ORDINALITY k(num, ord) \
                 JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.num ORDER BY k.ord), \
           ic.relname::text, fn.nspname::text, fc.relname::text, \
           ARRAY(SELECT a.attname::text FROM unnest(c.confkey) WITH ORDINALITY k(num, ord) \
                 JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.num ORDER BY k.ord), \
           c.confupdtype::text, c.confdeltype::text \
    FROM pg_constraint c \
    LEFT JOIN pg_class ic ON ic.oid = c.conindid \
    LEFT JOIN pg_class fc ON fc.oid = c.confrelid \
    LEFT JOIN pg_namespace fn ON fn.oid = fc.relnamespace \
    WHERE c.conrelid = $1::regclass AND c.contype IN ('p', 'u', 'x', 'c', 'f') \
      AND (c.contype <> 'f' OR c.confrelid = ",
    made_with!("c", "confrelid"),
    ") ORDER BY position(c.contype::text IN 'puxcf'), c.conname"
);

const STRUCTURE_INDEXES: &str = "\
    SELECT ic.relname::text, i.indisprimary, i.indisunique, am.amname::text, pg_get_indexdef(i.indexrelid), \
           ARRAY(SELECT a.attname::text FROM unnest(i.indkey::int2[]) WITH ORDINALITY k(num, ord) \
                 JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.num ORDER BY k.ord) \
    FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid JOIN pg_am am ON am.oid = ic.relam \
    WHERE i.indrelid = $1::regclass ORDER BY i.indisprimary DESC, ic.relname";

/// The keys of a table in partitions are listed once, not again for each of them.
const STRUCTURE_REFERENCED_BY: &str = concat!(
    "\
    SELECT c.conname::text, rn.nspname::text, r.relname::text, \
           ARRAY(SELECT a.attname::text FROM unnest(c.conkey) WITH ORDINALITY k(num, ord) \
                 JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.num ORDER BY k.ord), \
           ARRAY(SELECT a.attname::text FROM unnest(c.confkey) WITH ORDINALITY k(num, ord) \
                 JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.num ORDER BY k.ord), \
           c.confdeltype::text \
    FROM pg_constraint c JOIN pg_class r ON r.oid = c.conrelid JOIN pg_namespace rn ON rn.oid = r.relnamespace \
    WHERE c.confrelid = $1::regclass AND c.contype = 'f' AND c.conrelid = ",
    made_with!("c", "conrelid"),
    " ORDER BY rn.nspname, r.relname, c.conname"
);

const STRUCTURE_TRIGGERS: &str = "\
    SELECT t.tgname::text, pg_get_triggerdef(t.oid), t.tgenabled::text, t.tgtype::int4, \
           ARRAY(SELECT a.attname::text FROM unnest(t.tgattr::int2[]) WITH ORDINALITY k(num, ord) \
                 JOIN pg_attribute a ON a.attrelid = t.tgrelid AND a.attnum = k.num ORDER BY k.ord), \
           format('%I.%I()', pn.nspname, p.proname), pg_get_functiondef(p.oid), \
           pn.nspname::text, p.proname::text, p.oid::bigint \
    FROM pg_trigger t JOIN pg_proc p ON p.oid = t.tgfoid JOIN pg_namespace pn ON pn.oid = p.pronamespace \
    WHERE t.tgrelid = $1::regclass AND NOT t.tgisinternal ORDER BY t.tgname";

/// Views (and materialized views) whose rules read the table, with the columns they use.
const STRUCTURE_VIEWS: &str = "\
    SELECT format('%I.%I', vn.nspname, v.relname), vn.nspname::text, v.relname::text, v.relkind::text, \
           pg_get_viewdef(v.oid, true), \
           ARRAY(SELECT DISTINCT a.attname::text FROM pg_depend d JOIN pg_attribute a \
                   ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid \
                 WHERE d.classid = 'pg_rewrite'::regclass AND d.objid = r.oid \
                   AND d.refobjid = $1::regclass AND d.refobjsubid > 0 ORDER BY 1) \
    FROM pg_rewrite r JOIN pg_class v ON v.oid = r.ev_class JOIN pg_namespace vn ON vn.oid = v.relnamespace \
    WHERE v.oid <> $1::regclass AND v.relkind IN ('v', 'm') AND r.oid IN \
          (SELECT objid FROM pg_depend WHERE classid = 'pg_rewrite'::regclass AND refobjid = $1::regclass) \
    ORDER BY 1";

/// What each column's enum can be. Not that of its domain, which `= 'new'` can't be said of:
/// there's no such operator.
const STRUCTURE_CHOICES: &str = "\
    SELECT a.attname::text, array_agg(e.enumlabel::text ORDER BY e.enumsortorder) \
    FROM pg_attribute a JOIN pg_enum e ON e.enumtypid = a.atttypid \
    WHERE a.attrelid = $1::regclass AND a.attnum > 0 AND NOT a.attisdropped \
    GROUP BY a.attnum, a.attname ORDER BY a.attnum";

pub(super) async fn structure(pool: &PgPool, table: &TableRef) -> Result<Structure, Failure> {
    let name = Dialect::Postgres.qualified(table);
    let mut conn = pool.acquire().await.map_err(failed)?;
    let questions = [
        STRUCTURE_RELATION,
        STRUCTURE_COLUMNS,
        STRUCTURE_TRIGGERS,
        STRUCTURE_CONSTRAINTS,
        STRUCTURE_INDEXES,
        STRUCTURE_REFERENCED_BY,
        STRUCTURE_VIEWS,
        STRUCTURE_CHOICES,
    ];
    let mut answers = ask(&mut *conn, about(table, &questions)).await;
    type Relation = (String, String, String, Option<String>, String, Option<String>);
    let relation: Vec<Relation> = answers.read().map_err(failed)?;
    let (relation, kind, persistence, comment, size, definition) =
        relation.into_iter().next().ok_or_else(|| failed(sqlx::Error::RowNotFound))?;
    let raw_columns: Vec<PgColumn> = answers.read().map_err(failed)?;
    let raw_triggers: Vec<PgTrigger> = answers.read().map_err(failed)?;
    // A view has none of these.
    let raw_constraints: Vec<PgConstraint> = answers.read().map_err(failed)?;
    let raw_indexes: Vec<(String, bool, bool, String, String, Vec<String>)> =
        answers.read().map_err(failed)?;
    let raw_refs: Vec<PgReference> = answers.read().map_err(failed)?;
    let raw_views: Vec<(String, String, String, String, String, Vec<String>)> =
        answers.read().map_err(failed)?;
    let choices: Vec<(String, Vec<String>)> = answers.read().map_err(failed)?;
    // Few tables have one, and it's asked of every sequence there is.
    let identities = if raw_columns.iter().any(|c| !c.5.is_empty()) {
        number_sources(&mut *conn, &name).await?
    } else {
        Vec::new()
    };
    drop(conn);
    let label = |nsp: &str, rel: &str| if nsp == "public" { rel.to_owned() } else { format!("{nsp}.{rel}") };
    let primary: Vec<&String> = raw_constraints.iter().filter(|c| c.2 == "p").flat_map(|c| &c.4).collect();

    let columns: Vec<ColumnDef> = raw_columns
        .iter()
        .map(|(name, _, type_name, nullable, default, identity, generated, comment)| ColumnDef {
            name: name.clone(),
            type_name: type_name.clone(),
            nullable: *nullable,
            primary_key: primary.contains(&name),
            default: if identity.is_empty() && generated.is_empty() { default.clone() } else { None },
            automatic: if !identity.is_empty() {
                Some("identity")
            } else if !generated.is_empty() {
                Some("generated")
            } else {
                None
            },
            comment: comment.clone(),
        })
        .collect();
    let column_at = |name: &str| columns.iter().position(|c| c.name == name);

    let mut triggers = Vec::new();
    let mut trigger_sql = Vec::new();
    for (name, def, enabled, kind, of, function, function_sql, schema, proname, oid) in raw_triggers {
        let (timing, events) = pg_trigger_kind(kind, &of);
        let mut uses = of.clone();
        for name in names_used(&function_sql, Dialect::Postgres, &columns) {
            if !uses.contains(&name) {
                uses.push(name);
            }
        }
        triggers.push(Trigger {
            name,
            timing,
            events,
            each_row: kind & 1 != 0,
            action: format!("runs {function}"),
            function: Some(Object {
                for_triggers: true,
                ..Object::postgres(routines::Kind::Function, schema, proname, oid)
            }),
            enabled: enabled != "D",
            definition: def.clone(),
            uses,
        });
        trigger_sql.push(def);
    }

    let mut ddl = Ddl::default();
    if let Some(def) = definition {
        let what = if kind == "m" { "MATERIALIZED VIEW" } else { "VIEW" };
        ddl.add(&format!("CREATE {what} {relation} AS"), &[]);
        ddl.add(def.trim_end(), &[]);
        let structure = Structure {
            columns,
            triggers,
            source: "from pg_get_viewdef",
            server: "PostgreSQL",
            is_view: true,
            choices,
            ..Default::default()
        };
        return Ok(finish_pg(structure, ddl, &relation, comment, &trigger_sql, size));
    }

    let backing: Vec<(&str, &str)> = raw_constraints
        .iter()
        .filter_map(|c| {
            c.5.as_deref().filter(|_| matches!(c.2.as_str(), "p" | "u" | "x")).map(|i| (i, c.2.as_str()))
        })
        .collect();
    let indexes: Vec<Index> = raw_indexes
        .iter()
        .map(|(name, primary, unique, method, def, covers)| Index {
            name: name.clone(),
            columns: index_columns(def).unwrap_or_else(|| covers.join(", ")),
            covers: covers.clone(),
            unique: *unique,
            kind: if *primary {
                IndexKind::PrimaryKey
            } else if backing.iter().any(|(i, kind)| i == name && *kind == "u") {
                IndexKind::UniqueKey
            } else {
                IndexKind::Index
            },
            method: Some(method.clone()),
            definition: Some(def.clone()),
            condition: index_condition(def),
        })
        .collect();

    let mut checks = Vec::new();
    let mut foreign_keys = Vec::new();
    // Each item inside CREATE TABLE, as its lines and what they define.
    let mut items: Vec<(String, Vec<Item>)> = raw_columns
        .iter()
        .enumerate()
        .map(|(i, (name, quoted, type_name, nullable, default, identity, generated, _))| {
            let mut line = format!("    {quoted} {type_name}");
            let options = || {
                let of_it = identities.iter().find(|s| s.takes == Takes::Identity && s.column == *name);
                of_it.map_or_else(String::new, |s| {
                    identity_options(&s.type_name, s.start, s.step, s.min, s.max, s.cache, s.cycles)
                })
            };
            match (identity.as_str(), generated.as_str(), default) {
                ("a", _, _) => line.push_str(&format!(" GENERATED ALWAYS AS IDENTITY{}", options())),
                ("d", _, _) => line.push_str(&format!(" GENERATED BY DEFAULT AS IDENTITY{}", options())),
                (_, "s", Some(expr)) => line.push_str(&format!(" GENERATED ALWAYS AS ({expr}) STORED")),
                (_, "v", Some(expr)) => line.push_str(&format!(" GENERATED ALWAYS AS ({expr}) VIRTUAL")),
                (_, _, Some(expr)) => line.push_str(&format!(" DEFAULT {expr}")),
                _ => {}
            }
            if !nullable && identity.is_empty() {
                line.push_str(" NOT NULL");
            }
            (line, vec![Item::Column(i)])
        })
        .collect();
    for (name, quoted, kind, def, keys, index, fk_schema, fk_table, fk_keys, on_update, on_delete) in
        &raw_constraints
    {
        let mut defines = Vec::new();
        match kind.as_str() {
            "p" | "u" | "x" => {
                if let Some(i) = index.as_ref().and_then(|ix| indexes.iter().position(|x| &x.name == ix)) {
                    defines.push(Item::Index(i));
                }
                if let [only] = keys.as_slice() {
                    defines.extend(column_at(only).map(Item::Column));
                }
            }
            "c" => {
                defines.push(Item::Check(checks.len()));
                checks.push(Check {
                    name: Some(name.clone()),
                    expression: def.strip_prefix("CHECK ").unwrap_or(def).to_owned(),
                    column: if let [only] = keys.as_slice() { Some(only.clone()) } else { None },
                    in_column: false,
                });
            }
            _ => {
                defines.push(Item::ForeignKey(foreign_keys.len()));
                let (nsp, rel) =
                    (fk_schema.clone().unwrap_or_default(), fk_table.clone().unwrap_or_default());
                foreign_keys.push(ForeignKey {
                    name: Some(name.clone()),
                    columns: keys.clone(),
                    target_label: label(&nsp, &rel),
                    target: TableRef { schema: Some(nsp), name: rel, is_view: false },
                    target_columns: fk_keys.clone(),
                    on_update: pg_action(on_update),
                    on_delete: pg_action(on_delete),
                });
            }
        }
        items.push((format!("    CONSTRAINT {quoted} {def}"), defines));
    }
    let unlogged = if persistence == "u" { "UNLOGGED " } else { "" };
    ddl.add(&format!("CREATE {unlogged}TABLE {relation} ("), &[]);
    let last = items.len().saturating_sub(1);
    for (i, (line, defines)) in items.iter().enumerate() {
        ddl.add(&format!("{line}{}", if i < last { "," } else { "" }), defines);
    }
    ddl.add(");", &[]);
    // Indexes behind a constraint come with it; the others are their own statement.
    let own: Vec<(usize, &String)> = raw_indexes
        .iter()
        .enumerate()
        .filter(|(_, ix)| !backing.iter().any(|(name, _)| ix.0 == *name))
        .map(|(i, ix)| (i, &ix.4))
        .collect();
    if !own.is_empty() {
        ddl.gap();
    }
    for (i, def) in own {
        ddl.add(&format!("{def};"), &[Item::Index(i)]);
    }
    let commented: Vec<(usize, &String, &String)> = raw_columns
        .iter()
        .enumerate()
        .filter_map(|(i, c)| c.7.as_ref().map(|comment| (i, &c.1, comment)))
        .collect();
    if !commented.is_empty() {
        ddl.gap();
    }
    for (i, quoted, comment) in commented {
        ddl.add(
            &format!("COMMENT ON COLUMN {relation}.{quoted} IS {};", literal(comment)),
            &[Item::Column(i)],
        );
    }

    let referenced_by =
        group_references(raw_refs.into_iter().map(|(name, nsp, rel, cols, to, rule)| Reference {
            name: Some(name),
            label: label(&nsp, &rel),
            table: TableRef { schema: Some(nsp), name: rel, is_view: false },
            columns: cols,
            refers_to: to,
            on_delete: pg_action(&rule),
        }));
    let views = raw_views
        .into_iter()
        .map(|(quoted, nsp, rel, kind, def, uses)| {
            let what = if kind == "m" { "MATERIALIZED VIEW" } else { "VIEW" };
            Dependent {
                definition: format!("CREATE {what} {quoted} AS\n{}", def.trim_end().trim_end_matches(';')),
                name: quoted,
                label: label(&nsp, &rel),
                uses,
                materialized: kind == "m",
                into: None,
            }
        })
        .collect();
    let structure = Structure {
        columns,
        indexes,
        foreign_keys,
        referenced_by,
        checks,
        choices,
        triggers,
        views,
        source: "rebuilt from pg_catalog",
        server: "PostgreSQL",
        ..Default::default()
    };
    Ok(finish_pg(structure, ddl, &relation, comment, &trigger_sql, size))
}

// ---- Functions, procedures and sequences -------------------------------------

/// Functions and procedures, then standalone sequences, outside the system's
/// schemas; an extension's own, and sequences a column owns, left out.
const ROUTINES: &str = "\
    SELECT * FROM ( \
        SELECT n.nspname::text, p.proname::text, p.prokind::text, oidvectortypes(p.proargtypes)::text, \
               p.oid::bigint, p.prorettype IN ('trigger'::regtype, 'event_trigger'::regtype) \
        FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
        WHERE p.prokind IN ('f', 'p') \
          AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
          AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%' \
          AND NOT EXISTS (SELECT 1 FROM pg_depend d \
                          WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e') \
        UNION ALL \
        SELECT n.nspname::text, c.relname::text, 'S'::text, ''::text, c.oid::bigint, false \
        FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
        WHERE c.relkind = 'S' \
          AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
          AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%' \
          AND NOT EXISTS (SELECT 1 FROM pg_depend d \
                          WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid \
                            AND d.deptype IN ('a', 'i', 'e')) \
    ) o (schema, name, kind, args, oid, for_triggers) \
    ORDER BY schema <> 'public', schema, name, args";

pub(super) async fn routines(pool: &PgPool) -> Result<Vec<Object>, Failure> {
    let rows: Vec<(String, String, String, String, i64, bool)> =
        sqlx::query_as(ROUTINES).fetch_all(pool).await.map_err(failed)?;
    let mut list: Vec<Object> = rows
        .into_iter()
        .map(|(schema, name, kind, args, oid, for_triggers)| {
            let kind = match kind.as_str() {
                "p" => Kind::Procedure,
                "S" => Kind::Sequence,
                _ => Kind::Function,
            };
            let overload = Some(format!("({args})"));
            Object { overload, for_triggers, ..Object::postgres(kind, schema, name, oid) }
        })
        .collect();
    // Argument types only where they tell routines of one name apart.
    let named = |o: &Object| (o.schema.clone(), o.name.clone(), o.kind == Kind::Sequence);
    let counts = list.iter().fold(std::collections::HashMap::new(), |mut m, o| {
        *m.entry(named(o)).or_insert(0) += 1;
        m
    });
    for o in &mut list {
        if o.kind == Kind::Sequence || counts[&named(o)] < 2 {
            o.overload = None;
        }
    }
    Ok(list)
}

const ROUTINE: &str = "\
    SELECT p.prokind::text, l.lanname::text, p.provolatile::text, p.proparallel::text, p.prosecdef, \
           pg_get_function_result(p.oid), obj_description(p.oid, 'pg_proc'), pg_get_functiondef(p.oid), \
           p.proretset \
    FROM pg_proc p JOIN pg_language l ON l.oid = p.prolang \
    WHERE p.oid::bigint = $1";

/// Each argument in order, with its mode and default. A RETURNS TABLE's
/// columns are among them, as mode t.
const ROUTINE_ARGUMENTS: &str = "\
    SELECT a.n::int4, COALESCE(p.proargnames[a.n], '')::text, format_type(a.t, NULL)::text, \
           COALESCE(p.proargmodes[a.n]::text, 'i'), pg_get_function_arg_default(p.oid, a.n::int4) \
    FROM pg_proc p, unnest(COALESCE(p.proallargtypes, p.proargtypes::oid[])) WITH ORDINALITY AS a (t, n) \
    WHERE p.oid::bigint = $1 ORDER BY a.n";

const ROUTINE_TRIGGERS: &str = "\
    SELECT t.tgname::text, n.nspname::text, c.relname::text, c.relkind::text \
    FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
    WHERE t.tgfoid::bigint = $1 AND NOT t.tgisinternal ORDER BY n.nspname, c.relname, t.tgname";

pub(super) async fn routine(pool: &PgPool, object: &Object) -> Result<Routine, Failure> {
    let oid = object.oid.ok_or_else(|| Failure::plain("No such function"))?;
    type Facts = (String, String, String, String, bool, Option<String>, Option<String>, String, bool);
    let row: Option<Facts> = sqlx::query_as(ROUTINE).bind(oid).fetch_optional(pool).await.map_err(failed)?;
    let Some((kind, language, volatile, parallel, definer, result, comment, definition, set)) = row else {
        return Err(gone(object));
    };
    let raw: Vec<(i32, String, String, String, Option<String>)> =
        sqlx::query_as(ROUTINE_ARGUMENTS).bind(oid).fetch_all(pool).await.map_err(failed)?;
    let triggers: Vec<(String, String, String, String)> =
        sqlx::query_as(ROUTINE_TRIGGERS).bind(oid).fetch_all(pool).await.map_err(failed)?;

    let procedure = kind == "p";
    let mut args = Vec::new();
    let mut table = Vec::new();
    for (_, name, type_name, mode, default) in raw {
        let mode = match mode.as_str() {
            "o" => "OUT",
            "b" => "INOUT",
            "v" => "VARIADIC",
            "t" => {
                table.push((name, type_name));
                continue;
            }
            _ => "IN",
        };
        args.push(Argument { name, type_name, mode, default });
    }
    let returns = match (procedure, result) {
        (true, _) | (false, None) => Returns::Nothing,
        _ if !table.is_empty() => Returns::Table(table),
        (false, Some(result)) => Returns::Type(result),
    };
    let volatility = (!procedure).then(|| {
        match volatile.as_str() {
            "i" => "immutable",
            "s" => "stable",
            _ => "volatile",
        }
        .to_owned()
    });
    let mut facts = vec![("Language", language.clone())];
    if let Some(v) = &volatility {
        facts.push(("Volatility", v.clone()));
        let parallel = match parallel.as_str() {
            "s" => "safe",
            "r" => "restricted",
            _ => "unsafe",
        };
        facts.push(("Parallel", parallel.to_owned()));
    }
    facts.push(("Security", if definer { "definer" } else { "invoker" }.to_owned()));
    if let Some(comment) = comment.filter(|c| !c.is_empty()) {
        facts.push(("Comment", comment));
    }
    let used_by = triggers
        .into_iter()
        .map(|(name, schema, table, kind)| routines::Trigger {
            name,
            label: if schema == "public" { table.clone() } else { format!("{schema}.{table}") },
            table: TableRef { schema: Some(schema), name: table, is_view: kind == "v" || kind == "m" },
        })
        .collect();
    let callable = !matches!(&returns, Returns::Type(t) if t == "trigger" || t == "event_trigger");
    let kind = if procedure { Kind::Procedure } else { Kind::Function };
    let call =
        callable.then(|| postgres_call(object, kind, &args, set || matches!(returns, Returns::Table(_))));
    let open_sql = format!("{};\n", definition.trim_end());
    Ok(Routine {
        language: Some(language),
        volatility,
        args,
        returns,
        facts,
        used_by,
        // pg_get_functiondef ends with a line break, which would show as an empty line.
        definition: Some(definition.trim_end().to_owned()),
        source: "from pg_get_functiondef",
        open_sql: Some(open_sql),
        call,
    })
}

const SEQUENCE: &str = "\
    SELECT data_type::text, start_value, min_value, max_value, increment_by, cycle, cache_size, last_value \
    FROM pg_sequences WHERE schemaname = $1 AND sequencename = $2";

/// Columns whose default takes the sequence's values.
const SEQUENCE_USERS: &str = "\
    SELECT n.nspname::text, c.relname::text, c.relkind::text, a.attname::text, pg_get_expr(ad.adbin, ad.adrelid) \
    FROM pg_depend d JOIN pg_attrdef ad ON ad.oid = d.objid \
      JOIN pg_class c ON c.oid = ad.adrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
      JOIN pg_attribute a ON a.attrelid = ad.adrelid AND a.attnum = ad.adnum \
    WHERE d.classid = 'pg_attrdef'::regclass AND d.refobjid::bigint = $1 AND d.deptype = 'n' \
    ORDER BY 1, 2, 4";

pub(super) async fn sequence(pool: &PgPool, object: &Object) -> Result<Sequence, Failure> {
    type Values = (String, i64, i64, i64, i64, bool, i64, Option<i64>);
    let row: Option<Values> = sqlx::query_as(SEQUENCE)
        .bind(&object.schema)
        .bind(&object.name)
        .fetch_optional(pool)
        .await
        .map_err(failed)?;
    let Some((type_name, start, min, max, step, cycles, cache, last)) = row else {
        return Err(gone(object));
    };
    let users: Vec<(String, String, String, String, String)> = match object.oid {
        Some(oid) => sqlx::query_as(SEQUENCE_USERS).bind(oid).fetch_all(pool).await.map_err(failed)?,
        None => Vec::new(),
    };
    // Not yet given any: it starts where it starts.
    let next = Some(last.map_or(start, |last| last.saturating_add(step)));
    let n = grouped;
    let facts = vec![
        ("Type", type_name.clone()),
        ("Next value", next.map_or_else(|| "—".to_owned(), n)),
        ("Starts at", n(start)),
        ("Step", n(step)),
        ("Least", n(min)),
        ("Greatest", n(max)),
        ("Cache", n(cache)),
        ("Cycles", if cycles { "yes" } else { "no" }.to_owned()),
    ];
    let used_by = users
        .into_iter()
        .map(|(schema, table, kind, column, default)| ColumnUse {
            label: if schema == "public" {
                format!("{table}.{column}")
            } else {
                format!("{schema}.{table}.{column}")
            },
            table: TableRef { schema: Some(schema), name: table, is_view: kind == "v" || kind == "m" },
            default,
        })
        .collect();
    let name = format!(
        "{}.{}",
        Dialect::Postgres.identifier(&object.schema),
        Dialect::Postgres.identifier(&object.name)
    );
    let ddl = sequence_ddl(&name, &type_name, start, step, min, max, cache, cycles);
    Ok(Sequence { type_name, next, facts, used_by, ddl, source: "as pg_dump writes it" })
}

// ---- The cards in Relations --------------------------------------------------

/// Every column of the tables named, each with its table's place among them (from 1),
/// whether it's in the primary key and whether it's in a foreign key.
const RELATIONS_COLUMNS: &str = "\
    SELECT t.ord, a.attname::text, format_type(a.atttypid, a.atttypmod), \
           COALESCE(a.attnum = ANY(i.indkey), false), \
           EXISTS (SELECT 1 FROM pg_constraint f \
                   WHERE f.conrelid = a.attrelid AND f.contype = 'f' AND a.attnum = ANY(f.conkey)) \
    FROM unnest($1::text[]) WITH ORDINALITY t(name, ord) \
    JOIN pg_attribute a ON a.attrelid = t.name::regclass AND a.attnum > 0 AND NOT a.attisdropped \
    LEFT JOIN pg_index i ON i.indrelid = a.attrelid AND i.indisprimary \
    ORDER BY t.ord, a.attnum";

pub(super) async fn card_columns(pool: &PgPool, tables: &[TableRef]) -> Result<CardColumns, Failure> {
    let dialect = Dialect::Postgres;
    let mut out: CardColumns = HashMap::new();
    let names: Vec<String> = tables.iter().map(|t| dialect.qualified(t)).collect();
    let rows: Vec<(i64, String, String, bool, bool)> =
        sqlx::query_as(RELATIONS_COLUMNS).bind(names).fetch_all(pool).await.map_err(failed)?;
    for (ord, name, type_name, key, foreign) in rows {
        let type_name = dialect.type_label(&type_name);
        let at = usize::try_from(ord - 1).unwrap_or_default();
        out.entry(at).or_default().push(CardColumn { name, type_name, key, foreign });
    }
    Ok(out)
}

// ---- The schema as the AI is told it -----------------------------------------

const SCHEMA_COLUMNS: &str = "\
    SELECT n.nspname::text, c.relname::text, a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull \
    FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
    WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND a.attnum > 0 AND NOT a.attisdropped \
      AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
      AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%' \
    ORDER BY 1, 2, a.attnum";

const SCHEMA_CONSTRAINTS: &str = concat!(
    "\
    SELECT n.nspname::text, c.relname::text, pg_get_constraintdef(con.oid) \
    FROM pg_constraint con JOIN pg_class c ON c.oid = con.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
    WHERE con.contype IN ('p', 'u', 'f') AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
      AND (con.contype <> 'f' OR con.confrelid = ",
    made_with!("con", "confrelid"),
    ") ORDER BY 1, 2, con.contype DESC, con.conname"
);

pub(super) async fn every_column(pool: &PgPool) -> Result<EveryColumn, Failure> {
    let rows: Vec<(String, String, String, String, bool)> =
        sqlx::query_as(SCHEMA_COLUMNS).fetch_all(pool).await.map_err(failed)?;
    let mut all = EveryColumn::new();
    for (schema, table, name, type_name, _) in rows {
        all.entry((Some(schema), table)).or_default().push((name, type_name));
    }
    Ok(all)
}

/// Indexes that no constraint above already stands for.
const SCHEMA_INDEXES: &str = "\
    SELECT n.nspname::text, t.relname::text, pg_get_indexdef(i.indexrelid) \
    FROM pg_index i JOIN pg_class t ON t.oid = i.indrelid JOIN pg_namespace n ON n.oid = t.relnamespace \
    WHERE NOT EXISTS (SELECT 1 FROM pg_constraint con WHERE con.conindid = i.indexrelid) \
      AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%' \
    ORDER BY 1, 2, 3";

/// How many rows the catalogs `schema_text` reads hold for this database's
/// own schemas, and the sum of their row versions (xmin): any change to a
/// table, column, key or index adds, drops or rewrites one of those rows.
const SCHEMA_MARK: &str = "\
    SELECT concat_ws(' ', \
      (SELECT count(*) || ':' || coalesce(sum(c.xmin::text::bigint), 0) \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') \
           AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'), \
      (SELECT count(*) || ':' || coalesce(sum(a.xmin::text::bigint), 0) \
         FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE a.attnum > 0 AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
           AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'), \
      (SELECT count(*) || ':' || coalesce(sum(con.xmin::text::bigint), 0) \
         FROM pg_constraint con JOIN pg_namespace n ON n.oid = con.connamespace \
         WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')), \
      (SELECT count(*) || ':' || coalesce(sum(i.xmin::text::bigint), 0) \
         FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') \
           AND n.nspname NOT LIKE 'pg_toast%' AND n.nspname NOT LIKE 'pg_temp%'))";

pub(super) async fn server_version(pool: &PgPool) -> Result<String, Failure> {
    sqlx::query_scalar("SELECT version()").fetch_one(pool).await.map_err(failed)
}

pub(super) async fn schema_details(pool: &PgPool) -> Result<Details, Failure> {
    let columns = sqlx::query_as::<_, (String, String, String, String, bool)>(SCHEMA_COLUMNS)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
    let constraints = sqlx::query_as::<_, (String, String, String)>(SCHEMA_CONSTRAINTS)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
    let indexes = sqlx::query_as::<_, (String, String, String)>(SCHEMA_INDEXES)
        .fetch_all(pool)
        .await
        .map_err(failed)?;
    let mut details = Details::default();
    for (schema, table, column, type_name, not_null) in columns {
        let null = if not_null { " not null" } else { "" };
        details.add((schema, table), format!("{column} {type_name}{null}"));
    }
    for (schema, table, definition) in constraints {
        details.add((schema, table), definition);
    }
    for (schema, table, definition) in indexes {
        details.add((schema, table), definition);
    }
    Ok(details)
}

pub(super) async fn schema_mark(pool: &PgPool) -> Result<String, Failure> {
    sqlx::query_scalar(SCHEMA_MARK).fetch_one(pool).await.map_err(failed)
}

fn failed(err: sqlx::Error) -> Failure {
    Failure::of(&err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(takes: Takes, step: i64, last: Option<i64>, last_known: bool) -> NumberSource {
        NumberSource {
            column: "Id".into(),
            quoted: "\"Id\"".into(),
            whole_numbers: true,
            takes,
            name: "public.t_id_seq".into(),
            type_name: "bigint".into(),
            start: if step > 0 { 1 } else { -1 },
            step,
            min: if step > 0 { 1 } else { i64::MIN },
            max: if step > 0 { i64::MAX } else { -1 },
            cache: 1,
            cycles: false,
            last,
            last_known,
        }
    }

    fn go_on(s: NumberSource) -> Vec<String> {
        numbering_of("public.t", &[s]).go_on
    }

    #[test]
    fn a_table_s_numbers_go_on_from_the_last_one_given() {
        assert_eq!(
            go_on(source(Takes::Identity, 1, Some(9), true)),
            ["SELECT setval(pg_get_serial_sequence('public.t', 'Id'), 9);"]
        );
        assert_eq!(
            go_on(source(Takes::Owned, 1, Some(9), true)),
            [
                "ALTER SEQUENCE public.t_id_seq OWNED BY public.t.\"Id\";",
                "SELECT setval('public.t_id_seq', 9);"
            ]
        );
        // One others take from too is never set back.
        assert_eq!(
            go_on(source(Takes::Named, 1, Some(9), true)),
            ["SELECT setval('public.t_id_seq', GREATEST(9, last_value)) FROM public.t_id_seq;"]
        );
        assert_eq!(
            go_on(source(Takes::Named, -1, Some(-9), true)),
            ["SELECT setval('public.t_id_seq', LEAST(-9, last_value)) FROM public.t_id_seq;"]
        );
        // None given yet: it's as it was made.
        assert!(go_on(source(Takes::Identity, 1, None, true)).is_empty());
    }

    /// Someone granted the tables and not their sequences can't read where those are.
    #[test]
    fn numbers_that_may_not_be_read_go_on_from_the_rows() {
        assert_eq!(
            go_on(source(Takes::Identity, 1, None, false)),
            ["SELECT setval(pg_get_serial_sequence('public.t', 'Id'), (SELECT max(\"Id\") FROM public.t));"]
        );
        assert_eq!(
            go_on(source(Takes::Owned, -1, None, false))[1],
            "SELECT setval('public.t_id_seq', (SELECT min(\"Id\") FROM public.t));"
        );
        let text = NumberSource { whole_numbers: false, ..source(Takes::Named, 1, None, false) };
        assert!(go_on(text).is_empty(), "a text column's highest isn't a number");
    }

    #[test]
    fn a_sequence_two_columns_take_from_is_made_once() {
        let two = [source(Takes::Named, 1, Some(3), true), source(Takes::Named, 1, Some(3), true)];
        let all = numbering_of("public.t", &two);
        assert_eq!((all.make.len(), all.go_on.len()), (1, 1));
        assert!(all.make[0].starts_with("CREATE SEQUENCE IF NOT EXISTS public.t_id_seq\n"), "{all:?}");
        assert!(numbering_of("public.t", &[source(Takes::Identity, 1, None, true)]).make.is_empty());
    }
}
