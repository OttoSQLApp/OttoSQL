//! A server of the tests' own, which answers what it's told to, cut where it's told to.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::super::commit::{Behind, End, Table, earlier, let_go};
use super::super::said::Trouble;
use super::super::server::{May, Server};
use super::*;
use crate::db::stop::{STOPPED, Stop};
use crate::db::write::{Pause, Watch};
use crate::db::{NOT_CONFIRMED, ONLY_READS, UNREACHED};

/// A question as it came.
#[derive(Clone, Debug)]
pub(super) struct Asked {
    /// Its first line and its headers.
    pub head: String,
    pub sql: String,
    /// Which connection it came on, the first being 0: of several servers behind one address,
    /// each is one server's.
    pub connection: usize,
}

/// What's written back, a piece at a time.
#[derive(Clone)]
pub(super) struct Reply {
    pieces: Vec<Vec<u8>>,
    /// The connection's closed after it.
    closes: bool,
}

impl Reply {
    pub fn raw(bytes: impl Into<Vec<u8>>) -> Self {
        Self { pieces: vec![bytes.into()], closes: true }
    }

    /// `body`, in pieces, as a table that was asked for.
    pub fn table(pieces: &[&[u8]]) -> Self {
        Self::with("X-ClickHouse-Format: TabSeparatedWithNamesAndTypes\r\n", pieces, true)
    }

    /// The same, and the connection's closed after it.
    pub fn and_closes(self) -> Self {
        Self { closes: true, ..self }
    }

    pub fn with(headers: &str, pieces: &[&[u8]], whole: bool) -> Self {
        let head = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-ClickHouse-Query-Id: q\r\nX-ClickHouse-Exception-Tag: {TAG}\r\n{headers}\r\n"
        );
        let mut all = vec![head.into_bytes()];
        for piece in pieces.iter().filter(|p| !p.is_empty()) {
            all.push([format!("{:x}\r\n", piece.len()).as_bytes(), piece, b"\r\n"].concat());
        }
        if whole {
            all.push(b"0\r\n\r\n".to_vec());
        }
        Self { pieces: all, closes: !whole }
    }
}

const TAG: &str = "abcdefghijklmnop";

/// The first answer to [`Server::open`]'s question.
fn who(version: &str, readonly: &str) -> Reply {
    let row = format!("a\tb\tc\td\nString\tString\tUInt64\tString\n{version}\tdefault\t{readonly}\t\\\\N\n");
    Reply::table(&[row.as_bytes()])
}

pub(super) struct Pretend {
    pub port: u16,
    seen: Arc<Mutex<Vec<Asked>>>,
}

impl Pretend {
    /// Signs anyone in, and answers `READS_ONLY` as a server does; `says` has the rest.
    pub async fn new(says: impl Fn(&Asked) -> Reply + Send + Sync + 'static) -> Self {
        Self::answering(None, move |asked| {
            if asked.sql.starts_with("SELECT version()") {
                who("26.12.10.4", "0")
            } else if asked.sql == "SELECT getSetting('readonly')" {
                Reply::table(&[if asked.head.contains("&readonly=1") {
                    b"r\nUInt64\n1\n"
                } else {
                    b"r\nUInt64\n0\n"
                }])
            } else {
                says(asked)
            }
        })
        .await
    }

    async fn answering(
        tls: Option<Arc<rustls::ServerConfig>>,
        says: impl Fn(&Asked) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, says) = (Arc::new(Mutex::new(Vec::new())), Arc::new(says));
        let noted = seen.clone();
        tokio::spawn(async move {
            let mut connections = 0..;
            while let (Ok((stream, _)), Some(connection)) = (listener.accept().await, connections.next()) {
                let _ = stream.set_nodelay(true);
                let (says, noted, tls) = (says.clone(), noted.clone(), tls.clone());
                tokio::spawn(async move {
                    match tls {
                        Some(tls) => {
                            if let Ok(stream) = tokio_rustls::TlsAcceptor::from(tls).accept(stream).await {
                                talk(stream, connection, &*says, &noted).await;
                            }
                        }
                        None => talk(stream, connection, &*says, &noted).await,
                    }
                });
            }
        });
        Self { port, seen }
    }

    /// Everything asked, in order.
    pub fn asked(&self) -> Vec<Asked> {
        self.seen.lock().unwrap().clone()
    }

    async fn open(&self) -> Server {
        open(address(self.port)).await.unwrap()
    }
}

