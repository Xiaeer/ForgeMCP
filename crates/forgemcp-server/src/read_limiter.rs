use forgemcp_workspace::{ReadCancellation, WorkspaceError, WorkspaceResult};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

const MAX_ACTIVE_READS: usize = 8;
const MAX_WAITING_READS: usize = 32;
pub(crate) const READ_BUSY_MESSAGE: &str =
    "Project reads are busy (8 running, 32 waiting). Retry after an outstanding read completes.";

/// Shared by every project served by this handler.
#[derive(Clone)]
pub(crate) struct ReadLimiter {
    active: Arc<Semaphore>,
    admitted: Arc<Semaphore>,
    shutdown: CancellationToken,
}

impl Default for ReadLimiter {
    fn default() -> Self {
        Self {
            active: Arc::new(Semaphore::new(MAX_ACTIVE_READS)),
            admitted: Arc::new(Semaphore::new(MAX_ACTIVE_READS + MAX_WAITING_READS)),
            shutdown: CancellationToken::new(),
        }
    }
}

impl ReadLimiter {
    pub(crate) fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    pub(crate) async fn acquire(
        &self,
        cancellation: &CancellationToken,
    ) -> WorkspaceResult<ReadPermit> {
        if cancellation.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(WorkspaceError::cancelled());
        }
        let admitted = self
            .admitted
            .clone()
            .try_acquire_owned()
            .map_err(|_| WorkspaceError::denied(READ_BUSY_MESSAGE))?;
        let active = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(WorkspaceError::cancelled()),
            () = self.shutdown.cancelled() => return Err(WorkspaceError::cancelled()),
            permit = self.active.clone().acquire_owned() => permit.map_err(|_| WorkspaceError::cancelled())?,
        };
        Ok(ReadPermit {
            _slots: Arc::new(ReadSlots {
                _active: active,
                _admitted: admitted,
            }),
            cancellation: cancellation.clone(),
            shutdown: self.shutdown.clone(),
        })
    }
}

#[derive(Clone)]
pub(crate) struct ReadPermit {
    _slots: Arc<ReadSlots>,
    cancellation: CancellationToken,
    shutdown: CancellationToken,
}

struct ReadSlots {
    _active: OwnedSemaphorePermit,
    _admitted: OwnedSemaphorePermit,
}

impl ReadPermit {
    pub(crate) async fn run<T, F>(self, operation: F) -> WorkspaceResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&ReadCancellation) -> WorkspaceResult<T> + Send + 'static,
    {
        let cancellation = self.cancellation.clone();
        let shutdown = self.shutdown.clone();
        if cancellation.is_cancelled() || shutdown.is_cancelled() {
            return Err(WorkspaceError::cancelled());
        }
        let control = ReadCancellation::default();
        let mut guard = CancelReadOnDrop(Some(control.clone()));
        let work_phase = crate::diagnostics::phase("read_work");
        let mut work = tokio::task::spawn_blocking(move || {
            crate::diagnostics::blocking_phase(work_phase, || {
                // The slots belong to the real work, including read-ahead cleanup.
                // Dropping the async waiter must not admit replacement work early.
                let _permit = self;
                control.check()?;
                let result = operation(&control);
                control.check()?;
                result
            })
        });
        let result = tokio::select! {
            biased;
            () = cancellation.cancelled() => {
                guard.cancel();
                let _ = work.await;
                Err(WorkspaceError::cancelled())
            }
            () = shutdown.cancelled() => {
                guard.cancel();
                let _ = work.await;
                Err(WorkspaceError::cancelled())
            }
            result = &mut work => result.map_err(|_| WorkspaceError::denied("The project read stopped unexpectedly."))?,
        };
        guard.0.take();
        if cancellation.is_cancelled() || shutdown.is_cancelled() {
            return Err(WorkspaceError::cancelled());
        }
        result
    }
}

struct CancelReadOnDrop(Option<ReadCancellation>);

impl CancelReadOnDrop {
    fn cancel(&mut self) {
        if let Some(control) = self.0.take() {
            control.cancel();
        }
    }
}

impl Drop for CancelReadOnDrop {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    #[tokio::test]
    async fn cloned_permits_keep_both_limits_until_the_last_owner_finishes() {
        let limiter = ReadLimiter::default();
        let permit = limiter.acquire(&CancellationToken::new()).await.unwrap();
        let worker_permit = permit.clone();
        drop(permit);
        assert_eq!(limiter.active.available_permits(), MAX_ACTIVE_READS - 1);
        assert_eq!(
            limiter.admitted.available_permits(),
            MAX_ACTIVE_READS + MAX_WAITING_READS - 1
        );
        drop(worker_permit);
        assert_eq!(limiter.active.available_permits(), MAX_ACTIVE_READS);
        assert_eq!(
            limiter.admitted.available_permits(),
            MAX_ACTIVE_READS + MAX_WAITING_READS
        );
    }

