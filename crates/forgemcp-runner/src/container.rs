use crate::bundle::remove_link_free_tree;
use crate::{
    CommandResult, CommandTerminationReason, GitStatusEntry, GitStatusResult, IsolatedRunner,
    MAX_RUNNER_OUTPUT_BYTES, MAX_RUNNER_TIMEOUT_SECONDS, RemoteEngine, RunnerDescription,
    RunnerError, RunnerFuture, RunnerLimits, RunnerResult,
};
#[cfg(unix)]
use forgemcp_platform::current_user_id;
use forgemcp_platform::{
    FileIdentity, file_identity, open_directory_no_follow, open_read_no_follow,
};
use forgemcp_workspace::SafeFs;
use regex::Regex;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MIN_RUNNER_WORKSPACE_BYTES: u64 = 1024 * 1024;
const MAX_RUNNER_WORKSPACE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const RUNNER_IMAGE_PROTOCOL: &str = "1";
const RUNNER_HOLD_EXECUTABLE: &str = "/forgemcp/hold";
const REDACTED_HOST_PATH: &str = "[redacted-host-path]";

#[derive(Clone, Debug)]
pub struct ContainerConfiguration {
    pub engine: RemoteEngine,
    pub engine_path: Option<PathBuf>,
    pub require_trusted_engine_path: bool,
    pub state_root: PathBuf,
    pub images: BTreeMap<String, String>,
    pub network: String,
    pub limits: RunnerLimits,
}

struct SnapshotCommand {
    key: String,
    executable: String,
    args: Vec<String>,
    working_directory: String,
    display_command: String,
    timeout_seconds: u64,
    include_git: bool,
}

impl ContainerConfiguration {
    pub fn from_environment(
        state_root: &Path,
        environment: &BTreeMap<String, String>,
        require_trusted_engine_path: bool,
    ) -> RunnerResult<Self> {
        validate_absolute_path(state_root, "Runner state root")?;
        let engine = match environment
            .get("MCP_RUNNER_ENGINE")
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .as_deref()
            .unwrap_or("docker")
        {
            "docker" => RemoteEngine::Docker,
            "podman" => RemoteEngine::Podman,
            _ => {
                return Err(RunnerError::denied(
                    "MCP_RUNNER_ENGINE must be docker or podman.",
                ));
            }
        };
        let engine_path = environment
            .get("MCP_RUNNER_ENGINE_PATH")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        if engine_path
            .as_deref()
            .is_some_and(|path| !path.is_absolute())
        {
            return Err(RunnerError::denied(
                "MCP_RUNNER_ENGINE_PATH must be absolute.",
            ));
        }
        if require_trusted_engine_path && engine_path.is_none() {
            return Err(RunnerError::denied(
                "The production runner service requires an absolute MCP_RUNNER_ENGINE_PATH.",
            ));
        }
        let mut images = BTreeMap::new();
        for key in crate::RUNNER_IMAGE_KEYS {
            let name = image_environment_name(key);
            let Some(image) = environment
                .get(&name)
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
            else {
                continue;
            };
            if !pinned_image(image) {
                return Err(RunnerError::denied(format!(
                    "{name} must use an immutable sha256 image digest."
                )));
            }
            images.insert(key.to_owned(), image.to_owned());
        }
        let network = validate_network(environment.get("MCP_RUNNER_NETWORK").map(String::as_str))?;
        let limits = RunnerLimits {
            workspace_bytes: parse_integer(
                environment
                    .get("MCP_RUNNER_WORKSPACE_BYTES")
                    .map(String::as_str),
                1024 * 1024 * 1024,
                MIN_RUNNER_WORKSPACE_BYTES,
                MAX_RUNNER_WORKSPACE_BYTES,
                "MCP_RUNNER_WORKSPACE_BYTES",
            )?,
        };
        Ok(Self {
            engine,
            engine_path,
            require_trusted_engine_path,
            state_root: state_root.to_path_buf(),
            images,
            network,
            limits,
        })
    }

    fn validate(&self) -> RunnerResult<()> {
        validate_absolute_path(&self.state_root, "Runner state root")?;
        if self.require_trusted_engine_path && self.engine_path.is_none() {
            return Err(RunnerError::denied(
                "A trusted absolute runner engine path is required.",
            ));
        }
        if self
            .engine_path
            .as_deref()
            .is_some_and(|path| !path.is_absolute())
            || self.images.iter().any(|(key, image)| {
                !crate::RUNNER_IMAGE_KEYS.contains(&key.as_str()) || !pinned_image(image)
            })
        {
            return Err(RunnerError::denied(
                "Runner configuration contains an unsafe engine or image.",
            ));
        }
        validate_network(Some(&self.network))?;
        validate_limits(&self.limits)
    }
}

struct DirectoryPin {
    path: PathBuf,
    identity: FileIdentity,
    _handle: File,
}

