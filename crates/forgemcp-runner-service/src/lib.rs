#![forbid(unsafe_code)]

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
#[cfg(unix)]
use forgemcp_platform::current_user_id;
use forgemcp_platform::{
    FileIdentity, file_identity, open_directory_no_follow, read_private_token_file,
};
use forgemcp_runner::{
    ContainerConfiguration, ContainerRunner, IsolatedRunner, MAX_REMOTE_RUNNER_REQUEST_BYTES,
    MAX_REMOTE_RUNNER_RESPONSE_BYTES, REMOTE_RUNNER_PROTOCOL_VERSION, RemoteExecutionRequest,
    RemoteExecutionResponse, RemoteNetwork, RemoteServiceDescription, RunnerError, RunnerResult,
    decode_remote_cancel, decode_remote_request, extract_workspace_bundle,
};
use forgemcp_workspace::SafeFs;
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, Semaphore, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MAX_SERVICE_CONCURRENCY: usize = 2;
const CANCEL_TOMBSTONE_TTL: Duration = Duration::from_secs(60);
const MAX_CANCEL_TOMBSTONES: usize = 1000;

#[derive(Clone)]
pub struct RunnerServiceConfiguration {
    pub exchange_root: PathBuf,
    pub service_private_root: PathBuf,
    pub token: String,
    pub runner: Arc<dyn IsolatedRunner>,
    pub host: IpAddr,
    pub port: u16,
}

struct DirectoryPin {
    path: PathBuf,
    identity: FileIdentity,
    _handle: File,
    private: bool,
}

impl DirectoryPin {
    fn open(path: &Path, private: bool, label: &str) -> RunnerResult<Self> {
        validate_absolute(path, label)?;
        let handle = open_directory_no_follow(path)
            .map_err(|_| RunnerError::denied(format!("{label} is unavailable or not trusted.")))?;
        let metadata = handle
            .metadata()
            .map_err(|_| RunnerError::denied(format!("{label} is unavailable or not trusted.")))?;
        let identity = file_identity(&handle)
            .map_err(|_| RunnerError::denied(format!("{label} identity is unavailable.")))?;
        if !metadata.is_dir() || identity.reparse_point {
            return Err(RunnerError::denied(format!(
                "{label} must be a real directory."
            )));
        }
        assert_canonical(path, label)?;
        assert_directory_mode(path, private, label)?;
        Ok(Self {
            path: path.to_path_buf(),
            identity,
            _handle: handle,
            private,
        })
    }

    fn verify(&self, label: &str) -> RunnerResult<()> {
        let current = open_directory_no_follow(&self.path)
            .map_err(|_| RunnerError::denied(format!("{label} is unavailable or not trusted.")))?;
        let metadata = current
            .metadata()
            .map_err(|_| RunnerError::denied(format!("{label} is unavailable or not trusted.")))?;
        let identity = file_identity(&current)
            .map_err(|_| RunnerError::denied(format!("{label} identity is unavailable.")))?;
        if !metadata.is_dir()
            || identity.reparse_point
            || identity.device != self.identity.device
            || identity.file != self.identity.file
        {
            return Err(RunnerError::denied(format!(
                "{label} identity changed; service is disabled."
            )));
        }
        assert_directory_mode(&self.path, self.private, label)
    }
}

#[derive(Clone)]
struct JobRecord {
    cancellation: CancellationToken,
    completion: watch::Receiver<Option<bool>>,
}

struct JobRegistry {
    active: HashMap<Uuid, JobRecord>,
    cancelled: HashMap<Uuid, Instant>,
    completed: HashMap<Uuid, (bool, Instant)>,
    closing: bool,
}

struct ServiceState {
    exchange: DirectoryPin,
    private: DirectoryPin,
    token_digest: [u8; 32],
    runner: Arc<dyn IsolatedRunner>,
    description: RemoteServiceDescription,
    jobs: Mutex<JobRegistry>,
    slots: Arc<Semaphore>,
    shutdown: CancellationToken,
}

