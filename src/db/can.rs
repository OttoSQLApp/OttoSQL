//! What a connection's database can do. What OttoSQL offers, hides or warns
//! of follows these answers, not which database it is, so a new database is
//! described once, in [`Can::of`], where it has to answer every question.
//!
//! How each database writes its SQL is [`Dialect`]'s. The rules only one
//! database has, and how a feature goes about its work on each, stay with the
//! feature, in matches that name every database.

use super::dialect::Dialect;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Can {
    /// Anything at all can be changed. Not on a connection opened read-only
    /// (CONN-16), so it's each connection's answer, which its driver gives
    /// ([`super::driver::Driver::can`]).
    pub change: bool,
    /// Why not, when it can't: the login may only read, by the server's own
    /// word, and not by the form's Read-only.
    pub login_reads: bool,
    /// Rows can be edited, added and deleted in the grid.
    pub change_rows: bool,
    /// Tables can be made, renamed, emptied, deleted, and their structure changed.
    pub change_tables: bool,
    /// Rows can be brought in from a file.
    pub import: bool,
    /// A table can have keys that point at another's rows, which Relations draws.
    pub foreign_keys: bool,
    /// Something can be set to run as rows are put in, changed or deleted. What ClickHouse has
    /// for that is its materialized views.
    pub triggers: bool,
    /// Checks and foreign keys can be added to a table that exists, and
    /// dropped from it, and its unique keys changed. DuckDB can only make them
    /// with the table.
    pub change_constraints: bool,
    /// A check and a foreign key keep the name they're given. DuckDB calls
    /// them what it likes.
    pub constraint_names: bool,
    /// A foreign key can do something of its own when the row it points at
    /// changes or goes: CASCADE and the rest. DuckDB's only refuse.
    pub key_actions: bool,
    /// Schema changes, and renaming, emptying or deleting a table, run in the
    /// commit's transaction and roll back with it. MySQL and MariaDB commit
    /// each as it runs.
    pub roll_back_schema_changes: bool,
    /// Columns can be put in another order. PostgreSQL keeps the order they
    /// were made in.
    pub move_columns: bool,
    /// A column has a comment of its own. SQLite's is the "--" after it in
    /// its CREATE TABLE, which stays as written.
    pub column_comments: bool,
    /// An index can cover only the rows a condition picks. MySQL has none.
    pub index_conditions: bool,
    /// An index can have a column backwards. DuckDB takes DESC and forgets it.
    pub index_order: bool,
    /// A column takes only values of its type, and text only up to its
    /// length. SQLite keeps any value in any column.
    pub typed_columns: bool,
    /// Foreign keys are checked only while the connection turns them on, as
    /// SQLite's foreign_keys does.
    pub optional_foreign_keys: bool,
    /// A table's lone INTEGER PRIMARY KEY is its rowid, which the database
    /// fills in itself (SQLite).
    pub rowid_keys: bool,
    /// A number is made single-precision beside a column that is with
    /// `CAST(19.99 AS FLOAT)`: MySQL from 8.0.17 and MariaDB from 10.4.5, so it's
    /// each connection's answer, and ClickHouse. The others need none
    /// ([`Dialect::beside_single`]).
    pub float_casts: bool,
    /// A column is renamed by its name alone, with RENAME COLUMN, and MySQL's index with RENAME
    /// INDEX: MariaDB from 10.5.2, so it's each connection's answer. An older one is given the
    /// column's whole definition with the new name, and makes the index again.
    pub renames: bool,
    /// Several statements can be one transaction. ClickHouse keeps each as it runs, but all of
    /// one INSERT or none of it.
    pub transactions: bool,
    /// No two rows have the same primary key. ClickHouse's is only what a table is sorted by.
    pub unique_keys: bool,
    /// A column can number new rows, as an id does.
    pub numbers_rows: bool,
    /// A row is known by where it's kept, and the server moves it when it likes: a staged change
    /// has to follow it. It also goes through a whole piece of the table to change one, and says
    /// how far it is. ClickHouse's.
    pub rows_move: bool,
    /// A column that takes no NULL has a value of its own where it's given none, 0 or empty
    /// text, and needn't have a default for a row to go in without it.
    pub fills_in: bool,
}

/// What a person would change, each of which a connection may not take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
    Rows,
    Tables,
    Import,
}

impl Can {
    pub fn allows(self, what: Want) -> bool {
        match what {
            Want::Rows => self.change_rows,
            Want::Tables => self.change_tables,
            Want::Import => self.import,
        }
    }

    /// The same, on a connection that can't change anything.
    pub fn read_only(self) -> Can {
        Can { change: false, change_rows: false, change_tables: false, import: false, ..self }
    }

    /// The same, for a login that the server lets only read.
    pub fn login_reads(self) -> Can {
        Can { login_reads: true, ..self.read_only() }
    }

