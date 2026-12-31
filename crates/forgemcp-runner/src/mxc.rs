use crate::{
    CommandResult, CommandTerminationReason, GitCommitResult, GitMutationResult, GitPrecondition,
    GitStagePath, GitStatusResult, IsolatedRunner, MAX_RUNNER_OUTPUT_BYTES,
    MAX_RUNNER_TIMEOUT_SECONDS, RunnerDescription, RunnerError, RunnerFuture, RunnerLimits,
    RunnerResult, ShellExecutionResult, ShellRequest,
};
use forgemcp_platform::{fill_secure_random, open_read_no_follow};
use forgemcp_protocol::shell_network_request::{SHELL_NETWORK_V1_HOST_ONLY, ShellNetworkRequestV1};
use forgemcp_protocol::tool_setup::ToolSetup;
use forgemcp_workspace::{SafeFs, WorkspaceChange};
use regex::{Regex, RegexBuilder};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

const MAX_HELPER_FRAME_BYTES: usize = 3 * 1024 * 1024;
// A raw control byte can expand to six bytes in a JSON string. Only replies
// need this headroom. The decoded output budget is checked separately.
const MAX_HELPER_RESPONSE_BYTES: usize = MAX_HELPER_FRAME_BYTES + 5 * MAX_RUNNER_OUTPUT_BYTES;
const MAX_ERROR_BYTES: usize = 500;
const MAX_PUBLIC_PATH_CHARS: usize = 1_000;
const REDACTED_PROJECT_ROOT: &str = "[redacted-project-root]";
const MXC_BACKEND: &str = "mxc-process-v1";
// These reach the trusted helper. Only the explicit allowlist built in
// mxc_runtime reaches the sandbox, with a private HOME and temp directory.
const HELPER_MACHINE_DISCOVERY_ENVIRONMENT: [&str; 12] = [
    "SystemDrive",
    "ComSpec",
    "USERPROFILE",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
];
const QUARANTINE_ERROR: &str =
    "MXC sandbox is quarantined; repair and re-enable this project before retrying.";

fn flexible_path_regex(value: &str) -> String {
    let mut expression = String::new();
    let mut literal = String::new();
    for character in value.chars() {
        if matches!(character, '\\' | '/') {
            expression.push_str(&regex::escape(&literal));
            literal.clear();
            expression.push_str(r"[\\/]");
        } else {
            literal.push(character);
        }
    }
    expression.push_str(&regex::escape(&literal));
    expression
}

enum RedactionRoot {
    Project,
    ScratchParent,
}

fn root_redaction_pattern(root: &Path, kind: RedactionRoot) -> RunnerResult<Regex> {
    let project_root = root.to_string_lossy();
    let project_root = project_root
        .strip_prefix("\\\\?\\")
        .or_else(|| project_root.strip_prefix("//?/"))
        .unwrap_or(&project_root);
    if project_root.is_empty() {
        return Err(RunnerError::denied(
            "MXC sandbox path redaction root is empty.",
        ));
    }
    // A scratch parent can have similarly named siblings in the user's Temp.
    // Preserve the delimiter and leave those unrelated tool paths intact.
    let boundary = match kind {
        RedactionRoot::Project => "",
        RedactionRoot::ScratchParent => r#"(?P<end>[\\/\s"'<>|:;,)]|$)"#,
    };
    let expression = format!(
        r"(?:[\\/][\\/]\?[\\/])?{}{boundary}",
        flexible_path_regex(project_root)
    );
    RegexBuilder::new(&expression)
        .case_insensitive(cfg!(windows))
        .build()
        .map_err(|_| RunnerError::denied("MXC sandbox path redaction could not be initialized."))
}

fn redact_with_patterns(value: &str, patterns: &[Regex]) -> String {
    let replacement = format!("{REDACTED_PROJECT_ROOT}$end");
    patterns.iter().fold(value.to_owned(), |current, pattern| {
        pattern
            .replace_all(&current, replacement.as_str())
            .into_owned()
    })
}

