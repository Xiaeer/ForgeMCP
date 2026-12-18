use crate::{WorkspaceError, WorkspaceResult};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

/// Cooperative cancellation for a read operation and its background reads.
#[derive(Clone, Default)]
pub struct ReadCancellation(Arc<CancellationState>);

#[derive(Default)]
struct CancellationState {
    cancelled: AtomicBool,
    parent: Option<ReadCancellation>,
}

impl ReadCancellation {
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        crate::safe_fs::discard_cancelled_reads();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
            || self.0.parent.as_ref().is_some_and(Self::is_cancelled)
    }

    pub fn check(&self) -> WorkspaceResult<()> {
        if self.is_cancelled() {
            Err(WorkspaceError::cancelled())
        } else {
            Ok(())
        }
    }

    fn child(&self) -> Self {
        Self(Arc::new(CancellationState {
            cancelled: AtomicBool::new(false),
            parent: Some(self.clone()),
        }))
    }
}

/// Cancels unused read-ahead and waits for every submitted read on all exits.
pub(crate) struct ReadScope {
    pub(crate) cancellation: ReadCancellation,
    pending: Arc<PendingReads>,
}

#[derive(Default)]
struct PendingReads {
    count: Mutex<usize>,
    finished: Condvar,
}

impl ReadScope {
    pub(crate) fn new(parent: &ReadCancellation) -> Self {
        Self {
            cancellation: parent.child(),
            pending: Arc::default(),
        }
    }

    pub(crate) fn track(&self) -> ReadCompletion {
        *self
            .pending
            .count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
        ReadCompletion(self.pending.clone())
    }
}

impl Drop for ReadScope {
    fn drop(&mut self) {
        self.cancellation.cancel();
        let mut count = self
            .pending
            .count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *count != 0 {
            count = self
                .pending
                .finished
                .wait(count)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }
}

pub(crate) struct ReadCompletion(Arc<PendingReads>);

impl Drop for ReadCompletion {
    fn drop(&mut self) {
        let mut count = self
            .0
            .count
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *count -= 1;
        if *count == 0 {
            self.0.finished.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn scope_cancels_children_and_waits_without_cancelling_parent() {
        let parent = ReadCancellation::default();
        let scope = ReadScope::new(&parent);
        let child = scope.cancellation.clone();
        let completion = scope.track();
        let (finished, receive) = std::sync::mpsc::sync_channel(1);
        let task = std::thread::spawn(move || {
            drop(scope);
            finished.send(()).unwrap();
        });
        let started = Instant::now();
        while !child.is_cancelled() {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::yield_now();
        }
        assert!(!parent.is_cancelled());
        assert!(receive.try_recv().is_err());
        drop(completion);
        receive.recv_timeout(Duration::from_secs(5)).unwrap();
        task.join().unwrap();
    }
}
