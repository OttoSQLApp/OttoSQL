//! What's different in ClickHouse Cloud, as `OTTOSQL_TEST_CLICKHOUSE_CLOUD` names a service:
//! `user:password@host:port/database`, with TLS on its own port 8443. Several servers are behind
//! its address and each connection is to any of them, so what goes well once can go wrong the next
//! time: each of these does what it does several times. They work in databases of their own.
//!
//! `task clickhouse-cloud-test` runs them on a service of your own, and afterwards deletes what
//! [`made`] named, also what a test that failed has left there.
//!
//! Without a service there's [`super::tabs`] and [`super::pretend`], with a server that acts as
//! several.

use std::time::{Duration, Instant};

use super::bringing::{bring, load, some};
use super::changing::{APART, FAILS, said, slow_pieces};
use super::real::{own, read};
use super::tables::Own;
use super::tabs::one;
use super::*;
use crate::db::stop::Stop;
use crate::db::write::{self, Watch};

fn cloud() -> Vec<Address> {
    let Ok(spec) = std::env::var("OTTOSQL_TEST_CLICKHOUSE_CLOUD") else {
        eprintln!("OTTOSQL_TEST_CLICKHOUSE_CLOUD not set; skipping");
        return Vec::new();
    };
    let to = read(&spec);
    let tls = if to.port == 8443 { Tls::On } else { Tls::Off };
    vec![Address { tls, limit: Duration::from_secs(60), ..to }]
}

/// A name for something made there. `scripts/clickhouse-cloud-test.py` looks for names like it.
fn made(what: &str) -> String {
    format!("ottosql_cloud_{what}")
}

/// How many queries with `mark` in them run on any of its servers.
async fn running(tab: &mut Console, mark: &str) -> String {
    let all = "clusterAllReplicas('default', system.processes)";
    one(
        tab,
        &format!("SELECT count() FROM {all} WHERE query LIKE '%{mark}%' AND query NOT LIKE '%processes%'"),
    )
    .await
}