fn normalize_error_controls(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn truncate_utf8_bytes(value: &str, maximum: usize) -> String {
    if value.len() <= maximum {
        return value.to_owned();
    }
    let mut end = maximum;
    while !value.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    value[..end].to_owned()
}

fn sanitize_error_text(value: &str, redaction_patterns: &[Regex]) -> String {
    let normalized = normalize_error_controls(value);
    let redacted = redact_with_patterns(&normalized, redaction_patterns);
    let compact = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_utf8_bytes(&compact, MAX_ERROR_BYTES)
}

fn sanitize_command_result(
    mut result: CommandResult,
    redaction_patterns: &[Regex],
) -> RunnerResult<CommandResult> {
    if result.stdout.len().saturating_add(result.stderr.len()) > MAX_RUNNER_OUTPUT_BYTES {
        return Err(RunnerError::denied(
            "MXC helper returned oversized command output.",
        ));
    }
    validate_command_termination(&result)?;
    result.stdout = redact_with_patterns(&result.stdout, redaction_patterns);
    result.stderr = redact_with_patterns(&result.stderr, redaction_patterns);
    if result.stdout.len().saturating_add(result.stderr.len()) > MAX_RUNNER_OUTPUT_BYTES {
        return Err(RunnerError::denied(
            "MXC helper output exceeded its limit after path redaction.",
        ));
    }
    Ok(result)
}

fn validate_command_termination(value: &CommandResult) -> RunnerResult<()> {
    let valid = match value.termination_reason {
        None => {
            !value.termination_requested_by_server
                && !value.timed_out
                && (!value.output_limit_exceeded || value.truncated)
        }
        Some(CommandTerminationReason::Timeout) => {
            value.termination_requested_by_server && value.timed_out
        }
        Some(CommandTerminationReason::OutputLimit) => {
            value.termination_requested_by_server
                && !value.timed_out
                && value.output_limit_exceeded
                && value.truncated
        }
    };
    if !valid {
        return Err(RunnerError::denied(
            "MXC helper returned an inconsistent command termination result.",
        ));
    }
    Ok(())
}

fn sanitize_git_status(mut value: GitStatusResult) -> RunnerResult<GitStatusResult> {
    let invalid_header = !value.is_repository
        || value.entries.len() > 50_000
        || value
            .branch
            .as_ref()
            .is_some_and(|branch| branch.len() > 1_000 || branch.contains(['\0', '\r', '\n']))
        || value
            .head_revision
            .as_deref()
            .is_none_or(|revision| !valid_head_revision(revision))
        || value
            .index_revision
            .as_deref()
            .is_none_or(|revision| !is_sha256(revision))
        || value.stderr.is_some()
        || value.clean != value.entries.is_empty();
    if invalid_header {
        return Err(RunnerError::denied(
            "MXC helper returned an invalid Git status.",
        ));
    }

    let mut paths = BTreeSet::new();
    for entry in &mut value.entries {
        if entry.index_status.chars().count() != 1
            || entry.work_tree_status.chars().count() != 1
            || entry.path.len() > 4_096
            || entry.work_tree_revision.is_some()
        {
            return Err(RunnerError::denied(
                "MXC helper returned an invalid Git status.",
            ));
        }
        entry.path = safe_relative(&entry.path, false)?;
        if !paths.insert(entry.path.clone()) {
            return Err(RunnerError::denied(
                "MXC helper returned duplicate Git status paths.",
            ));
        }
    }
    Ok(value)
}

fn sanitize_git_mutation_result(
    mut value: GitMutationResult,
    expected_paths: &[String],
    expected_head_revision: &str,
) -> RunnerResult<GitMutationResult> {
    if value.head_revision != expected_head_revision
        || !valid_head_revision(&value.head_revision)
        || !is_sha256(&value.index_revision)
        || value.paths.len() != expected_paths.len()
    {
        return Err(RunnerError::denied(
            "MXC helper returned an invalid Git mutation result.",
        ));
    }
    for path in &mut value.paths {
        *path = safe_relative(path, true)?;
    }
    if value.paths.as_slice() != expected_paths {
        return Err(RunnerError::denied(
            "MXC helper returned mismatched Git mutation paths.",
        ));
    }
    Ok(value)
}

fn sanitize_git_commit_result(
    value: GitCommitResult,
    expected_message: &str,
    expected_head_revision: &str,
    expected_index_revision: &str,
) -> RunnerResult<GitCommitResult> {
    if value.previous_head_revision != expected_head_revision
        || value.index_revision != expected_index_revision
        || !valid_head_revision(&value.previous_head_revision)
        || value.head_revision == "unborn"
        || value.head_revision == value.previous_head_revision
        || !valid_head_revision(&value.head_revision)
        || !is_sha256(&value.index_revision)
        || value.message != expected_message
    {
        return Err(RunnerError::denied(
            "MXC helper returned an invalid Git commit result.",
        ));
    }
    Ok(value)
}

fn valid_head_revision(value: &str) -> bool {
    value == "unborn" || matches!(value.len(), 40 | 64) && is_lower_hex(value)
}

async fn inspect_revision(workspace: Arc<SafeFs>, path: String) -> RunnerResult<Option<String>> {
    tokio::task::spawn_blocking(move || workspace.inspect_file_revision(&path))
        .await
        .map_err(|_| RunnerError::denied("Project revision inspection stopped unexpectedly."))?
        .map_err(|error| RunnerError::denied(error.message()))
}

fn validate_timeout(timeout: u64) -> RunnerResult<()> {
    if timeout == 0 || timeout > MAX_RUNNER_TIMEOUT_SECONDS {
        return Err(RunnerError::denied(format!(
            "timeoutSeconds must be an integer from 1 through {MAX_RUNNER_TIMEOUT_SECONDS}."
        )));
    }
    Ok(())
}

fn validate_git_paths(paths: Vec<String>, maximum: usize) -> RunnerResult<Vec<String>> {
    if paths.is_empty() || paths.len() > maximum {
        return Err(RunnerError::denied(
            "Git path count is outside the allowed range.",
        ));
    }
    let mut unique = BTreeSet::new();
    let mut checked = Vec::with_capacity(paths.len());
    for path in paths {
        let path = safe_public_relative(&path, true)?;
        if !unique.insert(path.clone()) {
            return Err(RunnerError::denied("Git paths must be unique."));
        }
        checked.push(path);
    }
    Ok(checked)
}

fn validate_git_precondition(precondition: &GitPrecondition) -> RunnerResult<()> {
    let head = &precondition.expected_head_revision;
    if head != "unborn" && (!matches!(head.len(), 40 | 64) || !is_lower_hex(head)) {
        return Err(RunnerError::denied(
            "Expected Git HEAD revision is invalid.",
        ));
    }
    if !is_sha256(&precondition.expected_index_revision) {
        return Err(RunnerError::denied(
            "Expected Git index revision is invalid.",
        ));
    }
    Ok(())
}

fn safe_relative(value: &str, allow_dot: bool) -> RunnerResult<String> {
    if value.is_empty() || value.contains('\0') || Path::new(value).is_absolute() {
        return Err(RunnerError::denied("Path must be project-relative."));
    }
    let normalized = value.replace('\\', "/");
    if normalized.starts_with('/') || normalized.len() >= 2 && normalized.as_bytes()[1] == b':' {
        return Err(RunnerError::denied("Path must be project-relative."));
    }
    let mut segments = Vec::new();
    for segment in normalized.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains(':') {
            return Err(RunnerError::denied("Path must be project-relative."));
        }
        if [".git", ".forgemcp", ".godot"]
            .iter()
            .any(|reserved| segment.eq_ignore_ascii_case(reserved))
            || segment
                .get(..".forgemcp-txn-".len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(".forgemcp-txn-"))
        {
            return Err(RunnerError::denied(
                "Path cannot address protected project metadata.",
            ));
        }
        segments.push(segment);
    }
    if segments.is_empty() {
        if allow_dot && normalized == "." {
            Ok(".".to_owned())
        } else {
            Err(RunnerError::denied("Path must identify a project entry."))
        }
    } else {
        Ok(segments.join("/"))
    }
}