pub struct RunningRunnerService {
    pub origin: String,
    state: Arc<ServiceState>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl RunningRunnerService {
    pub async fn close(mut self) -> RunnerResult<()> {
        self.state.close().await?;
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.server
            .await
            .map_err(|_| RunnerError::denied("Runner service stopped unexpectedly."))?
            .map_err(|_| RunnerError::denied("Runner service could not shut down."))
    }
}

impl ServiceState {
    fn verify_roots(&self) -> RunnerResult<()> {
        self.exchange.verify("Runner exchange root")?;
        self.private.verify("Runner service-private root")
    }

    async fn close(&self) -> RunnerResult<()> {
        self.shutdown.cancel();
        let completions = {
            let mut registry = self.jobs.lock().await;
            registry.closing = true;
            registry
                .active
                .values()
                .map(|record| {
                    record.cancellation.cancel();
                    record.completion.clone()
                })
                .collect::<Vec<_>>()
        };
        let mut cleanup_ok = true;
        for mut completion in completions {
            while completion.borrow().is_none() {
                if completion.changed().await.is_err() {
                    cleanup_ok = false;
                    break;
                }
            }
            cleanup_ok &= completion.borrow().unwrap_or(false);
        }
        if cleanup_ok {
            Ok(())
        } else {
            Err(RunnerError::denied(
                "One or more runner-service tasks did not shut down safely.",
            ))
        }
    }
}

pub async fn start_runner_service(
    configuration: RunnerServiceConfiguration,
) -> RunnerResult<RunningRunnerService> {
    if !configuration.host.is_loopback() {
        return Err(RunnerError::denied(
            "Runner service must bind to a loopback address.",
        ));
    }
    validate_token(&configuration.token)?;
    if paths_overlap(
        &configuration.exchange_root,
        &configuration.service_private_root,
    ) {
        return Err(RunnerError::denied(
            "Runner exchange and service-private roots must not overlap.",
        ));
    }
    let exchange = DirectoryPin::open(&configuration.exchange_root, false, "Runner exchange root")?;
    let private = DirectoryPin::open(
        &configuration.service_private_root,
        true,
        "Runner service-private root",
    )?;
    let description = service_description(&configuration.runner)?;
    let state = Arc::new(ServiceState {
        exchange,
        private,
        token_digest: Sha256::digest(configuration.token.as_bytes()).into(),
        runner: configuration.runner,
        description,
        jobs: Mutex::new(JobRegistry {
            active: HashMap::new(),
            cancelled: HashMap::new(),
            completed: HashMap::new(),
            closing: false,
        }),
        slots: Arc::new(Semaphore::new(MAX_SERVICE_CONCURRENCY)),
        shutdown: CancellationToken::new(),
    });
    let router = service_router(state.clone());
    let listener =
        tokio::net::TcpListener::bind(SocketAddr::new(configuration.host, configuration.port))
            .await
            .map_err(|_| RunnerError::denied("Runner service listener could not start."))?;
    let address = listener
        .local_addr()
        .map_err(|_| RunnerError::denied("Runner service address is unavailable."))?;
    let origin = if address.is_ipv6() {
        format!("http://[{}]:{}", address.ip(), address.port())
    } else {
        format!("http://{address}")
    };
    let (shutdown, shutdown_receiver) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async {
                let _ = shutdown_receiver.await;
            })
            .await
    });
    Ok(RunningRunnerService {
        origin,
        state,
        shutdown: Some(shutdown),
        server,
    })
}

fn service_router(state: Arc<ServiceState>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v2/describe", get(describe))
        .route("/v2/execute", post(execute))
        .route("/v2/cancel", post(cancel))
        .fallback(not_found)
        .layer(axum::extract::DefaultBodyLimit::max(
            MAX_REMOTE_RUNNER_REQUEST_BYTES,
        ))
        .with_state(state)
}

async fn health(OriginalUri(uri): OriginalUri) -> Response {
    if uri.query().is_some() {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    }
    json_response(StatusCode::OK, &json!({ "ok": true }))
}

