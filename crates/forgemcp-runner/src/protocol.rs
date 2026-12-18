use crate::{CommandResult, GitStatusResult, RunnerError, RunnerLimits, RunnerResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const REMOTE_RUNNER_PROTOCOL_VERSION: &str = "2";
pub const MAX_REMOTE_RUNNER_REQUEST_BYTES: usize = 8 * 1024;
pub const MAX_REMOTE_RUNNER_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

pub const RUNNER_IMAGE_KEYS: [&str; 1] = ["git"];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RemoteExecutionRequest {
    GitStatus {
        #[serde(rename = "workspaceId")]
        workspace_id: String,
    },
    GitDiff {
        #[serde(rename = "workspaceId")]
        workspace_id: String,
        staged: bool,
        #[serde(rename = "relativePath", skip_serializing_if = "Option::is_none")]
        relative_path: Option<String>,
    },
}

impl RemoteExecutionRequest {
    pub fn workspace_id(&self) -> &str {
        match self {
            Self::GitStatus { workspace_id } | Self::GitDiff { workspace_id, .. } => workspace_id,
        }
    }

    pub fn validate(&self) -> RunnerResult<()> {
        validate_workspace_id(self.workspace_id())?;
        match self {
            Self::GitDiff { relative_path, .. } => {
                if let Some(path) = relative_path {
                    validate_relative_filter(path)?;
                }
            }
            Self::GitStatus { .. } => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteCancelRequest {
    pub workspace_id: String,
}

impl RemoteCancelRequest {
    pub fn validate(&self) -> RunnerResult<()> {
        validate_workspace_id(&self.workspace_id)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteEngine {
    Docker,
    Podman,
}

impl RemoteEngine {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteNetwork {
    None,
    RegistryProxy,
}

impl RemoteNetwork {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::RegistryProxy => "registry-proxy",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteServiceDescription {
    pub protocol_version: String,
    pub available: bool,
    pub engine: RemoteEngine,
    pub network: RemoteNetwork,
    pub configured_images: Vec<String>,
    pub limits: RunnerLimits,
    pub revision_salt: String,
}

impl RemoteServiceDescription {
    pub fn validate(&self) -> RunnerResult<()> {
        if self.protocol_version != REMOTE_RUNNER_PROTOCOL_VERSION
            || self.configured_images.len() > RUNNER_IMAGE_KEYS.len()
            || self
                .configured_images
                .iter()
                .any(|key| !RUNNER_IMAGE_KEYS.contains(&key.as_str()))
            || self.configured_images.iter().collect::<BTreeSet<_>>().len()
                != self.configured_images.len()
            || self.revision_salt.is_empty()
            || self.revision_salt.len() > 4096
            || self.revision_salt.contains(['\0', '\r', '\n'])
        {
            return Err(RunnerError::denied("Invalid remote runner description."));
        }
        validate_limits(&self.limits)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "operation",
    content = "value",
    rename_all = "kebab-case",
    deny_unknown_fields
)]
pub enum RemoteExecutionResponse {
    GitStatus(GitStatusResult),
    GitDiff(CommandResult),
}

impl RemoteExecutionResponse {
    pub fn validate(&self) -> RunnerResult<()> {
        match self {
            Self::GitStatus(value) => validate_git_status(value),
            Self::GitDiff(value) => validate_command_result(value),
        }
    }
}

pub fn decode_remote_request(input: &[u8]) -> RunnerResult<RemoteExecutionRequest> {
    if input.len() > MAX_REMOTE_RUNNER_REQUEST_BYTES {
        return Err(RunnerError::denied(
            "Remote runner request exceeds its limit.",
        ));
    }
    let request: RemoteExecutionRequest = serde_json::from_slice(input)
        .map_err(|_| RunnerError::denied("Invalid remote runner request."))?;
    request.validate()?;
    Ok(request)
}

pub fn decode_remote_cancel(input: &[u8]) -> RunnerResult<RemoteCancelRequest> {
    if input.len() > MAX_REMOTE_RUNNER_REQUEST_BYTES {
        return Err(RunnerError::denied(
            "Remote runner request exceeds its limit.",
        ));
    }
    let request: RemoteCancelRequest = serde_json::from_slice(input)
        .map_err(|_| RunnerError::denied("Invalid remote cancellation request."))?;
    request.validate()?;
    Ok(request)
}

pub fn decode_service_description(input: &[u8]) -> RunnerResult<RemoteServiceDescription> {
    let description: RemoteServiceDescription = serde_json::from_slice(input)
        .map_err(|_| RunnerError::denied("Invalid remote runner description."))?;
    description.validate()?;
    Ok(description)
}

pub fn decode_remote_response(input: &[u8]) -> RunnerResult<RemoteExecutionResponse> {
    if input.len() > MAX_REMOTE_RUNNER_RESPONSE_BYTES {
        return Err(RunnerError::denied(
            "Remote runner response exceeded the protocol limit.",
        ));
    }
    let response: RemoteExecutionResponse = serde_json::from_slice(input)
        .map_err(|_| RunnerError::denied("Invalid remote runner response."))?;
    response.validate()?;
    Ok(response)
}

fn validate_workspace_id(value: &str) -> RunnerResult<()> {
    let bytes = value.as_bytes();
    let hyphens = [8usize, 13, 18, 23];
    let valid = bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if hyphens.contains(&index) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
            }
        })
        && bytes.get(14) == Some(&b'4')
        && bytes
            .get(19)
            .is_some_and(|byte| matches!(byte, b'8' | b'9' | b'a' | b'b'));
    if !valid {
        return Err(RunnerError::denied("Invalid remote workspace identifier."));
    }
    Ok(())
}

fn validate_relative_filter(value: &str) -> RunnerResult<()> {
    if value.is_empty()
        || value.chars().take(1_001).count() > 1_000
        || value.starts_with('/')
        || value.contains(['\\', '\0', '\r', '\n'])
        || value.split('/').any(|part| {
            part == ".."
                || part
                    .get(..".forgemcp-txn-".len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(".forgemcp-txn-"))
        })
    {
        return Err(RunnerError::denied("Invalid remote Git path filter."));
    }
    Ok(())
}

fn validate_limits(value: &RunnerLimits) -> RunnerResult<()> {
    if !(1024 * 1024..=8 * 1024 * 1024 * 1024).contains(&value.workspace_bytes) {
        return Err(RunnerError::denied("Invalid remote runner limits."));
    }
    Ok(())
}

fn validate_command_result(value: &CommandResult) -> RunnerResult<()> {
    let termination_valid = match value.termination_reason {
        None => {
            !value.termination_requested_by_server
                && !value.timed_out
                && (!value.output_limit_exceeded || value.truncated)
        }
        Some(crate::CommandTerminationReason::Timeout) => {
            value.termination_requested_by_server && value.timed_out
        }
        Some(crate::CommandTerminationReason::OutputLimit) => {
            value.termination_requested_by_server
                && !value.timed_out
                && value.output_limit_exceeded
                && value.truncated
        }
    };
    if value.command.len() > 1000
        || value
            .signal
            .as_ref()
            .is_some_and(|signal| signal.len() > 100)
        || value.stdout.len().saturating_add(value.stderr.len()) > 1024 * 1024
        || !termination_valid
    {
        return Err(RunnerError::denied("Invalid remote command result."));
    }
    Ok(())
}

fn validate_git_status(value: &GitStatusResult) -> RunnerResult<()> {
    if value.entries.len() > 50_000
        || value.entries.iter().any(|entry| {
            entry.index_status.chars().count() != 1
                || entry.work_tree_status.chars().count() != 1
                || entry.path.len() > 4096
                || entry.path.contains(['\0', '\r', '\n'])
                || entry
                    .work_tree_revision
                    .as_deref()
                    .is_some_and(|revision| !hex_revision(revision))
        })
    {
        return Err(RunnerError::denied("Invalid remote Git status response."));
    }
    Ok(())
}

fn hex_revision(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_v2_rejects_injected_fields_and_invalid_paths() {
        let valid = br#"{"operation":"git-diff","workspaceId":"12345678-1234-4123-8123-123456789abc","staged":false,"relativePath":"src/main.rs"}"#;
        assert!(decode_remote_request(valid).is_ok());
        for invalid in [
            br#"{"operation":"git-diff","workspaceId":"12345678-1234-4123-8123-123456789abc","staged":false,"relativePath":"../x"}"#.as_slice(),
            br#"{"operation":"git-diff","workspaceId":"12345678-1234-4123-8123-123456789abc","staged":false,"relativePath":".forgemcp-txn-test-000-new"}"#.as_slice(),
            br#"{"operation":"git-status","workspaceId":"12345678-1234-4123-8123-123456789abc","unexpected":"value"}"#.as_slice(),
        ] {
            assert!(decode_remote_request(invalid).is_err());
        }
    }

    #[test]
    fn remote_git_filters_allow_root_and_count_unicode_scalars() {
        assert!(validate_relative_filter(".").is_ok());
        assert!(validate_relative_filter(&"界".repeat(1_000)).is_ok());
        assert!(validate_relative_filter(&"界".repeat(1_001)).is_err());
    }
}
