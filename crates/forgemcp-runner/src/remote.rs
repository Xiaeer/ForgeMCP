use crate::{
    CommandResult, GitStatusResult, IsolatedRunner, MAX_REMOTE_RUNNER_REQUEST_BYTES,
    MAX_REMOTE_RUNNER_RESPONSE_BYTES, RemoteCancelRequest, RemoteExecutionRequest,
    RemoteExecutionResponse, RemoteServiceDescription, RunnerDescription, RunnerError,
    RunnerFuture, RunnerResult, WorkspaceBundleIdentity, create_workspace_bundle,
    decode_remote_response, decode_service_description, remove_workspace_bundle,
};
use forgemcp_platform::{FileIdentity, file_identity, open_directory_no_follow};
use forgemcp_workspace::SafeFs;
use std::fs::{self, File};
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

const DESCRIPTION_TIMEOUT: Duration = Duration::from_secs(10);
const CANCELLATION_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug)]
pub struct RemoteRunnerConfiguration {
    pub endpoint: String,
    pub exchange_root: PathBuf,
    pub token: String,
}

struct Endpoint {
    address: SocketAddr,
    host_header: String,
}

struct SharedDirectoryPin {
    path: PathBuf,
    identity: FileIdentity,
    _handle: File,
}

impl SharedDirectoryPin {
    fn open(path: &Path) -> RunnerResult<Self> {
        validate_absolute(path)?;
        let handle = open_directory_no_follow(path).map_err(|_| {
            RunnerError::denied("Remote runner exchange root must be a real directory.")
        })?;
        let metadata = handle.metadata().map_err(|_| {
            RunnerError::denied("Remote runner exchange root could not be inspected.")
        })?;
        let identity = file_identity(&handle).map_err(|_| {
            RunnerError::denied("Remote runner exchange root identity is unavailable.")
        })?;
        if !metadata.is_dir() || identity.reparse_point {
            return Err(RunnerError::denied(
                "Remote runner exchange root must be a real directory.",
            ));
        }
        assert_canonical(path)?;
        assert_not_other_writable(path)?;
        Ok(Self {
            path: path.to_path_buf(),
            identity,
            _handle: handle,
        })
    }

    fn verify(&self) -> RunnerResult<()> {
        let current = open_directory_no_follow(&self.path).map_err(|_| {
            RunnerError::denied("Remote runner exchange root is unavailable or no longer trusted.")
        })?;
        let metadata = current.metadata().map_err(|_| {
            RunnerError::denied("Remote runner exchange root is unavailable or no longer trusted.")
        })?;
        let identity = file_identity(&current).map_err(|_| {
            RunnerError::denied("Remote runner exchange root identity is unavailable.")
        })?;
        if !metadata.is_dir()
            || identity.reparse_point
            || identity.device != self.identity.device
            || identity.file != self.identity.file
        {
            return Err(RunnerError::denied(
                "Remote runner exchange root identity changed; execution is disabled.",
            ));
        }
        assert_not_other_writable(&self.path)
    }
}

pub struct RemoteRunner {
    configuration: RemoteRunnerConfiguration,
    endpoint: Endpoint,
    exchange_pin: SharedDirectoryPin,
    service_description: RemoteServiceDescription,
}

impl RemoteRunner {
    pub async fn connect(configuration: RemoteRunnerConfiguration) -> RunnerResult<Self> {
        validate_token(&configuration.token)?;
        let endpoint = parse_endpoint(&configuration.endpoint)?;
        let exchange_root = normalize_path(&configuration.exchange_root)?;
        let exchange_pin = SharedDirectoryPin::open(&exchange_root)?;
        let body = http_request(
            &endpoint,
            &configuration.token,
            "GET",
            "/v2/describe",
            &[],
            DESCRIPTION_TIMEOUT,
            CancellationToken::new(),
        )
        .await?;
        let service_description = decode_service_description(&body)?;
        Ok(Self {
            configuration: RemoteRunnerConfiguration {
                exchange_root,
                ..configuration
            },
            endpoint,
            exchange_pin,
            service_description,
        })
    }

    pub fn description(&self) -> RunnerDescription {
        RunnerDescription {
            kind: "remote".to_owned(),
            engine: self.service_description.engine.as_str().to_owned(),
            available: self.service_description.available,
            control_plane: "runner-service".to_owned(),
            production_separated: true,
            security_level: "production-separated".to_owned(),
            warning: "Container-engine control is held by the separately authenticated ForgeMCP runner service.".to_owned(),
            network: self.service_description.network.as_str().to_owned(),
            configured_images: self.service_description.configured_images.clone(),
            limits: self.service_description.limits.clone(),
            revision_salt: self.service_description.revision_salt.clone(),
            manifest_revision: None,
            identities: None,
        }
    }

