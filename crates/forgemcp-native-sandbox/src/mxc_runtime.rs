use forgemcp_platform::{
    atomic_replace_file, file_identity, file_inspection, open_directory_no_follow,
    open_read_no_follow,
};
use forgemcp_protocol::shell_network::ShellNetworkRole;
use forgemcp_protocol::shell_network_request::{ShellNetworkRequestV1, SHELL_NETWORK_V1_HOST_ONLY};
use forgemcp_protocol::tool_setup::ToolSetup;
use mxc_sdk::v1::configs::ProcessContainerConfig;
use mxc_sdk::v1::{
    self, ContainerRequest, Containment, FilesystemPolicy, NetworkAction, NetworkEgressPolicy,
    NetworkIngressPolicy, NetworkPolicy, UiPolicy, WaitResult,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows_sys::Win32::System::IO::{
    CancelIoEx, CancelSynchronousIo, GetOverlappedResult, OVERLAPPED,
};

const MAX_FRAME: usize = 3 * 1024 * 1024;
const MAX_OUTPUT: u64 = 1024 * 1024;
// Match the runner's allowance for JSON escaping, keeping raw pipe limits intact.
const MAX_RESPONSE_FRAME: usize = MAX_FRAME + 5 * MAX_OUTPUT as usize;
const MAX_COMMAND_CHARS: usize = 16 * 1024;
const MAX_ARGUMENTS: usize = 512;
const MAX_ARGUMENT_CHARS: usize = 32 * 1024;
const MAX_TOOL_ROOTS: usize = 128;
const MAX_PATH_ENTRIES: usize = 128;
const MAX_CHANGES: usize = 500;
const WATCH_BUFFER_BYTES: usize = 64 * 1024;
const FILE_SHARE_READ_ONLY: u32 = 0x1;
const MAX_GIT_PATHS: usize = 100;
const MAX_GIT_STAGE_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_GIT_STAGE_BYTES: u64 = 256 * 1024 * 1024;
static GIT_SCRATCH_NONCE: AtomicUsize = AtomicUsize::new(0);

type Handle = windows_sys::Win32::Foundation::HANDLE;

mod git;
mod links;
mod policy;
mod watch;
use git::{git_commit, git_diff, git_stage_or_unstage, git_status};
use policy::{container_request, environment, validate_git_boundary, Launch, RuntimeConfig};
use watch::ChangeWatch;

// The command is data in a private environment block, never concatenated
// into the CreateProcess command line. Remove it before starting children.
// The exit check must run inside the user's script block. A successful
// invocation of the block itself resets $? even when its last process failed.
const PROJECT_BINDING_HELPER: &str =
    include_str!("../../../scripts/windows/environments/project-bindings.ps1");
const POWERSHELL_COMMAND: &str =
    include_str!("../../../scripts/windows/environments/shell-bootstrap.ps1");

#[derive(Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
enum CommandTerminationReason {
    Timeout,
    OutputLimit,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CommandResult {
    command: String,
    exit_code: Option<u32>,
    signal: Option<String>,
    timed_out: bool,
    truncated: bool,
    output_limit_exceeded: bool,
    termination_requested_by_server: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    termination_reason: Option<CommandTerminationReason>,
    duration_ms: u128,
    stdout: String,
    stderr: String,
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value
        .as_ref()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn quote_argument(value: &str) -> String {
    if !value.is_empty()
        && !value
            .chars()
            .any(|character| character.is_whitespace() || character == '"')
    {
        return value.to_string();
    }
    let mut result = String::from("\"");
    let mut slashes = 0;
    for character in value.chars() {
        if character == '\\' {
            slashes += 1;
            continue;
        }
        if character == '"' {
            result.push_str(&"\\".repeat(slashes * 2 + 1));
            result.push('"');
        } else {
            result.push_str(&"\\".repeat(slashes));
            result.push(character);
        }
        slashes = 0;
    }
    result.push_str(&"\\".repeat(slashes * 2));
    result.push('"');
    result
}

fn command_line(application: &Path, arguments: &[String]) -> String {
    let mut command = quote_argument(&application.to_string_lossy());
    for argument in arguments {
        command.push(' ');
        command.push_str(&quote_argument(argument));
    }
    command
}

fn ancestor_lock_error(directory: &Path, error: &std::io::Error) -> String {
    // Keep the runner's availability prefix. Report no local paths or raw OS text.
    const PREFIX: &str = "approved application ancestor could not be locked";
    match error.raw_os_error() {
        Some(code)
            if code == ERROR_ACCESS_DENIED as i32
                && directory.parent().is_none()
                && directory.has_root() =>
        {
            format!("{PREFIX} [MXC_DRIVE_ROOT_DENIED]. Windows error {code}: access denied at the drive root. \
                MXC did not start. If already inside a sandbox, run 'forgemcp doctor' and MXC checks \
                from a standard Windows desktop session outside it. Do not grant drive-root access.")
        }
        Some(code) => format!("{PREFIX} (Windows error {code})."),
        None => PREFIX.to_owned(),
    }
}

fn lock_application_ancestors(path: &Path) -> Result<Vec<File>, String> {
    let mut ancestors = Vec::new();
    let mut current = path
        .parent()
        .ok_or("approved application has no parent directory")?
        .to_path_buf();
    loop {
        let directory = open_directory_no_follow(&current)
            .map_err(|error| ancestor_lock_error(&current, &error))?;
        let inspected = file_inspection(&directory)
            .map_err(|_| "approved application ancestor identity could not be inspected")?;
        if !inspected.is_directory || inspected.identity.reparse_point {
            return Err("approved application ancestor is not a stable directory".into());
        }
        ancestors.push(directory);
        if !current.pop() {
            break;
        }
    }
    Ok(ancestors)
}

fn reserve_output(total: &AtomicUsize, amount: usize, maximum: usize) -> (usize, bool) {
    let ceiling = maximum.saturating_add(1);
    let previous = total
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
            Some(value.saturating_add(amount).min(ceiling))
        })
        .unwrap_or(ceiling);
    let retained = amount.min(maximum.saturating_sub(previous));
    (retained, previous.saturating_add(amount) > maximum)
}

fn bounded_pipe_reader(
    mut pipe: Box<dyn Read + Send>,
    total: Arc<AtomicUsize>,
    limit_exceeded: Arc<AtomicBool>,
    read_failed: Arc<AtomicBool>,
) -> Result<Vec<u8>, String> {
    let mut output = Vec::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = match pipe.read(&mut buffer) {
            Ok(read) => read,
            Err(_) => {
                read_failed.store(true, Ordering::SeqCst);
                return Err("sandbox output pipe could not be read".into());
            }
        };
        if read == 0 {
            break;
        }
        let (retained, exceeded) = reserve_output(&total, read, MAX_OUTPUT as usize);
        output.extend_from_slice(&buffer[..retained]);
        if exceeded {
            limit_exceeded.store(true, Ordering::SeqCst);
        }
    }
    Ok(output)
}

