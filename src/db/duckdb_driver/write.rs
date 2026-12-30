//! Commits to a DuckDB file: the staged edits and schema changes in one transaction, all or
//! none.
//!
//! - **Its COMMIT can't be taken at its word.** Any failure ends the transaction, and a
//!   COMMIT after one says it worked, having kept nothing (tried 26 Dec 2026). So whether
//!   it's still going is asked first ([`Conn::still_going`]), of a query tab's too.
//! - **Two at once.** Everything on the file is one engine's, so a query tab's open
//!   transaction can have the row a commit changes. DuckDB doesn't wait for it: it
//!   refuses the second, and it's said who has it.
//! - **Rows pointed at.** DuckDB changes a row's indexed and list columns by deleting the row
//!   and adding it again, which its foreign keys refuse, though nothing they're about
//!   changes. Nor does it see, until a commit, that the rows pointing at one are gone.
//! - **What it takes and shouldn't.** Three things in one commit cost it the file or its
//!   engine, without a word at the time ([`crate::db::alter::duckdb`] has them). They're
//!   stopped where they're staged, by what's known of the table there, and here again by
//!   what's in the file ([`Conn::safe`]).

use std::borrow::Cow;

use duckdb::types::Value;

use super::engine::Conn;
use super::read::{Said, TEMPORARY, Trouble, as_name, parts, starts_a_name};
use crate::db::Failure;
use crate::db::dialect::Dialect;
use crate::db::write::{self, Statement};
use crate::editor::sql::{Kind, Token};

impl Conn {
    /// Runs the edits in a transaction begun with `begin`, then the schema changes. Each edit
    /// must change exactly one row, and if any fails or doesn't, nothing's written.
    pub(super) fn commit(&self, begin: &str, edits: &[Statement], schema: &[String]) -> Result<(), Failure> {
        self.raw().execute_batch(begin).map_err(|e| failed(e.into(), None))?;
        let done = self
            .safe(edits, schema)
            .and_then(|()| edits.iter().try_for_each(|edit| self.edit(edit)))
            .and_then(|()| schema.iter().try_for_each(|sql| self.change(sql)))
            .and_then(|()| self.land());
        if done.is_err() {
            // Over already, where it was the COMMIT that failed.
            let _ = self.raw().execute_batch("ROLLBACK");
        }
        done
    }

    fn edit(&self, edit: &Statement) -> Result<(), Failure> {
        let params = edit.params.iter().map(|p| Value::Text(p.clone()));
        let run = || -> Result<usize, Trouble> {
            let (mut statement, _) = self.ready(&edit.sql)?;
            Ok(statement.execute(duckdb::params_from_iter(params))?)
        };
        match run() {
            Ok(1) => Ok(()),
            Ok(rows) => Err(write::not_one(edit, rows as u64)),
            Err(trouble) => Err(failed(trouble, Some(edit))),
        }
    }

    fn change(&self, sql: &str) -> Result<(), Failure> {
        let run = || -> Result<(), Trouble> {
            let full = self.placed(sql)?;
            let (mut statement, _) = self.ready(&full)?;
            statement.execute([])?;
            Ok(())
        };
        run().map_err(|trouble| unchanged(trouble, sql))
    }