impl DirectoryPin {
    fn open(path: &Path, label: &str) -> RunnerResult<Self> {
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
        assert_private_directory(path, label)?;
        Ok(Self {
            path: path.to_path_buf(),
            identity,
            _handle: handle,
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
                "{label} identity changed; execution is disabled."
            )));
        }
        assert_private_directory(&self.path, label)
    }
}

pub struct ContainerRunner {
    configuration: ContainerConfiguration,
    runner_root: PathBuf,
    state_pin: DirectoryPin,
    runner_pin: DirectoryPin,
}

impl ContainerRunner {
    pub fn open(configuration: ContainerConfiguration) -> RunnerResult<Self> {
        configuration.validate()?;
        verify_engine_path(&configuration)?;
        fs::create_dir_all(&configuration.state_root)
            .map_err(|_| RunnerError::denied("Runner state root could not be created."))?;
        make_private_directory(&configuration.state_root)?;
        let state_pin = DirectoryPin::open(&configuration.state_root, "Runner private state root")?;
        let runner_root = configuration.state_root.join("runner-workspaces");
        fs::create_dir(&runner_root)
            .or_else(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(error)
                }
            })
            .map_err(|_| RunnerError::denied("Runner workspace root could not be created."))?;
        make_private_directory(&runner_root)?;
        let runner_pin = DirectoryPin::open(&runner_root, "Runner workspace root")?;
        Ok(Self {
            configuration,
            runner_root,
            state_pin,
            runner_pin,
        })
    }

    pub fn description(&self) -> RunnerDescription {
        let revision_salt = self
            .configuration
            .images
            .iter()
            .map(|(key, image)| format!("{key}={image}"))
            .chain([format!("protocol={RUNNER_IMAGE_PROTOCOL}")])
            .collect::<Vec<_>>()
            .join(";");
        RunnerDescription {
            kind: "container".to_owned(),
            engine: self.configuration.engine.as_str().to_owned(),
            available: !self.configuration.images.is_empty(),
            control_plane: "controller-local".to_owned(),
            production_separated: false,
            security_level: "development-container".to_owned(),
            warning: "The MCP controller invokes a local container engine and therefore is not a production-separated runner.".to_owned(),
            network: if self.configuration.network == "none" {
                "none".to_owned()
            } else {
                "registry-proxy".to_owned()
            },
            configured_images: self.configuration.images.keys().cloned().collect(),
            limits: self.configuration.limits.clone(),
            revision_salt,
            manifest_revision: None,
            identities: None,
        }
    }

    fn engine_executable(&self) -> OsString {
        self.configuration
            .engine_path
            .as_ref()
            .map(|path| path.as_os_str().to_owned())
            .unwrap_or_else(|| OsString::from(self.configuration.engine.as_str()))
    }

    fn verify_roots(&self) -> RunnerResult<()> {
        self.state_pin.verify("Runner private state root")?;
        self.runner_pin.verify("Runner workspace root")
    }

    fn image_for(&self, key: &str) -> RunnerResult<&str> {
        self.configuration
            .images
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| {
                RunnerError::denied(format!(
                    "No pinned isolated runner image is configured for {key}."
                ))
            })
    }

    async fn verify(&self, cancellation: CancellationToken) -> RunnerResult<()> {
        self.verify_roots()?;
        if self.configuration.images.is_empty() {
            return Err(RunnerError::denied(
                "Sandboxed execution requires at least one pinned runner image.",
            ));
        }
        let version = run_fixed_process(
            &self.engine_executable(),
            &[
                "version".into(),
                "--format".into(),
                "{{.Server.Version}}".into(),
            ],
            Duration::from_secs(10),
            format!("{} version", self.configuration.engine.as_str()),
            cancellation.clone(),
        )
        .await?;
        if version.exit_code != Some(0) {
            return Err(RunnerError::denied("Container runner is unavailable."));
        }
        for image in self.configuration.images.values() {
            let inspected = run_fixed_process(
                &self.engine_executable(),
                &[
                    "image".into(),
                    "inspect".into(),
                    "--format".into(),
                    "{{ index .Config.Labels \"org.forgemcp.runner-protocol\" }}".into(),
                    image.clone(),
                ],
                Duration::from_secs(15),
                format!("{} image inspect", self.configuration.engine.as_str()),
                cancellation.clone(),
            )
            .await?;
            if inspected.exit_code != Some(0) || inspected.stdout.trim() != RUNNER_IMAGE_PROTOCOL {
                return Err(RunnerError::denied(
                    "Pinned runner image is unavailable or has an incompatible protocol label.",
                ));
            }
        }
        self.verify_roots()
    }

    async fn execute_snapshot(
        &self,
        workspace: Arc<SafeFs>,
        command: SnapshotCommand,
        cancellation: CancellationToken,
    ) -> RunnerResult<(String, CommandResult)> {
        validate_timeout(command.timeout_seconds)?;
        validate_working_directory(&command.working_directory)?;
        if command.executable.contains('\0')
            || command.args.iter().any(|argument| argument.contains('\0'))
        {
            return Err(RunnerError::denied(
                "Runner command contains an invalid null character.",
            ));
        }
        if cancellation.is_cancelled() {
            return Err(RunnerError::cancelled());
        }
        self.verify_roots()?;
        let task_id = Uuid::new_v4();
        let snapshot_path = self.runner_root.join(task_id.to_string());
        let container_name = format!("forgemcp-{task_id}");
        let snapshot = workspace
            .create_execution_snapshot(&snapshot_path, command.include_git)
            .map_err(|error| RunnerError::denied(error.message()))?;
        self.verify_roots()?;
        let sensitive = [
            snapshot_path.clone(),
            self.runner_root.clone(),
            self.configuration.state_root.clone(),
            workspace.authorization_root().to_path_buf(),
        ];
        let operation = async {
            let image = self.image_for(&command.key)?;
            let launch = build_container_launch_arguments(
                &self.configuration,
                &command.key,
                &container_name,
                image,
            );
            let started = run_fixed_process(
                &self.engine_executable(),
                &launch,
                Duration::from_secs(command.timeout_seconds.min(30)),
                format!("{} run", self.configuration.engine.as_str()),
                cancellation.clone(),
            )
            .await?;
            if started.exit_code != Some(0) {
                return Err(RunnerError::denied(
                    "The isolated task container could not start.",
                ));
            }
            let copy_source = format!("{}{}.", snapshot.path.display(), std::path::MAIN_SEPARATOR);
            let copied = run_fixed_process(
                &self.engine_executable(),
                &[
                    "cp".into(),
                    copy_source,
                    format!("{container_name}:/workspace"),
                ],
                Duration::from_secs(command.timeout_seconds.min(120)),
                format!("{} cp", self.configuration.engine.as_str()),
                cancellation.clone(),
            )
            .await?;
            if copied.exit_code != Some(0) {
                return Err(RunnerError::denied(
                    "The isolated workspace could not be populated.",
                ));
            }
            let workdir = if command.working_directory == "." {
                "/workspace".to_owned()
            } else {
                format!("/workspace/{}", command.working_directory)
            };
            let mut execute = vec![
                "exec".to_owned(),
                "--user".to_owned(),
                "65532:65532".to_owned(),
                "--workdir".to_owned(),
                workdir,
                container_name.clone(),
                command.executable,
            ];
            execute.extend(command.args);
            run_fixed_process(
                &self.engine_executable(),
                &execute,
                Duration::from_secs(command.timeout_seconds),
                command.display_command,
                cancellation.clone(),
            )
            .await
        }
        .await;

        let cleanup = self.force_remove(&container_name).await;
        let snapshot_cleanup = if cleanup.is_ok() {
            remove_link_free_tree(&snapshot_path)
        } else {
            Err(RunnerError::denied(
                "The isolated task container could not be destroyed; its workspace was preserved for operator cleanup.",
            ))
        };
        cleanup.and(snapshot_cleanup)?;
        let mut result = operation?;
        result.stdout = redact_paths(&result.stdout, &sensitive);
        result.stderr = redact_paths(&result.stderr, &sensitive);
        Ok((snapshot.revision, result))
    }

    async fn force_remove(&self, name: &str) -> RunnerResult<()> {
        let result = run_fixed_process(
            &self.engine_executable(),
            &["rm".into(), "-f".into(), name.to_owned()],
            Duration::from_secs(15),
            format!("{} rm", self.configuration.engine.as_str()),
            CancellationToken::new(),
        )
        .await?;
        if result.exit_code == Some(0)
            || result
                .stderr
                .to_ascii_lowercase()
                .contains("no such container")
            || result
                .stderr
                .to_ascii_lowercase()
                .contains("no such object")
            || result.stderr.to_ascii_lowercase().contains("not found")
        {
            Ok(())
        } else {
            Err(RunnerError::denied(
                "The isolated task container could not be destroyed safely.",
            ))
        }
    }

    async fn status(
        &self,
        workspace: Arc<SafeFs>,
        cancellation: CancellationToken,
    ) -> RunnerResult<GitStatusResult> {
        if !git_directory_supported(workspace.authorization_root())? {
            return Ok(GitStatusResult {
                is_repository: false,
                branch: None,
                head_revision: None,
                index_revision: None,
                clean: false,
                entries: Vec::new(),
                stderr: None,
            });
        }
        let args = safe_git_prefix()
            .into_iter()
            .chain([
                "status".to_owned(),
                "--porcelain=v1".to_owned(),
                "-z".to_owned(),
                "--branch".to_owned(),
                "--untracked-files=all".to_owned(),
            ])
            .collect::<Vec<_>>();
        let (_, result) = self
            .execute_snapshot(
                workspace.clone(),
                SnapshotCommand {
                    key: "git".to_owned(),
                    executable: "git".to_owned(),
                    args,
                    working_directory: ".".to_owned(),
                    display_command: "git status".to_owned(),
                    timeout_seconds: 30,
                    include_git: true,
                },
                cancellation,
            )
            .await?;
        if result.exit_code != Some(0) {
            return Ok(GitStatusResult {
                is_repository: false,
                branch: None,
                head_revision: None,
                index_revision: None,
                clean: false,
                entries: Vec::new(),
                stderr: Some(if result.stderr.trim().is_empty() {
                    "Git status failed in the isolated runner.".to_owned()
                } else {
                    result.stderr.trim().to_owned()
                }),
            });
        }
        let mut records = result
            .stdout
            .split('\0')
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let branch = records
            .first()
            .filter(|record| record.starts_with("## "))
            .map(|record| record[3..].to_owned());
        if branch.is_some() {
            records.remove(0);
        }
        let mut entries = Vec::new();
        let mut index = 0usize;
        while index < records.len() {
            let record = &records[index];
            if record.len() < 3 {
                return Err(RunnerError::denied("Git status returned malformed data."));
            }
            let index_status = record[0..1].to_owned();
            let work_tree_status = record[1..2].to_owned();
            let path = record[3..].to_owned();
            validate_git_filter(&path)?;
            let work_tree_revision = if work_tree_status == "D" {
                None
            } else {
                workspace
                    .inspect_file_revision(&path)
                    .map_err(|error| RunnerError::denied(error.message()))?
            };
            let renamed = matches!(index_status.as_str(), "R" | "C")
                || matches!(work_tree_status.as_str(), "R" | "C");
            entries.push(GitStatusEntry {
                index_status,
                work_tree_status,
                path,
                work_tree_revision,
            });
            index += if renamed { 2 } else { 1 };
        }
        let (head_revision, index_revision) =
            inspect_git_revisions(workspace.authorization_root())?;
        Ok(GitStatusResult {
            is_repository: true,
            branch,
            head_revision,
            index_revision: Some(index_revision),
            clean: entries.is_empty(),
            entries,
            stderr: None,
        })
    }

    async fn diff(
        &self,
        workspace: Arc<SafeFs>,
        relative_path: Option<String>,
        staged: bool,
        cancellation: CancellationToken,
    ) -> RunnerResult<CommandResult> {
        if let Some(path) = relative_path.as_deref() {
            validate_git_filter(path)?;
        }
        let mut args = safe_git_prefix();
        args.extend([
            "--literal-pathspecs".to_owned(),
            "diff".to_owned(),
            "--no-ext-diff".to_owned(),
            "--no-textconv".to_owned(),
            "--no-color".to_owned(),
        ]);
        if staged {
            args.push("--cached".to_owned());
        }
        if let Some(path) = relative_path {
            args.extend(["--".to_owned(), path]);
        }
        self.execute_snapshot(
            workspace,
            SnapshotCommand {
                key: "git".to_owned(),
                executable: "git".to_owned(),
                args,
                working_directory: ".".to_owned(),
                display_command: if staged {
                    "git diff --cached".to_owned()
                } else {
                    "git diff".to_owned()
                },
                timeout_seconds: 30,
                include_git: true,
            },
            cancellation,
        )
        .await
        .map(|(_, result)| result)
    }
}