fn safe_public_relative(value: &str, allow_dot: bool) -> RunnerResult<String> {
    if value.chars().take(MAX_PUBLIC_PATH_CHARS + 1).count() > MAX_PUBLIC_PATH_CHARS {
        return Err(RunnerError::denied(format!(
            "Path must contain at most {MAX_PUBLIC_PATH_CHARS} characters."
        )));
    }
    safe_relative(value, allow_dot)
}

fn validate_git_stage_path(value: &str, expected_revision: Option<&str>) -> RunnerResult<String> {
    let path = safe_public_relative(value, true)?;
    if path == "." {
        if expected_revision.is_some() {
            return Err(RunnerError::denied(
                "The project root cannot use a file revision precondition.",
            ));
        }
    } else if expected_revision.is_some_and(|value| !is_sha256(value)) {
        return Err(RunnerError::denied("Git stage path revision is invalid."));
    }
    Ok(path)
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && is_lower_hex(value)
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

#[derive(Clone)]
pub struct MxcRunnerConfiguration {
    pub project_device: u64,
    pub project_file: u64,
    pub private_root: PathBuf,
    /// Trusted parent for per-call Shell scratch. Never granted to the guest.
    pub shell_scratch_parent: PathBuf,
    pub tool_setup: Option<ToolSetup>,
    pub tool_bindings: Option<String>,
    pub tool_roots: Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>,
    pub excluded_tool_roots: Vec<PathBuf>,
    pub helper_path: PathBuf,
    pub helper_sha256: String,
    pub project_root: PathBuf,
    pub git_available: bool,
    pub limits: RunnerLimits,
    pub revision_salt: String,
    pub network: String,
}

/// One unique scratch directory per invocation, including queued commands.
/// The controller owns it so cancellation of the helper also cleans up.
struct Scratch {
    path: PathBuf,
    // Do not allow the parent to be renamed while cleanup still uses it.
    _parent: std::fs::File,
}

impl Scratch {
    fn for_shell(preferred: &Path, registry: &Path) -> RunnerResult<Self> {
        // The user's Temp cleaner can remove the empty parent between calls.
        // The registry is already private and pinned before we write there.
        match Self::create(preferred) {
            Err(_) if preferred != registry => Self::create(registry),
            other => other,
        }
    }

    fn create(parent: &Path) -> RunnerResult<Self> {
        let invalid = || RunnerError::denied("MXC scratch parent is unavailable or redirected.");
        let pin = forgemcp_platform::open_directory_no_follow(parent).map_err(|_| invalid())?;
        let info = forgemcp_platform::file_inspection(&pin).map_err(|_| invalid())?;
        if !info.is_directory || info.identity.reparse_point {
            return Err(invalid());
        }
        #[cfg(windows)]
        {
            let canonical = std::fs::canonicalize(parent).map_err(|_| invalid())?;
            let canonical = canonical.to_string_lossy();
            let actual = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical);
            let requested = parent.to_string_lossy();
            let requested = requested.strip_prefix(r"\\?\").unwrap_or(&requested);
            if !actual.eq_ignore_ascii_case(&requested.replace('/', "\\")) {
                return Err(invalid());
            }
        }
        // HOME and TEMP are inherited by Windows tools that still limit path
        // lengths at startup. Keep this component short and exclusive.
        let mut nonce = [0u8; 12];
        fill_secure_random(&mut nonce)
            .map_err(|_| RunnerError::denied("Cannot generate a private MXC scratch name."))?;
        let path = parent.join(format!("s{}", hex::encode(nonce)));
        std::fs::create_dir(&path)
            .map_err(|_| RunnerError::denied("Cannot create private MXC scratch directory."))?;
        Ok(Self { path, _parent: pin })
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Serialize)]
#[serde(tag = "operation", rename_all = "kebab-case")]
enum HelperRequest<'a> {
    Verify,
    Shell {
        access: &'a str,
        #[serde(rename = "toolSetupV1", skip_serializing_if = "Option::is_none")]
        tool_setup: Option<&'a ToolSetup>,
        #[serde(rename = "toolBindings", skip_serializing_if = "Option::is_none")]
        tool_bindings: Option<&'a str>,
        #[serde(rename = "shellNetworkV1", skip_serializing_if = "Option::is_none")]
        shell_network: Option<ShellNetworkRequestV1>,
        command: &'a str,
        cwd: &'a str,
        #[serde(rename = "timeoutSeconds")]
        timeout_seconds: u64,
    },
    GitStatus,
    GitDiff {
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<&'a str>,
        staged: bool,
    },
    GitStage {
        paths: &'a [GitStagePath],
        #[serde(rename = "expectedHeadRevision")]
        expected_head_revision: &'a str,
        #[serde(rename = "expectedIndexRevision")]
        expected_index_revision: &'a str,
    },
    GitUnstage {
        paths: &'a [String],
        #[serde(rename = "expectedHeadRevision")]
        expected_head_revision: &'a str,
        #[serde(rename = "expectedIndexRevision")]
        expected_index_revision: &'a str,
    },
    GitCommit {
        message: &'a str,
        #[serde(rename = "expectedHeadRevision")]
        expected_head_revision: &'a str,
        #[serde(rename = "expectedIndexRevision")]
        expected_index_revision: &'a str,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HelperExecutionResult {
    #[serde(flatten)]
    command: CommandResult,
    changes: Vec<WorkspaceChange>,
    changes_truncated: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperSuccessResponse<T> {
    ok: bool,
    value: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperFailureResponse {
    ok: bool,
    fatal: bool,
    error: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperVerifyResult {
    verified: bool,
    backend: String,
    network: String,
    #[serde(default)]
    git_available: bool,
    #[serde(default)]
    shell_network_v1: Vec<String>,
}

fn verification_matches(result: &HelperVerifyResult, expected_network: &str) -> bool {
    result.verified
        && result.backend == MXC_BACKEND
        && result.network == expected_network
        && result
            .shell_network_v1
            .iter()
            .all(|mode| mode == SHELL_NETWORK_V1_HOST_ONLY)
}

pub struct MxcRunner {
    configuration: MxcRunnerConfiguration,
    limiter: Arc<Semaphore>,
    quarantined: AtomicBool,
    unavailable: AtomicBool,
    git_available: AtomicBool,
    host_loopback_verified: AtomicBool,
    active_helpers: Arc<AtomicUsize>,
    peak_helpers: Arc<AtomicUsize>,
    project_root_patterns: Vec<Regex>,
}

impl MxcRunner {
    pub fn open(
        configuration: MxcRunnerConfiguration,
        limiter: Arc<Semaphore>,
    ) -> RunnerResult<Self> {
        if !configuration.helper_path.is_absolute()
            || !configuration.project_root.is_absolute()
            || !configuration.private_root.is_absolute()
            || configuration
                .private_root
                .parent()
                .and_then(Path::parent)
                .is_none()
            || !configuration.shell_scratch_parent.is_absolute()
            || configuration.shell_scratch_parent.parent().is_none()
            || configuration.helper_sha256.len() != 64
            || configuration.revision_salt.is_empty()
            || configuration.network != "none"
        {
            return Err(RunnerError::denied("MXC runner configuration is invalid."));
        }
        verify_helper(&configuration.helper_path, &configuration.helper_sha256)?;
        let mut project_root_patterns = vec![
            root_redaction_pattern(&configuration.project_root, RedactionRoot::Project)?,
            root_redaction_pattern(&configuration.private_root, RedactionRoot::Project)?,
            root_redaction_pattern(
                &configuration.shell_scratch_parent,
                RedactionRoot::ScratchParent,
            )?,
        ];
        let registry = configuration
            .private_root
            .parent()
            .expect("validated project storage");
        if registry != configuration.shell_scratch_parent {
            project_root_patterns.push(root_redaction_pattern(
                registry,
                RedactionRoot::ScratchParent,
            )?);
        }
        let git_available = configuration.git_available;
        Ok(Self {
            configuration,
            limiter,
            quarantined: AtomicBool::new(false),
            unavailable: AtomicBool::new(false),
            git_available: AtomicBool::new(git_available),
            host_loopback_verified: AtomicBool::new(false),
            active_helpers: Arc::new(AtomicUsize::new(0)),
            peak_helpers: Arc::new(AtomicUsize::new(0)),
            project_root_patterns,
        })
    }

    pub fn is_quarantined(&self) -> bool {
        self.quarantined.load(Ordering::Acquire)
    }

    pub fn peak_helpers(&self) -> usize {
        self.peak_helpers.load(Ordering::Acquire)
    }

    fn ensure_available(&self) -> RunnerResult<()> {
        if self.is_quarantined() {
            Err(RunnerError::denied(QUARANTINE_ERROR))
        } else {
            Ok(())
        }
    }

    fn quarantine(&self) {
        self.quarantined.store(true, Ordering::Release);
    }

    fn sanitize_command(&self, result: CommandResult) -> RunnerResult<CommandResult> {
        sanitize_command_result(result, &self.project_root_patterns)
    }

    fn sanitize_error(&self, value: &str) -> String {
        sanitize_error_text(value, &self.project_root_patterns)
    }

    async fn request<R, V>(
        &self,
        request: &HelperRequest<'_>,
        cancellation: CancellationToken,
        invalid_response: &'static str,
        validate: V,
    ) -> RunnerResult<R>
    where
        R: DeserializeOwned,
        V: FnOnce(R) -> RunnerResult<R>,
    {
        self.ensure_available()?;
        let permit = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(RunnerError::cancelled()),
            permit = self.limiter.clone().acquire_owned() => permit
                .map_err(|_| RunnerError::denied("MXC runner is shutting down."))?,
        };
        self.ensure_available()?;
        let config = &self.configuration;
        verify_helper(&config.helper_path, &config.helper_sha256)
            .inspect_err(|_| self.quarantine())?;
        // Keep Git's private index and object files on the original volume.
        // Shell needs the shortest available prefix for child process startup.
        let scratch = match request {
            HelperRequest::Shell { .. } => Scratch::for_shell(
                &config.shell_scratch_parent,
                config
                    .private_root
                    .parent()
                    .expect("validated project storage"),
            ),
            _ => Scratch::create(&config.private_root),
        }?;
        let frame = serde_json::json!({
            "projectRoot": {
                "path": config.project_root,
                "identity": { "device": config.project_device, "file": config.project_file },
            },
            "scratchRoot": scratch.path,
            "projectStorage": config.private_root,
            "toolRoots": (config.tool_roots)(),
            "excludedToolRoots": config.excluded_tool_roots,
            "request": request
        });
        let payload = serde_json::to_vec(&frame)
            .map_err(|_| RunnerError::denied("MXC request could not be encoded."))?;
        if payload.len() > MAX_HELPER_FRAME_BYTES {
            return Err(RunnerError::denied("MXC request exceeds its limit."));
        }
        let active = self.active_helpers.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak_helpers.fetch_max(active, Ordering::AcqRel);
        let _active = ActiveHelper {
            count: self.active_helpers.clone(),
        };
        let result = invoke_one_shot_helper(
            &self.configuration.helper_path,
            payload,
            matches!(request, HelperRequest::GitCommit { .. }),
            cancellation,
            &self.project_root_patterns,
        )
        .await;
        drop(scratch);
        drop(permit);
        let encoded = result.inspect_err(|error| {
            if !error.is_cancelled() {
                self.unavailable.store(true, Ordering::Release);
            }
        })?;
        if let Ok(response) = serde_json::from_slice::<HelperSuccessResponse<R>>(&encoded)
            && response.ok
        {
            self.unavailable.store(false, Ordering::Release);
            return validate(response.value).inspect_err(|_| self.quarantine());
        }
        if let Ok(response) = serde_json::from_slice::<HelperFailureResponse>(&encoded)
            && !response.ok
        {
            if response.fatal {
                self.quarantine();
            }
            self.unavailable.store(
                response.error.starts_with("approved application ")
                    || response.error.starts_with("MXC "),
                Ordering::Release,
            );
            return Err(RunnerError::denied(self.sanitize_error(&response.error)));
        }
        {
            self.quarantine();
            Err(RunnerError::denied(invalid_response))
        }
    }
}

impl IsolatedRunner for MxcRunner {
    fn describe(&self) -> RunnerDescription {
        RunnerDescription {
            kind: "native".to_owned(),
            engine: "windows-mxc-process".to_owned(),
            available: !self.is_quarantined() && !self.unavailable.load(Ordering::Acquire),
            control_plane: "local-one-shot-helper".to_owned(),
            production_separated: true,
            security_level: "windows-mxc-process".to_owned(),
            warning: "Commands are bounded by Microsoft MXC. Shell cannot write Git metadata."
                .to_owned(),
            network: self.configuration.network.clone(),
            configured_images: Vec::new(),
            limits: self.configuration.limits.clone(),
            revision_salt: self.configuration.revision_salt.clone(),
            manifest_revision: None,
            identities: Some(
                ["read-only", "workspace-write", "git"]
                    .map(str::to_owned)
                    .to_vec(),
            ),
        }
    }

    fn is_native(&self) -> bool {
        true
    }

    fn is_quarantined(&self) -> bool {
        MxcRunner::is_quarantined(self)
    }

    fn native_git_available(&self) -> bool {
        self.configuration.git_available && self.git_available.load(Ordering::Acquire)
    }

    fn host_loopback_available(&self) -> bool {
        !self.is_quarantined()
            && !self.unavailable.load(Ordering::Acquire)
            && self.host_loopback_verified.load(Ordering::Acquire)
    }

    fn verify_available(&self, cancellation: CancellationToken) -> RunnerFuture<'_, ()> {
        Box::pin(async move {
            let result: HelperVerifyResult = self
                .request(
                    &HelperRequest::Verify,
                    cancellation,
                    "MXC helper returned an invalid verification result.",
                    Ok,
                )
                .await?;
            self.git_available
                .store(result.git_available, Ordering::Release);
            if !verification_matches(&result, &self.configuration.network) {
                self.host_loopback_verified.store(false, Ordering::Release);
                self.quarantine();
                return Err(RunnerError::denied("MXC helper verification failed."));
            }
            self.host_loopback_verified.store(
                result
                    .shell_network_v1
                    .iter()
                    .any(|mode| mode == SHELL_NETWORK_V1_HOST_ONLY),
                Ordering::Release,
            );
            Ok(())
        })
    }

    fn execute_shell(
        &self,
        _workspace: Arc<SafeFs>,
        request: ShellRequest,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, ShellExecutionResult> {
        Box::pin(async move {
            validate_timeout(request.timeout_seconds)?;
            if let Some(network) = request.network {
                network
                    .validate_for_role(request.access.role())
                    .map_err(RunnerError::denied)?;
                if !self.host_loopback_verified.load(Ordering::Acquire) {
                    return Err(RunnerError::denied(
                        "MXC host-loopback networking is unavailable for this runner.",
                    ));
                }
            }
            let access = request.access.as_str();
            let output: HelperExecutionResult = self
                .request(
                    &HelperRequest::Shell {
                        access,
                        tool_setup: self
                            .configuration
                            .tool_setup
                            .as_ref()
                            .filter(|_| access == "workspace-write"),
                        tool_bindings: self
                            .configuration
                            .tool_bindings
                            .as_deref()
                            .filter(|_| access == "workspace-write"),
                        shell_network: request.network,
                        command: &request.command,
                        cwd: &request.cwd,
                        timeout_seconds: request.timeout_seconds,
                    },
                    cancellation,
                    "MXC helper returned an invalid Shell result.",
                    |value: HelperExecutionResult| {
                        let command = self.sanitize_command(value.command)?;
                        Ok(HelperExecutionResult { command, ..value })
                    },
                )
                .await?;
            Ok(ShellExecutionResult {
                changes: output.changes,
                truncated: output.changes_truncated,
                history_recorded: false,
                result: output.command,
            })
        })
    }

    fn git_status(
        &self,
        workspace: Arc<SafeFs>,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitStatusResult> {
        Box::pin(async move {
            self.require_git()?;
            let mut result: GitStatusResult = self
                .request(
                    &HelperRequest::GitStatus,
                    cancellation,
                    "MXC helper returned an invalid Git status.",
                    sanitize_git_status,
                )
                .await?;
            for entry in &mut result.entries {
                entry.work_tree_revision = if entry.work_tree_status == "D" {
                    None
                } else {
                    inspect_revision(workspace.clone(), entry.path.clone()).await?
                };
            }
            Ok(result)
        })
    }

    fn git_diff(
        &self,
        _workspace: Arc<SafeFs>,
        relative_path: Option<&str>,
        staged: bool,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, CommandResult> {
        let relative_path = relative_path.map(str::to_owned);
        Box::pin(async move {
            self.require_git()?;
            let path = relative_path
                .as_deref()
                .map(|value| safe_public_relative(value, true))
                .transpose()?;
            self.request(
                &HelperRequest::GitDiff {
                    path: path.as_deref(),
                    staged,
                },
                cancellation,
                "MXC helper returned an invalid Git diff result.",
                |value| self.sanitize_command(value),
            )
            .await
        })
    }

    fn git_stage(
        &self,
        workspace: Arc<SafeFs>,
        paths: Vec<GitStagePath>,
        precondition: GitPrecondition,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitMutationResult> {
        Box::pin(async move {
            self.require_git()?;
            if paths.is_empty() || paths.len() > 100 {
                return Err(RunnerError::denied(
                    "Git path count is outside the allowed range.",
                ));
            }
            let mut checked = Vec::with_capacity(paths.len());
            let mut unique = BTreeSet::new();
            for item in paths {
                let path = validate_git_stage_path(&item.path, item.expected_revision.as_deref())?;
                if !unique.insert(path.clone()) {
                    return Err(RunnerError::denied("Git stage paths must be unique."));
                }
                let actual = if path == "." {
                    None
                } else {
                    inspect_revision(workspace.clone(), path.clone()).await?
                };
                if actual != item.expected_revision {
                    return Err(RunnerError::denied(format!(
                        "Git stage path revision changed: {path}."
                    )));
                }
                checked.push(GitStagePath {
                    path,
                    expected_revision: actual,
                });
            }
            validate_git_precondition(&precondition)?;
            let expected_paths = checked
                .iter()
                .map(|item| item.path.clone())
                .collect::<Vec<_>>();
            let expected_head = precondition.expected_head_revision.clone();
            self.request(
                &HelperRequest::GitStage {
                    paths: &checked,
                    expected_head_revision: &precondition.expected_head_revision,
                    expected_index_revision: &precondition.expected_index_revision,
                },
                cancellation,
                "MXC helper returned an invalid Git mutation result.",
                |value| sanitize_git_mutation_result(value, &expected_paths, &expected_head),
            )
            .await
        })
    }

    fn git_unstage(
        &self,
        paths: Vec<String>,
        precondition: GitPrecondition,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitMutationResult> {
        Box::pin(async move {
            self.require_git()?;
            let paths = validate_git_paths(paths, 100)?;
            validate_git_precondition(&precondition)?;
            let expected_paths = paths.clone();
            let expected_head = precondition.expected_head_revision.clone();
            self.request(
                &HelperRequest::GitUnstage {
                    paths: &paths,
                    expected_head_revision: &precondition.expected_head_revision,
                    expected_index_revision: &precondition.expected_index_revision,
                },
                cancellation,
                "MXC helper returned an invalid Git mutation result.",
                |value| sanitize_git_mutation_result(value, &expected_paths, &expected_head),
            )
            .await
        })
    }

    fn git_commit(
        &self,
        message: &str,
        precondition: GitPrecondition,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitCommitResult> {
        let message = message.to_owned();
        Box::pin(async move {
            self.require_git()?;
            if message.trim().is_empty() || message.len() > 10_000 || message.contains('\0') {
                return Err(RunnerError::denied("Git commit message is invalid."));
            }
            validate_git_precondition(&precondition)?;
            let expected_head = precondition.expected_head_revision.clone();
            let expected_index = precondition.expected_index_revision.clone();
            self.request(
                &HelperRequest::GitCommit {
                    message: &message,
                    expected_head_revision: &precondition.expected_head_revision,
                    expected_index_revision: &precondition.expected_index_revision,
                },
                cancellation,
                "MXC helper returned an invalid Git commit result.",
                |value| {
                    sanitize_git_commit_result(value, &message, &expected_head, &expected_index)
                },
            )
            .await
        })
    }
}

impl MxcRunner {
    fn require_git(&self) -> RunnerResult<()> {
        if self.native_git_available() {
            Ok(())
        } else {
            Err(RunnerError::denied(
                "Controlled Git is unavailable for this project boundary.",
            ))
        }
    }
}

struct ActiveHelper {
    count: Arc<AtomicUsize>,
}

impl Drop for ActiveHelper {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn invoke_one_shot_helper(
    helper: &Path,
    payload: Vec<u8>,
    git_commit: bool,
    cancellation: CancellationToken,
    redaction_patterns: &[Regex],
) -> RunnerResult<Vec<u8>> {
    let mut command = Command::new(helper);
    command
        .arg("--serve-mxc")
        .env_clear()
        .env(
            "SystemRoot",
            std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned()),
        )
        .env(
            "windir",
            std::env::var("windir").unwrap_or_else(|_| "C:\\Windows".to_owned()),
        );
    for name in HELPER_MACHINE_DISCOVERY_ENVIRONMENT {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    // Only the trusted commit helper may need the global config location.
    // Its MXC child still gets a private HOME and GIT_CONFIG_GLOBAL=NUL.
    if git_commit {
        for name in ["HOME", "XDG_CONFIG_HOME", "GIT_CONFIG_GLOBAL"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
    }
    invoke_helper_process(command, payload, cancellation, redaction_patterns).await
}

async fn invoke_helper_process(
    mut command: Command,
    payload: Vec<u8>,
    cancellation: CancellationToken,
    redaction_patterns: &[Regex],
) -> RunnerResult<Vec<u8>> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command
        .spawn()
        .map_err(|_| RunnerError::denied("MXC helper failed to start."))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| RunnerError::denied("MXC helper input is unavailable."))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| RunnerError::denied("MXC helper output is unavailable."))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| RunnerError::denied("MXC helper diagnostics are unavailable."))?;
    let writer = tokio::spawn(async move {
        stdin
            .write_all(&(payload.len() as u32).to_le_bytes())
            .await?;
        stdin.write_all(&payload).await?;
        stdin.flush().await?;
        drop(stdin);
        Ok::<(), std::io::Error>(())
    });
    let reader = tokio::spawn(async move {
        let mut header = [0u8; 4];
        stdout.read_exact(&mut header).await?;
        let length = u32::from_le_bytes(header) as usize;
        if length == 0 || length > MAX_HELPER_RESPONSE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid MXC helper frame",
            ));
        }
        let mut response = vec![0u8; length];
        stdout.read_exact(&mut response).await?;
        Ok::<Vec<u8>, std::io::Error>(response)
    });
    let diagnostics = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stderr.take(64 * 1024).read_to_end(&mut bytes).await?;
        Ok::<Vec<u8>, std::io::Error>(bytes)
    });
    let status = tokio::select! {
        biased;
        () = cancellation.cancelled() => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(RunnerError::cancelled());
        }
        status = child.wait() => status
            .map_err(|_| RunnerError::denied("MXC helper did not exit cleanly."))?,
    };
    // Startup validation can exit before reading stdin or writing a response.
    // Keep the exit diagnostic instead of masking it with a broken pipe or EOF.
    let (input, output, diagnostics) = tokio::join!(writer, reader, diagnostics);
    let diagnostics = diagnostics
        .map_err(|_| RunnerError::denied("MXC helper diagnostics task failed."))?
        .unwrap_or_default();
    if !status.success() {
        let message = String::from_utf8_lossy(&diagnostics);
        return Err(RunnerError::denied(sanitize_error_text(
            &format!(
                "MXC helper failed closed ({status}). Run 'forgemcp doctor' for details. {message}"
            ),
            redaction_patterns,
        )));
    }
    input
        .map_err(|_| RunnerError::denied("MXC helper input task failed."))?
        .map_err(|_| RunnerError::denied("MXC helper input failed."))?;
    let response = output
        .map_err(|_| RunnerError::denied("MXC helper output task failed."))?
        .map_err(|error| {
            RunnerError::denied(format!(
                "MXC helper response frame failed ({:?}). Run 'forgemcp doctor' for details.",
                error.kind()
            ))
        })?;
    Ok(response)
}

