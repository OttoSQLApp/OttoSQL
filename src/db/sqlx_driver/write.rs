//! Commits on sqlx's pools: the staged edits, then the schema changes, as each
//! database can take them.

use sqlx::{AssertSqlSafe, Connection as _};

use super::Pools;
use crate::db::write::{self, CommitFailure, SchemaRun, Statement};
use crate::db::{Failure, connection_failed};

/// Runs the edits' statements in the transaction `$tx`. Each must match
/// exactly one row; returning early drops `$tx`, which rolls everything back.
/// A macro, because the three drivers' transactions share no trait that binds
/// strings generically.
macro_rules! run_edits {
    ($tx:expr, $statements:expr) => {
        for statement in $statements {
            let mut query = sqlx::query(AssertSqlSafe(statement.sql.clone()));
            for param in &statement.params {
                query = query.bind(param.clone());
            }
            let done = query.execute(&mut *$tx).await.map_err(|e| failed(e, Some(statement)))?;
            if done.rows_affected() != 1 {
                return Err(write::not_one(statement, done.rows_affected()).into());
            }
        }
    };
}

/// Runs schema statements in `$tx`, stopping at the first that fails.
macro_rules! run_schema {
    ($tx:expr, $schema:expr) => {
        for sql in $schema.iter().flat_map(|run: &SchemaRun| &run.statements) {
            sqlx::raw_sql(AssertSqlSafe(sql.clone()))
                .execute(&mut *$tx)
                .await
                .map_err(|e| schema_failed(e, sql))?;
        }
    };
}

fn schema_failed(err: sqlx::Error, sql: &str) -> Failure {
    with_hint(&err, write::while_changing(sql))
}

/// The error in its own words (plainly, when the server couldn't be reached,
/// with how), and what it means for the commit after that.
fn with_hint(err: &sqlx::Error, hint: String) -> Failure {
    let failure = Failure::of(err);
    let hint = match &failure.hint {
        Some(how) => format!("{how}. {hint}"),
        None => hint,
    };
    Failure { hint: Some(hint), ..failure }
}

fn failed(err: sqlx::Error, statement: Option<&Statement>) -> Failure {
    with_hint(&err, write::while_running(statement))
}

/// A COMMIT that failed: refused, so nothing was saved, or never answered, so nobody knows.
fn uncommitted(err: sqlx::Error) -> CommitFailure {
    let failure = Failure::of(&err);
    if failure.broken { write::unanswered(failure) } else { failed(err, None).into() }
}

/// Where a commit stopped on `server` (MySQL or MariaDB), which had committed everything
/// before it: at the schema change `at`, or before the first. When the connection went at
/// `at`, that may have landed too.
fn stopped(
    server: &str,
    err: &sqlx::Error,
    at: Option<&str>,
    edits: bool,
    landed: Vec<usize>,
) -> CommitFailure {
    let statements = match landed.iter().sum() {
        0 => None,
        1 => Some("1 schema statement".to_owned()),
        n => Some(format!("{n} schema statements")),
    };
    let before = match (edits, statements) {
        (true, Some(statements)) => format!("the cell edits and {statements}"),
        (true, None) => "the cell edits".to_owned(),
        (false, Some(statements)) => statements,
        (false, None) => "nothing".to_owned(),
    };
    let how = format!("{server} commits each schema change as it runs: {before} before it landed.");
    // The switches around a truncate change nothing that lasts.
    let unknown = at.filter(|sql| connection_failed(err) && !sql.starts_with(KEY_CHECKS));
    let failure = match unknown {
        Some(sql) => {
            let sql = write::one_line(sql);
            let means = format!("{how} Whether this did isn't known, so it's still staged: {sql}.");
            write::in_doubt(Failure::of(err), &means)
        }
        None => with_hint(err, format!("{how} What didn't is still staged.")),
    };
    CommitFailure {
        edits_landed: edits,
        schema_landed: landed,
        in_doubt: unknown.is_some(),
        ..CommitFailure::from(failure)
    }
}