    #[tokio::test]
    async fn bounds_running_and_waiting_reads_and_removes_cancelled_waiters() {
        let limiter = ReadLimiter::default();
        let token = CancellationToken::new();
        let mut running = Vec::new();
        for _ in 0..MAX_ACTIVE_READS {
            running.push(limiter.acquire(&token).await.unwrap());
        }
        let tokens: Vec<_> = (0..MAX_WAITING_READS)
            .map(|_| CancellationToken::new())
            .collect();
        let mut waiting = Vec::new();
        for token in &tokens {
            let mut future = Box::pin(limiter.acquire(token));
            assert!(matches!(
                future
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            ));
            waiting.push(future);
        }
        let error = limiter.acquire(&token).await.err().unwrap();
        assert!(error.message().contains("busy"));
        tokens[0].cancel();
        assert!(waiting.remove(0).await.err().unwrap().is_cancelled());
        assert_eq!(limiter.admitted.available_permits(), 1);
        running.pop();
        let next = waiting.remove(0).await.unwrap();
        assert_eq!(limiter.active.available_permits(), 0);
        drop(waiting);
        assert_eq!(limiter.admitted.available_permits(), MAX_WAITING_READS);
        drop(next);
        drop(running);
        assert_eq!(limiter.active.available_permits(), MAX_ACTIVE_READS);
    }

    async fn cancellation_keeps_slot_until_cleanup(abort_waiter: bool, disconnect: bool) {
        let limiter = ReadLimiter::default();
        let token = CancellationToken::new();
        let permit = limiter.acquire(&token).await.unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (cancelled, observed) = tokio::sync::oneshot::channel();
        let (release, finish) = std::sync::mpsc::channel();
        let task = tokio::spawn(permit.run(move |control| {
            started.send(()).unwrap();
            while !control.is_cancelled() {
                std::thread::sleep(Duration::from_millis(1));
            }
            cancelled.send(()).unwrap();
            finish.recv_timeout(Duration::from_secs(5)).unwrap();
            control.check()
        }));
        tokio::time::timeout(Duration::from_secs(5), ready)
            .await
            .unwrap()
            .unwrap();
        if abort_waiter {
            task.abort();
        } else if disconnect {
            limiter.shutdown_token().cancel();
        } else {
            token.cancel();
        }
        tokio::time::timeout(Duration::from_secs(5), observed)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(limiter.active.available_permits(), MAX_ACTIVE_READS - 1);
        assert_eq!(
            limiter.admitted.available_permits(),
            MAX_ACTIVE_READS + MAX_WAITING_READS - 1
        );
        release.send(()).unwrap();
        if abort_waiter {
            assert!(task.await.unwrap_err().is_cancelled());
        } else {
            assert!(task.await.unwrap().unwrap_err().is_cancelled());
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while limiter.active.available_permits() != MAX_ACTIVE_READS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            limiter.admitted.available_permits(),
            MAX_ACTIVE_READS + MAX_WAITING_READS
        );
    }

    #[tokio::test]
    async fn client_cancellation_waits_for_actual_cleanup() {
        cancellation_keeps_slot_until_cleanup(false, false).await;
    }

    #[tokio::test]
    async fn dropping_handler_future_cancels_work_without_releasing_slot_early() {
        cancellation_keeps_slot_until_cleanup(true, false).await;
    }

    #[tokio::test]
    async fn disconnect_cancels_running_and_waiting_reads() {
        cancellation_keeps_slot_until_cleanup(false, true).await;
        let limiter = ReadLimiter::default();
        let token = CancellationToken::new();
        let mut running = Vec::new();
        for _ in 0..MAX_ACTIVE_READS {
            running.push(limiter.acquire(&token).await.unwrap());
        }
        let mut waiting = Box::pin(limiter.acquire(&token));
        assert!(matches!(
            waiting
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        ));
        limiter.shutdown_token().cancel();
        assert!(waiting.await.err().unwrap().is_cancelled());
        assert!(
            limiter
                .acquire(&CancellationToken::new())
                .await
                .err()
                .unwrap()
                .is_cancelled()
        );
    }
}
