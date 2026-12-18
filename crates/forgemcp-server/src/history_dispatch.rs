use forgemcp_history::HistoryError;
use forgemcp_workspace::{WorkspaceError, WorkspaceResult};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub(crate) async fn run_history<T, F>(
    gate: Arc<Mutex<()>>,
    cancellation: CancellationToken,
    shutdown: CancellationToken,
    operation: F,
) -> WorkspaceResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, HistoryError> + Send + 'static,
{
    let cancellation = cancellation.child_token();
    let _cancel_on_drop = CancelQueuedHistory(cancellation.clone());
    let wait_phase = crate::diagnostics::phase("mutation_lock_wait");
    let guard = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(cancelled()),
        () = shutdown.cancelled() => return Err(cancelled()),
        guard = gate.lock_owned() => guard,
    };
    drop(wait_phase);
    let work_phase = crate::diagnostics::phase("history_work");
    tokio::task::spawn_blocking(move || {
        crate::diagnostics::blocking_phase(work_phase, || {
            // Both the lock and cancellation check belong to the actual worker:
            // it may have waited in the blocking pool after obtaining the lock.
            let _guard = guard;
            if cancellation.is_cancelled() || shutdown.is_cancelled() {
                return Err(cancelled());
            }
            // Once the transaction starts, complete its filesystem/audit work even
            // if the async caller disappears. Never release the gate prematurely.
            operation().map_err(|error| WorkspaceError::denied(error.message()))
        })
    })
    .await
    .map_err(|_| WorkspaceError::denied("The project operation stopped unexpectedly."))?
}

fn cancelled() -> WorkspaceError {
    WorkspaceError::denied(
        "Project history operation was cancelled before its transaction started.",
    )
}

struct CancelQueuedHistory(CancellationToken);

impl Drop for CancelQueuedHistory {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    fn poll_once<T>(future: Pin<&mut impl Future<Output = T>>) -> Poll<T> {
        future.poll(&mut Context::from_waker(Waker::noop()))
    }

    #[tokio::test]
    async fn cancelled_or_closed_queued_work_returns_without_waiting_for_the_gate() {
        for close in [false, true] {
            let gate = Arc::new(Mutex::new(()));
            let guard = gate.clone().lock_owned().await;
            let cancellation = CancellationToken::new();
            let shutdown = CancellationToken::new();
            let mut operation = Box::pin(run_history(
                gate.clone(),
                cancellation.clone(),
                shutdown.clone(),
                || -> Result<(), HistoryError> { panic!("cancelled operation ran") },
            ));
            assert!(poll_once(operation.as_mut()).is_pending());
            if close {
                shutdown.cancel();
            } else {
                cancellation.cancel();
            }
            assert!(
                tokio::time::timeout(Duration::from_secs(1), operation)
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(gate.try_lock().is_err());
            drop(guard);
            run_history(
                gate,
                CancellationToken::new(),
                CancellationToken::new(),
                || Ok(()),
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn cancellation_wins_when_the_gate_is_already_available() {
        for close in [false, true] {
            let cancellation = CancellationToken::new();
            let shutdown = CancellationToken::new();
            if close {
                shutdown.cancel();
            } else {
                cancellation.cancel();
            }
            assert!(
                run_history(
                    Arc::new(Mutex::new(())),
                    cancellation,
                    shutdown,
                    || -> Result<(), HistoryError> { panic!("cancelled operation ran") },
                )
                .await
                .is_err()
            );
        }
    }

    #[test]
    fn work_queued_in_the_blocking_pool_checks_cancellation_and_caller_drop() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            for drop_waiter in [false, true] {
                let (started, ready) = tokio::sync::oneshot::channel();
                let (release, wait) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                });
                ready.await.unwrap();
                let gate = Arc::new(Mutex::new(()));
                let cancellation = CancellationToken::new();
                let ran = Arc::new(AtomicBool::new(false));
                let observed = ran.clone();
                let mut operation = Box::pin(run_history(
                    gate.clone(),
                    cancellation.clone(),
                    CancellationToken::new(),
                    move || {
                        observed.store(true, Ordering::SeqCst);
                        Ok(())
                    },
                ));
                assert!(poll_once(operation.as_mut()).is_pending());
                assert!(gate.try_lock().is_err());
                if drop_waiter {
                    drop(operation);
                    release.send(()).unwrap();
                } else {
                    cancellation.cancel();
                    release.send(()).unwrap();
                    assert!(operation.await.is_err());
                }
                blocker.await.unwrap();
                // This work queues behind the cancelled transaction on the
                // single blocking worker, so its return proves cleanup ran.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                assert!(!ran.load(Ordering::SeqCst));
                assert!(gate.try_lock().is_ok());
            }
        });
    }

    #[tokio::test]
    async fn a_started_transaction_keeps_its_lock_after_the_caller_is_dropped() {
        let gate = Arc::new(Mutex::new(()));
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let completed = Arc::new(AtomicBool::new(false));
        let observed = completed.clone();
        let worker = tokio::spawn(run_history(
            gate.clone(),
            CancellationToken::new(),
            CancellationToken::new(),
            move || {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                observed.store(true, Ordering::SeqCst);
                Ok(())
            },
        ));
        ready.await.unwrap();
        worker.abort();
        assert!(worker.await.unwrap_err().is_cancelled());
        assert!(gate.try_lock().is_err());
        let mut following = Box::pin(run_history(
            gate,
            CancellationToken::new(),
            CancellationToken::new(),
            || Ok(()),
        ));
        assert!(poll_once(following.as_mut()).is_pending());
        release.send(()).unwrap();
        following.await.unwrap();
        assert!(completed.load(Ordering::SeqCst));
    }
}
