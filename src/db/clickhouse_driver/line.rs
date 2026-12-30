//! A connection of a query tab's own, for what has to reach the same server each time.
//!
//! There can be several servers behind one address, as there are in ClickHouse Cloud. A new
//! connection may be to any of them, and stays with the one it reached. What a tab has set is on
//! one of them alone (tried on Cloud, 30 Dec 2026), so what's asked of it goes down one
//! connection, which the pool, giving each question whichever is free, doesn't promise.

use std::sync::PoisonError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use hyper::body::Incoming;
use hyper::client::conn::http1::{self, SendRequest};
use hyper::header::{HOST, HeaderValue};
use hyper::{Request, Response, Uri};

use super::said::Trouble;
use super::server::{Asked, IDLE};
use super::way::Way;

pub(super) struct Line {
    way: Way,
    /// `None` until something's asked, and while something is: whoever lets go of a question
    /// before its answer has nothing more to do with the connection either.
    held: std::sync::Mutex<Option<Held>>,
    /// The number of the connection the last question went down, of all there have been.
    last: AtomicU64,
}

struct Held {
    asks: SendRequest<Asked>,
    number: u64,
    used: Instant,
}

impl Line {
    pub(super) fn new(way: Way) -> Self {
        Self { way, held: std::sync::Mutex::default(), last: AtomicU64::new(0) }
    }

    fn hold(&self, held: Option<Held>) -> Option<Held> {
        std::mem::replace(&mut *self.held.lock().unwrap_or_else(PoisonError::into_inner), held)
    }

    /// Goes on with the connection of another.
    pub(super) fn switch_to(&self, other: &Line) {
        self.hold(other.hold(None));
        self.last.store(other.last(), Ordering::Relaxed);
    }

    /// Which connection the last question went down: as long as it's the same one, so is the
    /// server.
    pub(super) fn last(&self) -> u64 {
        self.last.load(Ordering::Relaxed)
    }

    /// The last answer has been read to its end: how long it's waited is counted from here.
    pub(super) fn is_free(&self) {
        if let Some(held) = self.held.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            held.used = Instant::now();
        }
    }

    /// Sends a question down the connection there is, or a new one when that has waited too long
    /// or is gone. The answer to the one before has been read, or let go of.
    pub(super) async fn send(&self, mut request: Request<Asked>) -> Result<Response<Incoming>, Trouble> {
        to_the_server(&mut request);
        let mut held = match self.free().await {
            Some(held) => held,
            None => self.connect().await?,
        };
        let answer = match held.asks.try_send_request(request).await {
            Ok(answer) => answer,
            // One given back never went: the server had closed the connection just before.
            Err(mut failed) => match failed.take_message() {
                Some(request) => {
                    held = self.connect().await?;
                    held.asks.send_request(request).await.map_err(|e| Trouble::from_http(&e))?
                }
                None => return Err(Trouble::from_http(failed.error())),
            },
        };
        self.last.store(held.number, Ordering::Relaxed);
        self.hold(Some(Held { used: Instant::now(), ..held }));
        Ok(answer)
    }

    /// The connection there is, if it's good for another question.
    async fn free(&self) -> Option<Held> {
        let mut held = self.hold(None).filter(|held| held.used.elapsed() < IDLE)?;
        held.asks.ready().await.ok().map(|()| held)
    }

    async fn connect(&self) -> Result<Held, Trouble> {
        static NUMBER: AtomicU64 = AtomicU64::new(1);
        let link = self.way.connect().await.map_err(Trouble::NoWay)?;
        let (asks, connection) = http1::handshake(link).await.map_err(|e| Trouble::from_http(&e))?;
        // It's over once this lets go of its end.
        tokio::spawn(connection);
        Ok(Held { asks, number: NUMBER.fetch_add(1, Ordering::Relaxed), used: Instant::now() })
    }
}

/// A request says the server's name in a header and only the rest of the address in its first
/// line, which the pool does by itself.
fn to_the_server(request: &mut Request<Asked>) {
    let to = std::mem::take(request.uri_mut()).into_parts();
    let host = to.authority.and_then(|name| HeaderValue::from_str(name.as_str()).ok());
    if let Some(host) = host {
        request.headers_mut().insert(HOST, host);
    }
    *request.uri_mut() = to.path_and_query.map(Uri::from).unwrap_or_default();
}