async fn until(tab: &mut Console, mark: &str, wanted: &str) {
    let began = Instant::now();
    while running(tab, mark).await != wanted {
        assert!(began.elapsed() < Duration::from_secs(20), "{mark}: not {wanted}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

const ENDLESS: &str = "SELECT count() FROM system.numbers WHERE NOT ignore(sipHash128(number))";

/// As the form connects, with its 10 seconds as they are: a service that's asleep takes longer
/// than that to wake. The script runs this one first, so that it's what wakes it.
#[tokio::test]
async fn it_s_connected_to_even_when_it_s_asleep() {
    for to in cloud() {
        let began = Instant::now();
        let theirs = session(&to).await;
        println!("Connected after {:.1} seconds.", began.elapsed().as_secs_f32());
        let mut tab = theirs.console().await.unwrap();
        assert_eq!(one(&mut tab, "SELECT 1").await, "1");
        tab.discard();
        theirs.close().await;
    }
}

/// The connection a tab's session is on is closed when it's quiet, and the next can be to any of
/// the servers.
#[tokio::test]
async fn a_tab_keeps_what_it_set_when_it_s_quiet_for_a_while() {
    for to in cloud() {
        let theirs = session(&to).await;
        let tab = async |n: usize| {
            let mut tab = theirs.console().await.unwrap();
            run(&mut tab, "CREATE TEMPORARY TABLE kept (id UInt8)").await;
            for turn in 0..3 {
                run(&mut tab, &format!("INSERT INTO kept VALUES ({turn})")).await;
                tokio::time::sleep(Duration::from_millis(5500)).await;
                assert_eq!(one(&mut tab, "SELECT count() FROM kept").await, (turn + 1).to_string(), "{n}");
            }
            tab.discard();
        };
        futures_util::future::join_all((0..6).map(tab)).await;
        theirs.close().await;
    }
}

/// Stop, and a tab that's closed, end what runs whichever server it's on. A connection that's
/// closed ends nothing there.
#[tokio::test]
async fn whatever_s_stopped_or_let_go_of_ends() {
    for to in cloud() {
        let theirs = session(&to).await;
        let mark = own(&made("mark"));
        let stops = async |n: usize| {
            let mut tab = theirs.console().await.unwrap();
            let sql = format!("{ENDLESS} -- {mark}");
            if n.is_multiple_of(2) {
                let _ = tokio::time::timeout(Duration::from_secs(2), query::run(&mut tab, &sql, None)).await;
                tab.discard();
                return;
            }
            let stop = Stop::new();
            let asks = stop.clone();
            let asking = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                asks.ask().await
            });
            let stopped = query::run_stoppable(&mut tab, &sql, None, &stop).await.unwrap_err();
            assert!(stopped.is_stopped(), "{stopped:?}");
            asking.await.unwrap().unwrap();
            tab.discard();
        };
        futures_util::future::join_all((0..6).map(stops)).await;
        let mut tab = theirs.console().await.unwrap();
        until(&mut tab, &mark, "0").await;
        tab.discard();
        theirs.close().await;
    }
}

/// What's said to be saved is what's in the table, then and later, when a change fails and when
/// it's stopped: there a piece takes a change's number when the change is called off, too.
#[tokio::test]
async fn what_s_said_to_be_saved_is() {
    for to in cloud() {
        let fails = async {
            let mut db = Own::new(&to, &made("fails")).await;
            db.run(&format!("{FAILS} SETTINGS {APART}")).await;
            for from in [0, 10, 20] {
                db.run(&format!(
                    "INSERT INTO t (id, name, n) SELECT number + {from}, 'x', 1 FROM numbers(10)"
                ))
                .await;
            }
            let mut grid = db.grid("t").await;
            for (row, n) in [(5, "2"), (15, "13"), (25, "3")] {
                grid.set(grid.find("id", &row.to_string()), "n", Some(n));
            }
            let failed = grid.commit(&db.session).await.unwrap_err();
            assert!(failed.told && !failed.in_doubt && said(&failed).contains("not 13"), "{failed:?}");
            for wait in [0, 3] {
                tokio::time::sleep(Duration::from_secs(wait)).await;
                let made = db.count("t WHERE n != 1").await;
                assert_eq!(made, failed.rows_landed.len() as u64, "{failed:?}");
            }
            assert!(db.pending().await.is_empty());
            // It goes in once what's wrong is put right.
            let mut grid = db.grid("t").await;
            for (row, n) in [(5, "2"), (15, "4"), (25, "3")] {
                if db.one(&format!("SELECT n FROM t WHERE id = {row}")).await == "1" {
                    grid.set(grid.find("id", &row.to_string()), "n", Some(n));
                }
            }
            grid.committed(&db.session).await;
            assert_eq!(db.all("SELECT n FROM t WHERE n != 1 ORDER BY id").await, ["2", "4", "3"]);
            db.drop().await;
        };
        let stopped = async |pieces: usize| {
            let mut db = Own::new(&to, &made("stopped")).await;
            slow_pieces(&mut db, pieces as u32).await;
            let mut grid = db.grid("t").await;
            for piece in 0..pieces {
                grid.set(grid.find("id", &(piece * 10).to_string()), "name", Some("changed"));
            }
            let (watch, statements) = (Watch::default(), grid.statements());
            let stop = async {
                while !watch.can_stop() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                watch.stop();
            };
            let commit = write::commit_watched(&db.session, &statements, &[], &watch);
            let (done, ()) = tokio::join!(commit, stop);
            let landed = done.as_ref().map_or_else(|f| f.rows_landed.len(), |()| pieces);
            for wait in [0, 5] {
                tokio::time::sleep(Duration::from_secs(wait)).await;
                let made = db.count("t WHERE name = 'changed'").await;
                assert_eq!(made, landed as u64, "after {wait} s: {done:?}");
            }
            assert!(db.pending().await.is_empty());
            println!("{landed} of {pieces} by the time it stopped");
            db.drop().await;
        };
        tokio::join!(fails, stopped(20), stopped(100));
    }
}

/// Its tables drop what's put in twice, unless they're told that it's meant.
#[tokio::test]
async fn the_same_row_twice_is_two_rows() {
    for to in cloud() {
        let mut db = Own::new(&to, &made("again")).await;
        db.run("CREATE TABLE t (n UInt32, s String) ORDER BY n").await;
        for _ in 0..3 {
            let mut grid = db.grid("t").await;
            grid.add(&[("n", Some("7")), ("s", Some("a"))]);
            grid.committed(&db.session).await;
        }
        assert_eq!(db.count("t").await, 3);
        let file = load(&db, "t", &[("n", "UInt32"), ("s", "String")], vec![some(&["8", "b"])]);
        for _ in 0..3 {
            bring(&db, &file).await.unwrap();
        }
        assert_eq!(db.count("t").await, 6);
        db.drop().await;
    }
}

/// What's told of a table: its engine without what every one there says, and that it can be
/// brought back for eight hours, which is then so.
#[tokio::test]
async fn a_table_s_facts_are_its_own() {
    for to in cloud() {
        let mut db = Own::new(&to, &made("facts")).await;
        db.run("CREATE TABLE t (n UInt32, v UInt32) ENGINE = ReplacingMergeTree(v) ORDER BY n").await;
        db.run("INSERT INTO t VALUES (1, 1)").await;
        let storage = db.structure("t").await.storage.unwrap();
        assert_eq!(storage.facts[0], ("Engine", "SharedReplacingMergeTree(v)".to_owned()));
        assert_eq!(storage.undrop, Some(8 * 3600));
        db.run("DROP TABLE t").await;
        let left = "SELECT max(dateDiff('second', now(), table_dropped_time)) FROM system.dropped_tables \
                    WHERE database = currentDatabase() AND table = 't'";
        let left: u64 = db.one(left).await.parse().unwrap();
        assert!((8 * 3600 - 60..=8 * 3600).contains(&left), "{left}");
        db.run("UNDROP TABLE t").await;
        assert_eq!(db.count("t").await, 1);
        db.drop().await;
    }
}

/// `OTTOSQL_TEST_CLICKHOUSE_CLOUD_HOST` alone: its certificate is one this computer trusts, and
/// nothing is said to it, so no login is needed.
#[tokio::test]
async fn its_certificate_is_trusted() {
    let Ok(host) = std::env::var("OTTOSQL_TEST_CLICKHOUSE_CLOUD_HOST") else {
        return eprintln!("OTTOSQL_TEST_CLICKHOUSE_CLOUD_HOST not set; skipping");
    };
    let to = |host: &str| Address { host: host.to_owned(), tls: Tls::On, ..address(8443) };
    let trusted = super::super::way::trusted().await;
    let way = super::super::way::Way::to(&to(&host), trusted.clone()).unwrap();
    assert!(way.connect().await.is_ok());
    // And only because it's trusted.
    let way = super::super::way::Way::to(&to(&host), RootCertStore::empty()).unwrap();
    assert!(way.connect().await.is_err());
}
