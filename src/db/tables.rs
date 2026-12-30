//! Changes to a whole table, from the tables list's right-click menu
//! (proposal 15, WS-11): rename it, empty it or delete it, written as each
//! database needs. They're staged with the others, and Commit runs them last.

use super::browse::{Dialect, TableRef};
use super::write::literal;

/// A change to a whole table.
#[derive(Clone, Debug, PartialEq)]
pub enum TableAction {
    Rename {
        to: String,
        /// ClickHouse: the materialized views that read it, each with its query for the new name.
        views: Vec<Repointed>,
    },
    /// Every row goes. `also`: the tables with a key pointing at this one,
    /// directly or through each other, emptied with it, nearest first.
    Truncate {
        also: Vec<TableRef>,
        /// Numbering starts again: PostgreSQL's identities and sequences,
        /// SQLite's AUTOINCREMENT. MySQL's always does.
        restart: bool,
    },
    Delete {
        /// PostgreSQL: the keys and views that depend on it go too.
        cascade: bool,
        /// All but PostgreSQL: views that read it, deleted first.
        views: Vec<TableRef>,
        /// MySQL and SQLite: other tables' keys pointing at it, by key id,
        /// dropped first as those tables' own schema changes.
        keys: Vec<(TableRef, String)>,
        /// DuckDB: the sequences its columns were numbered from, deleted after it.
        sequences: Vec<TableRef>,
    },
}

/// A materialized view that goes on reading a table under its new name.
#[derive(Clone, Debug, PartialEq)]
pub struct Repointed {
    /// As SQL, quoted and with its database.
    pub view: String,
    pub query: String,
}

impl TableAction {
    /// What's left of it once the first `ran` of its statements have run, where nothing's rolled
    /// back; `None` when it's done. A renamed table has its new name, whatever its views do.
    pub fn left(&self, d: Dialect, table: &TableRef, ran: usize) -> Option<TableAction> {
        if ran >= self.statements(d, table).len() {
            return None;
        }
        match self {
            TableAction::Rename { .. } if ran > 0 => None,
            TableAction::Delete { cascade: false, views, keys, sequences } => Some(TableAction::Delete {
                cascade: false,
                views: views[ran.min(views.len())..].to_vec(),
                keys: keys.clone(),
                sequences: sequences.clone(),
            }),
            other => Some(other.clone()),
        }
    }