    /// One of the app's schema changes with the file named too, where a schema in it has a
    /// name that could be the file's ([`read::named_in_full`] has why). A new table or an
    /// index isn't there to be asked about, but all that's named here is in a schema.
    fn placed<'s>(&self, sql: &'s str) -> Result<Cow<'s, str>, Trouble> {
        let file = self.engine().catalog();
        let mut full = Cow::Borrowed(sql);
        for schema in [file, "system", TEMPORARY] {
            // In a string too, which is where a default has its sequence's name.
            if (starts_a_name(sql, schema) || sql.contains("nextval(")) && self.has_schema(schema)? {
                full = Cow::Owned(in_file(&full, file, schema));
            }
        }
        Ok(full)
    }

    /// Whether what's to run together is safe to: see the top. It reads the app's own
    /// statements, which are written one way each, and nothing a person typed runs here.
    fn safe(&self, edits: &[Statement], schema: &[String]) -> Result<(), Failure> {
        if schema.is_empty() {
            return Ok(());
        }
        let asked = |sql: &str| {
            let read = || -> Result<Vec<Table>, Trouble> {
                let named = |row: Vec<Option<String>>| {
                    let mut row = row.into_iter().flatten();
                    Some(Table::of(&row.next()?, &row.next()?))
                };
                Ok(self.all(sql, &[])?.into_iter().filter_map(named).collect())
            };
            read().map_err(|trouble| failed(trouble, None))
        };
        let does: Vec<Does> = schema.iter().map(|sql| Does::read(sql)).collect();
        let edited: Vec<Table> = edits.iter().filter_map(|edit| edited(&edit.sql)).collect();
        let mut let_go: Vec<Table> = Vec::new();
        for gone in &does {
            let Does::DropIndex(Table { schema, name }) = gone else { continue };
            let_go.extend(asked(&format!(
                "SELECT schema_name, table_name FROM duckdb_indexes() WHERE database_name = \
                 current_database() AND lower(schema_name) = {} AND lower(index_name) = {}",
                literal(schema),
                literal(name)
            ))?);
        }
        let renamed = does.iter().any(|d| matches!(d, Does::Rename(_)));
        let pointing = if renamed {
            asked(
                "SELECT schema_name, table_name FROM duckdb_constraints() WHERE database_name = \
                 current_database() AND constraint_type = 'FOREIGN KEY'",
            )?
        } else {
            Vec::new()
        };
        for one in &does {
            let stopped = match one {
                Does::Rename(table) if pointing.contains(table) => {
                    "DuckDB can't safely rename a table that has a foreign key"
                }
                Does::Rename(table) | Does::Change(table) | Does::Strict(table) if let_go.contains(table) => {
                    "DuckDB can't safely drop an index and change its table in one commit"
                }
                Does::NewIndex(table) | Does::Strict(table) if edited.contains(table) => {
                    "DuckDB can't build a table's indexes in the same commit as changes to its rows"
                }
                _ => continue,
            };
            return Err(Failure::new(stopped, "Nothing was committed; your changes are still staged."));
        }
        Ok(())
    }

    fn land(&self) -> Result<(), Failure> {
        self.still_going()?;
        self.raw().execute_batch("COMMIT").map_err(|e| failed(e.into(), None))
    }

    /// Before a COMMIT: that nothing has ended the transaction, or there'd be nothing in it.
    /// It's rolled back then, which is all DuckDB takes. See the top.
    pub(super) fn still_going(&self) -> Result<(), Failure> {
        if self.raw().execute_batch("SELECT 1").is_ok() {
            return Ok(());
        }
        let _ = self.raw().execute_batch("ROLLBACK");
        let how = "DuckDB undid all of it then. Put that right, and run it again from BEGIN.";
        Err(Failure::new("Not committed: something before it in the transaction had failed", how))
    }
}

/// A table, or an index, as DuckDB tells one from another: whatever case it's written in.
#[derive(Clone, Debug, PartialEq)]
struct Table {
    schema: String,
    name: String,
}

impl Table {
    fn of(schema: &str, name: &str) -> Self {
        Self { schema: schema.to_lowercase(), name: name.to_lowercase() }
    }

    /// The name `words` start with, and what comes after it.
    fn read<'a, 's>(words: &'a [&'s str]) -> Option<(Self, &'a [&'s str])> {
        let name = |word: &str| match word.strip_prefix('"').and_then(|w| w.strip_suffix('"')) {
            Some(quoted) => quoted.replace("\"\"", "\""),
            None => word.to_owned(),
        };
        match words {
            [schema, ".", table, rest @ ..] => Some((Self::of(&name(schema), &name(table)), rest)),
            [table, rest @ ..] => {
                Some((Self::of(Dialect::Duckdb.home_schema().unwrap_or_default(), &name(table)), rest))
            }
            [] => None,
        }
    }
}