async fn talk(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    connection: usize,
    says: &(impl Fn(&Asked) -> Reply + Send + Sync),
    noted: &Mutex<Vec<Asked>>,
) {
    let mut held = Vec::new();
    loop {
        let whole = |held: &[u8]| {
            let end = held.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
            let head = String::from_utf8_lossy(&held[..end]).into_owned();
            let length = head
                .lines()
                .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ")?.parse().ok());
            let length: usize = length.unwrap_or(0);
            let body = held.get(end..end + length)?;
            let sql = String::from_utf8_lossy(body).into_owned();
            Some((Asked { head, sql, connection }, end + length))
        };
        let asked = loop {
            if let Some((asked, end)) = whole(&held) {
                held.drain(..end);
                break asked;
            }
            if !matches!(stream.read_buf(&mut held).await, Ok(1..)) {
                return;
            }
        };
        noted.lock().unwrap().push(asked.clone());
        let reply = says(&asked);
        for piece in &reply.pieces {
            if stream.write_all(piece).await.is_err() || stream.flush().await.is_err() {
                return;
            }
            // So that each comes by itself.
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        if reply.closes {
            let _ = stream.shutdown().await;
            return;
        }
    }
}

fn late(message: &str) -> Vec<u8> {
    let whole = format!(
        "Code: 395. DB::Exception: {message}. (FUNCTION_THROW_IF_VALUE_IS_NON_ZERO) (version 26.12.10.4 (official build))"
    );
    format!("\r\n__exception__\r\n{TAG}\r\n{whole}\n{} {TAG}\r\n__exception__\r\n", whole.len() + 1)
        .into_bytes()
}

fn said(trouble: Trouble) -> String {
    match trouble {
        Trouble::Said(said) => said.message,
        other => panic!("{other:?}"),
    }
}

/// The question as it's sent: the SQL alone and as it was written, and nothing secret where a
/// log on the way would keep it.
#[tokio::test]
async fn a_question_says_who_asks_in_its_headers_and_the_sql_as_it_is() {
    let server = Pretend::new(|_| Reply::table(&[b"a\nUInt8\n1\n"])).await;
    let sql = "SELECT 1 -- é?&=%\n\t;";
    let mut to = address(server.port);
    (to.user, to.password, to.database) = ("zoë".to_owned(), "p\"ä ss\\".to_owned(), "a b&c=d/é".to_owned());
    let opened = open(to).await.unwrap();
    opened.ask(sql, None, None).await.unwrap();
    let asked = server.asked();
    let last = asked.last().unwrap();
    assert_eq!(last.sql, sql);
    let first_line = last.head.lines().next().unwrap();
    assert!(first_line.contains("&database=a%20b%26c%3Dd%2F%C3%A9&"), "{first_line}");
    assert!(first_line.contains("default_format=TabSeparatedWithNamesAndTypes"), "{first_line}");
    assert!(!first_line.contains("readonly=1&") && !first_line.contains("&readonly="), "{first_line}");
    let small = last.head.to_ascii_lowercase();
    assert!(small.contains("x-clickhouse-user: zoë"), "{small}");
    assert!(last.head.contains("p\"ä ss\\") && !first_line.contains("ss"), "{}", last.head);
    assert!(small.contains("user-agent: ottosql\r\n"), "{small}");
    // A name of its own for each.
    let id = |a: &Asked| a.head.split("query_id=").nth(1).map(|rest| rest[..36].to_owned());
    opened.ask(sql, None, None).await.unwrap();
    assert_ne!(id(last), id(server.asked().last().unwrap()));
    // `{:?}` of what's sent is what a log would have.
    let bad = Address { password: "two\nlines".to_owned(), ..address(server.port) };
    let (message, hint) = refused(bad).await;
    assert_eq!(message, "The password has a character that can't be sent");
    assert!(!hint.contains("two"));
}

/// Rows and values are the same wherever the pieces they came in were cut.
#[tokio::test]
async fn an_answer_is_the_same_however_it_s_cut() {
    let body =
        "id\tna\\tme\nUInt8\tNullable(String)\n1\ta\\tb\n2\t\\N\n3\té\\\\N\n4\t\n\n0\tall\n".as_bytes();
    let at = Arc::new(Mutex::new(0));
    let cut = at.clone();
    let server = Pretend::new(move |_| {
        let (one, two) = body.split_at(*cut.lock().unwrap());
        Reply::table(&[one, two])
    })
    .await;
    let opened = server.open().await;
    for here in 0..=body.len() {
        *at.lock().unwrap() = here;
        let got = opened.ask("SELECT 1", None, None).await.unwrap();
        assert_eq!(got.columns, ["id", "na\tme"], "cut at {here}");
        assert_eq!(got.types, ["UInt8", "Nullable(String)"]);
        assert_eq!(rows(&got), [["1", "a\tb"], ["2", "∅"], ["3", "é\\N"], ["4", ""]], "cut at {here}");
        assert_eq!((got.total, got.more.len()), (4, 1));
        assert_eq!(rows(&got.more[0]), [["0", "all"]], "its totals");
    }
}

/// An error that comes after some rows is one wherever it's cut, and never a row. ClickHouse's
/// own library misses some of these (its issues 498 and 538).
#[tokio::test]
async fn an_error_after_some_rows_is_one_however_it_s_cut() {
    let before = b"a\tb\nUInt8\tString\n1\tx\n2\ty\n";
    for before in [&before[..], &before[..before.len() - 2], b"a\tb\nUInt8\tString\n", b""] {
        let body = [before, &late("oh no")].concat();
        let at = Arc::new(Mutex::new(0));
        let (cut, sent) = (at.clone(), body.clone());
        let server = Pretend::new(move |_| {
            let (one, two) = sent.split_at(*cut.lock().unwrap());
            Reply::table(&[one, two])
        })
        .await;
        let opened = server.open().await;
        for here in 0..=body.len() {
            *at.lock().unwrap() = here;
            let failed = opened.ask("SELECT 1", None, None).await.unwrap_err();
            assert_eq!(said(failed), "oh no.", "cut at {here}, after {} bytes", before.len());
        }
    }
}

/// And in as many pieces as it has bytes, and with its end missing.
#[tokio::test]
async fn an_error_whose_end_never_came_still_says_what_it_says() {
    let body = [b"a\nUInt8\n1\n", &late("oh no")[..]].concat();
    let end = body.len() - 60;
    let server = Pretend::new(move |asked| {
        let body = if asked.sql.ends_with("cut") { &body[..end] } else { &body[..] };
        let bytes: Vec<&[u8]> = body.chunks(1).collect();
        Reply::with(
            "X-ClickHouse-Format: TabSeparatedWithNamesAndTypes\r\n",
            &bytes,
            !asked.sql.ends_with("cut"),
        )
    })
    .await;
    let opened = server.open().await;
    for sql in ["SELECT 1", "SELECT 1 AS cut"] {
        assert_eq!(said(opened.ask(sql, None, None).await.unwrap_err()), "oh no.", "{sql}");
    }
}

/// The text of an error in a value is a value: the server's own log of failed queries is full
/// of them (issue 504).
#[tokio::test]
async fn a_row_that_reads_like_an_error_is_a_row() {
    let text = "Code: 395. DB::Exception: oh no. (SYNTAX_ERROR) (version 26.12.10.4 (official build))";
    let body = format!("e\tx\nString\tString\n{text}\t__exception__\n__exception__\\r\\n{TAG}\t{text}\n");
    let server = Pretend::new(move |_| Reply::table(&[body.as_bytes()])).await;
    let got = server.open().await.ask("SELECT 1", None, None).await.unwrap();
    assert_eq!(rows(&got), [[text, "__exception__"], [&format!("__exception__\r\n{TAG}"), text]]);

    // In a format of someone's own, where a `\r` can be anything, only the answer's own tag counts.
    let body = b"a\r\n__exception__\r\nanothertaganothe\r\nCode: 1. DB::Exception: x\n".as_slice();
    let server = Pretend::new(move |_| Reply::with("X-ClickHouse-Format: CSV\r\n", &[body], true)).await;
    let got = server.open().await.ask("SELECT 1 FORMAT CSV", None, None).await.unwrap();
    assert_eq!(got.columns, ["CSV"]);
    assert_eq!(
        rows(&got),
        [["a\r"], ["__exception__\r"], ["anothertaganothe\r"], ["Code: 1. DB::Exception: x"]]
    );
}

/// A connection that breaks off never leaves a short answer that looks like a whole one.
#[tokio::test]
async fn an_answer_that_breaks_off_is_never_taken_for_a_whole_one() {
    let body = b"a\nUInt8\n1\n2\n";
    let at = Arc::new(Mutex::new(0));
    let cut = at.clone();
    let server = Pretend::new(move |_| {
        Reply::with(
            "X-ClickHouse-Format: TabSeparatedWithNamesAndTypes\r\n",
            &[&body[..*cut.lock().unwrap()]],
            false,
        )
    })
    .await;
    let opened = server.open().await;
    for here in 0..=body.len() {
        *at.lock().unwrap() = here;
        let failure = opened.ask("SELECT 1", None, None).await.unwrap_err().into_failure();
        assert!(failure.broken, "{failure:?}");
        assert_eq!(failure.message, UNREACHED);
        assert_eq!(
            failure.hint.as_deref(),
            Some("The connection closed before the whole answer came."),
            "{here}"
        );
    }
    let gone = Pretend::new(|_| Reply::raw("")).await;
    let failure = gone.open().await.ask("SELECT 1", None, None).await.unwrap_err().into_failure();
    assert_eq!(failure.hint.as_deref(), Some("It closed the connection before it answered."));
    assert!(failure.broken);
}

/// A row with too many values, or too few, isn't shown under the wrong names.
#[tokio::test]
async fn an_answer_that_doesn_t_add_up_isn_t_shown() {
    for body in ["a\tb\nUInt8\tUInt8\n1\n", "a\nUInt8\n1\t2\n", "a\tb\nUInt8\n"] {
        let server = Pretend::new(move |_| Reply::table(&[body.as_bytes()])).await;
        let failure = server.open().await.ask("SELECT 1", None, None).await.unwrap_err().into_failure();
        assert_eq!(failure.message, "The server's answer couldn't be read.", "{body:?}");
    }
}

/// The password goes with every question, so it goes nowhere but where it was meant for.
#[tokio::test]
async fn it_s_never_sent_on_to_another_server() {
    let other = Pretend::new(|_| Reply::table(&[b"a\nUInt8\n1\n"])).await;
    for status in ["301 Moved Permanently", "302 Found", "307 Temporary Redirect", "308 Permanent Redirect"] {
        let reply = format!(
            "HTTP/1.1 {status}\r\nLocation: http://127.0.0.1:{}/\r\nContent-Length: 0\r\n\r\n",
            other.port
        );
        let server = Pretend::answering(None, move |_| Reply::raw(reply.clone())).await;
        let (message, _) = refused(address(server.port)).await;
        assert_eq!(message, format!("127.0.0.1:{} isn't a ClickHouse server", server.port));
    }
    assert!(other.asked().is_empty());
}

#[tokio::test]
async fn what_isn_t_clickhouse_is_told_so() {
    let page = "HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n<html></html>";
    let missing = "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\n\r\nnot found";
    let postgres = "E\0\0\0\u{1}SFATAL\0unsupported";
    for reply in [page, missing, "SSH-2.0-OpenSSH_9.9\r\n", postgres] {
        let server = Pretend::answering(None, move |_| Reply::raw(reply)).await;
        let (message, hint) = refused(address(server.port)).await;
        assert_eq!(message, format!("127.0.0.1:{} isn't a ClickHouse server", server.port), "{reply}");
        assert_eq!(hint, "Something else answered. Is the port right?");
    }
    let native = "HTTP/1.0 400 Bad Request\r\n\r\nPort 9000 is for clickhouse-client program\r\n";
    let server = Pretend::answering(None, move |_| Reply::raw(native)).await;
    let (message, hint) = refused(address(server.port)).await;
    assert_eq!(message, format!("OttoSQL doesn't connect on port {}", server.port));
    assert_eq!(hint, "ClickHouse's own programs use it. Try 8123, or 8443 with TLS.");

    let proxy = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 17\r\n\r\nno healthy server";
    let server = Pretend::answering(None, move |_| Reply::raw(proxy)).await;
    let (message, hint) = refused(address(server.port)).await;
    assert_eq!(message, format!("127.0.0.1:{} couldn't reach its ClickHouse server", server.port));
    assert_eq!(hint, "It answered with HTTP 502: no healthy server");
}

#[tokio::test]
async fn one_that_never_answers_is_given_up_on_in_time() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let began = Instant::now();
    let (message, _) = refused(Address { limit: Duration::from_secs(1), ..address(port) }).await;
    assert_eq!(message, format!("No response from 127.0.0.1:{port} after 1 s"));
    // The same when it's TLS it doesn't answer.
    let quiet = Address { limit: Duration::from_secs(1), tls: Tls::Unchecked, ..address(port) };
    assert_eq!(refused(quiet).await.0, format!("No response from 127.0.0.1:{port} after 1 s"));
    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    drop(listener);
    let (message, _) = refused(address(port)).await;
    assert_eq!(message, format!("Connection refused by 127.0.0.1:{port}"));
}