impl IsolatedRunner for ContainerRunner {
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
        let relative_path = relative_path.map(str::to_owned);
        Box::pin(self.diff(workspace, relative_path, staged, cancellation))
    }
}

pub fn build_container_launch_arguments(
    configuration: &ContainerConfiguration,
    key: &str,
    name: &str,
    image: &str,
) -> Vec<String> {
    let mut arguments = vec![
        "run".into(),
        "--detach".into(),
        "--rm".into(),
        "--init".into(),
        "--name".into(),
        name.into(),
        "--pull".into(),
        "never".into(),
        "--network".into(),
        configuration.network.clone(),
        "--ulimit".into(),
        "nofile=1024:1024".into(),
        "--ipc".into(),
        "none".into(),
        "--read-only".into(),
        "--cap-drop".into(),
        "ALL".into(),
        "--security-opt".into(),
        "no-new-privileges".into(),
        "--user".into(),
        "65532:65532".into(),
        "--workdir".into(),
        "/workspace".into(),
        "--tmpfs".into(),
        format!(
            "/workspace:rw,nosuid,nodev,size={},mode=0777",
            configuration.limits.workspace_bytes
        ),
        "--tmpfs".into(),
        format!(
            "/tmp:rw,nosuid,nodev,size={}",
            configuration.limits.workspace_bytes.min(512 * 1024 * 1024)
        ),
    ];
    for variable in fixed_environment(key) {
        arguments.extend(["--env".to_owned(), variable]);
    }
    arguments.extend([image.to_owned(), RUNNER_HOLD_EXECUTABLE.to_owned()]);
    arguments
}

