use crate::handler::log_server_phase;
use crate::image_download::download_image;
use crate::image_limiter::{ImageWriteLimiter, cancelled};
use forgemcp_history::ProjectHistory;
use forgemcp_workspace::{
    ImageFileInput, SafeFs, WorkspaceError, WorkspaceResult, WriteImageInput,
};
use schemars::JsonSchema;
use serde::Serialize;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImageWriteReceipt {
    path: String,
    bytes: usize,
    created: bool,
    revision: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    change_id: Option<String>,
    timings: ImageWriteTimings,
}

#[derive(Default, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImageWriteTimings {
    preflight_ms: u64,
    download_ms: u64,
    lock_wait_ms: u64,
    mutation_ms: u64,
    total_ms: u64,
}

pub(crate) async fn execute_image_write(
    workspace: Arc<SafeFs>,
    history: Arc<ProjectHistory>,
    gate: Arc<Mutex<()>>,
    input: WriteImageInput,
    cancellation: CancellationToken,
    shutdown: CancellationToken,
) -> WorkspaceResult<ImageWriteReceipt> {
    write_with_downloader(
        workspace,
        history,
        gate,
        input,
        ImageWriteControl {
            limiter: ImageWriteLimiter::shared(),
            cancellation,
            shutdown,
        },
        |file, token| async move { download_image(&file, token).await },
    )
    .await
}

struct ImageWriteControl {
    limiter: ImageWriteLimiter,
    cancellation: CancellationToken,
    shutdown: CancellationToken,
}