/// Whether it's there is asked on a connection made for it, and answered by a server, not by the
/// near end of a tunnel, which takes every connection.
#[tokio::test]
async fn whether_it_s_there_is_asked_of_the_server_itself() {
    let gone = Arc::new(Mutex::new(false));
    let is_gone = gone.clone();
    let server = Pretend::answering(None, move |_| match *is_gone.lock().unwrap() {
        true => Reply::raw(""),
        false => who("26.12.10.4", "0"),
    })
    .await;
    let through = Address { tunnel: Some(server.port), ..address(1) };
    for to in [address(server.port), through] {
        *gone.lock().unwrap() = false;
        let opened = open(to).await.unwrap();
        assert!(opened.reaches().await);
        *gone.lock().unwrap() = true;
        assert!(!opened.reaches().await);
    }
}

#[tokio::test]
async fn one_too_old_is_told_so() {
    let server = Pretend::answering(None, |_| who("25.8.33.6", "0")).await;
    let (message, hint) = refused(address(server.port)).await;
    assert_eq!(message, "This server is ClickHouse 25.8.33.6, which is too old for OttoSQL");
    assert_eq!(hint, "It needs ClickHouse 26.3 or newer.");

    // One that doesn't know what it's asked, and can still say how old it is.
    let server = Pretend::answering(None, |asked| {
        if asked.sql == "SELECT version()" {
            Reply::table(&[b"v\nString\n1.1.54388\n"])
        } else {
            let said = "Code: 46, e.displayText() = DB::Exception: Unknown function getSetting";
            Reply::raw(format!(
                "HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\nX-ClickHouse-Exception-Code: 46\r\nContent-Length: {}\r\n\r\n{said}",
                said.len()
            ))
        }
    })
    .await;
    let (message, _) = refused(address(server.port)).await;
    assert_eq!(message, "This server is ClickHouse 1.1.54388, which is too old for OttoSQL");
}

