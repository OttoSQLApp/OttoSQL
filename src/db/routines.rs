//! Functions, procedures and sequences (WS-1, proposal 24, decided 2026-11-04):
//! listed under the tables and views, and each read for a tab of its own.
//! PostgreSQL's come from pg_proc and pg_sequences, MySQL's and MariaDB's from
//! information_schema and SHOW CREATE, MariaDB's sequences from themselves;
//! SQLite has none. Functions that belong
//! to an extension are left out, and so are sequences a column owns, which
//! show as that column's default in its table's Structure.
//!
//! Everything here only reads. Changing a routine happens in a SQL tab, from
//! the SQL [`Routine::open_sql`] writes; [`Routine::call`] writes a call to it.

use std::ops::Range;

use super::browse::{Dialect, TableRef};
use super::{Failure, Session};
use crate::editor::sql::{self, Kind as Part};

/// What an object in the list is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Function,
    Procedure,
    Sequence,
}

impl Kind {
    pub fn noun(self) -> &'static str {
        match self {
            Kind::Function => "function",
            Kind::Procedure => "procedure",
            Kind::Sequence => "sequence",
        }
    }
}

/// A function, procedure or sequence in the list.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Object {
    pub kind: Kind,
    /// The schema (PostgreSQL) or database (MySQL, MariaDB).
    pub schema: String,
    pub name: String,
    /// "price_with_tax", or "billing.price_with_tax" outside the default schema.
    pub label: String,
    /// "(bigint)": its argument types, where the name is used more than once.
    pub overload: Option<String>,
    /// PostgreSQL's oid, which its reads go by.
    pub oid: Option<i64>,
    /// A trigger's own function, which nothing else can call.
    pub for_triggers: bool,
}

impl Object {
    /// A PostgreSQL one by its oid, labelled as the list labels it.
    pub fn postgres(kind: Kind, schema: String, name: String, oid: i64) -> Object {
        Object {
            kind,
            label: if schema == "public" { name.clone() } else { format!("{schema}.{name}") },
            overload: None,
            schema,
            name,
            oid: Some(oid),
            for_triggers: false,
        }
    }

    /// What its tab is called: the label, and its argument types where they tell it apart.
    pub fn title(&self) -> String {
        format!("{}{}", self.label, self.overload.as_deref().unwrap_or_default())
    }

    /// Its name as SQL: with its schema where the list shows one.
    fn sql_name(&self, d: Dialect) -> String {
        if self.label == self.name {
            d.identifier(&self.name)
        } else {
            format!("{}.{}", d.identifier(&self.schema), d.identifier(&self.name))
        }
    }
}

/// An argument, as its tab lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Argument {
    /// Empty where it has none (PostgreSQL allows that).
    pub name: String,
    pub type_name: String,
    /// IN, OUT, INOUT or VARIADIC.
    pub mode: &'static str,
    /// The default, as SQL.
    pub default: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Returns {
    /// A procedure.
    Nothing,
    /// "numeric", "SETOF orders", "trigger".
    Type(String),
    /// RETURNS TABLE: each column's name and type.
    Table(Vec<(String, String)>),
}

/// A trigger that runs a function, on its table.
#[derive(Clone, Debug, PartialEq)]
pub struct Trigger {
    pub name: String,
    pub table: TableRef,
    /// The table as the list names it.
    pub label: String,
}

/// A call written for a SQL tab, and the value in it to select, to type over.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub sql: String,
    pub first: Option<Range<usize>>,
}

/// A function or procedure, read for its tab.
#[derive(Clone, Debug, PartialEq)]
pub struct Routine {
    /// "sql", "plpgsql"; MySQL's are all SQL, so it says nothing.
    pub language: Option<String>,
    /// immutable, stable or volatile (PostgreSQL's functions).
    pub volatility: Option<String>,
    pub args: Vec<Argument>,
    pub returns: Returns,
    /// The rest, in order: language, volatility, security, comment…
    pub facts: Vec<(&'static str, String)>,
    /// A trigger's function: the triggers that run it.
    pub used_by: Vec<Trigger>,
    /// `None` where the database won't show it to this account.
    pub definition: Option<String>,
    /// Where the definition comes from: "from pg_get_functiondef".
    pub source: &'static str,
    /// What Edit (a sequence's Open in SQL tab) puts in a new SQL tab.
    pub open_sql: Option<String>,
    /// What Call writes; `None` for a trigger's function, which can't be called.
    pub call: Option<Call>,
}

/// A column whose default takes a sequence's values.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnUse {
    /// "invoices.number"
    pub label: String,
    pub table: TableRef,
    /// "nextval('invoice_number_seq'::regclass)"
    pub default: String,
}