async fn describe(
    State(state): State<Arc<ServiceState>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    if uri.query().is_some() {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    }
    if let Some(response) = authorize(&state, &headers) {
        return response;
    }
    if state.verify_roots().is_err() {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "unavailable");
    }
    json_response(StatusCode::OK, &state.description)
}

async fn execute(
    State(state): State<Arc<ServiceState>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if uri.query().is_some() {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    }
    if let Some(response) = authorize(&state, &headers) {
        return response;
    }
    if !is_json_content_type(&headers) {
        return error_response(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_content_type");
    }
    let request = match decode_remote_request(&body) {
        Ok(request) => request,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    let workspace_id = match Uuid::parse_str(request.workspace_id()) {
        Ok(value) => value,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    let permit = match state.slots.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => return error_response(StatusCode::TOO_MANY_REQUESTS, "concurrency_limit"),
    };
    let (completion_sender, completion) = watch::channel(None);
    let cancellation = state.shutdown.child_token();
    {
        let mut registry = state.jobs.lock().await;
        prune_registry(&mut registry);
        if registry.closing {
            return error_response(StatusCode::SERVICE_UNAVAILABLE, "shutting_down");
        }
        if registry.cancelled.contains_key(&workspace_id) {
            return error_response(StatusCode::CONFLICT, "cancelled");
        }
        if registry.active.contains_key(&workspace_id) {
            return error_response(StatusCode::CONFLICT, "workspace_busy");
        }
        registry.active.insert(
            workspace_id,
            JobRecord {
                cancellation: cancellation.clone(),
                completion: completion.clone(),
            },
        );
    }
    let (result_sender, result_receiver) = tokio::sync::oneshot::channel();
    let task_state = state.clone();
    tokio::spawn(async move {
        let _permit = permit;
        let result = process_execution(task_state.clone(), request, cancellation).await;
        let cleanup_confirmed = result.cleanup_confirmed;
        {
            let mut registry = task_state.jobs.lock().await;
            registry.active.remove(&workspace_id);
            registry.completed.insert(
                workspace_id,
                (cleanup_confirmed, Instant::now() + CANCEL_TOMBSTONE_TTL),
            );
            prune_registry(&mut registry);
        }
        let _ = completion_sender.send(Some(cleanup_confirmed));
        let _ = result_sender.send(result);
    });
    match result_receiver.await {
        Ok(result) => result.response,
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "execution_failed"),
    }
}

async fn cancel(
    State(state): State<Arc<ServiceState>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if uri.query().is_some() {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    }
    if let Some(response) = authorize(&state, &headers) {
        return response;
    }
    if !is_json_content_type(&headers) {
        return error_response(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_content_type");
    }
    let request = match decode_remote_cancel(&body) {
        Ok(request) => request,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    let workspace_id = match Uuid::parse_str(&request.workspace_id) {
        Ok(value) => value,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_request"),
    };
    let (record, completed) = {
        let mut registry = state.jobs.lock().await;
        prune_registry(&mut registry);
        registry
            .cancelled
            .insert(workspace_id, Instant::now() + CANCEL_TOMBSTONE_TTL);
        (
            registry.active.get(&workspace_id).cloned(),
            registry.completed.get(&workspace_id).map(|value| value.0),
        )
    };
    let cancelled = record.is_some();
    let cleanup_confirmed = if let Some(mut record) = record {
        record.cancellation.cancel();
        while record.completion.borrow().is_none() {
            if record.completion.changed().await.is_err() {
                return error_response(StatusCode::SERVICE_UNAVAILABLE, "cleanup_unconfirmed");
            }
        }
        record.completion.borrow().unwrap_or(false)
    } else {
        completed.unwrap_or(true)
    };
    if !cleanup_confirmed {
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "cleanup_unconfirmed");
    }
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "cancelled": cancelled }),
    )
}

async fn not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, "not_found")
}

struct ExecutionOutcome {
    response: Response,
    cleanup_confirmed: bool,
}