// ---- The reading side (AI-11) ---------------------------------------------------------

/// Something on the way that drops the setting: the server then says it isn't set, and nothing
/// is read through it.
#[tokio::test]
async fn nothing_is_read_until_the_server_says_it_only_reads() {
    for says in ["r\nUInt64\n0\n", "r\nUInt64\n2\n", "r\nUInt64\n", "", "r\nString\nyes\n"] {
        let server = Pretend::answering(None, move |asked| {
            if asked.sql.starts_with("SELECT version()") {
                who("26.12.10.4", "0")
            } else {
                Reply::table(&[says.as_bytes()])
            }
        })
        .await;
        let reader = server.open().await.reader();
        for _ in 0..2 {
            let failure = reader.ask("SELECT 1", None, None).await.unwrap_err().into_failure();
            assert_eq!(failure.message, NOT_CONFIRMED, "{says:?}");
        }
        let asked: Vec<_> = server.asked().into_iter().map(|a| a.sql).collect();
        assert_eq!(asked[1..], ["SELECT getSetting('readonly')"; 2], "asked again, and nothing else");
    }
}

#[tokio::test]
async fn the_reading_side_says_so_with_every_question_and_asks_nothing_else() {
    let server = Pretend::new(|_| Reply::table(&[b"a\nUInt8\n1\n"])).await;
    let opened = server.open().await;
    assert_eq!(opened.login().may, May::Change);
    let reader = opened.reader();
    for sql in
        ["BACKUP TABLE t TO File('x')", "KILL QUERY WHERE 1", "INSERT INTO t SELECT 1", "SET readonly=0", ""]
    {
        let failure = reader.ask(sql, None, None).await.unwrap_err().into_failure();
        assert_eq!(failure.message, ONLY_READS, "{sql}");
    }
    assert_eq!(server.asked().len(), 1, "none of it was sent");
    for _ in 0..3 {
        reader.clone().ask("SELECT 1", None, None).await.unwrap();
    }
    let asked = server.asked();
    assert_eq!(asked.len(), 5, "it's asked to confirm once");
    for one in &asked[1..] {
        assert!(one.head.lines().next().unwrap().contains("&readonly=1"), "{}", one.head);
    }
}