fn fixed_environment(key: &str) -> Vec<String> {
    let mut variables = vec![
        "CI=1".to_owned(),
        "HOME=/tmp".to_owned(),
        "XDG_CONFIG_HOME=/tmp/xdg".to_owned(),
    ];
    if key == "git" {
        variables.extend(
            [
                "GIT_CONFIG_NOSYSTEM=1",
                "GIT_CONFIG_GLOBAL=/dev/null",
                "GIT_ATTR_NOSYSTEM=1",
                "GIT_TERMINAL_PROMPT=0",
                "GIT_ASKPASS=/bin/false",
                "SSH_ASKPASS=/bin/false",
                "GIT_SSH_COMMAND=false",
                "GIT_DISCOVERY_ACROSS_FILESYSTEM=0",
                "GIT_CEILING_DIRECTORIES=/workspace",
            ]
            .map(str::to_owned),
        );
    }
    variables
}

#[derive(Default)]
struct CapturedOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    bytes: usize,
    truncated: bool,
}

async fn run_fixed_process(
    executable: &OsString,
    arguments: &[String],
    timeout: Duration,
    display_command: String,
    cancellation: CancellationToken,
) -> RunnerResult<CommandResult> {
    if cancellation.is_cancelled() {
        return Err(RunnerError::cancelled());
    }
    let mut command = Command::new(executable);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear();
    if Path::new(executable).is_relative()
        && let Some(path) = std::env::var_os("PATH")
    {
        command.env("PATH", path);
    }
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", system_root).env(
            "windir",
            std::env::var_os("windir").unwrap_or_else(|| OsString::from("C:\\Windows")),
        );
    }
    #[cfg(windows)]
    {
        command.creation_flags(0x0800_0000);
    }
    let mut child = command
        .spawn()
        .map_err(|_| RunnerError::denied("The fixed runner process could not start."))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RunnerError::denied("Runner stdout is unavailable."))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| RunnerError::denied("Runner stderr is unavailable."))?;
    let captured = Arc::new(Mutex::new(CapturedOutput {
        stdout: Vec::new(),
        stderr: Vec::new(),
        bytes: 0,
        truncated: false,
    }));
    let overflow = CancellationToken::new();
    let stdout_task = tokio::spawn(capture_stream(
        stdout,
        captured.clone(),
        true,
        overflow.clone(),
    ));
    let stderr_task = tokio::spawn(capture_stream(
        stderr,
        captured.clone(),
        false,
        overflow.clone(),
    ));
    let started = Instant::now();
    let mut timed_out = false;
    let mut output_terminated = false;
    let mut was_cancelled = false;
    let status = tokio::select! {
        result = child.wait() => result,
        () = cancellation.cancelled() => {
            was_cancelled = true;
            let _ = child.kill().await;
            child.wait().await
        }
        () = overflow.cancelled() => {
            output_terminated = true;
            let _ = child.kill().await;
            child.wait().await
        }
        () = tokio::time::sleep(timeout) => {
            timed_out = true;
            let _ = child.kill().await;
            child.wait().await
        }
    }
    .map_err(|_| RunnerError::denied("The fixed runner process could not be reaped."))?;
    let _ = stdout_task.await;
    let _ = stderr_task.await;
    if was_cancelled {
        return Err(RunnerError::cancelled());
    }
    let output = captured.lock().await;
    let output_limit_exceeded = output_terminated || output.truncated;
    let termination_reason = if timed_out {
        Some(CommandTerminationReason::Timeout)
    } else if output_terminated {
        Some(CommandTerminationReason::OutputLimit)
    } else {
        None
    };
    Ok(CommandResult {
        command: display_command,
        exit_code: status.code().and_then(|code| u32::try_from(code).ok()),
        signal: exit_signal(&status),
        timed_out,
        truncated: output.truncated,
        output_limit_exceeded,
        termination_requested_by_server: termination_reason.is_some(),
        termination_reason,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

async fn capture_stream(
    mut reader: impl AsyncRead + Unpin,
    output: Arc<Mutex<CapturedOutput>>,
    stdout: bool,
    overflow: CancellationToken,
) {
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let Ok(read) = reader.read(&mut buffer).await else {
            return;
        };
        if read == 0 {
            return;
        }
        let mut output = output.lock().await;
        let remaining = MAX_RUNNER_OUTPUT_BYTES.saturating_sub(output.bytes);
        let accepted = remaining.min(read);
        if stdout {
            output.stdout.extend_from_slice(&buffer[..accepted]);
        } else {
            output.stderr.extend_from_slice(&buffer[..accepted]);
        }
        output.bytes += accepted;
        if accepted < read {
            output.truncated = true;
            overflow.cancel();
            return;
        }
    }
}

fn safe_git_prefix() -> Vec<String> {
    [
        "--git-dir=.git",
        "--work-tree=.",
        "--no-pager",
        "-c",
        "core.quotepath=false",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.attributesFile=/dev/null",
        "-c",
        "core.excludesFile=/dev/null",
        "-c",
        "credential.helper=",
        "-c",
        "protocol.file.allow=never",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "safe.directory=/workspace",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn inspect_git_revisions(root: &Path) -> RunnerResult<(Option<String>, String)> {
    let git = root.join(".git");
    let head = read_stable_git_file(&git.join("HEAD"), 4096, false)?
        .ok_or_else(|| RunnerError::denied("Git HEAD is missing."))?;
    let head_text =
        String::from_utf8(head).map_err(|_| RunnerError::denied("Git HEAD is invalid."))?;
    let head_text = head_text.trim();
    let head_revision = if object_id(head_text) {
        Some(head_text.to_ascii_lowercase())
    } else {
        let reference = head_text
            .strip_prefix("ref: refs/heads/")
            .ok_or_else(|| RunnerError::denied("Git HEAD reference is unsupported."))?;
        if reference.is_empty()
            || reference
                .split('/')
                .any(|segment| segment.is_empty() || segment == "..")
            || reference.contains(['\\', '\0', '\r', '\n'])
        {
            return Err(RunnerError::denied("Git HEAD reference is unsupported."));
        }
        let full_reference = format!("refs/heads/{reference}");
        let loose_path = full_reference
            .split('/')
            .fold(git.clone(), |path, part| path.join(part));
        if let Some(loose) = read_stable_git_file(&loose_path, 4096, true)? {
            let value = String::from_utf8(loose)
                .map_err(|_| RunnerError::denied("Git branch reference is invalid."))?;
            let value = value.trim();
            if !object_id(value) {
                return Err(RunnerError::denied(
                    "Git branch reference contains an invalid object ID.",
                ));
            }
            Some(value.to_ascii_lowercase())
        } else {
            let packed = read_stable_git_file(&git.join("packed-refs"), 10 * 1024 * 1024, true)?;
            packed
                .and_then(|data| String::from_utf8(data).ok())
                .and_then(|text| {
                    text.lines().find_map(|line| {
                        line.strip_suffix(&format!(" {full_reference}"))
                            .filter(|value| object_id(value))
                            .map(str::to_ascii_lowercase)
                    })
                })
        }
    };
    let index =
        read_stable_git_file(&git.join("index"), 256 * 1024 * 1024, true)?.unwrap_or_default();
    Ok((head_revision, hex::encode(Sha256::digest(index))))
}

fn read_stable_git_file(
    path: &Path,
    max_bytes: usize,
    optional: bool,
) -> RunnerResult<Option<Vec<u8>>> {
    let mut file = match open_read_no_follow(path) {
        Ok(file) => file,
        Err(error) if optional && error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => {
            return Err(RunnerError::denied(
                "Git metadata could not be read safely.",
            ));
        }
    };
    let metadata = file
        .metadata()
        .map_err(|_| RunnerError::denied("Git metadata could not be inspected safely."))?;
    let identity = file_identity(&file)
        .map_err(|_| RunnerError::denied("Git metadata identity is unavailable."))?;
    let length = usize::try_from(metadata.len())
        .map_err(|_| RunnerError::denied("Git metadata is too large."))?;
    if !metadata.is_file() || identity.reparse_point || identity.links > 1 || length > max_bytes {
        return Err(RunnerError::denied(
            "Git metadata contains an unsafe regular file.",
        ));
    }
    let mut data = Vec::with_capacity(length);
    use std::io::Read as _;
    file.read_to_end(&mut data)
        .map_err(|_| RunnerError::denied("Git metadata could not be read safely."))?;
    let after = file
        .metadata()
        .map_err(|_| RunnerError::denied("Git metadata could not be re-inspected."))?;
    let after_identity = file_identity(&file)
        .map_err(|_| RunnerError::denied("Git metadata identity is unavailable."))?;
    if after_identity.device != identity.device
        || after_identity.file != identity.file
        || after.len() != metadata.len()
        || data.len() != length
    {
        return Err(RunnerError::denied(
            "Git metadata changed while it was read.",
        ));
    }
    Ok(Some(data))
}

fn git_directory_supported(root: &Path) -> RunnerResult<bool> {
    let path = root.join(".git");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(RunnerError::denied(
            "Git metadata links and junctions are not supported.",
        )),
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(RunnerError::denied(
            "Git metadata could not be inspected safely.",
        )),
    }
}

fn validate_git_filter(value: &str) -> RunnerResult<()> {
    if value.is_empty()
        || value.starts_with('/')
        || value.contains(['\\', '\0', '\r', '\n'])
        || value.split('/').any(|part| {
            part == ".."
                || part
                    .get(..".forgemcp-txn-".len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(".forgemcp-txn-"))
        })
    {
        return Err(RunnerError::denied(
            "Git path filter must be a safe project-relative path.",
        ));
    }
    Ok(())
}

fn object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_working_directory(value: &str) -> RunnerResult<()> {
    if value.is_empty()
        || value.starts_with('/')
        || value.contains(['\\', '\0'])
        || value
            .split('/')
            .any(|part| part == ".." || (part == "." && value != "."))
    {
        return Err(RunnerError::denied(
            "Runner working directory is not a safe project-relative path.",
        ));
    }
    Ok(())
}

fn validate_timeout(value: u64) -> RunnerResult<()> {
    if value == 0 || value > MAX_RUNNER_TIMEOUT_SECONDS {
        return Err(RunnerError::denied(format!(
            "timeoutSeconds must be an integer from 1 through {MAX_RUNNER_TIMEOUT_SECONDS}."
        )));
    }
    Ok(())
}

fn validate_absolute_path(path: &Path, label: &str) -> RunnerResult<()> {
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

fn verify_engine_path(configuration: &ContainerConfiguration) -> RunnerResult<()> {
    let Some(path) = configuration.engine_path.as_deref() else {
        return Ok(());
    };
    validate_absolute_path(path, "Runner engine path")?;
    assert_canonical(path, "Runner engine path")?;
    let file = open_read_no_follow(path)
        .map_err(|_| RunnerError::denied("Runner engine path is unavailable."))?;
    let metadata = file
        .metadata()
        .map_err(|_| RunnerError::denied("Runner engine path is unavailable."))?;
    let identity = file_identity(&file)
        .map_err(|_| RunnerError::denied("Runner engine identity is unavailable."))?;
    if !metadata.is_file() || identity.reparse_point || identity.links > 1 {
        return Err(RunnerError::denied(
            "Runner engine path must be a single-link regular file.",
        ));
    }
    assert_trusted_engine_permissions(path, &metadata)
}

fn image_environment_name(key: &str) -> String {
    format!(
        "MCP_RUNNER_IMAGE_{}",
        key.replace('-', "_").to_ascii_uppercase()
    )
}

fn pinned_image(value: &str) -> bool {
    let Some((name, digest)) = value.rsplit_once("@sha256:") else {
        return false;
    };
    !name.is_empty()
        && name.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric()
                || (index > 0 && matches!(byte, b'.' | b'_' | b'/' | b':' | b'-'))
        })
        && digest.len() == 64
        && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_network(value: Option<&str>) -> RunnerResult<String> {
    let network = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("none");
    if network == "none" {
        return Ok(network.to_owned());
    }
    if network.len() > 128
        || !network.bytes().enumerate().all(|(index, byte)| {
            byte.is_ascii_alphanumeric() || (index > 0 && matches!(byte, b'_' | b'.' | b'-'))
        })
        || ["bridge", "default", "host", "nat"]
            .iter()
            .any(|unsafe_name| network.eq_ignore_ascii_case(unsafe_name))
    {
        return Err(RunnerError::denied(
            "MCP_RUNNER_NETWORK must be none or a pre-created registry-only network.",
        ));
    }
    Ok(network.to_owned())
}

fn parse_integer(
    value: Option<&str>,
    fallback: u64,
    minimum: u64,
    maximum: u64,
    label: &str,
) -> RunnerResult<u64> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(fallback);
    };
    if value.starts_with('0') || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(RunnerError::denied(format!(
            "{label} must be a positive base-10 integer."
        )));
    }
    let parsed = value
        .parse::<u64>()
        .map_err(|_| RunnerError::denied(format!("{label} is invalid.")))?;
    if !(minimum..=maximum).contains(&parsed) {
        return Err(RunnerError::denied(format!(
            "{label} must be between {minimum} and {maximum}."
        )));
    }
    Ok(parsed)
}