async fn process_execution(
    state: Arc<ServiceState>,
    request: RemoteExecutionRequest,
    cancellation: CancellationToken,
) -> ExecutionOutcome {
    let workspace_id = match Uuid::parse_str(request.workspace_id()) {
        Ok(value) => value,
        Err(_) => {
            return ExecutionOutcome {
                response: error_response(StatusCode::BAD_REQUEST, "invalid_request"),
                cleanup_confirmed: true,
            };
        }
    };
    let workspace_path = state.private.path.join(workspace_id.to_string());
    let bundle_path = state.exchange.path.join(format!("{workspace_id}.bundle"));
    let mut cleanup_confirmed = true;
    let mut runner_invoked = false;
    let operation = async {
        state.verify_roots()?;
        extract_workspace_bundle(&bundle_path, &workspace_path, true)?;
        state.verify_roots()?;
        let workspace = Arc::new(
            SafeFs::open(&workspace_path).map_err(|error| RunnerError::denied(error.message()))?,
        );
        if cancellation.is_cancelled() {
            return Err(RunnerError::cancelled());
        }
        let response = match request {
            RemoteExecutionRequest::GitStatus { .. } => {
                runner_invoked = true;
                RemoteExecutionResponse::GitStatus(
                    state
                        .runner
                        .git_status(workspace.clone(), cancellation.clone())
                        .await?,
                )
            }
            RemoteExecutionRequest::GitDiff {
                staged,
                relative_path,
                ..
            } => {
                runner_invoked = true;
                RemoteExecutionResponse::GitDiff(
                    state
                        .runner
                        .git_diff(
                            workspace.clone(),
                            relative_path.as_deref(),
                            staged,
                            cancellation.clone(),
                        )
                        .await?,
                )
            }
        };
        workspace
            .verify_root_identity()
            .map_err(|error| RunnerError::denied(error.message()))?;
        state.verify_roots()?;
        Ok(response)
    }
    .await;

    if let Err(error) = &operation
        && runner_invoked
        && !error.is_cancelled()
    {
        cleanup_confirmed = false;
    }
    if workspace_path.exists() && remove_private_workspace(&state, &workspace_path).is_err() {
        cleanup_confirmed = false;
    }
    let response = match operation {
        Ok(value) if cleanup_confirmed => json_response(StatusCode::OK, &value),
        Ok(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "private_cleanup_failed"),
        Err(error) if error.is_cancelled() && cleanup_confirmed => {
            error_response(StatusCode::CONFLICT, "cancelled")
        }
        Err(_) if !cleanup_confirmed => {
            error_response(StatusCode::SERVICE_UNAVAILABLE, "cleanup_unconfirmed")
        }
        Err(_) => error_response(StatusCode::UNPROCESSABLE_ENTITY, "execution_failed"),
    };
    ExecutionOutcome {
        response,
        cleanup_confirmed,
    }
}

fn remove_private_workspace(state: &ServiceState, workspace: &Path) -> RunnerResult<()> {
    state.private.verify("Runner service-private root")?;
    let name = workspace
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| RunnerError::denied("Private runner workspace name is invalid."))?;
    let quarantine = state.private.path.join(format!(".cleanup-{name}"));
    fs::rename(workspace, &quarantine)
        .map_err(|_| RunnerError::denied("Private runner workspace could not be quarantined."))?;
    state.private.verify("Runner service-private root")?;
    remove_link_free_private_tree(&quarantine)
}