/// What one of the app's schema changes does, as far as it matters to [`Conn::safe`].
#[derive(Debug, PartialEq)]
enum Does {
    Rename(Table),
    /// A column, in a way DuckDB makes the table again for.
    Change(Table),
    /// NOT NULL, which has its keys built again too.
    Strict(Table),
    NewIndex(Table),
    /// The index.
    DropIndex(Table),
    Nothing,
}

impl Does {
    fn read(sql: &str) -> Self {
        let words = words(sql);
        let after = |word: &str| words.iter().position(|w| *w == word).map(|at| &words[at + 1..]);
        let on = |words: Option<&[&str]>| Table::read(words?).map(|(table, _)| table);
        let found = match words.as_slice() {
            ["ALTER", "TABLE", rest @ ..] => Table::read(rest).map(|(table, change)| match change {
                ["RENAME", "TO", ..] => Self::Rename(table),
                ["RENAME" | "DROP", ..] => Self::Change(table),
                ["ALTER", "COLUMN", _, "SET", "NOT", "NULL", ..] => Self::Strict(table),
                ["ALTER", "COLUMN", _, "SET" | "DROP", "DEFAULT", ..] => Self::Nothing,
                ["ALTER", ..] => Self::Change(table),
                ["ADD", "COLUMN", rest @ ..] if !rest.windows(2).any(|w| w == ["NOT", "NULL"]) => {
                    Self::Nothing
                }
                _ => Self::Change(table),
            }),
            ["CREATE", "INDEX", ..] | ["CREATE", "UNIQUE", "INDEX", ..] => {
                on(after("ON")).map(Self::NewIndex)
            }
            ["DROP", "INDEX", rest @ ..] => on(Some(rest)).map(Self::DropIndex),
            _ => None,
        };
        found.unwrap_or(Self::Nothing)
    }
}

/// `sql` with each name that starts with `schema` started with `file`, and so in the names
/// given to `nextval` as text.
fn in_file(sql: &str, file: &str, schema: &str) -> String {
    let all = parts(sql);
    let text = |at: usize| all.get(at).map_or("", |t: &Token| &sql[t.range.clone()]);
    let mut out = String::with_capacity(sql.len() + 16);
    let mut from = 0;
    for (at, token) in all.iter().enumerate() {
        let within = &sql[token.range.clone()];
        let starts = (at == 0 || text(at - 1) != ".") && text(at + 1) == ".";
        let named = as_name(within, token.kind).is_some_and(|n| n.eq_ignore_ascii_case(schema));
        let sequence = token.kind == Kind::Str && at > 1 && text(at - 2).eq_ignore_ascii_case("nextval");
        if starts && named {
            out.push_str(&sql[from..token.range.start]);
            out.push_str(&format!("{}.{within}", Dialect::Duckdb.quote(file)));
            from = token.range.end;
        } else if let (true, Some(name)) =
            (sequence, within.strip_prefix('\'').and_then(|w| w.strip_suffix('\'')))
        {
            out.push_str(&sql[from..token.range.start]);
            out.push_str(&literal(&in_file(&name.replace("''", "'"), file, schema)));
            from = token.range.end;
        }
    }
    out.push_str(&sql[from..]);
    out
}

/// The table an edit changes rows of.
fn edited(sql: &str) -> Option<Table> {
    let words = words(sql);
    let from = match words.as_slice() {
        ["UPDATE", rest @ ..] | ["INSERT", "INTO", rest @ ..] | ["DELETE", "FROM", rest @ ..] => rest,
        _ => return None,
    };
    Table::read(from).map(|(table, _)| table)
}

/// A statement's words, names and signs, without what's between them.
fn words(sql: &str) -> Vec<&str> {
    parts(sql).iter().map(|t| &sql[t.range.clone()]).collect()
}

fn literal(text: &str) -> String {
    write::literal(Dialect::Duckdb, Some(text), false)
}