fn verify_helper(path: &Path, expected_sha256: &str) -> RunnerResult<()> {
    let mut file = open_read_no_follow(path)
        .map_err(|_| RunnerError::denied("MXC helper could not be opened."))?;
    let metadata = file
        .metadata()
        .map_err(|_| RunnerError::denied("MXC helper could not be inspected."))?;
    if !metadata.is_file() {
        return Err(RunnerError::denied("MXC helper is not a regular file."));
    }
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = std::io::Read::read(&mut file, &mut buffer)
            .map_err(|_| RunnerError::denied("MXC helper could not be hashed."))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    if hex::encode(digest.finalize()) != expected_sha256 {
        return Err(RunnerError::denied("MXC helper identity changed."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versioned_setup_cannot_be_silently_skipped_by_the_previous_helper() {
        #[derive(Deserialize)]
        #[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
        enum PreviousRequest {
            Shell {
                #[serde(rename = "access")]
                _access: String,
                #[serde(rename = "toolSetup")]
                _setup: Option<String>,
                #[serde(rename = "toolBindings")]
                _bindings: Option<String>,
                #[serde(rename = "command")]
                _command: String,
                #[serde(rename = "cwd")]
                _cwd: String,
                #[serde(rename = "timeoutSeconds")]
                _timeout: u64,
            },
        }
        let setup = ToolSetup::BuiltIn {
            ids: vec!["go".into()],
        };
        let request = |tool_setup| {
            serde_json::to_value(HelperRequest::Shell {
                access: "workspace-write",
                tool_setup,
                tool_bindings: None,
                shell_network: None,
                command: "echo ok",
                cwd: ".",
                timeout_seconds: 2,
            })
            .unwrap()
        };
        assert!(serde_json::from_value::<PreviousRequest>(request(None)).is_ok());
        let wire = request(Some(&setup));
        assert_eq!(wire["toolSetupV1"]["ids"][0], "go");
        assert!(serde_json::from_value::<PreviousRequest>(wire).is_err());
    }

    #[test]
    fn versioned_shell_network_cannot_be_silently_skipped_by_the_previous_helper() {
        use forgemcp_protocol::shell_network::ShellNetworkRole;

        #[derive(Deserialize)]
        #[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
        enum PreviousRequest {
            Shell {
                #[serde(rename = "access")]
                _access: String,
                #[serde(rename = "toolSetupV1")]
                _setup: Option<ToolSetup>,
                #[serde(rename = "toolBindings")]
                _bindings: Option<String>,
                #[serde(rename = "command")]
                _command: String,
                #[serde(rename = "cwd")]
                _cwd: String,
                #[serde(rename = "timeoutSeconds")]
                _timeout: u64,
            },
        }
        let offline = serde_json::to_value(HelperRequest::Shell {
            access: "read-only",
            tool_setup: None,
            tool_bindings: None,
            shell_network: None,
            command: "echo ok",
            cwd: ".",
            timeout_seconds: 2,
        })
        .unwrap();
        assert!(offline.get("shellNetworkV1").is_none());
        assert!(serde_json::from_value::<PreviousRequest>(offline).is_ok());

        let host_only = ShellNetworkRequestV1::host_only(ShellNetworkRole::ReadOnly, 3).unwrap();
        let online = serde_json::to_value(HelperRequest::Shell {
            access: "read-only",
            tool_setup: None,
            tool_bindings: None,
            shell_network: Some(host_only),
            command: "echo ok",
            cwd: ".",
            timeout_seconds: 2,
        })
        .unwrap();
        assert_eq!(online["shellNetworkV1"]["mode"], "host-only");
        assert_eq!(online["shellNetworkV1"]["role"], "read-only");
        assert_eq!(online["shellNetworkV1"]["grantVersion"], 3);
        assert!(serde_json::from_value::<PreviousRequest>(online).is_err());
    }

    #[test]
    fn scratch_redaction_preserves_sibling_names_and_delimiters() {
        let patterns = [
            root_redaction_pattern(Path::new("C:/src"), RedactionRoot::Project).unwrap(),
            root_redaction_pattern(Path::new("C:/Temp/private"), RedactionRoot::ScratchParent)
                .unwrap(),
        ];
        assert_eq!(
            redact_with_patterns(
                r#"C:\src\file "C:/Temp/private" C:\Temp\private-tools\jbr C:\Temp\private\s1 C:/Temp/private"#,
                &patterns
            ),
            r#"[redacted-project-root]\file "[redacted-project-root]" C:\Temp\private-tools\jbr [redacted-project-root]\s1 [redacted-project-root]"#
        );
    }

    #[test]
    fn shell_scratch_falls_back_only_to_the_private_registry() {
        let registry = std::env::temp_dir().join(format!("mxc-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&registry).unwrap();
        let preferred = registry.join("missing");
        let scratch = Scratch::for_shell(&preferred, &registry).unwrap();
        assert_eq!(scratch.path.parent(), Some(registry.as_path()));
        let path = scratch.path.clone();
        drop(scratch);
        assert!(!path.exists());
        std::fs::remove_dir(&registry).unwrap();
        assert!(Scratch::for_shell(&preferred, &registry).is_err());
    }

    #[test]
    fn simultaneous_scratch_directories_are_private_and_cleaned_independently() {
        let parent = std::env::temp_dir().join(format!("mxc-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&parent).unwrap();
        let first = Scratch::create(&parent).unwrap();
        let second = Scratch::create(&parent).unwrap();
        assert_ne!(first.path, second.path);
        assert_eq!(first.path.parent(), Some(parent.as_path()));
        assert!(first.path.file_name().unwrap().len() <= 25);
        let path = first.path.clone();
        std::fs::write(path.join("temporary"), b"test").unwrap();
        drop(first);
        assert!(!path.exists());
        assert!(second.path.is_dir());
        drop(second);
        std::fs::remove_dir(parent).unwrap();
    }

    #[cfg(windows)]
    async fn run_helper_process_fixture(
        script: &str,
        payload: Vec<u8>,
        redaction_patterns: &[Regex],
    ) -> RunnerResult<Vec<u8>> {
        let system_root = std::env::var_os("SystemRoot").expect("Windows SystemRoot is available");
        let mut command = Command::new(
            Path::new(&system_root).join("System32/WindowsPowerShell/v1.0/powershell.exe"),
        );
        command.args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ]);
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            invoke_helper_process(
                command,
                payload,
                CancellationToken::new(),
                redaction_patterns,
            ),
        )
        .await
        .expect("helper transport fixture must finish promptly")
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn helper_early_exit_preserves_diagnostic_when_input_and_response_fail() {
        let error = run_helper_process_fixture(
            "[Console]::Error.WriteLine('sandbox boundary type or identity changed'); exit 23",
            vec![b' '; MAX_HELPER_FRAME_BYTES],
            &[],
        )
        .await
        .expect_err("startup validation failure must reject the request");

        let message = error.message();
        assert!(message.contains("failed closed"), "{message}");
        assert!(message.contains("23"), "{message}");
        assert!(message.contains("sandbox boundary type or identity changed"));
        assert!(message.contains("'forgemcp doctor'"));
        assert!(message.contains("failed closed"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn helper_nonzero_exit_rejects_valid_frame_and_redacts_bounded_diagnostics() {
        let patterns =
            [
                root_redaction_pattern(Path::new("C:/private/project"), RedactionRoot::Project)
                    .expect("project path redaction pattern"),
            ];
        let error = run_helper_process_fixture(
            r"[Console]::OpenStandardInput().CopyTo([IO.Stream]::Null)
              [Console]::OpenStandardOutput().Write([byte[]](2,0,0,0,123,125),0,6)
              [Console]::Error.WriteLine(('C:\private\project failure ' * 1000))
              exit 42",
            b"{}".to_vec(),
            &patterns,
        )
        .await
        .expect_err("a response frame cannot override an unsuccessful helper exit");

        let message = error.message();
        assert!(message.contains("42"), "{message}");
        assert!(message.contains(REDACTED_PROJECT_ROOT));
        assert!(!message.contains("private"));
        assert!(!message.contains(['\r', '\n']));
        assert!(message.len() <= MAX_ERROR_BYTES);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn helper_success_with_incomplete_frame_reports_protocol_failure() {
        let error = run_helper_process_fixture(
            r"[Console]::OpenStandardInput().CopyTo([IO.Stream]::Null)
              [Console]::OpenStandardOutput().Write([byte[]](5,0,0,0,123,125),0,6)",
            b"{}".to_vec(),
            &[],
        )
        .await
        .expect_err("an incomplete frame must not be accepted as a successful response");

        assert!(
            error
                .message()
                .contains("response frame failed (UnexpectedEof)")
        );
        assert!(error.message().contains("'forgemcp doctor'"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn helper_success_returns_complete_frame() {
        let response = run_helper_process_fixture(
            r"[Console]::OpenStandardInput().CopyTo([IO.Stream]::Null)
              [Console]::OpenStandardOutput().Write([byte[]](2,0,0,0,123,125),0,6)",
            b"{}".to_vec(),
            &[],
        )
        .await
        .expect("complete helper response should be preserved");

        assert_eq!(response, b"{}");
    }

    #[test]
    fn successful_shell_result_accepts_missing_optional_termination_reason() {
        let response: HelperSuccessResponse<HelperExecutionResult> = serde_json::from_slice(
            br#"{"ok":true,"value":{"command":"$null","exitCode":0,"signal":null,"timedOut":false,"truncated":false,"outputLimitExceeded":false,"terminationRequestedByServer":false,"durationMs":1,"stdout":"","stderr":"","changes":[],"changesTruncated":false}}"#,
        )
        .expect("successful helper response should deserialize directly into its result type");

        assert!(response.ok);
        assert_eq!(response.value.command.exit_code, Some(0));
        assert!(response.value.command.termination_reason.is_none());
    }

    #[test]
    fn verification_accepts_only_the_current_mxc_backend() {
        let current = HelperVerifyResult {
            verified: true,
            backend: "mxc-process-v1".into(),
            network: "none".into(),
            git_available: true,
            shell_network_v1: vec!["host-only".into()],
        };
        let legacy = HelperVerifyResult {
            verified: true,
            backend: "unsupported-backend".into(),
            network: "none".into(),
            git_available: true,
            shell_network_v1: vec![],
        };
        let unknown_mode = HelperVerifyResult {
            verified: true,
            backend: "mxc-process-v1".into(),
            network: "none".into(),
            git_available: true,
            shell_network_v1: vec!["internet-only".into()],
        };

        assert!(verification_matches(&current, "none"));
        assert!(!verification_matches(&legacy, "none"));
        assert!(!verification_matches(&current, "proxy"));
        assert!(!verification_matches(&unknown_mode, "none"));
    }
}