fn join_io_thread<T>(thread: JoinHandle<T>, label: &str) -> Result<T, String> {
    let thread_handle = thread.as_raw_handle() as Handle;
    let state = unsafe { WaitForSingleObject(thread_handle, 5000) };
    if state != WAIT_OBJECT_0 {
        unsafe {
            CancelSynchronousIo(thread_handle);
        }
        if unsafe { WaitForSingleObject(thread_handle, 1000) } != WAIT_OBJECT_0 {
            std::process::abort();
        }
        let _ = thread.join();
        return Err(if state == WAIT_TIMEOUT {
            format!("{label} did not stop after sandbox termination")
        } else {
            format!("{label} state could not be inspected")
        });
    }
    thread
        .join()
        .map_err(|_| format!("{label} stopped unexpectedly"))
}

fn join_pipe_reader(reader: JoinHandle<Result<Vec<u8>, String>>) -> Result<Vec<u8>, String> {
    join_io_thread(reader, "sandbox output reader")?
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Identity {
    device: u64,
    file: u64,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Boundary {
    path: PathBuf,
    identity: Identity,
}
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum GitMetadataKind {
    Directory,
    IndirectionFile,
    Missing,
}

struct GitBoundary {
    path: PathBuf,
    identity: Option<Identity>,
    kind: GitMetadataKind,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Tool {
    path: PathBuf,
    sha256: String,
}
#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
enum Request {
    Verify {},
    Shell {
        access: String,
        #[serde(rename = "toolSetupV1")]
        tool_setup: Option<ToolSetup>,
        #[serde(rename = "toolBindings")]
        tool_bindings: Option<String>,
        #[serde(rename = "shellNetworkV1", default)]
        shell_network: Option<ShellNetworkRequestV1>,
        command: String,
        cwd: String,
        #[serde(rename = "timeoutSeconds")]
        timeout_seconds: u64,
    },
    GitStatus {},
    GitDiff {
        path: Option<String>,
        staged: bool,
    },
    GitStage {
        paths: Vec<GitStagePath>,
        #[serde(rename = "expectedHeadRevision")]
        expected_head_revision: String,
        #[serde(rename = "expectedIndexRevision")]
        expected_index_revision: String,
    },
    GitUnstage {
        paths: Vec<String>,
        #[serde(rename = "expectedHeadRevision")]
        expected_head_revision: String,
        #[serde(rename = "expectedIndexRevision")]
        expected_index_revision: String,
    },
    GitCommit {
        message: String,
        #[serde(rename = "expectedHeadRevision")]
        expected_head_revision: String,
        #[serde(rename = "expectedIndexRevision")]
        expected_index_revision: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GitStagePath {
    path: String,
    expected_revision: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "kebab-case")]
enum ChangeStatus {
    Created,
    Modified,
    Deleted,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Change {
    path: String,
    status: ChangeStatus,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExecutionResult {
    #[serde(flatten)]
    command: CommandResult,
    changes: Vec<Change>,
    changes_truncated: bool,
}

struct RunSpec<'a> {
    access: &'a str,
    args: &'a [String],
    cwd: &'a Path,
    display_command: &'a str,
    timeout_seconds: u64,
    extra_environment: HashMap<String, String>,
    allow_git_capability: bool,
    shell_network: Option<ShellNetworkRequestV1>,
}
struct ApprovedApplicationLock {
    _file: File,
    _ancestors: Vec<File>,
}

fn last_error(label: &str) -> String {
    format!("{label} (Windows error {})", unsafe { GetLastError() })
}

fn validate_boundary(boundary: &Boundary, directory: bool) -> Result<(), String> {
    let handle = if directory {
        open_directory_no_follow(&boundary.path)
    } else {
        open_read_no_follow(&boundary.path)
    }
    .map_err(|_| "sandbox boundary could not be opened".to_string())?;
    let identity = file_identity(&handle)
        .map_err(|_| "sandbox boundary identity could not be inspected".to_string())?;
    let metadata = handle
        .metadata()
        .map_err(|_| "sandbox boundary metadata could not be inspected".to_string())?;
    if identity.reparse_point
        || identity.device != boundary.identity.device
        || identity.file != boundary.identity.file
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err("sandbox boundary type or identity changed".into());
    }
    Ok(())
}

fn real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
    })
}

fn comparable(path: &Path) -> String {
    let rendered = path.to_string_lossy();
    rendered
        .strip_prefix(r"\\?\")
        .unwrap_or(&rendered)
        .trim_end_matches(['/', '\\'])
        .replace('\\', "/")
        .to_lowercase()
}

fn is_at_or_below(candidate: &Path, root: &Path) -> bool {
    let candidate = comparable(candidate);
    let root = comparable(root);
    candidate == root
        || candidate
            .strip_prefix(&root)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn paths_overlap(first: &Path, second: &Path) -> bool {
    is_at_or_below(first, second) || is_at_or_below(second, first)
}

fn safe_relative(value: &str) -> Result<PathBuf, String> {
    if value.len() > 1000 || value.contains(['\0', '\r', '\n']) {
        return Err("sandbox working directory is invalid".into());
    }
    let value = if value.is_empty() { "." } else { value };
    let path = Path::new(value);
    if path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::CurDir | Component::Normal(_)))
    {
        return Err("sandbox working directory must be project-relative".into());
    }
    Ok(path.to_path_buf())
}

fn powershell_relative(value: &str) -> Result<PathBuf, String> {
    let relative = safe_relative(value)?;
    let mut normalized = PathBuf::new();
    for component in relative.components() {
        if let Component::Normal(part) = component {
            normalized.push(part);
        }
    }
    Ok(normalized)
}

fn working_directory(config: &RuntimeConfig, relative: &Path) -> Result<PathBuf, String> {
    let mut path = config.project_root.path.clone();
    for part in relative.components() {
        if let Component::Normal(name) = part {
            path.push(name);
            if !real_directory(&path) {
                return Err(
                    "sandbox working directory must be a real directory within the project".into(),
                );
            }
        }
    }
    let target = fs::canonicalize(&path)
        .map_err(|_| "sandbox working directory could not be resolved".to_string())?;
    if comparable(&path) != comparable(&target)
        || !is_at_or_below(&target, &config.project_root.path)
    {
        return Err("sandbox working directory left its project".into());
    }
    Ok(path)
}

fn lock_tool(tool: &Tool) -> Result<ApprovedApplicationLock, String> {
    let ancestors = lock_application_ancestors(&tool.path)?;
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ_ONLY)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&tool.path)
        .map_err(|_| "approved application could not be locked against replacement".to_string())?;
    let identity = file_identity(&file)
        .map_err(|_| "approved application identity could not be inspected".to_string())?;
    let metadata = file
        .metadata()
        .map_err(|_| "approved application metadata could not be inspected".to_string())?;
    if !metadata.is_file() || identity.reparse_point {
        return Err("approved application is not a stable regular file".into());
    }
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|_| "approved application could not be hashed".to_string())?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    if hex::encode(digest.finalize()) != tool.sha256 {
        return Err("approved application identity changed".into());
    }
    Ok(ApprovedApplicationLock {
        _file: file,
        _ancestors: ancestors,
    })
}
fn run_command(
    config: &RuntimeConfig,
    application: &Tool,
    spec: RunSpec<'_>,
) -> Result<ExecutionResult, String> {
    let RunSpec {
        access,
        args,
        cwd,
        display_command,
        timeout_seconds,
        extra_environment,
        allow_git_capability,
        shell_network,
    } = spec;
    if !(1..=300).contains(&timeout_seconds)
        || args.len() > MAX_ARGUMENTS
        || args.iter().map(String::len).sum::<usize>() > MAX_ARGUMENT_CHARS
    {
        return Err("sandbox command request exceeds its limit".into());
    }
    validate_boundary(&config.project_root, true)?;
    validate_git_boundary(&config.git_metadata)?;
    if access == "git" && !allow_git_capability {
        return Err("The Git role is reserved for controlled Git operations.".into());
    }
    if access == "git" && shell_network.is_some() {
        return Err("Controlled Git cannot use Shell networking.".into());
    }
    let _application = lock_tool(application)?;
    let mut watch = ChangeWatch::start(&config.project_root.path)?;
    let request = container_request(
        config,
        access,
        command_line(&application.path, args),
        cwd,
        timeout_seconds,
        environment(config, &extra_environment)?,
        shell_network,
    )?;
    // Never let the SDK select an older ACL-augmenting compatibility tier.
    let probe =
        v1::probe(Some(&request)).map_err(|e| format!("MXC environment probe failed: {e}"))?;
    if probe.tier != Some("base-container")
        || probe.needs_dacl_augmentation != Some(false)
        || probe.error.is_some()
    {
        return Err("MXC requires a Windows build with native ProcessContainer support. Run forgemcp doctor.".into());
    }
    if shell_network.is_some()
        && (!probe
            .probes
            .base_container_supports_ingress_host_loopback_allow
            || !probe.warnings.is_empty())
    {
        return Err("MXC host-loopback networking is unavailable on this Windows build.".into());
    }
    let started = Instant::now();
    let mut child =
        v1::spawn(request, Default::default()).map_err(|e| format!("MXC launch failed: {e}"))?;
    drop(child.take_stdin());
    let total = Arc::new(AtomicUsize::new(0));
    let exceeded = Arc::new(AtomicBool::new(false));
    let failed = Arc::new(AtomicBool::new(false));
    let read = |pipe| {
        let total = total.clone();
        let exceeded = exceeded.clone();
        let failed = failed.clone();
        std::thread::spawn(move || bounded_pipe_reader(pipe, total, exceeded, failed))
    };
    let stdout_reader = read(child.take_stdout().ok_or("MXC stdout unavailable")?);
    let stderr_reader = read(child.take_stderr().ok_or("MXC stderr unavailable")?);
    let outcome = loop {
        if exceeded.load(Ordering::Acquire) || failed.load(Ordering::Acquire) {
            child.kill().map_err(|e| format!("MXC stop failed: {e}"))?;
            break child
                .wait_detailed()
                .map_err(|e| format!("MXC wait failed: {e}"))?;
        }
        if let Some(result) = child
            .try_wait_detailed()
            .map_err(|e| format!("MXC wait failed: {e}"))?
        {
            break result;
        }
        if started.elapsed() >= Duration::from_secs(timeout_seconds) {
            child
                .kill_for_timeout()
                .map_err(|e| format!("MXC timeout failed: {e}"))?;
            child
                .wait_detailed()
                .map_err(|e| format!("MXC timeout cleanup failed: {e}"))?;
            break WaitResult::TimedOut;
        }
        watch.poll(0)?;
        std::thread::sleep(Duration::from_millis(8));
    };
    // Close the container and any remaining descendants before joining drains.
    drop(child);
    let stdout = join_pipe_reader(stdout_reader)?;
    let stderr = join_pipe_reader(stderr_reader)?;
    let timed_out = matches!(outcome, WaitResult::TimedOut);
    let output_limit_exceeded = !timed_out && exceeded.load(Ordering::Acquire);
    let exit_code = match outcome {
        WaitResult::Exited(code) => code as u32,
        WaitResult::TimedOut => 124,
    };
    validate_boundary(&config.project_root, true)?;
    validate_git_boundary(&config.git_metadata)?;
    let (changes, changes_truncated) = watch.finish(access == "workspace-write")?;
    let stdout_lossy = String::from_utf8_lossy(&stdout);
    let stderr_lossy = String::from_utf8_lossy(&stderr);
    let stdout = truncate_bytes(&stdout_lossy, MAX_OUTPUT as usize);
    let stderr = truncate_bytes(
        &stderr_lossy,
        (MAX_OUTPUT as usize).saturating_sub(stdout.len()),
    );
    let truncated = output_limit_exceeded
        || stdout.len() != stdout_lossy.len()
        || stderr.len() != stderr_lossy.len();
    Ok(ExecutionResult {
        command: CommandResult {
            command: display_command.to_owned(),
            exit_code: Some(exit_code),
            signal: None,
            timed_out,
            truncated,
            output_limit_exceeded,
            termination_requested_by_server: timed_out || output_limit_exceeded,
            termination_reason: if timed_out {
                Some(CommandTerminationReason::Timeout)
            } else if output_limit_exceeded {
                Some(CommandTerminationReason::OutputLimit)
            } else {
                None
            },
            duration_ms: started.elapsed().as_millis(),
            stdout,
            stderr,
        },
        changes,
        changes_truncated,
    })
}