/// How a truncate's switches around itself start (WS-11).
const KEY_CHECKS: &str = "SET FOREIGN_KEY_CHECKS";

pub(super) async fn commit(
    pools: &Pools,
    edits: &[Statement],
    schema: &[SchemaRun],
) -> Result<(), CommitFailure> {
    match pools {
        Pools::Postgres(pool) => {
            let mut tx = pool.begin().await.map_err(|e| failed(e, None))?;
            run_edits!(tx, edits);
            run_schema!(tx, schema);
            tx.commit().await.map_err(uncommitted)
        }
        Pools::Sqlite(pool) => {
            let mut conn = pool.acquire().await.map_err(|e| failed(e, None))?;
            // Foreign keys can only be switched off outside a transaction.
            let rebuild = schema.iter().any(|run| run.rebuild);
            let enforced: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&mut *conn)
                .await
                .map_err(|e| failed(e, None))?;
            if rebuild && enforced == 1 {
                sqlx::raw_sql("PRAGMA foreign_keys = OFF")
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| failed(e, None))?;
            }
            let result: Result<(), CommitFailure> = async {
                let mut tx = conn.begin().await.map_err(|e| failed(e, None))?;
                run_edits!(tx, edits);
                run_schema!(tx, schema);
                if rebuild && enforced == 1 {
                    let broken: Vec<(String, Option<i64>, String)> =
                        sqlx::query_as("SELECT \"table\", rowid, parent FROM pragma_foreign_key_check")
                            .fetch_all(&mut *tx)
                            .await
                            .map_err(|e| failed(e, None))?;
                    if let Some((table, _, parent)) = broken.first() {
                        return Err(Failure::new(
                            format!("{} rows of {table} would point at nothing in {parent}", broken.len()),
                            "Nothing was committed; your changes are still staged.",
                        )
                        .into());
                    }
                }
                tx.commit().await.map_err(uncommitted)
            }
            .await;
            if rebuild && enforced == 1 {
                let _ = sqlx::raw_sql("PRAGMA foreign_keys = ON").execute(&mut *conn).await;
            }
            result
        }
        Pools::Mysql(pool, flavor) => {
            if !edits.is_empty() {
                let mut tx = pool.begin().await.map_err(|e| failed(e, None))?;
                run_edits!(tx, edits);
                tx.commit().await.map_err(uncommitted)?;
            }
            if schema.is_empty() {
                return Ok(());
            }
            let mut landed = Vec::new();
            let mut conn = match pool.acquire().await {
                Ok(conn) => conn,
                Err(e) if edits.is_empty() => return Err(failed(e, None).into()),
                // The edits are in by now.
                Err(e) => return Err(stopped(flavor.name(), &e, None, true, landed)),
            };
            // A truncate turns key checks off around itself (WS-11).
            let mut keys_off = false;
            for run in schema {
                landed.push(0);
                for sql in &run.statements {
                    if let Err(e) = sqlx::raw_sql(AssertSqlSafe(sql.clone())).execute(&mut *conn).await {
                        // Key checks go back on before the connection returns
                        // to the pool, or it's closed rather than reused.
                        if keys_off
                            && sqlx::raw_sql("SET FOREIGN_KEY_CHECKS = 1").execute(&mut *conn).await.is_err()
                        {
                            let _ = conn.close().await;
                        }
                        return Err(stopped(flavor.name(), &e, Some(sql), !edits.is_empty(), landed));
                    }
                    match sql.as_str() {
                        "SET FOREIGN_KEY_CHECKS = 0" => keys_off = true,
                        "SET FOREIGN_KEY_CHECKS = 1" => keys_off = false,
                        _ => {}
                    }
                    *landed.last_mut().unwrap() += 1;
                }
            }
            Ok(())
        }
    }
}