/// Why a schema change wasn't made, plainly where it's one of DuckDB's own ways.
fn unchanged(trouble: Trouble, sql: &str) -> Failure {
    let running = write::while_changing(sql);
    let mut why = "";
    if let Trouble::DuckDb(said) = &trouble {
        let plain = if said.in_the_way() {
            Some((
                "Another tab or window has changed the same table, and hasn't committed yet",
                "Commit or roll back there first.",
            ))
        } else if said.message.contains("outstanding updates") {
            Some((
                "DuckDB can't build a table's indexes while changes to its rows aren't committed",
                "Commit or roll back the tab that changed them first.",
            ))
        } else if said.message.contains("main key table of") {
            Some((
                "Another table's foreign key points at this one",
                "DuckDB won't delete a table while one does: delete the other first.",
            ))
        } else if said.pointed_at() {
            Some((
                "Rows in another table point at this one's",
                "Delete or empty those first, and commit that: DuckDB can't do both at once.",
            ))
        } else if said.kind == "Dependency" {
            Some((
                "Something depends on this table, and DuckDB won't change it while it does",
                "It's an index of its own, or another table's foreign key or trigger.",
            ))
        } else {
            None
        };
        if let Some((what, how)) = plain {
            return Failure::new(what, format!("{how} {running}"));
        }
        if said.kind == "Conversion" {
            // Tried 26 Dec 2026: one that's gone still stops it, even after a CHECKPOINT.
            why = "DuckDB counts values of rows deleted since, too. ";
        }
    }
    let failure = trouble.into_failure();
    let how = failure.hint.as_ref().map(|how| format!("{how} ")).unwrap_or_default();
    Failure { hint: Some(format!("{how}{why}{running}")), ..failure }
}

/// Why it wasn't written, plainly where it's one of DuckDB's own ways, and what was running.
fn failed(trouble: Trouble, edit: Option<&Statement>) -> Failure {
    let running = write::while_running(edit);
    if let Trouble::DuckDb(said) = &trouble {
        if said.in_the_way() {
            let what = "Another tab or window has changed the same rows, and hasn't committed yet";
            return Failure::new(what, format!("Commit or roll back there first. {running}"));
        }
        if let Some(edit) = edit
            && said.pointed_at()
        {
            let deleting = edit.sql.starts_with("DELETE");
            let how = if deleting {
                "If they're deleted in this commit too, commit that first: DuckDB can't do both at once."
            } else {
                "DuckDB can't change a key, unique, indexed or list column of a row that others point at."
            };
            return Failure::new("Rows in another table point at this one", format!("{how} {running}"));
        }
    }
    let failure = trouble.into_failure();
    let hint = match &failure.hint {
        Some(how) => format!("{how} {running}"),
        None => running,
    };
    Failure { hint: Some(hint), ..failure }
}

impl Said {
    /// Another transaction has changed the same rows, or their table.
    pub(super) fn in_the_way(&self) -> bool {
        ["Conflict on ", "Transaction conflict", "Catalog write-write conflict", "Attempting to modify table"]
            .iter()
            .any(|what| self.message.contains(what))
    }

