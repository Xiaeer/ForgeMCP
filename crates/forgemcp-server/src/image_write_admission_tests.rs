use super::tests::{Fixture, PNG, input};
use super::*;
use std::fs;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};

fn poll_once<T>(future: Pin<&mut impl Future<Output = T>>) -> Poll<T> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

fn one_image() -> ImageWriteLimiter {
    ImageWriteLimiter::new(1, 1, Duration::from_secs(5))
}

fn request_control(
    limiter: &ImageWriteLimiter,
    cancellation: &CancellationToken,
    shutdown: &CancellationToken,
) -> ImageWriteControl {
    ImageWriteControl {
        limiter: limiter.clone(),
        cancellation: cancellation.clone(),
        shutdown: shutdown.clone(),
    }
}

fn assert_unchanged(fixture: &Fixture, workspace: &SafeFs, history: &ProjectHistory) {
    assert!(!fixture.0.join("project/concept.png").exists());
    assert!(history.list_changes(workspace, 10).unwrap().is_empty());
}

#[tokio::test]
async fn downloads_and_buffers_waiting_for_different_project_locks_share_capacity() {
    let limiter = ImageWriteLimiter::default();
    let shutdown = CancellationToken::new();
    let fixtures: Vec<_> = (0..5).map(|_| Fixture::new()).collect();
    let services: Vec<_> = fixtures.iter().map(Fixture::services).collect();
    let tokens: Vec<_> = (0..5).map(|_| CancellationToken::new()).collect();
    let gates: Vec<_> = (0..5).map(|_| Arc::new(Mutex::new(()))).collect();
    let mut guards = Vec::new();
    for gate in &gates {
        guards.push(gate.clone().lock_owned().await);
    }
    let transfers = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for index in 0..4 {
        let (downloaded, ready) = tokio::sync::oneshot::channel();
        let observed = transfers.clone();
        tasks.push(tokio::spawn(write_with_downloader(
            services[index].0.clone(),
            services[index].1.clone(),
            gates[index].clone(),
            input("concept.png"),
            request_control(&limiter, &tokens[index], &shutdown),
            move |_, _| async move {
                observed.fetch_add(1, Ordering::SeqCst);
                downloaded.send(()).unwrap();
                Ok(PNG.to_vec())
            },
        )));
        tokio::time::timeout(Duration::from_secs(5), ready)
            .await
            .unwrap()
            .unwrap();
    }
    let (downloaded, ready) = tokio::sync::oneshot::channel();
    let observed = transfers.clone();
    let mut fifth = Box::pin(write_with_downloader(
        services[4].0.clone(),
        services[4].1.clone(),
        gates[4].clone(),
        input("concept.png"),
        request_control(&limiter, &tokens[4], &shutdown),
        move |_, _| async move {
            observed.fetch_add(1, Ordering::SeqCst);
            downloaded.send(()).unwrap();
            Ok(PNG.to_vec())
        },
    ));
    assert!(poll_once(fifth.as_mut()).is_pending());
    assert_eq!(transfers.load(Ordering::SeqCst), 4);
    tokens[0].cancel();
    assert!(tasks.remove(0).await.unwrap().is_err());
    tasks.push(tokio::spawn(fifth));
    tokio::time::timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(transfers.load(Ordering::SeqCst), 5);
    for token in &tokens {
        token.cancel();
    }
    for task in tasks {
        assert!(
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }
    for (fixture, (workspace, history)) in fixtures.iter().zip(&services) {
        assert_unchanged(fixture, workspace, history);
    }
    drop(guards);
    let result = write_with_downloader(
        services[0].0.clone(),
        services[0].1.clone(),
        gates[0].clone(),
        input("concept.png"),
        request_control(&limiter, &CancellationToken::new(), &shutdown),
        |_, _| async { Ok(PNG.to_vec()) },
    )
    .await
    .unwrap();
    assert!(result.change_id.is_some());
    assert_eq!(
        fs::read(fixtures[0].0.join("project/concept.png")).unwrap(),
        PNG
    );
}

#[tokio::test]
async fn queued_image_cancellation_and_shutdown_never_start_transfer() {
    let fixture = Fixture::new();
    let (workspace, history) = fixture.services();
    for close in [false, true] {
        let limiter = one_image();
        let cancellation = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let held = limiter
            .acquire(&CancellationToken::new(), &CancellationToken::new())
            .await
            .unwrap();
        let mut save = Box::pin(write_with_downloader(
            workspace.clone(),
            history.clone(),
            Arc::new(Mutex::new(())),
            input("concept.png"),
            request_control(&limiter, &cancellation, &shutdown),
            |_, _| async { panic!("cancelled queue entry must not download") },
        ));
        assert!(poll_once(save.as_mut()).is_pending());
        if close {
            shutdown.cancel();
        } else {
            cancellation.cancel();
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(1), save)
                .await
                .unwrap()
                .is_err()
        );
        assert_unchanged(&fixture, &workspace, &history);
        drop(held);
        assert!(
            limiter
                .acquire(&CancellationToken::new(), &CancellationToken::new())
                .await
                .is_ok()
        );
    }
}