/// A sequence, read for its tab.
#[derive(Clone, Debug, PartialEq)]
pub struct Sequence {
    pub type_name: String,
    /// The value it gives next, where this account may see it.
    pub next: Option<i64>,
    pub facts: Vec<(&'static str, String)>,
    pub used_by: Vec<ColumnUse>,
    pub ddl: String,
    /// Where the DDL comes from: "as pg_dump writes it".
    pub source: &'static str,
}

/// The connection's functions, procedures and sequences, in the list's order.
pub async fn list(session: &Session) -> Result<Vec<Object>, Failure> {
    session.catalog().routines().await
}

/// A function or procedure, read whole for its tab.
pub async fn routine(session: &Session, object: &Object) -> Result<Routine, Failure> {
    session.catalog().routine(object).await
}

/// A sequence, read for its tab (PostgreSQL's, MariaDB's and DuckDB's).
pub async fn sequence(session: &Session, object: &Object) -> Result<Sequence, Failure> {
    session.catalog().sequence(object).await
}

/// What a tab says when what it shows was dropped since the list was read.
pub(super) fn gone(object: &Object) -> Failure {
    Failure::new(format!("{} isn't there any more", object.title()), "Refresh (⌘R) reads the list again.")
}

// ---- PostgreSQL ----------------------------------------------------------------

/// A call with each argument to fill in: by name where every argument has
/// one, a default written in, the rest NULL. A function that returns rows is
/// selected from; a procedure is called, its OUT arguments given as NULL.
pub(super) fn postgres_call(object: &Object, kind: Kind, args: &[Argument], rows: bool) -> Call {
    let given: Vec<&Argument> = args.iter().filter(|a| kind == Kind::Procedure || a.mode != "OUT").collect();
    let named = given.iter().all(|a| !a.name.is_empty() && a.mode != "VARIADIC");
    let values: Vec<(String, String)> = given
        .iter()
        .map(|a| {
            let value = a.default.clone().unwrap_or_else(|| "NULL".to_owned());
            let before =
                if named { format!("{} => ", Dialect::Postgres.identifier(&a.name)) } else { String::new() };
            (before, value)
        })
        .collect();
    let head = match (kind, rows) {
        (Kind::Procedure, _) => "CALL ",
        (_, true) => "SELECT * FROM ",
        _ => "SELECT ",
    };
    lay_out_call(&format!("{head}{}", object.sql_name(Dialect::Postgres)), &values, ";")
}

/// A DuckDB macro's call, laid out as PostgreSQL's: each argument to fill in by name, a
/// default written in, the rest NULL. One that gives a table is selected from.
pub(super) fn duckdb_call(object: &Object, args: &[Argument], table: bool) -> Call {
    let values: Vec<(String, String)> = args
        .iter()
        .map(|a| {
            let value = a.default.clone().unwrap_or_else(|| "NULL".to_owned());
            (format!("{} := ", Dialect::Duckdb.identifier(&a.name)), value)
        })
        .collect();
    let head = if table { "SELECT * FROM " } else { "SELECT " };
    lay_out_call(&format!("{head}{}", object.sql_name(Dialect::Duckdb)), &values, ";")
}

/// A ClickHouse function's call: its arguments go by their place, each NULL to fill in.
pub(super) fn clickhouse_call(object: &Object, args: &[Argument]) -> Call {
    let values: Vec<(String, String)> = args.iter().map(|_| (String::new(), "NULL".to_owned())).collect();
    lay_out_call(&format!("SELECT {}", object.sql_name(Dialect::Clickhouse)), &values, ";")
}

/// `name(a, b)`: on one line for up to three arguments, else one to a line.
/// The first value is noted, to select.
fn lay_out_call(start: &str, values: &[(String, String)], end: &str) -> Call {
    let mut sql = format!("{start}(");
    let mut first = None;
    let one_line = values.len() <= 3;
    for (i, (before, value)) in values.iter().enumerate() {
        if one_line {
            if i > 0 {
                sql.push_str(", ");
            }
        } else {
            sql.push_str(if i > 0 { ",\n    " } else { "\n    " });
        }
        sql.push_str(before);
        if i == 0 {
            first = Some(sql.len()..sql.len() + value.len());
        }
        sql.push_str(value);
    }
    if !one_line {
        sql.push('\n');
    }
    sql.push(')');
    sql.push_str(end);
    Call { sql, first }
}

/// A sequence's CREATE SEQUENCE as pg_dump writes it: the type where it isn't
/// bigint, and NO MINVALUE and NO MAXVALUE where they're the defaults.
#[allow(clippy::too_many_arguments)]
pub(super) fn sequence_ddl(
    name: &str,
    type_name: &str,
    start: i64,
    step: i64,
    min: i64,
    max: i64,
    cache: i64,
    cycles: bool,
) -> String {
    let (default_min, default_max) = sequence_bounds(type_name, step);
    let mut ddl = format!("CREATE SEQUENCE {name}\n");
    if type_name != "bigint" {
        ddl.push_str(&format!("    AS {type_name}\n"));
    }
    ddl.push_str(&format!("    START WITH {start}\n    INCREMENT BY {step}\n"));
    ddl.push_str(&if min == default_min {
        "    NO MINVALUE\n".to_owned()
    } else {
        format!("    MINVALUE {min}\n")
    });
    ddl.push_str(&if max == default_max {
        "    NO MAXVALUE\n".to_owned()
    } else {
        format!("    MAXVALUE {max}\n")
    });
    ddl.push_str(&format!("    CACHE {cache}"));
    if cycles {
        ddl.push_str("\n    CYCLE");
    }
    ddl.push(';');
    ddl
}

/// The least and greatest value a sequence of this type has unless it's told otherwise.
fn sequence_bounds(type_name: &str, step: i64) -> (i64, i64) {
    let (least, greatest) = match type_name {
        "smallint" => (i64::from(i16::MIN), i64::from(i16::MAX)),
        "integer" => (i64::from(i32::MIN), i64::from(i32::MAX)),
        _ => (i64::MIN, i64::MAX),
    };
    if step > 0 { (1, greatest) } else { (least, -1) }
}

/// What's said of an identity column's sequence after `AS IDENTITY`, in brackets: only what
/// isn't as it would be anyway, so mostly nothing.
pub(super) fn identity_options(
    type_name: &str,
    start: i64,
    step: i64,
    min: i64,
    max: i64,
    cache: i64,
    cycles: bool,
) -> String {
    let (default_min, default_max) = sequence_bounds(type_name, step);
    let said = [
        (start != if step > 0 { min } else { max }).then(|| format!("START WITH {start}")),
        (step != 1).then(|| format!("INCREMENT BY {step}")),
        (min != default_min).then(|| format!("MINVALUE {min}")),
        (max != default_max).then(|| format!("MAXVALUE {max}")),
        (cache != 1).then(|| format!("CACHE {cache}")),
        cycles.then(|| "CYCLE".to_owned()),
    ];
    let said: Vec<String> = said.into_iter().flatten().collect();
    if said.is_empty() { String::new() } else { format!(" ({})", said.join(" ")) }
}

// ---- MySQL ---------------------------------------------------------------------

/// SHOW CREATE SEQUENCE's one line, a clause to a line as pg_dump lays a
/// sequence out; the table options, from ENGINE= on, kept as they are.
pub(super) fn mariadb_sequence_ddl(create: &str) -> String {
    let create = create.trim_end();
    // The name is in backticks, a backtick in it doubled.
    let Some(rest) = create.strip_prefix("CREATE SEQUENCE `") else { return format!("{create};") };
    let mut end = None;
    let mut chars = rest.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '`' {
            if chars.peek().is_some_and(|&(_, next)| next == '`') {
                chars.next();
            } else {
                end = Some(i + 1);
                break;
            }
        }
    }
    let Some(end) = end else { return format!("{create};") };
    let (name, after) = rest.split_at(end);
    let (clauses, options) = match after.find(" ENGINE=") {
        Some(at) => (&after[..at], Some(after[at..].trim_start())),
        None => (after, None),
    };
    // The words a clause starts with.
    const STARTS: &str =
        "as start minvalue maxvalue nominvalue nomaxvalue increment cache nocache cycle nocycle";
    let mut ddl = format!("CREATE SEQUENCE `{name}");
    for word in clauses.split_whitespace() {
        let starts = STARTS.split(' ').any(|s| s == word);
        ddl.push_str(if starts { "\n    " } else { " " });
        ddl.push_str(word);
    }
    if let Some(options) = options {
        ddl.push_str("\n    ");
        ddl.push_str(options);
    }
    ddl.push(';');
    ddl
}