fn truncate_bytes(value: &str, maximum: usize) -> String {
    if value.len() <= maximum {
        return value.to_owned();
    }
    let mut end = maximum;
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    value[..end].to_owned()
}

fn execute(config: &RuntimeConfig, request: Request) -> Result<Value, String> {
    match request {
        Request::Verify {} => {
            let check = run_command(
                config,
                &config.shell,
                RunSpec {
                    access: "read-only",
                    args: &[
                        "-NoLogo".into(),
                        "-NoProfile".into(),
                        "-NonInteractive".into(),
                        "-Command".into(),
                        "[Console]::Write('forge-mxc-ok')".into(),
                    ],
                    cwd: &config.project_root.path,
                    display_command: "MXC health check",
                    timeout_seconds: 15,
                    extra_environment: HashMap::new(),
                    allow_git_capability: false,
                    shell_network: None,
                },
            )?;
            if check.command.exit_code != Some(0) || check.command.stdout.trim() != "forge-mxc-ok" {
                let exit = check
                    .command
                    .exit_code
                    .map_or_else(|| "unavailable".to_owned(), |code| format!("{code:#010x}"));
                return Err(format!(
                    "MXC PowerShell check failed (exit {exit}, timed out {}). {}",
                    check.command.timed_out,
                    check.command.stderr.trim()
                ));
            }
            let host_loopback_probe = container_request(
                config,
                "read-only",
                command_line(&config.shell.path, &["-NoLogo".into()]),
                &config.project_root.path,
                5,
                environment(config, &HashMap::new())?,
                Some(
                    ShellNetworkRequestV1::host_only(ShellNetworkRole::ReadOnly, 1)
                        .map_err(str::to_owned)?,
                ),
            )?;
            let shell_network_v1 = if v1::probe(Some(&host_loopback_probe)).is_ok_and(|probe| {
                probe.tier == Some("base-container")
                    && probe.needs_dacl_augmentation == Some(false)
                    && probe.error.is_none()
                    && probe.warnings.is_empty()
                    && probe
                        .probes
                        .base_container_supports_ingress_host_loopback_allow
            }) {
                vec![SHELL_NETWORK_V1_HOST_ONLY]
            } else {
                Vec::new()
            };
            Ok(json!({
                "verified":true, "backend":"mxc-process-v1", "network":"none",
                "git_available":config.git.is_some() && config.git_metadata.kind==GitMetadataKind::Directory,
                "shell_network_v1":shell_network_v1
            }))
        }
        Request::Shell {
            access,
            tool_setup,
            tool_bindings,
            shell_network,
            command,
            cwd,
            timeout_seconds,
        } => {
            if command.is_empty() || command.chars().count() > MAX_COMMAND_CHARS {
                return Err("sandbox shell command is outside its limit".into());
            }
            let tool = &config.shell;
            let relative = powershell_relative(&cwd)?;
            if !matches!(access.as_str(), "read-only" | "workspace-write") {
                return Err("Invalid Shell access role".into());
            }
            if let Some(network) = shell_network {
                network
                    .validate_for_access(&access)
                    .map_err(str::to_owned)?;
            }
            let cwd = working_directory(config, &relative)?;
            let mut environment = HashMap::new();
            if let Some(bindings) = tool_bindings {
                environment.insert("FORGEMCP_TOOL_BINDINGS".into(), bindings);
            }
            if let Some(setup) = tool_setup {
                environment.extend(setup.step_environment()?);
                if setup.ids().iter().any(|id| id == "python-pip") {
                    // Use the same validated, normalized project-relative cwd as MXC.
                    environment.insert(
                        "FORGEMCP_PYTHON_CWD".into(),
                        format!(r".\{}", relative.display()),
                    );
                }
                environment.insert(
                    "FORGEMCP_BINDING_HELPER".into(),
                    PROJECT_BINDING_HELPER.into(),
                );
            }
            environment.insert("FORGEMCP_POWERSHELL_COMMAND".into(), command.clone());
            let args = vec![
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                POWERSHELL_COMMAND.into(),
            ];
            serde_json::to_value(run_command(
                config,
                tool,
                RunSpec {
                    access: &access,
                    args: &args,
                    cwd: &cwd,
                    display_command: &command,
                    timeout_seconds,
                    extra_environment: environment,
                    allow_git_capability: false,
                    shell_network,
                },
            )?)
            .map_err(|_| "sandbox command result could not be encoded".to_string())
        }
        Request::GitStatus {} => git_status(config),
        Request::GitDiff { path, staged } => git_diff(config, path.as_deref(), staged),
        Request::GitStage {
            paths,
            expected_head_revision,
            expected_index_revision,
        } => git_stage_or_unstage(
            config,
            &paths,
            &expected_head_revision,
            &expected_index_revision,
            false,
        ),
        Request::GitUnstage {
            paths,
            expected_head_revision,
            expected_index_revision,
        } => {
            let paths = paths
                .into_iter()
                .map(|path| GitStagePath {
                    path,
                    expected_revision: None,
                })
                .collect::<Vec<_>>();
            git_stage_or_unstage(
                config,
                &paths,
                &expected_head_revision,
                &expected_index_revision,
                true,
            )
        }
        Request::GitCommit {
            message,
            expected_head_revision,
            expected_index_revision,
        } => git_commit(
            config,
            &message,
            &expected_head_revision,
            &expected_index_revision,
        ),
    }
}