#[tokio::test]
async fn active_download_cancellation_shutdown_and_drop_release_capacity() {
    let fixture = Fixture::new();
    let (workspace, history) = fixture.services();
    for mode in 0..3 {
        let limiter = one_image();
        let cancellation = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let (started, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(write_with_downloader(
            workspace.clone(),
            history.clone(),
            Arc::new(Mutex::new(())),
            input("concept.png"),
            request_control(&limiter, &cancellation, &shutdown),
            move |_, token| async move {
                started.send(token).unwrap();
                std::future::pending::<WorkspaceResult<Vec<u8>>>().await
            },
        ));
        let child = tokio::time::timeout(Duration::from_secs(5), ready)
            .await
            .unwrap()
            .unwrap();
        match mode {
            0 => cancellation.cancel(),
            1 => shutdown.cancel(),
            _ => task.abort(),
        }
        let outcome = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap();
        if mode == 2 {
            assert!(outcome.is_err());
        } else {
            assert!(outcome.unwrap().is_err());
        }
        assert!(child.is_cancelled());
        assert_eq!(cancellation.is_cancelled(), mode == 0);
        assert_unchanged(&fixture, &workspace, &history);
        assert!(
            limiter
                .acquire(&CancellationToken::new(), &CancellationToken::new())
                .await
                .is_ok()
        );
    }
}

#[test]
fn queued_preflight_keeps_capacity_until_worker_exits_after_cancel_shutdown_or_drop() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let fixture = Fixture::new();
        let (workspace, history) = fixture.services();
        for mode in 0..3 {
            let (started, ready) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
            });
            ready.await.unwrap();
            let limiter = one_image();
            let cancellation = CancellationToken::new();
            let shutdown = CancellationToken::new();
            let mut save = Box::pin(write_with_downloader(
                workspace.clone(),
                history.clone(),
                Arc::new(Mutex::new(())),
                input("concept.png"),
                request_control(&limiter, &cancellation, &shutdown),
                |_, _| async { panic!("cancelled preflight must not download") },
            ));
            assert!(poll_once(save.as_mut()).is_pending());
            if mode == 2 {
                drop(save);
            } else {
                if mode == 0 {
                    cancellation.cancel();
                } else {
                    shutdown.cancel();
                }
                assert!(
                    tokio::time::timeout(Duration::from_secs(1), save)
                        .await
                        .unwrap()
                        .is_err()
                );
            }
            let next_cancellation = CancellationToken::new();
            let next_shutdown = CancellationToken::new();
            let mut following = Box::pin(limiter.acquire(&next_cancellation, &next_shutdown));
            assert!(poll_once(following.as_mut()).is_pending());
            release.send(()).unwrap();
            let next = tokio::time::timeout(Duration::from_secs(5), following)
                .await
                .unwrap()
                .unwrap();
            blocker.await.unwrap();
            assert_unchanged(&fixture, &workspace, &history);
            drop(next);
        }
    });
}

#[test]
fn queued_commit_checks_cancellation_and_keeps_gate_and_capacity_after_caller_drop() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let fixture = Fixture::new();
        let (workspace, history) = fixture.services();
        for mode in 0..3 {
            let limiter = one_image();
            let cancellation = CancellationToken::new();
            let shutdown = CancellationToken::new();
            let gate = Arc::new(Mutex::new(()));
            let (downloaded, ready) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let save = tokio::spawn(write_with_downloader(
                workspace.clone(),
                history.clone(),
                gate.clone(),
                input("concept.png"),
                request_control(&limiter, &cancellation, &shutdown),
                move |_, _| async move {
                    let (started, ready) = tokio::sync::oneshot::channel();
                    let blocker = tokio::task::spawn_blocking(move || {
                        started.send(()).unwrap();
                        wait.recv_timeout(Duration::from_secs(5)).unwrap();
                    });
                    ready.await.unwrap();
                    downloaded.send(blocker).unwrap();
                    Ok(PNG.to_vec())
                },
            ));
            let blocker = tokio::time::timeout(Duration::from_secs(5), ready)
                .await
                .unwrap()
                .unwrap();
            assert!(gate.try_lock().is_err());
            match mode {
                0 => cancellation.cancel(),
                1 => shutdown.cancel(),
                _ => {
                    save.abort();
                    // Awaiting the aborted task below also proves its drop
                    // guard ran before the queued blocking worker is released.
                }
            }
            let mut save = Some(save);
            if mode == 2 {
                assert!(save.take().unwrap().await.is_err());
            }
            let next_cancellation = CancellationToken::new();
            let next_shutdown = CancellationToken::new();
            let mut following = Box::pin(limiter.acquire(&next_cancellation, &next_shutdown));
            assert!(poll_once(following.as_mut()).is_pending());
            assert!(gate.try_lock().is_err());
            release.send(()).unwrap();
            let next = tokio::time::timeout(Duration::from_secs(5), following)
                .await
                .unwrap()
                .unwrap();
            blocker.await.unwrap();
            if let Some(save) = save {
                assert!(save.await.unwrap().is_err());
            }
            assert!(gate.try_lock().is_ok());
            assert_unchanged(&fixture, &workspace, &history);
            drop(next);
        }
    });
}