// ---- Stop -----------------------------------------------------------------------------

/// A Stop the server has no query for: asked again, and then it's said, rather than waited on.
#[tokio::test]
async fn a_stop_that_finds_nothing_says_so() {
    let nothing = "Code: 785. DB::Exception: No queries. (NOTHING_TO_KILL)";
    let server = Pretend::new(move |asked| {
        if asked.sql.starts_with("KILL") {
            Reply::raw(format!(
                "HTTP/1.1 500 x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{nothing}",
                nothing.len()
            ))
        } else {
            // Rows that go on and on.
            Reply::table(&[&[&b"a\nUInt8\n"[..]][..], &vec![&b"1\n"[..]; 20_000]].concat())
        }
    })
    .await;
    let (opened, stop) = (server.open().await, Stop::new());
    let running = tokio::spawn({
        let stop = stop.clone();
        async move { opened.ask("SELECT 1", None, Some(&stop)).await.map(drop) }
    });
    while !server.asked().iter().any(|a| a.sql == "SELECT 1") {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let began = Instant::now();
    let failure = stop.ask().await.unwrap_err();
    assert_eq!(failure.message, "The server didn't find the query to stop.");
    assert_eq!(failure.hint.as_deref(), Some("The query may still be running on the server."));
    assert!((3..6).contains(&began.elapsed().as_secs()), "{:?}", began.elapsed());
    let asked = server.asked();
    let id = asked.iter().find(|a| a.sql == "SELECT 1").unwrap().head.split("query_id=").nth(1).unwrap()
        [..36]
        .to_owned();
    let kills: Vec<_> = asked.iter().filter(|a| a.sql.starts_with("KILL")).collect();
    assert!(kills.len() > 5, "{}", kills.len());
    assert!(kills.iter().all(|a| a.sql == format!("KILL QUERY WHERE query_id = '{id}'")));
    running.abort();
}

/// A ClickHouse Cloud service may be asleep, and takes some 18 seconds to wake. No other server is
/// waited for longer than the form says.
#[test]
fn a_service_that_sleeps_is_given_time_to_wake() {
    let patience = |host: &str, limit: u64| {
        let limit = Duration::from_secs(limit);
        Address { host: host.to_owned(), limit, ..address(8443) }.patience().as_secs()
    };
    assert_eq!(patience("abc.eu-west-1.aws.clickhouse.cloud", 10), 60);
    assert_eq!(patience("abc.eu-west-1.aws.clickhouse.cloud", 120), 120);
    for other in ["localhost", "db.example.com", "clickhouse.cloud.example.com"] {
        assert_eq!(patience(other, 10), 10, "{other}");
    }
}

/// Of several servers behind one address, each knows of its own queries alone. Which one a Stop
/// reaches is chance, so it's told on new connections until one of them has it.
#[tokio::test]
async fn a_stop_finds_the_server_the_query_is_on() {
    for on in [1, 2, 6] {
        let server = Pretend::new(move |asked| {
            if !asked.sql.starts_with("KILL") {
                return Reply::table(&[&[&b"a\nUInt8\n"[..]][..], &vec![&b"1\n"[..]; 20_000]].concat());
            }
            match asked.connection == on {
                true => Reply::table(&[b"kill_status\nString\nwaiting\n"]),
                false => Reply::with("", &[], true),
            }
        })
        .await;
        let (opened, stop) = (server.open().await, Stop::new());
        let running = tokio::spawn({
            let stop = stop.clone();
            async move { opened.ask("SELECT 1", None, Some(&stop)).await.map(drop) }
        });
        while !server.asked().iter().any(|a| a.sql == "SELECT 1") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        stop.ask().await.unwrap_or_else(|f| panic!("{on}: {f:?}"));
        let kills = server.asked().iter().filter(|a| a.sql.starts_with("KILL")).count();
        assert!(kills <= on + 3, "{on}: it goes on once it's found: {kills}");
        running.abort();
    }
}

/// As the app ends: what runs is stopped, and what's over isn't asked about.
#[tokio::test]
async fn whatever_runs_is_stopped_as_the_app_ends() {
    let server = Pretend::new(|asked| match asked.sql.as_str() {
        sql if sql.starts_with("KILL") => Reply::table(&[b"kill_status\nString\nwaiting\n"]),
        "SELECT 'over'" => Reply::table(&[b"a\nUInt8\n1\n"]),
        _ => Reply::table(&[&[&b"a\nUInt8\n"[..]][..], &vec![&b"1\n"[..]; 20_000]].concat()),
    })
    .await;
    let opened = server.open().await;
    opened.ask("SELECT 'over'", None, None).await.unwrap();
    let running = tokio::spawn({
        let opened = opened.clone();
        async move { opened.ask("SELECT 'goes on'", None, None).await.map(drop) }
    });
    let id = |sql: &str| {
        let asked = server.asked().into_iter().find(|a| a.sql == sql)?;
        Some(asked.head.split("query_id=").nth(1)?[..36].to_owned())
    };
    while id("SELECT 'goes on'").is_none() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Not the other tests', which run at the same time.
    let ours = [id("SELECT 'goes on'").unwrap(), id("SELECT 'over'").unwrap()];
    let ends = super::super::stop::end_those(|one| ours.contains(&one.id)).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), ends).await;
    let kills: Vec<String> =
        server.asked().into_iter().map(|a| a.sql).filter(|sql| sql.starts_with("KILL")).collect();
    assert_eq!(kills, [format!("KILL QUERY WHERE query_id = '{}'", ours[0])]);
    running.abort();
}