fn validate_limits(value: &RunnerLimits) -> RunnerResult<()> {
    if !(MIN_RUNNER_WORKSPACE_BYTES..=MAX_RUNNER_WORKSPACE_BYTES).contains(&value.workspace_bytes) {
        return Err(RunnerError::denied("Runner limits are invalid."));
    }
    Ok(())
}

fn redact_paths(value: &str, paths: &[PathBuf]) -> String {
    let mut result = value.to_owned();
    let mut forms = paths
        .iter()
        .flat_map(|path| {
            let value = path.to_string_lossy().into_owned();
            [
                value.clone(),
                value.replace('\\', "/"),
                value.replace('/', "\\"),
            ]
        })
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    forms.sort_by_key(|value| std::cmp::Reverse(value.len()));
    forms.dedup();
    for form in forms {
        if cfg!(windows) {
            if let Ok(expression) = Regex::new(&format!("(?i){}", regex::escape(&form))) {
                result = expression
                    .replace_all(&result, REDACTED_HOST_PATH)
                    .into_owned();
            }
        } else {
            result = result.replace(&form, REDACTED_HOST_PATH);
        }
    }
    result
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(|signal| signal.to_string())
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<String> {
    None
}

#[cfg(unix)]
fn make_private_directory(path: &Path) -> RunnerResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| RunnerError::denied("Runner private directory permissions could not be set."))
}