    /// Refused as rows of another table point at the row.
    pub(super) fn pointed_at(&self) -> bool {
        self.kind == "Constraint" && self.message.contains("still referenced by a foreign key")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the safety check goes by: each statement the app writes, read for what it does
    /// and to which table. A NOT NULL in a new column's own words makes it a change of the
    /// table; one in a text or a name doesn't.
    #[test]
    fn what_a_schema_change_does_is_read_off_it() {
        let main = |name: &str| Table::of("main", name);
        for (sql, does) in [
            (r#"ALTER TABLE "main"."Notes" RENAME TO "x""#, Does::Rename(main("notes"))),
            (r#"ALTER TABLE "main"."notes" RENAME COLUMN "a" TO "b""#, Does::Change(main("notes"))),
            (r#"ALTER TABLE "main"."notes" DROP COLUMN "a""#, Does::Change(main("notes"))),
            (r#"ALTER TABLE "main"."notes" ALTER COLUMN "a" TYPE BIGINT"#, Does::Change(main("notes"))),
            (r#"ALTER TABLE "main"."notes" ALTER COLUMN "a" SET NOT NULL"#, Does::Strict(main("notes"))),
            (r#"ALTER TABLE "main"."notes" ALTER COLUMN "a" DROP NOT NULL"#, Does::Change(main("notes"))),
            (r#"ALTER TABLE "main"."notes" ALTER COLUMN "a" SET DEFAULT 5"#, Does::Nothing),
            (r#"ALTER TABLE "main"."notes" ALTER COLUMN "a" DROP DEFAULT"#, Does::Nothing),
            (r#"ALTER TABLE "main"."notes" ADD COLUMN "a" INTEGER"#, Does::Nothing),
            (r#"ALTER TABLE "main"."notes" ADD COLUMN "a" TEXT DEFAULT 'NOT NULL'"#, Does::Nothing),
            (r#"ALTER TABLE "main"."notes" ADD COLUMN "NOT NULL" TEXT"#, Does::Nothing),
            (r#"ALTER TABLE "main"."notes" ADD COLUMN "a" INTEGER NOT NULL"#, Does::Change(main("notes"))),
            (r#"CREATE INDEX "ON" ON "other"."a.b" ("a")"#, Does::NewIndex(Table::of("other", "a.b"))),
            (r#"CREATE UNIQUE INDEX "i" ON "main"."no""tes" ("a")"#, Does::NewIndex(main(r#"no"tes"#))),
            (r#"DROP INDEX "other"."i""#, Does::DropIndex(Table::of("other", "i"))),
            (r#"DROP TABLE "main"."notes""#, Does::Nothing),
            (r#"COMMENT ON TABLE "main"."notes" IS 'x'"#, Does::Nothing),
            ("", Does::Nothing),
        ] {
            assert_eq!(Does::read(sql), does, "{sql}");
        }
        for (sql, table) in [
            (r#"UPDATE "main"."notes" SET "a" = 1"#, Some(main("notes"))),
            (r#"INSERT INTO "other"."Notes" ("a") VALUES (1)"#, Some(Table::of("other", "notes"))),
            (r#"DELETE FROM "main"."notes" WHERE "a" = 1"#, Some(main("notes"))),
            ("SELECT 1", None),
        ] {
            assert_eq!(edited(sql), table, "{sql}");
        }
    }

    /// The file's name goes before a schema's where that starts a name, a sequence's in a
    /// text among them, and nowhere else.
    #[test]
    fn the_file_is_named_only_where_a_name_starts() {
        for (sql, full) in [
            (r#"DROP INDEX "shop"."i""#, r#"DROP INDEX "shop"."shop"."i""#),
            (r#"DROP INDEX "Shop"."i""#, r#"DROP INDEX "shop"."Shop"."i""#),
            (r#"ALTER TABLE "main"."shop" RENAME TO "x""#, r#"ALTER TABLE "main"."shop" RENAME TO "x""#),
            (
                r#"ALTER TABLE "a"."t" ADD COLUMN "shop" TEXT"#,
                r#"ALTER TABLE "a"."t" ADD COLUMN "shop" TEXT"#,
            ),
            (
                r#"CREATE TABLE "shop"."t" ("id" BIGINT DEFAULT nextval('"shop"."t_id_seq"'), "a" TEXT DEFAULT 'shop.b')"#,
                r#"CREATE TABLE "shop"."shop"."t" ("id" BIGINT DEFAULT nextval('"shop"."shop"."t_id_seq"'), "a" TEXT DEFAULT 'shop.b')"#,
            ),
            (r#"SELECT nextval('"shop"."it''s"')"#, r#"SELECT nextval('"shop"."shop"."it''s"')"#),
        ] {
            assert_eq!(in_file(sql, "shop", "shop"), full);
        }
    }
}
