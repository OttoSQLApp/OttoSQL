//! What a database says about itself: its tables, their columns, keys and
//! structure, its routines, and its schema as the AI is told it (reports/DuckDB
//! and more databases.md, step 2). Each driver gives one for its databases
//! ([`super::driver::Driver::catalog`]), and the features ask it, never the
//! database. Nothing here changes anything.

use std::collections::HashMap;

use futures_util::future::BoxFuture;

use super::Failure;
use super::browse::{Column, IndexColumns, RowKey, TableInfo, TableRef};
use super::check::Details;
use super::relations::CardColumn;
use super::routines::{Object, Routine, Sequence};
use super::structure::Structure;
use super::write::Toll;

/// A table's columns, and what its rows are found and sorted by.
#[derive(Debug)]
pub(crate) struct ColumnsAndKey {
    pub columns: Vec<Column>,
    /// The key's columns with their types, in key order.
    pub key: Vec<(String, String)>,
    /// See [`super::browse::Shape::order`].
    pub order: Vec<String>,
    /// See [`super::browse::Shape::apart`].
    pub apart: Vec<String>,
    /// See [`super::browse::Shape::indexes`]. Read with the key, in one trip.
    pub indexes: Vec<IndexColumns>,
    /// Why its rows can't be changed, where that's this table's own and not that it has no key.
    pub fixed: Option<String>,
    /// See [`super::browse::Shape::no_delete`].
    pub no_delete: bool,
}

/// Each table's columns as the cards in Relations show them, by the table's place
/// among those asked about.
pub(crate) type CardColumns = HashMap<usize, Vec<CardColumn>>;

/// Every table's columns in order, each with its type, by the table's schema and name.
pub(crate) type EveryColumn = HashMap<(Option<String>, String), Vec<(String, String)>>;

/// What a table's numbers come from that its CREATE TABLE doesn't say, for a file that makes
/// it again: SQL to run before it, and once its rows are in. Empty where there's nothing.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Numbering {
    /// The sequences its columns' defaults take numbers from.
    pub make: Vec<String>,
    /// What has each go on from where it is, for the next row to get the number it would have.
    pub go_on: Vec<String>,
}

pub(crate) trait Catalog: Send + Sync {
    /// Tables and views the user can browse, default schema first.
    fn tables(&self) -> BoxFuture<'_, Result<Vec<TableInfo>, Failure>>;

    /// The other databases on the server a window could be opened on: those the
    /// user may connect to.
    fn databases(&self) -> BoxFuture<'_, Result<Vec<String>, Failure>>;

    /// A table's columns and key, as browsing and autocomplete use them.
    fn columns_and_key<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<ColumnsAndKey, Failure>>;

    /// A table's structure, for the structure view.
    fn structure<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<Structure, Failure>>;

    /// What its rows' numbers come from, as it is now.
    fn numbering<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<Numbering, Failure>>;

    /// Its functions, procedures and sequences, in the list's order.
    fn routines(&self) -> BoxFuture<'_, Result<Vec<Object>, Failure>>;

    /// A function or procedure, read whole for its tab.
    fn routine<'a>(&'a self, object: &'a Object) -> BoxFuture<'a, Result<Routine, Failure>>;

    /// A sequence, read for its tab.
    fn sequence<'a>(&'a self, object: &'a Object) -> BoxFuture<'a, Result<Sequence, Failure>>;

    /// What changing the rows of `table` with these keys takes ([`super::write::Toll`]).
    fn toll<'a>(&'a self, table: &'a TableRef, rows: &'a [RowKey]) -> BoxFuture<'a, Result<Toll, Failure>>;

    /// The columns of `tables` in order, with which are keys, by each table's place.
    fn card_columns<'a>(&'a self, tables: &'a [TableRef]) -> BoxFuture<'a, Result<CardColumns, Failure>>;

    /// Every table's and view's columns, for autocomplete before a query says which it's about.
    fn every_column(&self) -> BoxFuture<'_, Result<EveryColumn, Failure>>;

    /// The server and its version, as the AI is told them.
    fn server_version(&self) -> BoxFuture<'_, Result<String, Failure>>;

    /// Each table's lines in the schema the AI is told: its columns, keys and
    /// indexes, or SQLite's CREATE statements.
    fn schema_details(&self) -> BoxFuture<'_, Result<Details, Failure>>;

    /// A short mark that changes whenever the schema does
    /// ([`super::check::schema_mark`]).
    fn schema_mark(&self) -> BoxFuture<'_, Result<String, Failure>>;
}