/// "CREATE SEQUENCE `s` as smallint unsigned start with 1 …": the type MariaDB
/// writes where it isn't bigint.
pub(super) fn mariadb_sequence_type(create: &str) -> String {
    let head = create.split(" start with ").next().unwrap_or_default();
    match head.rsplit_once("` as ") {
        Some((_, type_name)) => type_name.trim().to_owned(),
        None => "bigint".to_owned(),
    }
}

/// The sequences a default names, each with its database: MariaDB writes it
/// "nextval(`db`.`seq`)", in an expression or not.
pub(super) fn mariadb_sequences_in(default: &str) -> Vec<(String, String)> {
    let parts: Vec<sql::Token> =
        sql::tokens(default, Dialect::Mysql).into_iter().filter(|t| t.kind != Part::Space).collect();
    let text = |t: &sql::Token| &default[t.range.clone()];
    let name = |t: &sql::Token| {
        let quoted = text(t).strip_prefix('`')?.strip_suffix('`')?;
        Some(quoted.replace("``", "`"))
    };
    parts
        .windows(5)
        .filter(|w| text(&w[0]).eq_ignore_ascii_case("nextval") && text(&w[1]) == "(" && text(&w[3]) == ".")
        .filter_map(|w| Some((name(&w[2])?, name(&w[4])?)))
        .collect()
}

