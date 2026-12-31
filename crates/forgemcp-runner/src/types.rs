use forgemcp_protocol::shell_network::ShellNetworkRole;
use forgemcp_protocol::shell_network_request::ShellNetworkRequestV1;
use forgemcp_workspace::WorkspaceChange;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const MAX_RUNNER_OUTPUT_BYTES: usize = 1024 * 1024;
pub const MAX_RUNNER_TIMEOUT_SECONDS: u64 = 300;
pub const MAX_SHELL_COMMAND_CHARS: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommandTerminationReason {
    Timeout,
    OutputLimit,
}

impl CommandTerminationReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::OutputLimit => "output-limit",
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandResult {
    pub command: String,
    pub exit_code: Option<u32>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub truncated: bool,
    pub output_limit_exceeded: bool,
    pub termination_requested_by_server: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub termination_reason: Option<CommandTerminationReason>,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NativeShellAccess {
    ReadOnly,
    WorkspaceWrite,
}

#[derive(Clone, Debug)]
pub struct ShellRequest {
    pub command: String,
    pub cwd: String,
    pub access: NativeShellAccess,
    pub timeout_seconds: u64,
    /// Optional per-call network policy. `None` keeps the default offline `000` path.
    pub network: Option<ShellNetworkRequestV1>,
}

impl NativeShellAccess {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
        }
    }

    pub const fn role(self) -> ShellNetworkRole {
        match self {
            Self::ReadOnly => ShellNetworkRole::ReadOnly,
            Self::WorkspaceWrite => ShellNetworkRole::WorkspaceWrite,
        }
    }
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellExecutionResult {
    pub changes: Vec<WorkspaceChange>,
    pub truncated: bool,
    pub history_recorded: bool,
    pub result: CommandResult,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitStatusEntry {
    pub index_status: String,
    pub work_tree_status: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_tree_revision: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitStatusResult {
    pub is_repository: bool,
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// SHA-256 capability token for the logical staged tree, excluding volatile index metadata.
    pub index_revision: Option<String>,
    pub clean: bool,
    pub entries: Vec<GitStatusEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitStagePath {
    pub path: String,
    pub expected_revision: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitPrecondition {
    pub expected_head_revision: String,
    /// Latest logical staged-tree token returned by a Git status or mutation tool.
    pub expected_index_revision: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitMutationResult {
    pub head_revision: String,
    /// SHA-256 capability token for the logical staged tree after the mutation.
    pub index_revision: String,
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitCommitResult {
    pub previous_head_revision: String,
    pub head_revision: String,
    /// SHA-256 capability token for the logical staged tree after the commit.
    pub index_revision: String,
    pub message: String,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerDescription {
    pub kind: String,
    pub engine: String,
    pub available: bool,
    pub control_plane: String,
    pub production_separated: bool,
    pub security_level: String,
    pub warning: String,
    pub network: String,
    pub configured_images: Vec<String>,
    pub limits: RunnerLimits,
    pub revision_salt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identities: Option<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RunnerLimits {
    pub workspace_bytes: u64,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GitIdentity {
    pub name: String,
    pub email: String,
}

#[derive(Debug)]
pub struct RunnerError {
    message: String,
    cancelled: bool,
}

impl RunnerError {
    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancelled: false,
        }
    }

    pub fn cancelled() -> Self {
        Self {
            message: "Isolated runner operation was cancelled.".into(),
            cancelled: true,
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }
}

impl std::fmt::Display for RunnerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RunnerError {}

pub type RunnerResult<T> = Result<T, RunnerError>;