#[cfg(not(unix))]
fn make_private_directory(_path: &Path) -> RunnerResult<()> {
    Ok(())
}

#[cfg(unix)]
fn assert_private_directory(path: &Path, label: &str) -> RunnerResult<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = fs::symlink_metadata(path)
        .map_err(|_| RunnerError::denied(format!("{label} is unavailable.")))?;
    let current_uid = current_user_id();
    if metadata.permissions().mode() & 0o077 != 0
        || current_uid.is_some_and(|uid| uid != u64::from(metadata.uid()))
    {
        return Err(RunnerError::denied(format!(
            "{label} must be mode 0700 and owned by the runner account."
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn assert_private_directory(_path: &Path, _label: &str) -> RunnerResult<()> {
    Ok(())
}

#[cfg(unix)]
fn assert_trusted_engine_permissions(path: &Path, metadata: &fs::Metadata) -> RunnerResult<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let current_uid = current_user_id();
    if metadata.permissions().mode() & 0o022 != 0
        || (metadata.uid() != 0 && current_uid.is_none_or(|uid| uid != u64::from(metadata.uid())))
    {
        return Err(RunnerError::denied(format!(
            "Runner engine path is writable or not owned by a trusted account: {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn assert_trusted_engine_permissions(_path: &Path, _metadata: &fs::Metadata) -> RunnerResult<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn launch_arguments_preserve_the_isolation_boundary() {
        let configuration = ContainerConfiguration {
            engine: RemoteEngine::Docker,
            engine_path: None,
            require_trusted_engine_path: false,
            state_root: PathBuf::from("/private/state"),
            images: BTreeMap::new(),
            network: "none".to_owned(),
            limits: RunnerLimits {
                workspace_bytes: 1024 * 1024 * 1024,
            },
        };
        let arguments = build_container_launch_arguments(
            &configuration,
            "git",
            "forgemcp-test",
            "example/runner@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        );
        for required in [
            "--read-only",
            "--cap-drop",
            "no-new-privileges",
            "65532:65532",
            "--network",
            "none",
            "GIT_CONFIG_GLOBAL=/dev/null",
        ] {
            assert!(
                arguments.iter().any(|argument| argument == required),
                "{required}"
            );
        }
        assert!(!arguments.iter().any(|argument| argument == "--volume"));
    }

    #[test]
    fn git_filter_rejects_internal_transaction_artifacts() {
        assert!(validate_git_filter("src/main.rs").is_ok());
        assert!(validate_git_filter(".forgemcp-txn-test-000-new").is_err());
        assert!(validate_git_filter("nested/.ForgeMCP-Txn-test-000-old").is_err());
    }

    async fn capture_test_output(bytes: usize) -> (usize, bool, bool) {
        let (mut writer, reader) = tokio::io::duplex(64 * 1024);
        let output = Arc::new(Mutex::new(CapturedOutput::default()));
        let overflow = CancellationToken::new();
        let capture = tokio::spawn(capture_stream(
            reader,
            output.clone(),
            true,
            overflow.clone(),
        ));
        writer.write_all(&vec![b'x'; bytes]).await.unwrap();
        drop(writer);
        capture.await.unwrap();
        let output = output.lock().await;
        (output.bytes, output.truncated, overflow.is_cancelled())
    }

    #[tokio::test]
    async fn exact_output_limit_is_not_reported_as_overflow() {
        let (bytes, truncated, cancelled) = capture_test_output(MAX_RUNNER_OUTPUT_BYTES).await;
        assert_eq!(bytes, MAX_RUNNER_OUTPUT_BYTES);
        assert!(!truncated);
        assert!(!cancelled);
    }

    #[tokio::test]
    async fn output_beyond_limit_is_reported_as_overflow() {
        let (bytes, truncated, cancelled) = capture_test_output(MAX_RUNNER_OUTPUT_BYTES + 1).await;
        assert_eq!(bytes, MAX_RUNNER_OUTPUT_BYTES);
        assert!(truncated);
        assert!(cancelled);
    }
}
