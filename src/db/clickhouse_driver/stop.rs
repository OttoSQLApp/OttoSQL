//! Stopping a query: ClickHouse is told in another request, by the name this one was given.
//! A connection that's closed doesn't stop one that changes something.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::future::{BoxFuture, join_all};
use futures_util::stream::FuturesUnordered;
use tokio::time::Instant;

use super::said::Trouble;
use super::server::Server;
use crate::db::driver::Target;

/// How long it's asked again, when the server knows of no such query: it may not have started,
/// its end may be on its way here, or it runs on another of the servers behind the address.
const UNTIL_FOUND: Duration = Duration::from_secs(4);
const BETWEEN: Duration = Duration::from_millis(100);
/// How many new connections ask at once, each of any of those servers. A new one to ClickHouse
/// Cloud can take most of a second.
const AT_ONCE: usize = 3;

/// A query on its way or running, by the name it was given.
pub(super) struct Running {
    server: Server,
    pub(super) id: String,
    over: AtomicBool,
}

impl Running {
    pub(super) fn on(server: &Server) -> Arc<Self> {
        let id = uuid::Uuid::new_v4().to_string();
        Arc::new(Self { server: server.clone(), id, over: AtomicBool::new(false) })
    }

    async fn end(&self) -> Result<(), String> {
        let (began, mut asked) = (Instant::now(), false);
        while !self.over.load(Ordering::SeqCst) {
            let told = match std::mem::replace(&mut asked, true) {
                false => self.server.kill(&self.id, false).await,
                true => self.tell_any().await,
            };
            match told {
                Ok(true) => return Ok(()),
                Ok(false) if began.elapsed() < UNTIL_FOUND => tokio::time::sleep(BETWEEN).await,
                Ok(false) => return Err("The server didn't find the query to stop.".to_owned()),
                Err(Trouble::Said(said)) => return Err(said.message),
                Err(other) => {
                    let failure = other.into_failure();
                    return Err(failure.hint.unwrap_or(failure.message));
                }
            }
        }
        Ok(())
    }

    /// Asks on some new connections, and stops at the first that finds it.
    async fn tell_any(&self) -> Result<bool, Trouble> {
        let mut asked: FuturesUnordered<_> = (0..AT_ONCE).map(|_| self.server.kill(&self.id, true)).collect();
        let mut told = None;
        while let Some(this) = asked.next().await {
            match this {
                Ok(true) => return Ok(true),
                // One that got through and knows of none says more than one that didn't.
                Ok(false) => told = Some(Ok(false)),
                Err(why) => told = told.or(Some(Err(why))),
            }
        }
        told.unwrap_or(Ok(false))
    }
}

impl Target for Running {
    fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(self.end())
    }

    fn over(&self) {
        self.over.store(true, Ordering::SeqCst);
    }
}

/// Holds a query until it's over. Let go of before that, as when its tab's closed, it's stopped
/// on the server too, where it would go on with nobody to give its rows to.
pub(super) struct Going(pub(super) Arc<Running>);

/// What was asked and may not be over, for [`end_all`].
static ASKED: Mutex<Vec<Weak<Running>>> = Mutex::new(Vec::new());

impl Going {
    pub(super) fn on(running: Arc<Running>) -> Self {
        let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
        asked.retain(|one| one.strong_count() > 0);
        asked.push(Arc::downgrade(&running));
        Self(running)
    }
}

/// Stops all that still runs, on every server, as the app ends. A connection that's closed ends
/// what only reads, but not in ClickHouse Cloud, where it would go on and cost money (30 Dec 2026).
/// `None` when there's nothing.
pub(crate) fn end_all() -> Option<impl Future<Output = ()>> {
    end_those(|_| true)
}

/// The same, of those `ours` says yes to: a test's own.
pub(super) fn end_those(ours: impl Fn(&Running) -> bool) -> Option<impl Future<Output = ()>> {
    let asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
    let going = asked.iter().filter_map(Weak::upgrade).filter(|one| !one.over.load(Ordering::SeqCst));
    let going: Vec<_> = going.filter(|one| ours(one)).collect();
    (!going.is_empty()).then_some(async move {
        join_all(going.iter().map(|one| one.end())).await;
    })
}

impl Drop for Going {
    fn drop(&mut self) {
        if self.0.over.load(Ordering::SeqCst) {
            return;
        }
        let running = self.0.clone();
        if let Ok(here) = tokio::runtime::Handle::try_current() {
            here.spawn(async move { running.end().await });
        }
    }
}