#[tokio::test]
async fn one_stopped_before_it_starts_is_never_sent() {
    let server = Pretend::new(|_| Reply::table(&[b"a\nUInt8\n1\n"])).await;
    let (opened, stop) = (server.open().await, Stop::new());
    stop.ask().await.unwrap();
    let failure = opened.ask("SELECT 1", None, Some(&stop)).await.unwrap_err().into_failure();
    assert_eq!(failure.message, STOPPED);
    assert_eq!(server.asked().len(), 1);
}

// ---- TLS ------------------------------------------------------------------------------

/// What `earlier` and `let_go` are asked about.
const ON: Table<'static> = Table { database: "d", name: "t" };

fn lines(types: &[&str], lines: &str) -> Reply {
    let names = vec!["c"; types.len()].join("\t");
    Reply::table(&[format!("{names}\n{}\n{lines}", types.join("\t")).as_bytes()])
}

/// Once it's a moment since Stop was pressed, and not since the server heard of it, which can take
/// a busy one as long again. Nothing's said of what's over by then.
#[tokio::test]
async fn what_a_stop_waits_for_is_said_after_a_moment() {
    // At one piece for four looks.
    let watch = Arc::new(Watch::default());
    let (seen, looks) = (Arc::new(Mutex::new(Vec::new())), watch.clone());
    let sees = seen.clone();
    let server = Pretend::new(move |_| {
        let mut seen = sees.lock().unwrap();
        seen.push(looks.pause());
        let piece = if seen.len() % 5 == 0 { "" } else { "all_1_1_0\tall_1_1_0_2\n" };
        lines(&["String"; 2], piece)
    })
    .await;
    let at = server.open().await;
    let goes_on = async |since: Instant| {
        seen.lock().unwrap().clear();
        let done = let_go(&at, &watch, ON, since, |piece| piece == "all_1_1_0", || Box::pin(async {})).await;
        assert!(done.is_ok() && watch.pause().is_none());
        seen.lock().unwrap().clone()
    };
    let said = Some(Pause::Piece);
    assert_eq!(goes_on(Instant::now() - Duration::from_secs(1)).await, [None, said, said, said, said]);
    assert_eq!(goes_on(Instant::now() + Duration::from_secs(60)).await, [None; 5]);
    // Another table's piece, or someone else's, isn't waited for.
    let since = Instant::now() - Duration::from_secs(1);
    seen.lock().unwrap().clear();
    assert!(let_go(&at, &watch, ON, since, |_| false, || Box::pin(async {})).await.is_ok());
    assert_eq!(*seen.lock().unwrap(), [None]);

    // Stop is when it's pressed, however often.
    assert!(watch.stopped_at().is_none());
    let before = Instant::now();
    watch.stop();
    let pressed = watch.stopped_at().unwrap();
    assert!(before <= pressed && pressed <= Instant::now());
    tokio::time::sleep(Duration::from_millis(5)).await;
    watch.stop();
    assert_eq!(watch.stopped_at(), Some(pressed));
}