/// `root@%` and `root@%`, or `'root'@'%'`: the same account however it's written.
pub(super) fn same_account(a: &str, b: &str) -> bool {
    let plain = |s: &str| s.replace(['\'', '`'], "");
    plain(a) == plain(b)
}

/// MySQL has no CREATE OR REPLACE for routines: Edit writes a DROP
/// and the CREATE, without its DEFINER, so the routine is made again by whoever
/// runs it. Where that changes whose rights it runs with, the first line says so.
pub(super) fn mysql_open_sql(object: &Object, definition: &str, note: Option<(&str, &str)>) -> String {
    let kind = if object.kind == Kind::Procedure { "PROCEDURE" } else { "FUNCTION" };
    let create = without_definer(definition, kind);
    let mut sql = String::new();
    if let Some((definer, current)) = note {
        sql.push_str(&format!(
            "-- Defined by {definer}, so it ran with {definer}'s rights. \
             Made again here, it's defined by you, {current}, and runs with yours.\n"
        ));
    }
    let name = object.sql_name(Dialect::Mysql);
    sql.push_str(&format!("DROP {kind} IF EXISTS {name};\n"));
    // SHOW CREATE names it alone; outside the database in use, it's named with its own.
    let create = if object.label == object.name {
        create
    } else {
        let bare = format!("{kind} {}", Dialect::Mysql.identifier(&object.name));
        let quoted = format!("{kind} {}", Dialect::Mysql.quote(&object.name));
        create.replacen(&quoted, &format!("{kind} {name}"), 1).replacen(&bare, &format!("{kind} {name}"), 1)
    };
    sql.push_str(create.trim_end());
    sql.push_str(";\n");
    sql
}

/// The CREATE without `DEFINER=…` between CREATE and FUNCTION or PROCEDURE.
fn without_definer(definition: &str, kind: &str) -> String {
    let upper = definition.to_ascii_uppercase();
    if !upper.starts_with("CREATE DEFINER=") {
        return definition.to_owned();
    }
    match upper.find(&format!(" {kind} ")) {
        Some(at) => format!("CREATE{}", &definition[at..]),
        None => definition.to_owned(),
    }
}

/// A call with each argument to fill in. MySQL can't name them, so each name
/// goes beside its value as a comment. A procedure's OUT and INOUT arguments
/// are session variables, read after the call.
pub(super) fn mysql_call(object: &Object, args: &[Argument]) -> Call {
    let name = object.sql_name(Dialect::Mysql);
    if object.kind == Kind::Function {
        let values: Vec<(String, String)> =
            args.iter().map(|a| (format!("/* {} */ ", a.name), "NULL".to_owned())).collect();
        return lay_out_call(&format!("SELECT {name}"), &values, ";");
    }
    let variable = |a: &Argument| format!("@{}", a.name);
    let set: Vec<String> =
        args.iter().filter(|a| a.mode == "INOUT").map(|a| format!("SET {} = NULL;\n", variable(a))).collect();
    let values: Vec<(String, String)> = args
        .iter()
        .map(|a| match a.mode {
            "IN" => (format!("/* {} */ ", a.name), "NULL".to_owned()),
            _ => (String::new(), variable(a)),
        })
        .collect();
    let read: Vec<String> = args.iter().filter(|a| a.mode != "IN").map(variable).collect();
    let end = if read.is_empty() { ";".to_owned() } else { format!(";\nSELECT {};", read.join(", ")) };
    let mut call = lay_out_call(&format!("CALL {name}"), &values, &end);
    let before: String = set.concat();
    if !before.is_empty() {
        call.first = call.first.map(|r| r.start + before.len()..r.end + before.len());
        call.sql = before + &call.sql;
    }
    // The first value to type over is an IN argument's; a variable needs nothing.
    if args.first().is_some_and(|a| a.mode != "IN") {
        call.first = None;
    }
    call
}