    async fn verify(&self, cancellation: CancellationToken) -> RunnerResult<()> {
        self.exchange_pin.verify()?;
        let body = http_request(
            &self.endpoint,
            &self.configuration.token,
            "GET",
            "/v2/describe",
            &[],
            DESCRIPTION_TIMEOUT,
            cancellation,
        )
        .await?;
        let current = decode_service_description(&body)?;
        let expected = serde_json::to_vec(&self.service_description)
            .map_err(|_| RunnerError::denied("Remote runner description could not be encoded."))?;
        let actual = serde_json::to_vec(&current)
            .map_err(|_| RunnerError::denied("Remote runner description could not be encoded."))?;
        if expected != actual {
            return Err(RunnerError::denied(
                "Remote runner configuration changed; restart ForgeMCP before executing commands.",
            ));
        }
        if !current.available {
            return Err(RunnerError::denied(
                "Remote runner has no configured pinned images.",
            ));
        }
        Ok(())
    }

    async fn cancel_workspace(&self, workspace_id: Uuid) -> RunnerResult<()> {
        let body = serde_json::to_vec(&RemoteCancelRequest {
            workspace_id: workspace_id.to_string(),
        })
        .map_err(|_| RunnerError::denied("Remote cancellation could not be encoded."))?;
        http_request(
            &self.endpoint,
            &self.configuration.token,
            "POST",
            "/v2/cancel",
            &body,
            CANCELLATION_TIMEOUT,
            CancellationToken::new(),
        )
        .await
        .map(|_| ())
    }

    async fn execute_with_snapshot(
        &self,
        workspace: Arc<SafeFs>,
        include_git: bool,
        request: impl FnOnce(String) -> RemoteExecutionRequest,
        timeout_seconds: u64,
        cancellation: CancellationToken,
    ) -> RunnerResult<(String, RemoteExecutionResponse)> {
        if cancellation.is_cancelled() {
            return Err(RunnerError::cancelled());
        }
        self.exchange_pin.verify()?;
        let workspace_id = Uuid::new_v4();
        let bundle = self
            .configuration
            .exchange_root
            .join(format!("{workspace_id}.bundle"));
        let created =
            create_workspace_bundle(workspace.as_ref(), &bundle, include_git, &cancellation)?;
        let snapshot_revision = created.revision;
        let bundle_identity: Option<WorkspaceBundleIdentity> = Some(created.identity);
        let mut safe_to_cleanup = true;
        let outcome = async {
            self.exchange_pin.verify()?;
            if cancellation.is_cancelled() {
                return Err(RunnerError::cancelled());
            }
            let request = request(workspace_id.to_string());
            request.validate()?;
            let body = serde_json::to_vec(&request)
                .map_err(|_| RunnerError::denied("Remote runner request could not be encoded."))?;
            if body.len() > MAX_REMOTE_RUNNER_REQUEST_BYTES {
                return Err(RunnerError::denied(
                    "Remote runner request exceeded the protocol limit.",
                ));
            }
            let transport = http_request(
                &self.endpoint,
                &self.configuration.token,
                "POST",
                "/v2/execute",
                &body,
                Duration::from_secs(timeout_seconds.clamp(1, 300) + 30),
                CancellationToken::new(),
            );
            tokio::pin!(transport);
            let response = tokio::select! {
                result = &mut transport => {
                    match result {
                        Ok(response) => Ok(response),
                        Err(error) => {
                            if self.cancel_workspace(workspace_id).await.is_err() {
                                safe_to_cleanup = false;
                                Err(RunnerError::denied(
                                    "Remote runner transport failed and cleanup could not be confirmed.",
                                ))
                            } else {
                                Err(error)
                            }
                        }
                    }
                },
                () = cancellation.cancelled() => {
                    if self.cancel_workspace(workspace_id).await.is_err() {
                        safe_to_cleanup = false;
                        return Err(RunnerError::denied(
                            "Remote runner cancellation cleanup could not be confirmed.",
                        ));
                    }
                    return Err(RunnerError::cancelled());
                }
            }?;
            let response = decode_remote_response(&response)?;
            Ok((snapshot_revision, response))
        }
        .await;
        if let Some(identity) = bundle_identity.as_ref()
            && safe_to_cleanup
        {
            self.exchange_pin.verify()?;
            remove_workspace_bundle(&bundle, identity)?;
        }
        outcome
    }