    /// What the tables list and the preview call it.
    pub fn verb(&self) -> &'static str {
        match self {
            TableAction::Rename { .. } => "rename",
            TableAction::Truncate { .. } => "truncate",
            TableAction::Delete { .. } => "delete",
        }
    }

    /// The statements that make it, without semicolons, in the order they run.
    pub fn statements(&self, d: Dialect, table: &TableRef) -> Vec<String> {
        let t = d.qualified(table);
        match self {
            TableAction::Rename { to, views } => match d {
                Dialect::Mysql | Dialect::Clickhouse => {
                    let renamed = TableRef { name: to.clone(), ..table.clone() };
                    let follow = |v: &Repointed| format!("ALTER TABLE {} MODIFY QUERY {}", v.view, v.query);
                    [format!("RENAME TABLE {t} TO {}", d.qualified(&renamed))]
                        .into_iter()
                        .chain(views.iter().map(follow))
                        .collect()
                }
                Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb => {
                    vec![format!("ALTER TABLE {t} RENAME TO {}", d.quote(to))]
                }
            },
            TableAction::Truncate { also, restart } => {
                // The tables pointing at it first, farthest first.
                let all: Vec<&TableRef> = also.iter().rev().chain([table]).collect();
                match d {
                    Dialect::Postgres => {
                        let list: Vec<String> = all.iter().map(|x| d.qualified(x)).collect();
                        let restart = if *restart { " RESTART IDENTITY" } else { "" };
                        vec![format!("TRUNCATE TABLE {}{restart}", list.join(", "))]
                    }
                    Dialect::Mysql => {
                        // MySQL won't truncate a table a key points at, even
                        // from an empty table, unless key checks are off.
                        let truncates = all.iter().map(|x| format!("TRUNCATE TABLE {}", d.qualified(x)));
                        if also.is_empty() {
                            truncates.collect()
                        } else {
                            ["SET FOREIGN_KEY_CHECKS = 0".to_owned()]
                                .into_iter()
                                .chain(truncates)
                                .chain(["SET FOREIGN_KEY_CHECKS = 1".to_owned()])
                                .collect()
                        }
                    }
                    // One at a time, and DuckDB's sequences carry on, whoever asks.
                    Dialect::Duckdb | Dialect::Clickhouse => {
                        all.iter().map(|x| format!("TRUNCATE TABLE {}", d.qualified(x))).collect()
                    }
                    Dialect::Sqlite => {
                        let mut out = Vec::new();
                        if !also.is_empty() {
                            // Keys are checked at COMMIT, so the order the tables empty in doesn't matter.
                            out.push("PRAGMA defer_foreign_keys = ON".to_owned());
                        }
                        out.extend(all.iter().map(|x| format!("DELETE FROM {}", d.qualified(x))));
                        if *restart {
                            let names: Vec<String> =
                                all.iter().map(|x| literal(d, Some(&x.name), false)).collect();
                            out.push(format!(
                                "DELETE FROM \"sqlite_sequence\" WHERE \"name\" IN ({})",
                                names.join(", ")
                            ));
                        }
                        out
                    }
                }
            }
            TableAction::Delete { cascade, views, sequences, .. } => match d {
                Dialect::Postgres => {
                    vec![format!("DROP TABLE {t}{}", if *cascade { " CASCADE" } else { "" })]
                }
                Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => views
                    .iter()
                    .map(|v| format!("DROP VIEW {}", d.qualified(v)))
                    .chain([format!("DROP TABLE {t}")])
                    .chain(sequences.iter().map(|s| format!("DROP SEQUENCE {}", d.qualified(s))))
                    .collect(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(schema: Option<&str>, name: &str) -> TableRef {
        TableRef { schema: schema.map(String::from), name: name.into(), is_view: false }
    }

    #[test]
    fn a_rename_is_written_as_each_database_has_it() {
        let rename = TableAction::Rename { to: "clients".into(), views: Vec::new() };
        assert_eq!(
            rename.statements(Dialect::Postgres, &table(Some("public"), "customers")),
            [r#"ALTER TABLE "public"."customers" RENAME TO "clients""#]
        );
        assert_eq!(
            rename.statements(Dialect::Mysql, &table(Some("shop"), "customers")),
            ["RENAME TABLE `shop`.`customers` TO `shop`.`clients`"]
        );
        assert_eq!(
            rename.statements(Dialect::Sqlite, &table(None, "customers")),
            [r#"ALTER TABLE "customers" RENAME TO "clients""#]
        );
    }

    #[test]
    fn a_truncate_empties_the_tables_pointing_at_it_first() {
        let pg = TableAction::Truncate {
            also: vec![table(Some("public"), "customers"), table(Some("public"), "documents")],
            restart: true,
        };
        assert_eq!(
            pg.statements(Dialect::Postgres, &table(Some("public"), "plans")),
            [
                r#"TRUNCATE TABLE "public"."documents", "public"."customers", "public"."plans" RESTART IDENTITY"#
            ]
        );

        let my = TableAction::Truncate { also: vec![table(Some("shop"), "documents")], restart: false };
        assert_eq!(
            my.statements(Dialect::Mysql, &table(Some("shop"), "customers")),
            [
                "SET FOREIGN_KEY_CHECKS = 0",
                "TRUNCATE TABLE `shop`.`documents`",
                "TRUNCATE TABLE `shop`.`customers`",
                "SET FOREIGN_KEY_CHECKS = 1",
            ]
        );
        let alone = TableAction::Truncate { also: Vec::new(), restart: false };
        assert_eq!(
            alone.statements(Dialect::Mysql, &table(Some("shop"), "documents")),
            ["TRUNCATE TABLE `shop`.`documents`"],
            "key checks stay on when nothing points at it"
        );

        let sq = TableAction::Truncate { also: vec![table(None, "customers")], restart: true };
        assert_eq!(
            sq.statements(Dialect::Sqlite, &table(None, "plans")),
            [
                "PRAGMA defer_foreign_keys = ON",
                r#"DELETE FROM "customers""#,
                r#"DELETE FROM "plans""#,
                r#"DELETE FROM "sqlite_sequence" WHERE "name" IN ('customers', 'plans')"#,
            ]
        );
    }

    #[test]
    fn a_delete_cascades_on_postgres_and_drops_views_first_elsewhere() {
        let pg =
            TableAction::Delete { cascade: true, views: Vec::new(), keys: Vec::new(), sequences: Vec::new() };
        assert_eq!(
            pg.statements(Dialect::Postgres, &table(Some("public"), "customers")),
            [r#"DROP TABLE "public"."customers" CASCADE"#]
        );
        let alone = TableAction::Delete {
            cascade: false,
            views: Vec::new(),
            keys: Vec::new(),
            sequences: Vec::new(),
        };
        assert_eq!(
            alone.statements(Dialect::Postgres, &table(Some("public"), "documents")),
            [r#"DROP TABLE "public"."documents""#]
        );

        // The keys pointing at it are dropped as their own tables' changes, not here.
        let documents_key = (table(Some("shop"), "documents"), "documents_ibfk_1".to_owned());
        let my = TableAction::Delete {
            cascade: false,
            views: vec![TableRef { is_view: true, ..table(Some("shop"), "scale_customers") }],
            keys: vec![documents_key],
            sequences: Vec::new(),
        };
        assert_eq!(
            my.statements(Dialect::Mysql, &table(Some("shop"), "customers")),
            ["DROP VIEW `shop`.`scale_customers`", "DROP TABLE `shop`.`customers`"]
        );
        let sq = TableAction::Delete {
            cascade: false,
            views: Vec::new(),
            keys: Vec::new(),
            sequences: Vec::new(),
        };
        assert_eq!(sq.statements(Dialect::Sqlite, &table(None, "documents")), [r#"DROP TABLE "documents""#]);
        // DuckDB drops a sequence only once nothing takes numbers from it.
        let duck = TableAction::Delete {
            cascade: false,
            views: vec![TableRef { is_view: true, ..table(Some("main"), "scale_customers") }],
            keys: Vec::new(),
            sequences: vec![table(Some("main"), "customers_id_seq")],
        };
        assert_eq!(
            duck.statements(Dialect::Duckdb, &table(Some("main"), "customers")),
            [
                r#"DROP VIEW "main"."scale_customers""#,
                r#"DROP TABLE "main"."customers""#,
                r#"DROP SEQUENCE "main"."customers_id_seq""#,
            ]
        );
    }
}