fn remove_link_free_private_tree(root: &Path) -> RunnerResult<()> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let metadata = fs::symlink_metadata(&directory)
            .map_err(|_| RunnerError::denied("Private runner cleanup target is unavailable."))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(RunnerError::denied(
                "Private runner cleanup target changed; cleanup was refused.",
            ));
        }
        make_private_directory(&directory)?;
        for entry in fs::read_dir(&directory).map_err(|_| {
            RunnerError::denied("Private runner cleanup could not list a directory.")
        })? {
            let path = entry
                .map_err(|_| RunnerError::denied("Private runner cleanup entry is unavailable."))?
                .path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|_| RunnerError::denied("Private runner cleanup entry is unavailable."))?;
            if metadata.file_type().is_symlink() {
                return Err(RunnerError::denied(
                    "Private runner cleanup refuses links and junctions.",
                ));
            }
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() {
                let file = forgemcp_platform::open_read_no_follow(&path).map_err(|_| {
                    RunnerError::denied("Private runner cleanup file is unavailable.")
                })?;
                if file_identity(&file)
                    .map_err(|_| {
                        RunnerError::denied("Private runner cleanup identity is unavailable.")
                    })?
                    .links
                    != 1
                {
                    return Err(RunnerError::denied(
                        "Private runner cleanup refuses hard-linked files.",
                    ));
                }
                make_private_file(&path)?;
            } else {
                return Err(RunnerError::denied(
                    "Private runner cleanup refuses unsupported entries.",
                ));
            }
        }
    }
    fs::remove_dir_all(root)
        .map_err(|_| RunnerError::denied("Private runner workspace could not be cleaned safely."))
}

fn service_description(runner: &Arc<dyn IsolatedRunner>) -> RunnerResult<RemoteServiceDescription> {
    let description = runner.describe();
    if description.kind != "container" {
        return Err(RunnerError::denied(
            "Runner service accepts only a local container runner.",
        ));
    }
    let mut digest = Sha256::new();
    digest.update(format!(
        "remote-protocol={REMOTE_RUNNER_PROTOCOL_VERSION}\0"
    ));
    digest.update(description.revision_salt.as_bytes());
    let service = RemoteServiceDescription {
        protocol_version: REMOTE_RUNNER_PROTOCOL_VERSION.to_owned(),
        available: description.available,
        engine: match description.engine.as_str() {
            "docker" => forgemcp_runner::RemoteEngine::Docker,
            "podman" => forgemcp_runner::RemoteEngine::Podman,
            _ => return Err(RunnerError::denied("Runner service engine is invalid.")),
        },
        network: if description.network == "none" {
            RemoteNetwork::None
        } else {
            RemoteNetwork::RegistryProxy
        },
        configured_images: description.configured_images,
        limits: description.limits,
        revision_salt: format!("remote-runner-sha256:{}", hex::encode(digest.finalize())),
    };
    service.validate()?;
    Ok(service)
}

fn authorize(state: &ServiceState, headers: &HeaderMap) -> Option<Response> {
    if headers.contains_key("origin") {
        return Some(error_response(StatusCode::FORBIDDEN, "origin_forbidden"));
    }
    let candidate = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .filter(|value| value.len() <= 4096 && !value.contains(['\0', '\r', '\n']));
    let accepted = candidate.is_some_and(|candidate| {
        let digest: [u8; 32] = Sha256::digest(candidate.as_bytes()).into();
        bool::from(digest.ct_eq(&state.token_digest))
    });
    if accepted {
        None
    } else {
        let mut response = error_response(StatusCode::UNAUTHORIZED, "unauthorized");
        response
            .headers_mut()
            .insert("www-authenticate", HeaderValue::from_static("Bearer"));
        Some(response)
    }
}

fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
}

fn json_response(status: StatusCode, value: &impl Serialize) -> Response {
    let body = match serde_json::to_vec(value) {
        Ok(body) if body.len() <= MAX_REMOTE_RUNNER_RESPONSE_BYTES => body,
        _ => return error_response(StatusCode::BAD_GATEWAY, "response_limit"),
    };
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    response
}