fn read_request() -> Result<Launch, String> {
    let mut length = [0u8; 4];
    std::io::stdin()
        .lock()
        .read_exact(&mut length)
        .map_err(|_| "sandbox request frame header is invalid".to_string())?;
    let length = u32::from_le_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME {
        return Err("sandbox request frame length is invalid".into());
    }
    let mut payload = vec![0u8; length];
    std::io::stdin()
        .lock()
        .read_exact(&mut payload)
        .map_err(|_| "sandbox request frame body is invalid".to_string())?;
    serde_json::from_slice(&payload).map_err(|_| "sandbox request JSON is invalid".to_string())
}

fn write_response(response: Value) -> Result<(), String> {
    let encoded = serde_json::to_vec(&response)
        .map_err(|_| "sandbox response could not be encoded".to_string())?;
    if encoded.len() > MAX_RESPONSE_FRAME {
        return Err("sandbox response frame is too large".into());
    }
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(&(encoded.len() as u32).to_le_bytes())
        .and_then(|()| stdout.write_all(&encoded))
        .and_then(|()| stdout.flush())
        .map_err(|_| "sandbox response could not be written".to_string())
}

pub(super) fn serve() -> Result<(), String> {
    let launch = read_request()?;
    let response = match RuntimeConfig::prepare(launch)
        .and_then(|(config, request)| execute(&config, request))
    {
        Ok(value) => json!({ "ok": true, "value": value }),
        Err(error) => json!({ "ok": false, "fatal": false, "error": error }),
    };
    write_response(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_check_hint_requires_access_denied_at_the_drive_root() {
        let denied = std::io::Error::from_raw_os_error(5);
        let root = Path::new(r"C:\");
        let message = ancestor_lock_error(root, &denied);
        assert!(message.starts_with("approved application "));
        assert!(message.contains("[MXC_DRIVE_ROOT_DENIED]"));
        assert!(message.contains("If already inside a sandbox"));
        assert!(message.contains("forgemcp doctor"));
        assert!(!message.contains(r"C:\"));
        let subdir = ancestor_lock_error(Path::new(r"C:\private\bin"), &denied);
        assert_eq!(
            subdir,
            "approved application ancestor could not be locked (Windows error 5)."
        );
        let busy = ancestor_lock_error(root, &std::io::Error::from_raw_os_error(32));
        assert_eq!(
            busy,
            "approved application ancestor could not be locked (Windows error 32)."
        );
    }

    #[test]
    fn request_schema_rejects_capability_root_path_and_environment_injection() {
        for payload in [
            json!({
                "operation": "shell",
                "access": "workspace-write",
                "command": "Get-Location",
                "cwd": ".",
                "timeoutSeconds": 10,
                "capabilities": ["S-1-15-3-1"]
            }),
            json!({
                "operation": "shell",
                "access": "workspace-write",
                "command": "Get-Location",
                "cwd": "C:/",
                "timeoutSeconds": 10,
                "path": ["C:/Windows/System32"]
            }),
        ] {
            assert!(serde_json::from_value::<Request>(payload).is_err());
        }
    }

    #[test]
    fn controlled_git_request_schema_accepts_only_fixed_authority() {
        let request = json!({
            "operation": "git-stage",
            "paths": [{"path": "src/main.rs", "expectedRevision": "a".repeat(64)}],
            "expectedHeadRevision": "b".repeat(40),
            "expectedIndexRevision": "c".repeat(64)
        });
        assert!(serde_json::from_value::<Request>(request.clone()).is_ok());

        for injected in [
            ("access", json!("workspace-write")),
            ("capabilities", json!(["S-1-15-3-1"])),
            ("environment", json!({"PATH": "C:/"})),
            ("cwd", json!("C:/")),
        ] {
            let mut payload = request.clone();
            payload[injected.0] = injected.1;
            assert!(serde_json::from_value::<Request>(payload).is_err());
        }
    }

    #[test]
    fn relative_paths_and_change_paths_reject_escape() {
        assert!(safe_relative("src/bin").is_ok());
        assert!(safe_relative("../outside").is_err());
        assert!(safe_relative("C:/outside").is_err());
        assert_eq!(
            watch::normalize_change_path(r"src\main.rs").unwrap(),
            "src/main.rs"
        );
        assert!(watch::normalize_change_path("../outside").is_err());
    }

    #[test]
    fn launcher_lock_accepts_hardlinks_and_blocks_mutation() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "forgemcp-mxc-tool-hardlink-{}-{unique}",
                std::process::id()
            ));
        fs::create_dir_all(&root).unwrap();
        let executable = root.join("launcher.exe");
        let alias = root.join("launcher-alias.exe");
        fs::write(&executable, b"pinned-tool").unwrap();
        fs::hard_link(&executable, &alias).unwrap();
        let tool = Tool {
            path: executable,
            sha256: hex::encode(Sha256::digest(b"pinned-tool")),
        };

        let lock = lock_tool(&tool).unwrap();
        assert!(OpenOptions::new().write(true).open(&alias).is_err());
        drop(lock);
        OpenOptions::new().write(true).open(&alias).unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
