//! Query tabs: what the server's told, with one that answers as it's told to
//! ([`super::pretend`]), and what comes of it on real ones ([`super::real`]).

use std::sync::Mutex;

use super::pretend::{Asked, Pretend, Reply};
use super::real::{own, servers};
use super::*;
use crate::db::stop::Stop;

/// A query tab of a pretend server's.
async fn tab_of(server: &Pretend) -> Console {
    session(&address(server.port)).await.console().await.unwrap()
}

/// What a tab asked, but for what's asked of it as it's opened.
fn asked(server: &Pretend) -> Vec<Asked> {
    let own = |a: &Asked| !a.sql.starts_with("SELECT version()") && a.sql != "SELECT getSetting('readonly')";
    server.asked().into_iter().filter(own).collect()
}

fn session_of(asked: &Asked) -> Option<&str> {
    let (_, after) = asked.head.lines().next()?.split_once("session_id=")?;
    after.split(['&', ' ']).next()
}

fn ok() -> Reply {
    Reply::with("", &[], true)
}

fn one_row() -> Reply {
    Reply::table(&[b"n\nUInt8\n1\n"])
}

/// An error as the server says it.
fn said(code: u16, text: &str, name: &str) -> Reply {
    let body =
        format!("Code: {code}. DB::Exception: {text} ({name}) (version 26.12.10.4 (official build))\n");
    Reply::raw(format!(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nX-ClickHouse-Exception-Code: {code}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
}

/// A tab that only reads can be answered by any of the servers behind an address: nothing's kept
/// for it. The first statement that may set something begins what is, in the window's database.
#[tokio::test]
async fn a_session_begins_with_the_first_thing_that_may_need_one() {
    let server = Pretend::new(|asked| if asked.sql.starts_with("SELECT") { one_row() } else { ok() }).await;
    let mut tab = tab_of(&server).await;
    for sql in ["SELECT 1", "WITH 1 AS x SELECT x", "SELECT 2 -- SET a = 1", "SELECT 'SET a = 1'"] {
        let _ = query::run(&mut tab, sql, None).await;
    }
    assert!(tab.answers().await);
    assert!(asked(&server).iter().all(|a| session_of(a).is_none()), "{:#?}", asked(&server));
    let before = asked(&server).len();

    for sql in ["SET max_threads = 1", "SELECT 3", "INSERT INTO t VALUES (1)"] {
        query::run(&mut tab, sql, None).await.unwrap();
    }
    let after = asked(&server).split_off(before);
    let said: Vec<&str> = after.iter().map(|a| a.sql.as_str()).collect();
    let run = ["SET max_threads = 1", "SELECT 3", "INSERT INTO t VALUES (1)"];
    assert_eq!(said, [&["SELECT hostName()", "USE `default`"][..], &run].concat());
    let name = session_of(&after[0]).unwrap().to_owned();
    assert!(name.starts_with("ottosql-"), "{name}");
    assert!(after.iter().all(|a| session_of(a) == Some(&name)), "{after:#?}");
    // It has to be there but for the first, or the server would make another.
    let checks: Vec<bool> = after.iter().map(|a| a.head.contains("session_check=1")).collect();
    assert_eq!(checks, [false, true, true, true, true]);
    // And one connection has them all, which none of the others' questions go down.
    let theirs: Vec<usize> = asked(&server)[..before].iter().map(|a| a.connection).collect();
    assert!(after.iter().all(|a| a.connection == after[0].connection && !theirs.contains(&a.connection)));
    assert!(after.iter().all(|a| a.head.contains("session_timeout=3600")));

    // Another tab's is its own, and each is let go of with its tab.
    let mut other = tab_of(&server).await;
    query::run(&mut other, "SET max_threads = 1", None).await.unwrap();
    let last = asked(&server).pop().unwrap();
    assert_ne!(session_of(&last), Some(name.as_str()));
    let count = asked(&server).len();
    tab.discard();
    until(|| asked(&server).len() > count).await;
    let last = asked(&server).pop().unwrap();
    assert_eq!(session_of(&last), Some(name.as_str()));
    assert!(last.head.contains("close_session=1"), "{}", last.head);
}

async fn until(what: impl Fn() -> bool) {
    for _ in 0..500 {
        if what() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("it never was");
}

/// A server set up to keep them for less than an hour says how long it will.
#[tokio::test]
async fn a_server_that_keeps_them_for_less_is_taken_at_its_word() {
    let server = Pretend::new(|asked| {
        if asked.head.contains("session_timeout=3600") {
            let text = "Session timeout '3600' is larger than max_session_timeout: 600. Maximum session timeout could be modified in configuration file.";
            said(374, text, "INVALID_SESSION_TIMEOUT")
        } else {
            ok()
        }
    })
    .await;
    let mut tab = tab_of(&server).await;
    query::run(&mut tab, "SET max_threads = 1", None).await.unwrap();
    assert!(asked(&server).last().unwrap().head.contains("session_timeout=600"));
}

/// A restarted server has none of what a tab had set. If that was something, it's said, and what
/// was asked isn't run without it; if it was nothing, it's as if nothing happened.
#[tokio::test]
async fn what_a_tab_had_set_is_never_lost_without_a_word() {
    let gone: std::sync::Arc<Mutex<Vec<String>>> = Default::default();
    let known = gone.clone();
    let server = Pretend::new(move |asked| {
        let id = session_of(asked).unwrap_or_default().to_owned();
        if known.lock().unwrap().contains(&id) {
            return said(372, "Session not found.", "SESSION_NOT_FOUND");
        }
        if asked.sql.starts_with("SELECT") { one_row() } else { ok() }
    })
    .await;
    let restarted = || {
        let names = asked(&server).iter().filter_map(session_of).map(str::to_owned).collect();
        *gone.lock().unwrap() = names;
    };

    // It only put rows in: nothing's set, and the next is run in a session of its own.
    let mut tab = tab_of(&server).await;
    query::run(&mut tab, "INSERT INTO t VALUES (1)", None).await.unwrap();
    restarted();
    assert!(tab.answers().await);
    query::run(&mut tab, "INSERT INTO t VALUES (2)", None).await.unwrap();
    restarted();
    query::run(&mut tab, "INSERT INTO t VALUES (3)", None).await.unwrap();

    // A setting, or a temporary table: the tab's told, once.
    for set in ["SET max_threads = 1", "CREATE TEMPORARY TABLE u (id Int8)", "USE other"] {
        for asks_first in [false, true] {
            let mut tab = tab_of(&server).await;
            query::run(&mut tab, set, None).await.unwrap();
            tab.ran(set, 1);
            restarted();
            if asks_first {
                assert!(!tab.answers().await, "{set}");
                continue;
            }
            let before = asked(&server).len();
            let lost = query::run(&mut tab, "INSERT INTO t VALUES (4)", None).await.unwrap_err();
            assert!(lost.failure.broken, "{set}: {lost:?}");
            assert_eq!(lost.failure.message, "The server no longer has what this tab had set", "{set}");
            // On the connection that was to the server that had it, so nothing more is asked.
            let after = asked(&server).split_off(before);
            assert_eq!(after.len(), 1, "{set}: asked again without it: {after:#?}");
        }
    }
}

/// Several servers behind one address: each connection is to one of them, and each has sessions of
/// its own. `lets_go` closes a connection after its answer, as they do with one that's quiet.
async fn several(
    servers: usize,
    lets_go: impl Fn(&Asked) -> bool + Send + Sync + 'static,
) -> (Pretend, std::sync::Arc<Mutex<Vec<(usize, String)>>>) {
    let kept: std::sync::Arc<Mutex<Vec<(usize, String)>>> = Default::default();
    let known = kept.clone();
    let server = Pretend::new(move |asked| {
        let on = asked.connection % servers;
        if let Some(id) = session_of(asked) {
            let its = (on, id.to_owned());
            let mut known = known.lock().unwrap();
            if !known.contains(&its) {
                if asked.head.contains("session_check=1") {
                    return said(372, "Session not found.", "SESSION_NOT_FOUND");
                }
                known.push(its.clone());
            }
            if asked.head.contains("close_session=1") {
                known.retain(|one| *one != its);
            }
        }
        let host = format!("n\nString\nserver-{on}\n");
        let reply = match asked.sql.as_str() {
            "SELECT hostName()" => Reply::table(&[host.as_bytes()]),
            sql if sql.starts_with("SELECT") => one_row(),
            _ => ok(),
        };
        if lets_go(asked) { reply.and_closes() } else { reply }
    })
    .await;
    (server, kept)
}

/// ClickHouse Cloud has several servers behind its address, and closes a connection that's quiet
/// for some seconds. What a tab has set is on one of them, which it goes back to; the others are
/// asked nothing that would do anything, and none of it is run twice.
#[tokio::test]
async fn a_tab_goes_back_to_the_server_that_has_what_it_set() {
    for servers in [1, 2, 3, 7] {
        let (server, kept) = several(servers, |asked| asked.sql.starts_with("INSERT")).await;
        let mut tab = tab_of(&server).await;
        query::run(&mut tab, "CREATE TEMPORARY TABLE u (id Int8)", None).await.unwrap();
        tab.ran("CREATE TEMPORARY TABLE u (id Int8)", 1);
        let begun = kept.lock().unwrap().clone();
        let [(home, id)] = &begun[..] else { panic!("{begun:?}") };
        for n in 0..4 {
            query::run(&mut tab, &format!("INSERT INTO u VALUES ({n})"), None).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            // Also when it's only asked whether it's there.
            assert!(n % 2 == 0 || tab.answers().await, "{servers}: {n}");
        }
        for n in 0..4 {
            let insert = format!("INSERT INTO u VALUES ({n})");
            let all = asked(&server);
            let ran: Vec<&Asked> =
                all.iter().filter(|a| a.sql == insert && a.connection % servers == *home).collect();
            assert_eq!(ran.len(), 1, "{servers}: {insert}");
            assert!(all.iter().filter(|a| a.sql == insert).all(|a| a.head.contains("session_check=1")));
        }
        assert_eq!(*kept.lock().unwrap(), [(*home, id.clone())], "{servers}: no other session is made");
        // Its server is told when the tab's closed, wherever the connection is by then.
        tab.discard();
        until(|| kept.lock().unwrap().is_empty()).await;
    }
}

/// The one that had it is gone for good, as when there are fewer of them at night: that's looked
/// into for a while and then said.
#[tokio::test]
async fn a_server_that_s_no_longer_among_them_is_told_of() {
    let away = std::sync::Arc::new(Mutex::new(false));
    let is_away = away.clone();
    let server = Pretend::new(move |asked| {
        let away = *is_away.lock().unwrap();
        match (asked.sql.as_str(), session_of(asked)) {
            (_, Some(_)) if away => said(372, "Session not found.", "SESSION_NOT_FOUND"),
            ("SELECT hostName()", _) if away => Reply::table(&[b"n\nString\nother\n"]),
            ("SELECT hostName()", _) => Reply::table(&[b"n\nString\nfirst\n"]),
            (sql, _) if sql.starts_with("SELECT") => one_row(),
            (sql, _) if sql.starts_with("SET") => ok().and_closes(),
            _ => ok(),
        }
    })
    .await;
    let mut tab = tab_of(&server).await;
    query::run(&mut tab, "SET max_threads = 1", None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    tab.ran("SET max_threads = 1", 1);
    *away.lock().unwrap() = true;
    let began = std::time::Instant::now();
    let lost = query::run(&mut tab, "INSERT INTO t VALUES (4)", None).await.unwrap_err();
    assert_eq!(lost.failure.message, "The server no longer has what this tab had set");
    assert!((9..14).contains(&began.elapsed().as_secs()), "{:?}", began.elapsed());
    assert_eq!(asked(&server).iter().filter(|a| a.sql.starts_with("INSERT")).count(), 1);
}

/// A query that was let go of may still be ending on the server, which takes one at a time in a
/// session: the next waits for it a moment.
#[tokio::test]
async fn a_session_that_s_busy_is_waited_for() {
    for busy in [3, usize::MAX] {
        let left = Mutex::new(busy);
        let server = Pretend::new(move |asked| {
            let mut left = left.lock().unwrap();
            if asked.sql == "SELECT 7" && *left > 0 {
                *left -= 1;
                return said(373, "Session is locked by a concurrent client.", "SESSION_IS_LOCKED");
            }
            if asked.sql.starts_with("SELECT") { one_row() } else { ok() }
        })
        .await;
        let mut tab = tab_of(&server).await;
        query::run(&mut tab, "SET max_threads = 1", None).await.unwrap();
        let got = query::run(&mut tab, "SELECT 7", None).await;
        match busy {
            3 => assert_eq!(rows(&got.unwrap()), [["1"]]),
            _ => assert!(got.unwrap_err().failure.message.contains("locked"), "it's given up on in time"),
        }
    }
}

// ---- On real servers ---------------------------------------------------------------

/// What `sql` gives in a tab, its one value.
pub(super) async fn one(tab: &mut Console, sql: &str) -> String {
    rows(&run(tab, sql).await)[0][0].to_owned()
}

#[tokio::test]
async fn what_a_tab_sets_is_there_for_what_it_runs_next_and_for_nobody_else() {
    for to in servers() {
        let theirs = session(&to).await;
        let mut tab = theirs.console().await.unwrap();
        let mut other = theirs.console().await.unwrap();
        assert_eq!(one(&mut tab, "SELECT currentDatabase()").await, to.database);
        // Several at once in one SET, and one with a value of its own kind.
        run(&mut tab, "SET max_threads = 3, session_timezone = 'Asia/Kolkata'").await;
        let zone = "SELECT toString(getSetting('max_threads')) || ' ' || timezone()";
        assert_eq!(one(&mut tab, zone).await, "3 Asia/Kolkata");
        assert!(!one(&mut other, zone).await.contains("Kolkata"));
        assert_eq!(one(&mut tab, "SELECT currentDatabase()").await, to.database, "still where the window is");

        run(&mut tab, "CREATE TEMPORARY TABLE picked (id UInt8)").await;
        run(&mut tab, "INSERT INTO picked VALUES (1), (2)").await;
        assert_eq!(one(&mut tab, "SELECT count() FROM picked").await, "2");
        let nowhere = query::run(&mut other, "SELECT count() FROM picked", None).await.unwrap_err();
        assert!(nowhere.failure.message.contains("picked"), "{nowhere:?}");

        run(&mut tab, "USE system").await;
        assert_eq!(one(&mut tab, "SELECT currentDatabase()").await, "system");
        assert_eq!(one(&mut other, "SELECT currentDatabase()").await, to.database);
        run(&mut tab, "SET param_who = 'me'").await;
        assert_eq!(one(&mut tab, "SELECT {who:String}").await, "me");
        assert!(tab.answers().await && other.answers().await);
        tab.discard();
        other.discard();
        theirs.close().await;
    }
}

/// `SET readonly = 1` is a tab's own to say, and the server then takes no setting from it, the
/// ones the driver sends with each question among them.
#[tokio::test]
async fn a_tab_can_make_itself_only_read() {
    for to in servers() {
        let theirs = session(&to).await;
        let table = own("ro");
        let mut tab = theirs.console().await.unwrap();
        run(&mut tab, &format!("CREATE TABLE {table} (s Nullable(String)) ORDER BY tuple()")).await;
        run(&mut tab, &format!("INSERT INTO {table} VALUES (NULL), ('\\\\N'), ('a')")).await;
        run(&mut tab, "SET readonly = 1").await;
        let read = run(&mut tab, &format!("SELECT s FROM {table} ORDER BY s NULLS FIRST")).await;
        assert_eq!(rows(&read), [["∅"], ["\\N"], ["a"]], "a missing value is told from text all the same");
        let refused =
            query::run(&mut tab, &format!("INSERT INTO {table} VALUES ('b')"), None).await.unwrap_err();
        assert!(refused.failure.message.contains("readonly"), "{refused:?}");
        assert!(!refused.failure.broken);
        tab.discard();
        let mut tab = theirs.console().await.unwrap();
        run(&mut tab, &format!("DROP TABLE {table} SYNC")).await;
        tab.discard();
        theirs.close().await;
    }
}

/// A query that's stopped takes nothing else of the tab's with it.
#[tokio::test]
async fn a_stop_leaves_what_the_tab_has_set() {
    for to in servers() {
        let theirs = session(&to).await;
        let mut tab = theirs.console().await.unwrap();
        run(&mut tab, "SET max_threads = 1").await;
        run(&mut tab, "CREATE TEMPORARY TABLE kept (id UInt8)").await;
        for _ in 0..3 {
            let stop = Stop::new();
            let asks = stop.clone();
            let asking = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(200)).await;
                asks.ask().await
            });
            let slow = "SELECT count() FROM system.numbers WHERE NOT ignore(sipHash128(number))";
            let stopped = query::run_stoppable(&mut tab, slow, None, &stop).await.unwrap_err();
            assert!(stopped.is_stopped(), "{stopped:?}");
            asking.await.unwrap().unwrap();
            assert_eq!(one(&mut tab, "SELECT count() FROM kept").await, "0");
            assert_eq!(one(&mut tab, "SELECT toString(getSetting('max_threads'))").await, "1");
        }
        tab.discard();
        theirs.close().await;
    }
}

/// One let go of as it runs, its tab closed say, ends on the server, and so does what it had set.
#[tokio::test]
async fn a_tab_let_go_of_leaves_nothing_running() {
    for to in servers() {
        let theirs = session(&to).await;
        let mark = own("let_go");
        let mut tab = theirs.console().await.unwrap();
        run(&mut tab, "CREATE TEMPORARY TABLE kept (id UInt8)").await;
        let slow =
            format!("SELECT count() AS {mark} FROM system.numbers WHERE NOT ignore(sipHash128(number))");
        let _ = tokio::time::timeout(Duration::from_millis(300), query::run(&mut tab, &slow, None)).await;
        tab.discard();
        let mut other = theirs.console().await.unwrap();
        let running = format!(
            "SELECT count() FROM system.processes WHERE query LIKE '%{mark}%' AND query_id <> queryID()"
        );
        let mut left = String::new();
        for _ in 0..100 {
            left = one(&mut other, &running).await;
            if left == "0" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(left, "0");
        other.discard();
        theirs.close().await;
    }
}

/// Where a statement went wrong is where the squiggle goes.
#[tokio::test]
async fn an_error_is_put_where_it_is() {
    for to in servers() {
        let theirs = session(&to).await;
        let mut tab = theirs.console().await.unwrap();
        for (sql, at, hint) in [
            // The table's called WHERE, as far as the server can tell.
            ("SELECT 'é',\n  FROM WHERE 1", "1", ""),
            ("SELECT number, nope FROM numbers(1) -- nope", "nope", "Check the column name."),
            (
                "SELECT * FROM no_such_table",
                "no_such_table",
                "Check the table name and the database it's in.",
            ),
            ("SELECT summ(number) FROM numbers(1)", "summ", ""),
        ] {
            let failed = query::run(&mut tab, sql, None).await.unwrap_err();
            assert_eq!(failed.position, sql.find(at), "{sql}: {failed:?}");
            assert_eq!(failed.failure.hint.unwrap_or_default(), hint, "{sql}");
            assert!(!failed.failure.broken && failed.fixable, "{sql}");
        }
        tab.discard();
        theirs.close().await;
    }
}

/// A login the server only lets read has query tabs as well.
#[tokio::test]
async fn a_login_that_only_reads_has_a_tab() {
    for to in servers() {
        let root = session(&to).await;
        let mut admin = root.console().await.unwrap();
        for readonly in [1, 2] {
            let user = own("reads");
            run(&mut admin, &format!("CREATE USER {user} IDENTIFIED BY 'x' SETTINGS readonly = {readonly}"))
                .await;
            run(&mut admin, &format!("GRANT CURRENT GRANTS ON *.* TO {user}")).await;
            let theirs =
                session(&Address { user: user.clone(), password: "x".to_owned(), ..to.clone() }).await;
            let mut tab = theirs.console().await.unwrap();
            assert_eq!(rows(&run(&mut tab, "SELECT NULL, 1").await), [["∅", "1"]]);
            let set = query::run(&mut tab, "SET max_threads = 2", None).await;
            assert_eq!(set.is_ok(), readonly == 2, "{set:?}");
            let refused =
                query::run(&mut tab, "CREATE TABLE no (id UInt8) ORDER BY id", None).await.unwrap_err();
            assert!(!refused.failure.broken, "{refused:?}");
            assert_eq!(rows(&run(&mut tab, "SELECT NULL, 2").await), [["∅", "2"]]);
            tab.discard();
            theirs.close().await;
            run(&mut admin, &format!("DROP USER {user}")).await;
        }
        admin.discard();
        root.close().await;
    }
}