/// 1,000 and −1,000: digits in groups of three, as the grid writes counts.
pub(super) fn grouped(v: i64) -> String {
    let digits = crate::grid::thousands(v.unsigned_abs());
    if v < 0 { format!("-{digits}") } else { digits }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(kind: Kind, name: &str) -> Object {
        Object {
            kind,
            schema: "public".into(),
            name: name.into(),
            label: name.into(),
            overload: None,
            oid: None,
            for_triggers: false,
        }
    }

    fn arg(name: &str, mode: &'static str, default: Option<&str>) -> Argument {
        Argument { name: name.into(), type_name: "text".into(), mode, default: default.map(Into::into) }
    }

    #[test]
    fn postgres_calls_name_their_arguments_and_write_defaults_in() {
        let f = object(Kind::Function, "price_with_tax");
        let call = postgres_call(
            &f,
            Kind::Function,
            &[arg("amount", "IN", None), arg("country", "IN", Some("'DE'::text"))],
            false,
        );
        assert_eq!(call.sql, "SELECT price_with_tax(amount => NULL, country => 'DE'::text);");
        assert_eq!(&call.sql[call.first.unwrap()], "NULL");

        let t = object(Kind::Function, "top_customers");
        let call = postgres_call(&t, Kind::Function, &[arg("n", "IN", Some("10"))], true);
        assert_eq!(call.sql, "SELECT * FROM top_customers(n => 10);");
        assert_eq!(&call.sql[call.first.unwrap()], "10");

        let p = object(Kind::Procedure, "archive_orders");
        let call = postgres_call(
            &p,
            Kind::Procedure,
            &[arg("before", "IN", None), arg("moved", "INOUT", Some("NULL::integer"))],
            false,
        );
        assert_eq!(call.sql, "CALL archive_orders(before => NULL, moved => NULL::integer);");
    }

    #[test]
    fn postgres_calls_leave_out_a_function_s_out_arguments_and_go_by_place_without_names() {
        let f = object(Kind::Function, "split");
        let call = postgres_call(&f, Kind::Function, &[arg("", "IN", None), arg("part", "OUT", None)], false);
        assert_eq!(call.sql, "SELECT split(NULL);");
        let many = [arg("a", "IN", None), arg("b", "IN", None), arg("c", "IN", None), arg("d", "IN", None)];
        let call = postgres_call(&f, Kind::Function, &many, false);
        assert_eq!(
            call.sql,
            "SELECT split(\n    a => NULL,\n    b => NULL,\n    c => NULL,\n    d => NULL\n);"
        );
        let first = call.first.unwrap();
        assert_eq!(
            (&call.sql[first.clone()], &call.sql[..first.start]),
            ("NULL", "SELECT split(\n    a => ")
        );
    }

    #[test]
    fn mysql_calls_name_arguments_in_comments_and_read_out_ones_back() {
        let f = object(Kind::Function, "price_with_tax");
        let call = mysql_call(&f, &[arg("amount", "IN", None), arg("country", "IN", None)]);
        assert_eq!(call.sql, "SELECT price_with_tax(/* amount */ NULL, /* country */ NULL);");
        assert_eq!(&call.sql[call.first.unwrap()], "NULL");
        let p = object(Kind::Procedure, "archive_orders");
        let call = mysql_call(&p, &[arg("before", "IN", None), arg("moved", "OUT", None)]);
        assert_eq!(call.sql, "CALL archive_orders(/* before */ NULL, @moved);\nSELECT @moved;");
        let call = mysql_call(&p, &[arg("total", "INOUT", None)]);
        assert_eq!(call.sql, "SET @total = NULL;\nCALL archive_orders(@total);\nSELECT @total;");
        assert_eq!(call.first, None);
    }

    #[test]
    fn mysql_open_sql_drops_the_definer_and_says_so_when_it_matters() {
        let f = object(Kind::Function, "price_with_tax");
        let shown = "CREATE DEFINER=`root`@`%` FUNCTION `price_with_tax`(amount DECIMAL(10,2)) RETURNS decimal(10,2)\n    DETERMINISTIC\nBEGIN\n  RETURN amount;\nEND";
        let sql = mysql_open_sql(&f, shown, None);
        assert_eq!(
            sql,
            "DROP FUNCTION IF EXISTS price_with_tax;\nCREATE FUNCTION `price_with_tax`(amount DECIMAL(10,2)) RETURNS decimal(10,2)\n    DETERMINISTIC\nBEGIN\n  RETURN amount;\nEND;\n"
        );
        let sql = mysql_open_sql(&f, shown, Some(("root@%", "app@%")));
        assert!(sql.starts_with("-- Defined by root@%, so it ran with root@%'s rights. Made again here, it's defined by you, app@%, and runs with yours.\nDROP"), "{sql}");
        assert!(same_account("root@%", "`root`@`%`"));
        assert!(!same_account("root@%", "app@%"));
    }

    #[test]
    fn mariadb_sequences_say_their_type_where_it_isn_t_bigint() {
        let small = "CREATE SEQUENCE `s` as smallint unsigned start with 5 minvalue 1 maxvalue 65534 \
                     increment by 1 nocache cycle ENGINE=InnoDB";
        assert_eq!(mariadb_sequence_type(small), "smallint unsigned");
        let plain = "CREATE SEQUENCE `s` start with 1 minvalue 1 maxvalue 9223372036854775806 \
                     increment by 1 cache 1000 nocycle ENGINE=InnoDB";
        assert_eq!(mariadb_sequence_type(plain), "bigint");
    }

    #[test]
    fn mariadb_sequences_are_laid_out_a_clause_to_a_line() {
        let small = "CREATE SEQUENCE `odd``name` as smallint unsigned start with 5 minvalue 1 maxvalue 65534 \
                     increment by 1 nocache cycle ENGINE=InnoDB COMMENT='a cache'";
        assert_eq!(
            mariadb_sequence_ddl(small),
            "CREATE SEQUENCE `odd``name`\n    as smallint unsigned\n    start with 5\n    minvalue 1\n    \
             maxvalue 65534\n    increment by 1\n    nocache\n    cycle\n    ENGINE=InnoDB COMMENT='a cache';"
        );
    }

    #[test]
    fn mariadb_defaults_name_their_sequences() {
        let named = |default: &str| mariadb_sequences_in(default);
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(named("nextval(`shop`.`order_no`)"), [pair("shop", "order_no")]);
        assert_eq!(
            named("concat('nextval(`a`.`b`)',nextval(`a``b`.`c d`) + nextval(`shop`.`two`))"),
            [pair("a`b", "c d"), pair("shop", "two")]
        );
        assert_eq!(named("lastval(`shop`.`order_no`)"), []);
        assert_eq!(named("'nextval'"), []);
    }

    #[test]
    fn an_identity_says_only_what_isnt_usual() {
        let small = i64::from(i16::MAX);
        assert_eq!(identity_options("bigint", 1, 1, 1, i64::MAX, 1, false), "");
        assert_eq!(identity_options("smallint", 1, 1, 1, small, 1, false), "");
        assert_eq!(identity_options("bigint", -1, -1, i64::MIN, -1, 1, false), " (INCREMENT BY -1)");
        assert_eq!(
            identity_options("smallint", 5, 10, 5, 100, 20, true),
            " (INCREMENT BY 10 MINVALUE 5 MAXVALUE 100 CACHE 20 CYCLE)"
        );
        assert_eq!(identity_options("smallint", 7, 1, 1, small, 1, false), " (START WITH 7)");
    }

    #[test]
    fn sequences_are_written_as_pg_dump_writes_them() {
        assert_eq!(
            sequence_ddl("public.invoice_number_seq", "bigint", 1000, 1, 1000, i64::MAX, 1, false),
            "CREATE SEQUENCE public.invoice_number_seq\n    START WITH 1000\n    INCREMENT BY 1\n    MINVALUE 1000\n    NO MAXVALUE\n    CACHE 1;"
        );
        assert_eq!(
            sequence_ddl("public.countdown", "integer", -1, -1, -10, -1, 5, true),
            "CREATE SEQUENCE public.countdown\n    AS integer\n    START WITH -1\n    INCREMENT BY -1\n    MINVALUE -10\n    NO MAXVALUE\n    CACHE 5\n    CYCLE;"
        );
    }
}