fn error_response(status: StatusCode, code: &str) -> Response {
    let body = serde_json::to_vec(&json!({ "error": code }))
        .unwrap_or_else(|_| b"{\"error\":\"response_error\"}".to_vec());
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

fn prune_registry(registry: &mut JobRegistry) {
    let now = Instant::now();
    registry.cancelled.retain(|_, expires| *expires > now);
    registry.completed.retain(|_, (_, expires)| *expires > now);
    while registry.cancelled.len() > MAX_CANCEL_TOMBSTONES {
        let Some(oldest) = registry
            .cancelled
            .iter()
            .min_by_key(|(_, expires)| **expires)
            .map(|(id, _)| *id)
        else {
            break;
        };
        registry.cancelled.remove(&oldest);
    }
    while registry.completed.len() > MAX_CANCEL_TOMBSTONES {
        let Some(oldest) = registry
            .completed
            .iter()
            .min_by_key(|(_, (_, expires))| *expires)
            .map(|(id, _)| *id)
        else {
            break;
        };
        registry.completed.remove(&oldest);
    }
}

fn validate_token(token: &str) -> RunnerResult<()> {
    if !(32..=4096).contains(&token.len()) || token.contains(['\0', '\r', '\n']) {
        return Err(RunnerError::denied(
            "Runner service token must contain 32 to 4096 bytes without control lines.",
        ));
    }
    Ok(())
}

fn validate_absolute(path: &Path, label: &str) -> RunnerResult<()> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
        || path
            .as_os_str()
            .to_string_lossy()
            .contains(['\0', '\r', '\n'])
    {
        return Err(RunnerError::denied(format!(
            "{label} must be an absolute normalized path."
        )));
    }
    Ok(())
}

fn assert_canonical(path: &Path, label: &str) -> RunnerResult<()> {
    let canonical = fs::canonicalize(path)
        .map_err(|_| RunnerError::denied(format!("{label} is unavailable.")))?;
    if !paths_equal(&canonical, path) {
        return Err(RunnerError::denied(format!(
            "{label} must not contain links or junctions."
        )));
    }
    Ok(())
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    let left = left.to_string_lossy().replace('\\', "/");
    let right = right.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        left.trim_start_matches("//?/")
            .eq_ignore_ascii_case(right.trim_start_matches("//?/"))
    } else {
        left == right
    }
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    let left = comparable(left);
    let right = comparable(right);
    left == right
        || left.starts_with(&format!("{right}/"))
        || right.starts_with(&format!("{left}/"))
}

fn comparable(path: &Path) -> String {
    let value = path.to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        value.to_ascii_lowercase()
    } else {
        value
    }
}

#[cfg(unix)]
fn assert_directory_mode(path: &Path, private: bool, label: &str) -> RunnerResult<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = fs::symlink_metadata(path)
        .map_err(|_| RunnerError::denied(format!("{label} is unavailable.")))?;
    let forbidden = if private { 0o077 } else { 0o002 };
    if metadata.permissions().mode() & forbidden != 0
        || (private && current_user_id().is_some_and(|uid| uid != u64::from(metadata.uid())))
    {
        return Err(RunnerError::denied(format!(
            "{label} permissions are not private enough."
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn assert_directory_mode(_path: &Path, _private: bool, _label: &str) -> RunnerResult<()> {
    Ok(())
}

#[cfg(unix)]
fn make_private_directory(path: &Path) -> RunnerResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| RunnerError::denied("Private runner directory permissions could not be set."))
}

#[cfg(not(unix))]
fn make_private_directory(_path: &Path) -> RunnerResult<()> {
    Ok(())
}

#[cfg(unix)]
fn make_private_file(path: &Path) -> RunnerResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|_| RunnerError::denied("Private runner file permissions could not be set."))
}

#[cfg(not(unix))]
fn make_private_file(_path: &Path) -> RunnerResult<()> {
    Ok(())
}