    /// What each database can do.
    pub fn of(dialect: Dialect) -> Can {
        match dialect {
            Dialect::Postgres => Can {
                change: true,
                login_reads: false,
                change_rows: true,
                change_tables: true,
                import: true,
                foreign_keys: true,
                triggers: true,
                change_constraints: true,
                constraint_names: true,
                key_actions: true,
                roll_back_schema_changes: true,
                move_columns: false,
                column_comments: true,
                index_conditions: true,
                index_order: true,
                typed_columns: true,
                optional_foreign_keys: false,
                rowid_keys: false,
                float_casts: false,
                renames: true,
                transactions: true,
                unique_keys: true,
                numbers_rows: true,
                rows_move: false,
                fills_in: false,
            },
            Dialect::Mysql => Can {
                change: true,
                login_reads: false,
                change_rows: true,
                change_tables: true,
                import: true,
                foreign_keys: true,
                triggers: true,
                change_constraints: true,
                constraint_names: true,
                key_actions: true,
                roll_back_schema_changes: false,
                move_columns: true,
                column_comments: true,
                index_conditions: false,
                index_order: true,
                typed_columns: true,
                optional_foreign_keys: false,
                rowid_keys: false,
                float_casts: true,
                renames: true,
                transactions: true,
                unique_keys: true,
                numbers_rows: true,
                rows_move: false,
                fills_in: false,
            },
            Dialect::Sqlite => Can {
                change: true,
                login_reads: false,
                change_rows: true,
                change_tables: true,
                import: true,
                foreign_keys: true,
                triggers: true,
                change_constraints: true,
                constraint_names: true,
                key_actions: true,
                roll_back_schema_changes: true,
                move_columns: true,
                column_comments: false,
                index_conditions: true,
                index_order: true,
                typed_columns: false,
                optional_foreign_keys: true,
                rowid_keys: true,
                float_casts: false,
                renames: true,
                transactions: true,
                unique_keys: true,
                numbers_rows: true,
                rows_move: false,
                fills_in: false,
            },
            Dialect::Duckdb => Can {
                change: true,
                login_reads: false,
                change_rows: true,
                change_tables: true,
                import: true,
                foreign_keys: true,
                triggers: true,
                change_constraints: false,
                constraint_names: false,
                key_actions: false,
                roll_back_schema_changes: true,
                move_columns: false,
                column_comments: true,
                index_conditions: false,
                index_order: false,
                typed_columns: true,
                optional_foreign_keys: false,
                rowid_keys: false,
                float_casts: false,
                renames: true,
                transactions: true,
                unique_keys: true,
                numbers_rows: true,
                rows_move: false,
                fills_in: false,
            },
            // It has no keys that anything's kept to, and no transactions: each statement is there to
            // stay as it's run (reports/ClickHouse.md).
            Dialect::Clickhouse => Can {
                change: true,
                login_reads: false,
                change_rows: true,
                change_tables: true,
                import: true,
                foreign_keys: false,
                triggers: false,
                change_constraints: true,
                constraint_names: true,
                key_actions: false,
                roll_back_schema_changes: false,
                move_columns: true,
                column_comments: true,
                index_conditions: false,
                index_order: false,
                typed_columns: true,
                optional_foreign_keys: false,
                rowid_keys: false,
                float_casts: true,
                renames: true,
                transactions: false,
                unique_keys: false,
                numbers_rows: false,
                rows_move: true,
                fills_in: true,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_database_answers_what_it_can_do() {
        let answers = |d: Dialect| {
            let c = Can::of(d);
            [
                c.change,
                c.change_rows,
                c.change_tables,
                c.import,
                c.foreign_keys,
                c.triggers,
                c.change_constraints,
                c.constraint_names,
                c.key_actions,
                c.roll_back_schema_changes,
                c.move_columns,
                c.column_comments,
                c.index_conditions,
                c.index_order,
                c.typed_columns,
                c.optional_foreign_keys,
                c.rowid_keys,
                c.float_casts,
                c.renames,
                c.transactions,
                c.unique_keys,
                c.numbers_rows,
                c.rows_move,
                c.fills_in,
            ]
        };
        assert_eq!(
            answers(Dialect::Postgres),
            [
                true, true, true, true, true, true, true, true, true, true, false, true, true, true, true,
                false, false, false, true, true, true, true, false, false
            ]
        );
        assert_eq!(
            answers(Dialect::Mysql),
            [
                true, true, true, true, true, true, true, true, true, false, true, true, false, true, true,
                false, false, true, true, true, true, true, false, false
            ]
        );
        assert_eq!(
            answers(Dialect::Sqlite),
            [
                true, true, true, true, true, true, true, true, true, true, true, false, true, true, false,
                true, true, false, true, true, true, true, false, false
            ]
        );
        assert_eq!(
            answers(Dialect::Duckdb),
            [
                true, true, true, true, true, true, false, false, false, true, false, true, false, false,
                true, false, false, false, true, true, true, true, false, false
            ]
        );
    }

    #[test]
    fn clickhouse_has_no_transactions_and_no_keys() {
        let can = Can::of(Dialect::Clickhouse);
        assert!(can.change && !can.roll_back_schema_changes);
        assert!(!can.foreign_keys && !can.triggers, "it has neither to show");
        assert!(!can.transactions && !can.unique_keys && !can.numbers_rows);
        assert!(can.allows(Want::Import) && can.allows(Want::Rows) && can.allows(Want::Tables));
        assert!(can.rows_move && can.fills_in);
        assert!(can.login_reads().login_reads && !can.login_reads().change);
        assert!(!can.read_only().login_reads);
    }

    /// Opened read-only, a connection takes no change of any kind, and is otherwise as it was.
    #[test]
    fn a_read_only_one_takes_no_change_at_all() {
        let all = [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse];
        for d in all {
            let (can, reads) = (Can::of(d), Can::of(d).read_only());
            for want in [Want::Rows, Want::Tables, Want::Import] {
                assert!(!reads.allows(want), "{d:?} {want:?}");
            }
            assert!(can.allows(Want::Rows), "{d:?}");
            let Can { change, change_rows, change_tables, import, .. } = can;
            assert_eq!(Can { change, change_rows, change_tables, import, ..reads }, can, "{d:?}");
        }
    }
}
