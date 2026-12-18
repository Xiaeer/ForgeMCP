use forgemcp_workspace::{WorkspaceError, WorkspaceResult};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

const MAX_ACTIVE_IMAGES: usize = 4;
const MAX_WAITING_IMAGES: usize = 8;
const ADMISSION_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(crate) struct ImageWriteLimiter {
    active: Arc<Semaphore>,
    admitted: Arc<Semaphore>,
    wait_timeout: Duration,
}

impl Default for ImageWriteLimiter {
    fn default() -> Self {
        Self::new(
            MAX_ACTIVE_IMAGES,
            MAX_WAITING_IMAGES,
            ADMISSION_WAIT_TIMEOUT,
        )
    }
}

impl ImageWriteLimiter {
    pub(crate) fn shared() -> Self {
        // Independent handlers/projects in this Core process share capacity.
        // Connection shutdown tokens belong to requests, never to this singleton.
        static LIMITER: OnceLock<ImageWriteLimiter> = OnceLock::new();
        LIMITER.get_or_init(Self::default).clone()
    }

    pub(crate) fn new(active: usize, waiting: usize, wait_timeout: Duration) -> Self {
        Self {
            active: Arc::new(Semaphore::new(active)),
            admitted: Arc::new(Semaphore::new(active + waiting)),
            wait_timeout,
        }
    }

    pub(crate) async fn acquire(
        &self,
        cancellation: &CancellationToken,
        shutdown: &CancellationToken,
    ) -> WorkspaceResult<ImageWritePermit> {
        check_cancellation(cancellation, shutdown)?;
        let admitted = self.admitted.clone().try_acquire_owned().map_err(|_| {
            WorkspaceError::denied(
                "Image saves are busy; retry after an outstanding image save completes. No image was written.",
            )
        })?;
        let active = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled()),
            () = shutdown.cancelled() => return Err(cancelled()),
            result = tokio::time::timeout(self.wait_timeout, self.active.clone().acquire_owned()) => {
                result.map_err(|_| WorkspaceError::denied(
                    "Image save timed out waiting for shared capacity; retry after an outstanding image save completes. No image was written.",
                ))?.map_err(|_| cancelled())?
            }
        };
        Ok(ImageWritePermit {
            _slots: Arc::new(ImageSlots {
                _active: active,
                _admitted: admitted,
            }),
            cancellation: cancellation.clone(),
            shutdown: shutdown.clone(),
        })
    }
}

#[derive(Clone)]
pub(crate) struct ImageWritePermit {
    _slots: Arc<ImageSlots>,
    cancellation: CancellationToken,
    shutdown: CancellationToken,
}

struct ImageSlots {
    _active: OwnedSemaphorePermit,
    _admitted: OwnedSemaphorePermit,
}

impl ImageWritePermit {
    pub(crate) fn check(&self) -> WorkspaceResult<()> {
        check_cancellation(&self.cancellation, &self.shutdown)
    }

    pub(crate) async fn run_blocking<T, F>(&self, operation: F) -> WorkspaceResult<T>
    where
        T: Send + 'static,
        F: FnOnce() -> WorkspaceResult<T> + Send + 'static,
    {
        self.check()?;
        let permit = self.clone();
        tokio::task::spawn_blocking(move || {
            // Keep capacity until the real worker finishes, even if the async
            // caller is dropped. Drop captured data/locks before these slots
            // when cancellation prevents work queued in the pool from starting.
            let worker_permit = permit;
            let work = operation;
            worker_permit.check()?;
            // Started filesystem/audit transactions must finish atomically.
            work()
        })
        .await
        .map_err(|_| WorkspaceError::denied("Image save worker stopped unexpectedly."))?
    }
}

pub(crate) fn cancelled() -> WorkspaceError {
    WorkspaceError::denied("Image save was cancelled before mutation; no image was written.")
}

fn check_cancellation(
    cancellation: &CancellationToken,
    shutdown: &CancellationToken,
) -> WorkspaceResult<()> {
    if cancellation.is_cancelled() || shutdown.is_cancelled() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[path = "image_limiter_tests.rs"]
mod tests;
