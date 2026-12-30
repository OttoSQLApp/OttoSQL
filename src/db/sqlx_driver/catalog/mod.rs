//! What the databases sqlx talks to say about themselves: one module for each,
//! with its queries and the code that reads their rows (reports/DuckDB and more
//! databases.md, step 2). What reads only text, such as SQLite's CREATE
//! statements or MySQL's SHOW CREATE lines, stays with its feature, for any
//! driver of that database to use.

pub(super) mod mysql;
pub(super) mod postgres;
mod sqlite;

use futures_util::future::BoxFuture;

use super::super::Pools;
use super::SqlxDriver;
use crate::db::browse::{RowKey, TableInfo, TableRef};
use crate::db::catalog::{CardColumns, Catalog, ColumnsAndKey, EveryColumn, Numbering};
use crate::db::check::Details;
use crate::db::routines::{Object, Routine, Sequence};
use crate::db::structure::Structure;
use crate::db::write::Toll;
use crate::db::{Failure, Flavor};

impl Catalog for SqlxDriver {
    fn tables(&self) -> BoxFuture<'_, Result<Vec<TableInfo>, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::tables(pool).await,
                Pools::Mysql(pool, _) => mysql::tables(pool).await,
                Pools::Sqlite(pool) => sqlite::tables(pool).await,
            }
        })
    }

    fn databases(&self) -> BoxFuture<'_, Result<Vec<String>, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::databases(pool).await,
                Pools::Mysql(pool, _) => mysql::databases(pool).await,
                Pools::Sqlite(_) => sqlite::databases().await,
            }
        })
    }

    fn columns_and_key<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<ColumnsAndKey, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::columns_and_key(pool, table).await,
                Pools::Mysql(pool, flavor) => mysql::columns_and_key(pool, *flavor, table).await,
                Pools::Sqlite(pool) => sqlite::columns_and_key(pool, table).await,
            }
        })
    }

    fn structure<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<Structure, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::structure(pool, table).await,
                Pools::Mysql(pool, flavor) => mysql::structure(pool, *flavor, table).await,
                Pools::Sqlite(pool) => sqlite::structure(pool, table).await,
            }
        })
    }

    fn numbering<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<Numbering, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::numbering(pool, table).await,
                Pools::Mysql(pool, Flavor::Mariadb) => mysql::numbering(pool, table).await,
                // SHOW CREATE TABLE says where an AUTO_INCREMENT is, and there's nothing else.
                Pools::Mysql(_, Flavor::Mysql) => Ok(Numbering::default()),
                Pools::Sqlite(pool) => sqlite::numbering(pool, table).await,
            }
        })
    }

    fn routines(&self) -> BoxFuture<'_, Result<Vec<Object>, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::routines(pool).await,
                Pools::Mysql(pool, flavor) => mysql::routines(pool, *flavor).await,
                Pools::Sqlite(_) => sqlite::routines().await,
            }
        })
    }

    fn routine<'a>(&'a self, object: &'a Object) -> BoxFuture<'a, Result<Routine, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::routine(pool, object).await,
                Pools::Mysql(pool, _) => mysql::routine(pool, object).await,
                Pools::Sqlite(_) => Err(Failure::plain("SQLite has no functions or procedures")),
            }
        })
    }

    fn sequence<'a>(&'a self, object: &'a Object) -> BoxFuture<'a, Result<Sequence, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::sequence(pool, object).await,
                Pools::Mysql(pool, Flavor::Mariadb) => mysql::sequence(pool, object).await,
                _ => Err(Failure::plain("Only PostgreSQL and MariaDB have sequences")),
            }
        })
    }

    /// Each is found by its key.
    fn toll<'a>(&'a self, _: &'a TableRef, _: &'a [RowKey]) -> BoxFuture<'a, Result<Toll, Failure>> {
        Box::pin(async { Ok(Toll::default()) })
    }

    fn card_columns<'a>(&'a self, tables: &'a [TableRef]) -> BoxFuture<'a, Result<CardColumns, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::card_columns(pool, tables).await,
                Pools::Mysql(pool, _) => mysql::card_columns(pool, tables).await,
                Pools::Sqlite(pool) => sqlite::card_columns(pool, tables).await,
            }
        })
    }

    fn every_column(&self) -> BoxFuture<'_, Result<EveryColumn, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::every_column(pool).await,
                Pools::Mysql(pool, _) => mysql::every_column(pool).await,
                Pools::Sqlite(pool) => sqlite::every_column(pool).await,
            }
        })
    }

    fn server_version(&self) -> BoxFuture<'_, Result<String, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::server_version(pool).await,
                Pools::Mysql(pool, flavor) => mysql::server_version(pool, flavor).await,
                Pools::Sqlite(pool) => sqlite::server_version(pool).await,
            }
        })
    }

    fn schema_details(&self) -> BoxFuture<'_, Result<Details, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::schema_details(pool).await,
                Pools::Mysql(pool, _) => mysql::schema_details(pool).await,
                Pools::Sqlite(pool) => sqlite::schema_details(pool).await,
            }
        })
    }

    fn schema_mark(&self) -> BoxFuture<'_, Result<String, Failure>> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => postgres::schema_mark(pool).await,
                Pools::Mysql(pool, _) => mysql::schema_mark(pool).await,
                Pools::Sqlite(pool) => sqlite::schema_mark(pool).await,
            }
        })
    }
}
