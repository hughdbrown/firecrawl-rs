//! Runs CPU-bound extraction away from the async threads, under the request's deadline.

use std::sync::Arc;
use std::time::Duration;

use fc_core::{ErrorCode, FcError, FcResult};
use fc_extract::ExtractError;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// A page that arrived just in time is still read.
const GRACE: Duration = Duration::from_secs(1);

/// Threads that may read pages at once. One keeps its place until it really ended, so pages
/// whose requests are over can never take more of the machine than this.
#[derive(Debug, Clone)]
pub(crate) struct Extraction {
    slots: Arc<Semaphore>,
}

impl Default for Extraction {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, usize::from);
        Self {
            slots: Arc::new(Semaphore::new((cores / 2).clamp(1, 8))),
        }
    }
}

fn timed_out() -> FcError {
    FcError::new(
        ErrorCode::RequestTimeout,
        "Request timed out while the page was being read",
    )
}

fn cancelled() -> FcError {
    FcError::new(ErrorCode::Conflict, "request cancelled")
}

/// The caller's view of an extraction error. A stopped extraction has no caller left to see it.
pub(crate) fn extract_error(e: &ExtractError) -> FcError {
    match e {
        ExtractError::Stopped => timed_out(),
        ExtractError::InvalidSelector(_) => FcError::bad_request(e.to_string()),
    }
}

impl Extraction {
    /// Run `work`, whose argument tells it when to stop: at the deadline, on cancellation, and
    /// when the request is dropped. The caller never waits longer than that.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        deadline: Instant,
        cancel: &CancellationToken,
        work: impl FnOnce(&dyn Fn() -> bool) -> FcResult<T> + Send + 'static,
    ) -> FcResult<T> {
        let deadline = deadline.max(Instant::now() + GRACE);
        let ended = cancel.child_token();
        let _ended_with_this_future = ended.clone().drop_guard();
        let slots = self.slots.clone();
        let reading = async move {
            let slot = slots
                .acquire_owned()
                .await
                .map_err(|_| FcError::internal("Internal Server Error"))?;
            let done = tokio::task::spawn_blocking(move || {
                let _slot = slot;
                work(&|| ended.is_cancelled() || Instant::now() >= deadline)
            });
            done.await.unwrap_or_else(|e| {
                tracing::error!(error = %e, "reading a page");
                Err(FcError::internal("Internal Server Error"))
            })
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(cancelled()),
            read = tokio::time::timeout_at(deadline, reading) => {
                read.unwrap_or_else(|_| Err(timed_out()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Works until told to stop, then reports that it did.
    fn endless(
        stopped: &Arc<AtomicBool>,
    ) -> impl FnOnce(&dyn Fn() -> bool) -> FcResult<()> + use<> {
        let stopped = stopped.clone();
        move |stop| {
            while !stop() {
                std::thread::sleep(Duration::from_millis(5));
            }
            stopped.store(true, Ordering::SeqCst);
            Err(timed_out())
        }
    }

    async fn becomes_true(flag: &AtomicBool) {
        for _ in 0..200 {
            if flag.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the work went on");
    }

    fn one() -> Extraction {
        Extraction {
            slots: Arc::new(Semaphore::new(1)),
        }
    }

    #[tokio::test]
    async fn work_ends_at_the_deadline_on_cancellation_and_with_its_request() {
        let pool = one();
        let never = CancellationToken::new();
        let flag = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let soon = started + Duration::from_millis(1100);
        let e = pool.run(soon, &never, endless(&flag)).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::RequestTimeout);
        assert!(started.elapsed() < Duration::from_secs(3));
        becomes_true(&flag).await;

        let later = Instant::now() + Duration::from_secs(60);
        let flag = Arc::new(AtomicBool::new(false));
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop.cancel();
        });
        let e = pool.run(later, &cancel, endless(&flag)).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::Conflict);
        becomes_true(&flag).await;

        let flag = Arc::new(AtomicBool::new(false));
        let run = pool.run(later, &never, endless(&flag));
        let dropped = tokio::time::timeout(Duration::from_millis(50), run).await;
        assert!(dropped.is_err());
        becomes_true(&flag).await;
        assert_eq!(pool.run(later, &never, |_| Ok(7)).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn a_thread_that_does_not_stop_keeps_its_slot_and_nobody_waits_for_it() {
        let pool = one();
        let never = CancellationToken::new();
        let soon = || Instant::now() + Duration::from_millis(1100);
        let (release, held) = std::sync::mpsc::channel::<()>();
        let stuck = move |_: &dyn Fn() -> bool| {
            let _ = held.recv();
            Ok(())
        };
        assert!(pool.run(soon(), &never, stuck).await.is_err());
        assert_eq!(pool.slots.available_permits(), 0);
        let e = pool.run(soon(), &never, |_| Ok(())).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::RequestTimeout);
        release.send(()).unwrap();
        pool.run(soon(), &never, |_| Ok(())).await.unwrap();
    }

    #[tokio::test]
    async fn a_panic_is_one_failed_request() {
        let (pool, never) = (one(), CancellationToken::new());
        let soon = Instant::now() + Duration::from_secs(5);
        let e = pool
            .run(soon, &never, |_| -> FcResult<()> { panic!("bad page") })
            .await
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::Internal);
        pool.run(soon, &never, |_| Ok(())).await.unwrap();
    }
}