/// A change of someone else's is only said to be stuck when it's sure: telling someone to cancel
/// one that's fine would undo it halfway.
#[tokio::test]
async fn an_earlier_change_is_stuck_when_it_fails_by_itself() {
    // The changes at each look, `name reason time` and the last for good, and whether the server
    // is at one of them.
    type Looks = &'static [&'static str];
    let what: Arc<Mutex<(Looks, usize, bool)>> = Arc::default();
    let asked = what.clone();
    let server = Pretend::new(move |question| {
        let mut what = asked.lock().unwrap();
        if question.sql.contains("system.merges") {
            return lines(&["UInt64"], if what.2 { "1\n" } else { "0\n" });
        }
        let now = what.0[what.1.min(what.0.len() - 1)];
        what.1 += 1;
        let line = |change: &str| {
            let [name, reason, time] = change.split(' ').collect::<Vec<_>>()[..] else { panic!("{change}") };
            format!("{name}\t{}\tOOPS\t{time}\n", reason.trim_matches('-'))
        };
        lines(&["String"; 4], &now.split(", ").filter(|c| !c.is_empty()).map(line).collect::<String>())
    })
    .await;
    let at = server.open().await;
    at.doubt("d", "t", "ours_too", "1".to_owned());
    // Not another table's of the same name, as each counts its own.
    at.doubt("d", "other", "a", "1".to_owned());
    let ends = async |looks: Looks, at_work: bool, which: Behind| {
        *what.lock().unwrap() = (looks, 0, at_work);
        let (began, watch) = (Instant::now(), Watch::default());
        let done = earlier(&at, &watch, ON, which).await;
        assert!(watch.pause().is_none() && !watch.can_stop());
        let said = match done {
            Ok(waited) => format!("{waited:?}"),
            Err(End::Because { why, hint }) => {
                assert_eq!(hint.as_deref(), Some("oh"), "{why}");
                why.rsplit("mutation_id = ").next().unwrap().to_owned()
            }
            Err(_) => "something else".to_owned(),
        };
        (said, began.elapsed() >= Duration::from_secs(1))
    };
    let is = |said: &str, after_a_moment: bool| (said.to_owned(), after_a_moment);
    let now = Behind::Now;
    assert_eq!(ends(&[""], false, now).await, is("Some(false)", false));
    assert_eq!(ends(&["a - 0", ""], false, now).await.0, "Some(true)");
    // It failed while it was waited for.
    assert_eq!(ends(&["a - 0", "a - 0", "a oh 1"], false, now).await.0, "'a'");
    assert_eq!(ends(&["a oh 1", "a oh 2"], true, now).await.0, "'a'");
    // It had failed, and the server leaves it be.
    assert_eq!(ends(&["a oh 1"], false, now).await, is("'a'", true));
    // It had failed, and the server is at it again.
    const LONG: &[&str] =
        &["a oh 1", "a oh 1", "a oh 1", "a oh 1", "a oh 1", "a oh 1", "a oh 1", "a oh 1", "a oh 1", ""];
    assert_eq!(ends(LONG, true, now).await, is("Some(true)", true));
    // It failed along with ours: only once it fails again is it sure.
    const OURS_TOO: &[&str] = &[
        "ours_too oh 1",
        "ours_too oh 1",
        "ours_too oh 1",
        "ours_too oh 1",
        "ours_too oh 1",
        "ours_too oh 1",
        "ours_too oh 1",
        "ours_too oh 1",
        "ours_too oh 1",
        "",
    ];
    assert_eq!(ends(OURS_TOO, false, now).await, is("Some(true)", true));
    assert_eq!(ends(&["ours_too oh 1", "ours_too oh 2"], false, now).await.0, "'ours_too'");
    assert_eq!(ends(&["ours_too oh 2"], false, now).await.0, "'ours_too'", "it has by now");
    // Those that come meanwhile are waited for where they'd be in the way, or a busy table would
    // never be free.
    const COMES: &[&str] = &["a - 0", "a - 0, b - 0", "b - 0", "b - 0", ""];
    for (which, looks) in [(now, 3), (Behind::All, 5), (Behind::Back, 3)] {
        assert_eq!(ends(COMES, false, which).await.0, "Some(true)");
        assert_eq!(what.lock().unwrap().1, looks);
    }
    // Stop ends the wait, but not for what puts something back.
    *what.lock().unwrap() = (&["a - 0", "a - 0", ""], 0, false);
    let watch = Watch::default();
    watch.stop();
    assert!(matches!(earlier(&at, &watch, ON, now).await, Err(End::Stopped)));
    assert!(matches!(earlier(&at, &watch, ON, Behind::Back).await, Ok(Some(true))));
}

