//! What the driver does with a server that behaves oddly ([`pretend`], which run anywhere), and
//! with real ones: what it's asked and says ([`real`]), what's told of its tables ([`tables`]),
//! its query tabs ([`tabs`]), imports ([`bringing`]), changes to rows ([`changing`]) and to the
//! tables themselves ([`altering`]). And what's different in ClickHouse Cloud ([`cloud`]).
//!
//! `OTTOSQL_TEST_CLICKHOUSE=root:dbsql-test@127.0.0.1:8123/dbsql_test`, and the oldest version
//! in `OTTOSQL_TEST_CLICKHOUSE_OLDEST` the same way. They're written to, and logins are made on
//! them. `OTTOSQL_TEST_CLICKHOUSE_TLS` is the folder with their certificate's `ca.crt`, for
//! their TLS ports, 320 further on. `task clickhouse-test` sets all three. A service in ClickHouse
//! Cloud is named by itself, and `task clickhouse-cloud-test` does that.

mod altering;
mod bringing;
mod changing;
mod cloud;
mod pretend;
mod real;
mod tables;
mod tabs;

use std::time::Duration;

use rustls::RootCertStore;

use super::server::Server;
use super::{Address, Tls};
use crate::db::query::{self, Console, Outcome};
use crate::db::{Failure, Session};
use crate::model::{Draft, HttpTls};

fn address(port: u16) -> Address {
    Address {
        host: "127.0.0.1".to_owned(),
        port,
        tls: Tls::Off,
        tunnel: None,
        user: "root".to_owned(),
        password: "dbsql-test".to_owned(),
        database: String::new(),
        limit: Duration::from_secs(10),
    }
}

async fn open(address: Address) -> Result<Server, Failure> {
    Server::open(address, RootCertStore::empty()).await
}

/// Why it couldn't be opened, with what's said of it.
async fn refused(address: Address) -> (String, String) {
    let Err(failure) = open(address).await else { panic!("it was let in") };
    (failure.message, failure.hint.unwrap_or_default())
}

/// A session as the app opens it, on the database of `to`.
async fn session(to: &Address) -> Session {
    let mut draft = Draft::new();
    draft.set_driver(crate::model::Driver::Clickhouse);
    (draft.host, draft.port) = (to.host.clone(), to.port.to_string());
    (draft.user, draft.database) = (to.user.clone(), to.database.clone());
    let mut config = draft.to_config(false).unwrap();
    config.server.http_tls = match to.tls {
        Tls::Off => HttpTls::Off,
        Tls::On => HttpTls::On,
        Tls::Unchecked => HttpTls::Unchecked,
    };
    let opened = crate::db::open(&config, Some(to.password.clone())).await;
    opened.unwrap_or_else(|f| panic!("{}: {f:?}", to.shown())).0
}

/// Runs `sql` in a query tab; it must work.
async fn run(tab: &mut Console, sql: &str) -> Outcome {
    query::run(tab, sql, None).await.unwrap_or_else(|e| panic!("{sql}\n{e:?}"))
}

/// The rows kept, a missing value as `∅`.
fn rows(outcome: &Outcome) -> Vec<Vec<&str>> {
    outcome.rows.iter().map(|row| row.iter().map(|v| v.as_deref().unwrap_or("∅")).collect()).collect()
}