    async fn status(
        &self,
        workspace: Arc<SafeFs>,
        cancellation: CancellationToken,
    ) -> RunnerResult<GitStatusResult> {
        let (_, response) = self
            .execute_with_snapshot(
                workspace,
                true,
                |workspace_id| RemoteExecutionRequest::GitStatus { workspace_id },
                30,
                cancellation,
            )
            .await?;
        match response {
            RemoteExecutionResponse::GitStatus(value) => Ok(value),
            _ => Err(RunnerError::denied(
                "Remote runner returned a different Git operation.",
            )),
        }
    }

    async fn diff(
        &self,
        workspace: Arc<SafeFs>,
        relative_path: Option<String>,
        staged: bool,
        cancellation: CancellationToken,
    ) -> RunnerResult<CommandResult> {
        let (_, response) = self
            .execute_with_snapshot(
                workspace,
                true,
                |workspace_id| RemoteExecutionRequest::GitDiff {
                    workspace_id,
                    staged,
                    relative_path,
                },
                30,
                cancellation,
            )
            .await?;
        match response {
            RemoteExecutionResponse::GitDiff(value) => Ok(value),
            _ => Err(RunnerError::denied(
                "Remote runner returned a different Git operation.",
            )),
        }
    }
}

impl IsolatedRunner for RemoteRunner {
    fn describe(&self) -> RunnerDescription {
        self.description()
    }

    fn verify_available(&self, cancellation: CancellationToken) -> RunnerFuture<'_, ()> {
        Box::pin(self.verify(cancellation))
    }

    fn git_status(
        &self,
        workspace: Arc<SafeFs>,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitStatusResult> {
        Box::pin(self.status(workspace, cancellation))
    }

    fn git_diff(
        &self,
        workspace: Arc<SafeFs>,
        relative_path: Option<&str>,
        staged: bool,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, CommandResult> {
        Box::pin(self.diff(
            workspace,
            relative_path.map(str::to_owned),
            staged,
            cancellation,
        ))
    }
}

async fn http_request(
    endpoint: &Endpoint,
    token: &str,
    method: &str,
    path: &str,
    body: &[u8],
    timeout: Duration,
    cancellation: CancellationToken,
) -> RunnerResult<Vec<u8>> {
    if body.len() > MAX_REMOTE_RUNNER_REQUEST_BYTES {
        return Err(RunnerError::denied(
            "Remote runner request exceeded the protocol limit.",
        ));
    }
    let operation = async {
        let mut stream = TcpStream::connect(endpoint.address)
            .await
            .map_err(|_| RunnerError::denied("Remote runner service is unavailable."))?;
        let headers = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            endpoint.host_header,
            body.len()
        );
        stream
            .write_all(headers.as_bytes())
            .await
            .map_err(|_| RunnerError::denied("Remote runner request could not be sent."))?;
        if !body.is_empty() {
            stream
                .write_all(body)
                .await
                .map_err(|_| RunnerError::denied("Remote runner request could not be sent."))?;
        }
        read_http_response(&mut stream).await
    };
    tokio::select! {
        result = tokio::time::timeout(timeout, operation) => {
            result.map_err(|_| RunnerError::denied("Remote runner request timed out."))?
        }
        () = cancellation.cancelled() => Err(RunnerError::cancelled()),
    }
}