fn certificate(name: &str) -> (Arc<rustls::ServerConfig>, rustls::pki_types::CertificateDer<'static>) {
    let made = rcgen::generate_simple_self_signed([name.to_owned()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key.into())
        .unwrap();
    (Arc::new(config), made.cert.der().clone())
}

#[tokio::test]
async fn a_certificate_has_to_be_trusted_and_the_server_s_unless_it_isn_t_checked() {
    let (config, der) = certificate("localhost");
    let server = Pretend::answering(Some(config), |_| who("26.12.10.4", "0")).await;
    let mut trusts = RootCertStore::empty();
    trusts.add(der).unwrap();
    let to = |host: &str, tls| Address { host: host.to_owned(), tls, ..address(server.port) };
    let yours = "If you know the server is yours, pick “On, certificate not checked”.";

    Server::open(to("localhost", Tls::On), trusts.clone()).await.map(drop).unwrap();
    let failure = open(to("localhost", Tls::On)).await.err().unwrap();
    assert_eq!(failure, Failure::new("The certificate of localhost isn't trusted", yours));
    let failure = Server::open(to("127.0.0.1", Tls::On), trusts.clone()).await.err().unwrap();
    assert_eq!(failure.message, "The certificate there is for another name than 127.0.0.1");
    for host in ["localhost", "127.0.0.1"] {
        open(to(host, Tls::Unchecked)).await.map(drop).unwrap();
    }
    // Through a tunnel the name's still the server's own.
    let tunnelled = |host: &str| Address { tunnel: Some(server.port), port: 8443, ..to(host, Tls::On) };
    Server::open(tunnelled("localhost"), trusts.clone()).await.map(drop).unwrap();
    let failure = Server::open(tunnelled("db.example"), trusts).await.err().unwrap();
    assert_eq!(failure.message, "The certificate there is for another name than db.example");
}

#[tokio::test]
async fn tls_with_a_server_that_has_none_is_told_so() {
    let server = Pretend::answering(None, |_| who("26.12.10.4", "0")).await;
    // It reads the first words of TLS as the start of a question, and never hears its end.
    let limit = Duration::from_secs(1);
    let (message, _) = refused(Address { tls: Tls::On, limit, ..address(server.port) }).await;
    assert_eq!(message, format!("No response from 127.0.0.1:{} after 1 s", server.port));
    assert!(server.asked().is_empty(), "nothing in the clear");
}