// Dependency injection exercises transfer failures and concurrent destination
// changes without weakening the production downloader's HTTPS/public-IP policy.
async fn write_with_downloader<D, F>(
    workspace: Arc<SafeFs>,
    history: Arc<ProjectHistory>,
    gate: Arc<Mutex<()>>,
    input: WriteImageInput,
    control: ImageWriteControl,
    downloader: D,
) -> WorkspaceResult<ImageWriteReceipt>
where
    D: FnOnce(ImageFileInput, CancellationToken) -> F,
    F: Future<Output = WorkspaceResult<Vec<u8>>>,
{
    let started = Instant::now();
    let mut timings = ImageWriteTimings::default();
    let cancellation = control.cancellation.child_token();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let shutdown = control.shutdown;
    let admission_started = Instant::now();
    let permit = control.limiter.acquire(&cancellation, &shutdown).await?;
    log_server_phase("image-admission-wait", admission_started);
    let WriteImageInput {
        path,
        file,
        expected_revision,
        reason,
    } = input;
    permit.check()?;

    let preflight_started = Instant::now();
    let preflight_workspace = workspace.clone();
    let preflight_path = path.clone();
    let preflight_revision = expected_revision.clone();
    let preflight = tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(cancelled()),
        () = shutdown.cancelled() => Err(cancelled()),
        result = permit.run_blocking(move || {
            preflight_workspace.preflight_image_write(&preflight_path, preflight_revision.as_deref())
        }) => result,
    };
    timings.preflight_ms = elapsed_ms(preflight_started);
    log_server_phase("image-preflight", preflight_started);
    preflight?;
    permit.check()?;

    let download_started = Instant::now();
    let downloaded = tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(cancelled()),
        () = shutdown.cancelled() => Err(cancelled()),
        result = downloader(file, cancellation.clone()) => result,
    };
    timings.download_ms = elapsed_ms(download_started);
    log_server_phase("image-download", download_started);
    let data = downloaded?;

    let lock_started = Instant::now();
    let guard = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(cancelled()),
        () = shutdown.cancelled() => return Err(cancelled()),
        result = tokio::time::timeout(LOCK_WAIT_TIMEOUT, gate.lock_owned()) => {
            result.map_err(|_| WorkspaceError::denied(
                "Image save waited 30 seconds for the project mutation lock; no image was written.",
            ))?
        }
    };
    timings.lock_wait_ms = elapsed_ms(lock_started);
    log_server_phase("image-lock-wait", lock_started);
    permit.check()?;

    let mutation_started = Instant::now();
    let recorded = permit
        .run_blocking(move || {
            // Keep the gate owned by the transaction even if the requesting future
            // is dropped. Do not cancel halfway through a filesystem/audit commit.
            let _guard = guard;
            history
                .record_change_with_snapshots(
                    &workspace,
                    "write_project_image",
                    std::slice::from_ref(&path),
                    reason.as_deref(),
                    |_| {
                        workspace.write_image_file_recorded(
                            &path,
                            &data,
                            expected_revision.as_deref(),
                        )
                    },
                )
                .map_err(|error| WorkspaceError::denied(error.message()))
        })
        .await;
    timings.mutation_ms = elapsed_ms(mutation_started);
    log_server_phase("image-mutation", mutation_started);
    let recorded = recorded?;
    timings.total_ms = elapsed_ms(started);
    log_server_phase("image-total", started);
    Ok(ImageWriteReceipt {
        path: recorded.result.path,
        bytes: recorded.result.bytes,
        created: recorded.result.created,
        revision: recorded.result.revision,
        change_id: recorded.change.map(|change| change.id),
        timings,
    })
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "image_write_admission_tests.rs"]
mod admission_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use uuid::Uuid;

    pub(super) const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 96, 100, 98, 6, 0,
        0, 14, 0, 7, 215, 111, 228, 120, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    pub(super) struct Fixture(pub(super) PathBuf);

    impl Fixture {
        pub(super) fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("forgemcp-image-write-{}", Uuid::new_v4()));
            fs::create_dir_all(root.join("project")).unwrap();
            fs::create_dir_all(root.join("state")).unwrap();
            Self(fs::canonicalize(root).unwrap())
        }

        pub(super) fn services(&self) -> (Arc<SafeFs>, Arc<ProjectHistory>) {
            let workspace = Arc::new(SafeFs::open(self.0.join("project")).unwrap());
            let history =
                Arc::new(ProjectHistory::open(&workspace, &self.0.join("state")).unwrap());
            (workspace, history)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            assert_eq!(fs::canonicalize(&self.0).unwrap(), self.0);
            assert_eq!(
                self.0.parent(),
                Some(fs::canonicalize(std::env::temp_dir()).unwrap().as_path())
            );
            assert!(
                self.0
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("forgemcp-image-write-")
            );
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    pub(super) fn input(path: &str) -> WriteImageInput {
        WriteImageInput {
            path: path.to_owned(),
            file: ImageFileInput {
                download_url: "https://files.example.com/image?signature=do-not-record".to_owned(),
                file_id: "file-test".to_owned(),
                mime_type: String::new(),
                file_name: "untrusted-name.png".to_owned(),
            },
            expected_revision: None,
            reason: Some("image write regression".to_owned()),
        }
    }

    fn control(cancellation: CancellationToken) -> ImageWriteControl {
        ImageWriteControl {
            limiter: ImageWriteLimiter::default(),
            cancellation,
            shutdown: CancellationToken::new(),
        }
    }

    #[tokio::test]
    async fn stores_original_bytes_and_returns_timing_schema_without_file_secrets() {
        let fixture = Fixture::new();
        let (workspace, history) = fixture.services();
        let result = write_with_downloader(
            workspace.clone(),
            history.clone(),
            Arc::new(Mutex::new(())),
            input("concept.png"),
            control(CancellationToken::new()),
            |_, _| async { Ok(PNG.to_vec()) },
        )
        .await
        .unwrap();
        assert_eq!(
            fs::read(fixture.0.join("project/concept.png")).unwrap(),
            PNG
        );
        assert_eq!(
            workspace.inspect_image("concept.png").unwrap().revision,
            result.revision
        );
        assert!(result.created);
        assert!(result.change_id.is_some());
        let encoded = serde_json::to_value(&result).unwrap();
        let schema = crate::contract::generated_tool_schemas()
            .remove("write_project_image")
            .unwrap()
            .output_schema;
        assert!(jsonschema::draft202012::is_valid(&schema, &encoded));
        assert!(!encoded.to_string().contains("do-not-record"));
        assert_eq!(history.list_changes(&workspace, 10).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn rejects_unsafe_or_missing_parent_destinations_before_transfer() {
        let fixture = Fixture::new();
        let (workspace, history) = fixture.services();
        for path in [
            "../outside.png",
            ".git/pixel.png",
            "missing/pixel.png",
            "pixel.txt",
            ".",
        ] {
            let result = write_with_downloader(
                workspace.clone(),
                history.clone(),
                Arc::new(Mutex::new(())),
                input(path),
                control(CancellationToken::new()),
                |_, _| async { panic!("preflight must reject before downloading") },
            )
            .await;
            assert!(result.is_err());
        }
        assert!(history.list_changes(&workspace, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_or_invalid_download_leaves_no_image_or_audit_change() {
        let fixture = Fixture::new();
        let (workspace, history) = fixture.services();
        for body in [
            Err(WorkspaceError::denied("transfer failed")),
            Ok(b"not an image".to_vec()),
            // Valid signature, IHDR, CRCs and IEND, but no compressed pixels.
            Ok([&PNG[..33], &PNG[PNG.len() - 12..]].concat()),
        ] {
            let result = write_with_downloader(
                workspace.clone(),
                history.clone(),
                Arc::new(Mutex::new(())),
                input("concept.png"),
                control(CancellationToken::new()),
                |_, _| async move { body },
            )
            .await;
            assert!(result.is_err());
            assert!(!fixture.0.join("project/concept.png").exists());
        }
        assert!(history.list_changes(&workspace, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn invalid_image_replacement_preserves_original_file_and_history() {
        let fixture = Fixture::new();
        let (workspace, history) = fixture.services();
        let target = fixture.0.join("project/concept.png");
        fs::write(&target, PNG).unwrap();
        let mut request = input("concept.png");
        request.expected_revision = Some(workspace.inspect_image("concept.png").unwrap().revision);
        let result = write_with_downloader(
            workspace.clone(),
            history.clone(),
            Arc::new(Mutex::new(())),
            request,
            control(CancellationToken::new()),
            |_, _| async { Ok([&PNG[..33], &PNG[PNG.len() - 12..]].concat()) },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(fs::read(target).unwrap(), PNG);
        assert!(history.list_changes(&workspace, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn destination_created_during_download_is_not_overwritten_and_gate_is_free_during_transfer()
     {
        let fixture = Fixture::new();
        let (workspace, history) = fixture.services();
        let gate = Arc::new(Mutex::new(()));
        let download_gate = gate.clone();
        let target = fixture.0.join("project/concept.png");
        let target_for_download = target.clone();
        let result = write_with_downloader(
            workspace.clone(),
            history.clone(),
            gate,
            input("concept.png"),
            control(CancellationToken::new()),
            move |_, _| async move {
                let _guard = download_gate
                    .try_lock()
                    .expect("transfer must not hold mutation gate");
                fs::write(target_for_download, PNG).unwrap();
                Ok(PNG.to_vec())
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(fs::read(target).unwrap(), PNG);
        assert!(history.list_changes(&workspace, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancellation_after_download_does_not_mutate() {
        let fixture = Fixture::new();
        let (workspace, history) = fixture.services();
        let result = write_with_downloader(
            workspace.clone(),
            history.clone(),
            Arc::new(Mutex::new(())),
            input("concept.png"),
            control(CancellationToken::new()),
            |_, token| async move {
                token.cancel();
                Ok(PNG.to_vec())
            },
        )
        .await;
        assert!(result.is_err());
        assert!(!fixture.0.join("project/concept.png").exists());
        assert!(history.list_changes(&workspace, 10).unwrap().is_empty());
    }
}