async fn read_http_response(stream: &mut TcpStream) -> RunnerResult<Vec<u8>> {
    let mut received = Vec::new();
    let header_end = loop {
        if received.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(RunnerError::denied(
                "Remote runner response headers exceeded the protocol limit.",
            ));
        }
        let mut buffer = [0u8; 2048];
        let read = stream
            .read(&mut buffer)
            .await
            .map_err(|_| RunnerError::denied("Remote runner response could not be read."))?;
        if read == 0 {
            return Err(RunnerError::denied(
                "Remote runner returned an incomplete response.",
            ));
        }
        received.extend_from_slice(&buffer[..read]);
        if let Some(index) = received.windows(4).position(|window| window == b"\r\n\r\n") {
            break index + 4;
        }
    };
    let header = std::str::from_utf8(&received[..header_end])
        .map_err(|_| RunnerError::denied("Remote runner returned invalid HTTP headers."))?;
    let mut lines = header.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| RunnerError::denied("Remote runner returned an invalid HTTP status."))?;
    let mut content_length = None;
    let mut content_type = None;
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| RunnerError::denied("Remote runner returned invalid HTTP headers."))?;
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                if content_length.is_some() {
                    return Err(RunnerError::denied(
                        "Remote runner returned duplicate length headers.",
                    ));
                }
                content_length = value.trim().parse::<usize>().ok();
            }
            "content-type" => content_type = Some(value.trim().to_ascii_lowercase()),
            "transfer-encoding" => {
                return Err(RunnerError::denied(
                    "Remote runner response transfer encoding is unsupported.",
                ));
            }
            _ => {}
        }
    }
    let length = content_length
        .filter(|length| *length <= MAX_REMOTE_RUNNER_RESPONSE_BYTES)
        .ok_or_else(|| RunnerError::denied("Remote runner response exceeded its limit."))?;
    if content_type
        .as_deref()
        .is_none_or(|value| !value.starts_with("application/json"))
    {
        return Err(RunnerError::denied("Remote runner response is not JSON."));
    }
    let mut body = received[header_end..].to_vec();
    if body.len() > length {
        return Err(RunnerError::denied(
            "Remote runner response length is invalid.",
        ));
    }
    body.resize(length, 0);
    if received.len() - header_end < length {
        stream
            .read_exact(&mut body[received.len() - header_end..])
            .await
            .map_err(|_| RunnerError::denied("Remote runner response ended unexpectedly."))?;
    }
    if !(200..300).contains(&status) {
        return Err(RunnerError::denied(if status == 429 {
            "Remote runner concurrency limit was reached."
        } else {
            "Remote runner rejected or failed the isolated operation."
        }));
    }
    Ok(body)
}

fn parse_endpoint(value: &str) -> RunnerResult<Endpoint> {
    let url = Url::parse(value)
        .map_err(|_| RunnerError::denied("Remote runner endpoint is not a valid URL."))?;
    if url.scheme() != "http"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        return Err(RunnerError::denied(
            "Remote runner endpoint must be a credential-free loopback HTTP origin.",
        ));
    }
    let address = url
        .host_str()
        .and_then(|host| host.parse::<IpAddr>().ok())
        .filter(IpAddr::is_loopback)
        .map(|address| SocketAddr::new(address, url.port().unwrap_or(80)))
        .ok_or_else(|| {
            RunnerError::denied(
                "Remote runner endpoint must be a credential-free loopback HTTP origin.",
            )
        })?;
    let host_header = if address.is_ipv6() {
        format!("[{}]:{}", address.ip(), address.port())
    } else {
        address.to_string()
    };
    Ok(Endpoint {
        address,
        host_header,
    })
}

fn validate_token(token: &str) -> RunnerResult<()> {
    if !(32..=4096).contains(&token.len()) || token.contains(['\0', '\r', '\n']) {
        return Err(RunnerError::denied(
            "Remote runner token must contain 32 to 4096 bytes without control lines.",
        ));
    }
    Ok(())
}

fn normalize_path(path: &Path) -> RunnerResult<PathBuf> {
    validate_absolute(path)?;
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(RunnerError::denied(
                    "Remote runner exchange root must be normalized.",
                ));
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    Ok(normalized)
}

fn validate_absolute(path: &Path) -> RunnerResult<()> {
    if !path.is_absolute()
        || path
            .as_os_str()
            .to_string_lossy()
            .contains(['\0', '\r', '\n'])
    {
        return Err(RunnerError::denied(
            "Remote runner exchange root must be an absolute path.",
        ));
    }
    Ok(())
}

fn assert_canonical(path: &Path) -> RunnerResult<()> {
    let canonical = fs::canonicalize(path)
        .map_err(|_| RunnerError::denied("Remote runner exchange root is unavailable."))?;
    let left = canonical.to_string_lossy().replace('\\', "/");
    let right = path.to_string_lossy().replace('\\', "/");
    let same = if cfg!(windows) {
        left.trim_start_matches("//?/")
            .eq_ignore_ascii_case(right.trim_start_matches("//?/"))
    } else {
        left == right
    };
    if !same {
        return Err(RunnerError::denied(
            "Remote runner exchange root must not contain links or junctions.",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn assert_not_other_writable(path: &Path) -> RunnerResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = fs::symlink_metadata(path)
        .map_err(|_| RunnerError::denied("Remote runner exchange root is unavailable."))?;
    if metadata.permissions().mode() & 0o002 != 0 {
        return Err(RunnerError::denied(
            "Remote runner exchange root must not be writable by other users.",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn assert_not_other_writable(_path: &Path) -> RunnerResult<()> {
    Ok(())
}