pub async fn run_from_environment() -> anyhow::Result<RunningRunnerService> {
    let environment = std::env::vars().collect::<BTreeMap<_, _>>();
    let exchange_root = required_path(&environment, "MCP_RUNNER_SERVICE_EXCHANGE_ROOT")?;
    let state_root = required_path(&environment, "MCP_RUNNER_SERVICE_STATE_ROOT")?;
    let token_file = required_path(&environment, "MCP_RUNNER_SERVICE_TOKEN_FILE")?;
    if paths_overlap(&exchange_root, &state_root)
        || token_file.starts_with(&exchange_root)
        || token_file.starts_with(&state_root)
    {
        anyhow::bail!("Runner service roots and token file must not overlap.");
    }
    if cfg!(windows)
        && environment
            .get("MCP_WINDOWS_ACL_CONFIRMED")
            .map(String::as_str)
            != Some("true")
    {
        anyhow::bail!("Runner service private NTFS ACLs must be explicitly confirmed.");
    }
    let token = read_private_token_file(
        &token_file,
        "Runner service token file",
        environment
            .get("MCP_WINDOWS_ACL_CONFIRMED")
            .map(String::as_str)
            == Some("true"),
    )?;
    let configuration = ContainerConfiguration::from_environment(&state_root, &environment, true)
        .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
    let runner: Arc<dyn IsolatedRunner> = Arc::new(
        ContainerRunner::open(configuration)
            .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?,
    );
    runner
        .verify_available(CancellationToken::new())
        .await
        .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
    let private = state_root.join("remote-intake");
    fs::create_dir(&private).or_else(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            Ok(())
        } else {
            Err(error)
        }
    })?;
    make_private_directory(&private)
        .map_err(|error| anyhow::anyhow!(error.message().to_owned()))?;
    let port = environment
        .get("MCP_RUNNER_SERVICE_PORT")
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("7437")
        .parse::<u16>()
        .map_err(|_| anyhow::anyhow!("MCP_RUNNER_SERVICE_PORT is invalid."))?;
    if port == 0 {
        anyhow::bail!("MCP_RUNNER_SERVICE_PORT is invalid.");
    }
    start_runner_service(RunnerServiceConfiguration {
        exchange_root,
        service_private_root: private,
        token,
        runner,
        host: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port,
    })
    .await
    .map_err(|error| anyhow::anyhow!(error.message().to_owned()))
}

fn required_path(environment: &BTreeMap<String, String>, name: &str) -> anyhow::Result<PathBuf> {
    let value = environment
        .get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{name} is required."))?;
    let path = PathBuf::from(value);
    if !path.is_absolute() {
        anyhow::bail!("{name} must be absolute.");
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_description_is_bound_to_protocol_and_runner_revision() {
        struct Fake;
        impl IsolatedRunner for Fake {
            fn describe(&self) -> forgemcp_runner::RunnerDescription {
                forgemcp_runner::RunnerDescription {
                    kind: "container".to_owned(),
                    engine: "docker".to_owned(),
                    available: true,
                    control_plane: "controller-local".to_owned(),
                    production_separated: false,
                    security_level: "development-container".to_owned(),
                    warning: "test".to_owned(),
                    network: "none".to_owned(),
                    configured_images: vec!["git".to_owned()],
                    limits: forgemcp_runner::RunnerLimits {
                        workspace_bytes: 1024 * 1024 * 1024,
                    },
                    revision_salt: "git=image@sha256:test;protocol=2".to_owned(),
                    manifest_revision: None,
                    identities: None,
                }
            }

            fn verify_available(
                &self,
                _cancellation: CancellationToken,
            ) -> forgemcp_runner::RunnerFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }

            fn git_status(
                &self,
                _workspace: Arc<SafeFs>,
                _cancellation: CancellationToken,
            ) -> forgemcp_runner::RunnerFuture<'_, forgemcp_runner::GitStatusResult> {
                Box::pin(async { Err(RunnerError::denied("not used")) })
            }

            fn git_diff(
                &self,
                _workspace: Arc<SafeFs>,
                _relative_path: Option<&str>,
                _staged: bool,
                _cancellation: CancellationToken,
            ) -> forgemcp_runner::RunnerFuture<'_, forgemcp_runner::CommandResult> {
                Box::pin(async { Err(RunnerError::denied("not used")) })
            }
        }
        let first =
            service_description(&(Arc::new(Fake) as Arc<dyn IsolatedRunner>)).expect("description");
        assert_eq!(first.protocol_version, "2");
        assert!(first.revision_salt.starts_with("remote-runner-sha256:"));
    }
}
