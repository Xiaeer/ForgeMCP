use super::*;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Waker};

fn poll_once<T>(future: Pin<&mut impl Future<Output = T>>) -> Poll<T> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

#[tokio::test]
async fn shared_capacity_does_not_share_connection_shutdown() {
    let first = ImageWriteLimiter::shared();
    let second = ImageWriteLimiter::shared();
    assert!(Arc::ptr_eq(&first.active, &second.active));
    assert!(Arc::ptr_eq(&first.admitted, &second.admitted));

    let limiter = ImageWriteLimiter::new(1, 1, Duration::from_secs(1));
    let cancellation = CancellationToken::new();
    let first_shutdown = CancellationToken::new();
    let first = limiter
        .acquire(&cancellation, &first_shutdown)
        .await
        .unwrap();
    first_shutdown.cancel();
    assert!(first.check().is_err());
    drop(first);
    let second = limiter
        .acquire(&cancellation, &CancellationToken::new())
        .await
        .unwrap();
    assert!(second.check().is_ok());
}

#[tokio::test]
async fn bounds_active_images_and_waiters_and_reclaims_cancelled_or_dropped_waiters() {
    let limiter = ImageWriteLimiter::default();
    let cancellation = CancellationToken::new();
    let shutdown = CancellationToken::new();
    let mut active = Vec::new();
    for _ in 0..MAX_ACTIVE_IMAGES {
        active.push(limiter.acquire(&cancellation, &shutdown).await.unwrap());
    }
    let tokens: Vec<_> = (0..MAX_WAITING_IMAGES)
        .map(|_| CancellationToken::new())
        .collect();
    let mut waiting = Vec::new();
    for token in &tokens {
        let mut request = Box::pin(limiter.acquire(token, &shutdown));
        assert!(poll_once(request.as_mut()).is_pending());
        waiting.push(request);
    }
    assert!(
        limiter
            .acquire(&cancellation, &shutdown)
            .await
            .err()
            .unwrap()
            .message()
            .contains("busy")
    );
    assert_eq!(limiter.active.available_permits(), 0);
    assert_eq!(limiter.admitted.available_permits(), 0);
    tokens[0].cancel();
    assert!(waiting.remove(0).await.is_err());
    assert_eq!(limiter.admitted.available_permits(), 1);
    waiting.pop();
    assert_eq!(limiter.admitted.available_permits(), 2);
    active.pop();
    let replacement = waiting.remove(0).await.unwrap();
    assert_eq!(limiter.active.available_permits(), 0);
    drop(waiting);
    drop(replacement);
    drop(active);
    assert_eq!(limiter.active.available_permits(), MAX_ACTIVE_IMAGES);
    assert_eq!(
        limiter.admitted.available_permits(),
        MAX_ACTIVE_IMAGES + MAX_WAITING_IMAGES
    );
}

#[tokio::test]
async fn waiting_for_capacity_has_a_deadline_and_releases_admission_on_timeout() {
    let limiter = ImageWriteLimiter::new(1, 1, Duration::from_millis(5));
    let cancellation = CancellationToken::new();
    let shutdown = CancellationToken::new();
    let active = limiter.acquire(&cancellation, &shutdown).await.unwrap();
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        limiter.acquire(&cancellation, &shutdown),
    )
    .await
    .unwrap()
    .err()
    .unwrap();
    assert!(error.message().contains("timed out"));
    assert_eq!(limiter.active.available_permits(), 0);
    assert_eq!(limiter.admitted.available_permits(), 1);
    drop(active);
    assert!(limiter.acquire(&cancellation, &shutdown).await.is_ok());
}

#[tokio::test]
async fn cancellation_or_shutdown_wins_even_when_capacity_is_available() {
    for close in [false, true] {
        let limiter = ImageWriteLimiter::default();
        let cancellation = CancellationToken::new();
        let shutdown = CancellationToken::new();
        if close {
            shutdown.cancel();
        } else {
            cancellation.cancel();
        }
        assert!(limiter.acquire(&cancellation, &shutdown).await.is_err());
        assert_eq!(limiter.active.available_permits(), MAX_ACTIVE_IMAGES);
        assert_eq!(
            limiter.admitted.available_permits(),
            MAX_ACTIVE_IMAGES + MAX_WAITING_IMAGES
        );
    }
}

#[tokio::test]
async fn started_worker_keeps_capacity_and_finishes_after_async_caller_is_dropped() {
    let limiter = ImageWriteLimiter::new(1, 1, Duration::from_secs(5));
    let cancellation = CancellationToken::new();
    let child = cancellation.child_token();
    let shutdown = CancellationToken::new();
    let permit = limiter.acquire(&child, &shutdown).await.unwrap();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let completed = Arc::new(AtomicBool::new(false));
    let observed = completed.clone();
    let caller = tokio::spawn(async move {
        let _cancel_on_drop = child.drop_guard();
        permit
            .run_blocking(move || {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                observed.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    assert!(!cancellation.is_cancelled());
    let mut following = Box::pin(limiter.acquire(&cancellation, &shutdown));
    assert!(poll_once(following.as_mut()).is_pending());
    assert_eq!(limiter.active.available_permits(), 0);
    assert_eq!(limiter.admitted.available_permits(), 0);
    release.send(()).unwrap();
    let next = tokio::time::timeout(Duration::from_secs(5), following)
        .await
        .unwrap()
        .unwrap();
    assert!(completed.load(Ordering::SeqCst));
    drop(next);
    assert_eq!(limiter.active.available_permits(), 1);
    assert_eq!(limiter.admitted.available_permits(), 2);
}
