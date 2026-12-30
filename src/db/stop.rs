//! Stopping a query while it runs. The connection running it is busy, so the
//! asking comes from outside it, in a way its driver knows
//! ([`super::driver::Target`]): PostgreSQL and MySQL hear it on a connection of
//! their own, and SQLite checks a flag as it goes.
//!
//! A [`Stop`] only acts while its query runs. It holds what it would stop
//! under a lock that the query's end waits for, so the connection can't move
//! on to other work between the asking and the server hearing, and a Stop that
//! comes late ends nothing else.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::Mutex;

use super::Failure;
use super::driver::Target;

/// How long the server gets to hear it before we say it may still be running.
const ASK_LIMIT: Duration = Duration::from_secs(5);
/// A stopped statement's message; [`stopped`] pairs it with what to say about it.
pub(super) const STOPPED: &str = "Stopped.";

pub(super) fn stopped() -> Failure {
    Failure::new(STOPPED, "The database stopped it before it finished.")
}

/// The way to stop one piece of work. Clones share it.
#[derive(Clone, Default)]
pub struct Stop {
    asked: Arc<AtomicBool>,
    target: Arc<Mutex<Option<Arc<dyn Target>>>>,
}

impl Stop {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn was_asked(&self) -> bool {
        self.asked.load(Ordering::SeqCst)
    }

    /// A query's about to run on `target`. False if it's already been asked
    /// to stop, and shouldn't run at all.
    pub(super) async fn watch(&self, target: Arc<dyn Target>) -> bool {
        let mut watched = self.target.lock().await;
        if self.was_asked() {
            return false;
        }
        *watched = Some(target);
        true
    }

    /// The query's over. Waits for a Stop on its way to the server to get
    /// there, and only then may the connection do anything else.
    pub(super) async fn done(&self) {
        if let Some(target) = self.target.lock().await.take() {
            target.over();
        }
    }

    /// Stops the query if one's running, and any it would have gone on to.
    /// Fails if the server couldn't be told, when it may still be running.
    pub async fn ask(&self) -> Result<(), Failure> {
        if self.asked.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let target = self.target.lock().await;
        let Some(target) = target.as_ref() else { return Ok(()) };
        match tokio::time::timeout(ASK_LIMIT, target.stop()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(said)) => Err(Failure::new(said, "The query may still be running on the server.")),
            Err(_) => Err(Failure::new(
                "The server didn't answer in time.",
                "The query may still be running on the server.",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::future::BoxFuture;

    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A connection that only counts what it's told.
    #[derive(Default)]
    struct Told {
        stops: AtomicUsize,
        overs: AtomicUsize,
        deaf: bool,
    }

    impl Target for Told {
        fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { if self.deaf { Err("no route to host".to_owned()) } else { Ok(()) } })
        }

        fn over(&self) {
            self.overs.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Told {
        /// How often it was told to stop, and that the query was over.
        fn times(&self) -> (usize, usize) {
            (self.stops.load(Ordering::SeqCst), self.overs.load(Ordering::SeqCst))
        }
    }

    #[tokio::test]
    async fn a_running_query_is_told_once_however_often_it_s_asked() {
        let (told, stop) = (Arc::new(Told::default()), Stop::new());
        assert!(stop.watch(told.clone()).await);
        stop.clone().ask().await.unwrap();
        stop.ask().await.unwrap();
        assert_eq!(told.times(), (1, 0));
        stop.done().await;
        assert_eq!(told.times(), (1, 1), "and that it's over, or it might end the next");
    }

    /// Asked before, the query never starts; asked after, it ends nothing else.
    #[tokio::test]
    async fn nothing_running_is_never_told() {
        let (told, early) = (Arc::new(Told::default()), Stop::new());
        early.ask().await.unwrap();
        assert!(!early.watch(told.clone()).await, "it shouldn't run at all");
        early.done().await;
        assert_eq!(told.times(), (0, 0));

        let late = Stop::new();
        assert!(late.watch(told.clone()).await);
        late.done().await;
        late.ask().await.unwrap();
        assert!(late.was_asked());
        assert_eq!(told.times(), (0, 1));
    }

    /// One that couldn't be told may still be running, and it's said so.
    #[tokio::test]
    async fn one_that_can_t_be_told_says_it_may_still_be_running() {
        let (told, stop) = (Arc::new(Told { deaf: true, ..Told::default() }), Stop::new());
        assert!(stop.watch(told.clone()).await);
        let failed = stop.ask().await.unwrap_err();
        assert_eq!(failed.message, "no route to host");
        assert_eq!(failed.hint.as_deref(), Some("The query may still be running on the server."));
    }

    /// The query's end waits for a Stop on its way, so the connection can't go on
    /// to something else that the Stop would end.
    #[tokio::test]
    async fn the_end_waits_for_a_stop_on_its_way() {
        struct Slow(tokio::sync::Notify, Arc<Told>);
        impl Target for Slow {
            fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
                Box::pin(async {
                    self.0.notified().await;
                    self.1.stop().await
                })
            }
            fn over(&self) {
                self.1.over();
            }
        }
        let told = Arc::new(Told::default());
        let (slow, stop) = (Arc::new(Slow(tokio::sync::Notify::new(), told.clone())), Stop::new());
        assert!(stop.watch(slow.clone()).await);
        let asking = tokio::spawn({
            let stop = stop.clone();
            async move { stop.ask().await }
        });
        while !stop.was_asked() {
            tokio::task::yield_now().await;
        }
        let ending = tokio::spawn({
            let stop = stop.clone();
            async move { stop.done().await }
        });
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!ending.is_finished() && told.times() == (0, 0), "it waits");
        slow.0.notify_one();
        asking.await.unwrap().unwrap();
        ending.await.unwrap();
        assert_eq!(told.times(), (1, 1), "told first, then over");
    }
}
