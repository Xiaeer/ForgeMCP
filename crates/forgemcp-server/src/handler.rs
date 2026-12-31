use crate::config::{GatewayConfiguration, WorkspaceMode};
use crate::diagnostics::{self, Diagnostics};
use crate::history_dispatch::run_history;
use crate::project_gateway::{ProjectContext, ProjectGateway};
use crate::project_registry::shell_network::{
    VERIFIED_EXECUTION_NETWORK_COMBINATIONS, format_shell_network_grant_reference,
    is_valid_shell_network_grant_reference_syntax, parse_shell_network_grant_reference,
    shell_network_mode_name,
};
use crate::project_registry::{
    ProjectRecord, ShellNetworkAuthorizationCheck, normalize_project_alias,
};
use crate::read_limiter::ReadLimiter;
use anyhow::{Context, Result};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use forgemcp_history::{ChangeSummary, ProjectHistory, RecordedChange};
use forgemcp_protocol::shell_network::ShellNetworkRole;
use forgemcp_protocol::{MULTI_PROJECT_INSTRUCTIONS, load_tool_catalog};
use forgemcp_runner::{GitPrecondition, GitStagePath, IsolatedRunner, NativeShellAccess};
#[cfg(test)]
use forgemcp_workspace::SafeFs;
use forgemcp_workspace::{
    ApplyChangesInput, BatchReadResult, ContentSearchMatch, CopyInput, CountSearchMatch,
    CreateDirectoryInput, DeleteInput, FileSearchMatch, ListChangesInput, ListProjectFilesInput,
    MAX_BATCH_FILE_OPERATIONS, MAX_BATCH_REPLACEMENT_STEPS, MAX_FILE_EDITS, MoveInput,
    PatchTextInput, PathInput, ReadFilesInput, ReadTextInput, RollbackInput, SearchOutputMode,
    SearchPage, SearchResult, SearchTextInput, TextChangeResult, TextFileResult, WorkspaceChange,
    WorkspaceError, WorkspaceResult, WriteImageInput, WriteTextInput,
};
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorCode,
    Implementation, ListToolsResult, MetaObject, PaginatedRequestParams, ProtocolVersion,
    ServerCapabilities, ServerInfo, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData, ServerHandler};
use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::de::IntoDeserializer;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Instant;
#[cfg(test)]
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::task_manager::{ExecutionTaskManager, ShellWaitResult, TaskToolResult};

const SERVER_NAME: &str = "forgemcp";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_PUBLIC_PATH_CHARS: usize = 1_000;
const MAX_REASON_CHARS: usize = 500;

pub(crate) fn log_server_phase(phase: &str, started: Instant) {
    diagnostics::phase_timing(phase, started);
}
const TOOL_CATALOG_TTL_MS: u64 = 3_600_000;
const TOOL_LIST_PAGE_ITEMS_BYTES: usize = 24_000;
static SUPPORTED_PROTOCOL_VERSIONS: [ProtocolVersion; 3] = [
    ProtocolVersion::V_2026_07_28,
    ProtocolVersion::V_2025_11_25,
    ProtocolVersion::V_2025_06_18,
];
const PROJECT_REVISION_PREFIX: &str = "r1:";
const PROJECT_REVISION_PATTERN: &str =
    "^r1:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}:.+$";

fn gateway_execution_tool(name: &str) -> bool {
    matches!(
        name,
        "execute_project_shell"
            | "execute_project_shell_write"
            | "git_status"
            | "git_diff"
            | "git_stage"
            | "git_unstage"
            | "git_commit"
    )
}

fn gateway_task_tool(name: &str) -> bool {
    matches!(name, "get_project_task_status" | "cancel_project_task")
}

fn apply_mode_specific_tool_contract(tool: &mut Value, name: &str, mode_key: &str) -> Result<()> {
    {
        let input = tool
            .get_mut("inputSchema")
            .with_context(|| format!("Schema for {name} has no inputSchema."))?;
        if mode_key.starts_with("gateway-") && name != "list_projects" {
            add_required_project_property(input)?;
        }
        if mode_key.starts_with("gateway-") {
            scope_revision_properties(input);
        }
    }
    if mode_key.starts_with("gateway-")
        && let Some(output) = tool.get_mut("outputSchema")
    {
        scope_revision_properties(output);
        if mode_key == "gateway-sandboxed-exec"
            && matches!(
                name,
                "execute_project_shell"
                    | "execute_project_shell_write"
                    | "get_project_task_status"
                    | "cancel_project_task"
            )
        {
            remove_schema_property_recursive(output, "workspaceRevision");
            remove_schema_property_recursive(output, "newWorkspaceRevision");
        }
    }
    Ok(())
}

fn remove_schema_property_recursive(schema: &mut Value, name: &str) {
    match schema {
        Value::Array(values) => {
            for value in values {
                remove_schema_property_recursive(value, name);
            }
        }
        Value::Object(object) => {
            if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
                properties.remove(name);
            }
            if let Some(required) = object.get_mut("required").and_then(Value::as_array_mut) {
                required.retain(|value| value.as_str() != Some(name));
            }
            for value in object.values_mut() {
                remove_schema_property_recursive(value, name);
            }
        }
        _ => {}
    }
}

fn scope_revision_properties(schema: &mut Value) {
    match schema {
        Value::Array(values) => {
            for value in values {
                scope_revision_properties(value);
            }
        }
        Value::Object(object) => {
            if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
                for (name, property) in properties {
                    if is_revision_field(name) {
                        strip_revision_schema_constraints(property);
                        if let Some(property) = property.as_object_mut() {
                            property.insert("minLength".to_owned(), json!(41));
                            property.insert("maxLength".to_owned(), json!(512));
                            property.insert("pattern".to_owned(), json!(PROJECT_REVISION_PATTERN));
                        }
                    }
                    scope_revision_properties(property);
                }
            }
            for (name, value) in object {
                if name != "properties" {
                    scope_revision_properties(value);
                }
            }
        }
        _ => {}
    }
}

fn strip_revision_schema_constraints(schema: &mut Value) {
    match schema {
        Value::Array(values) => {
            for value in values {
                strip_revision_schema_constraints(value);
            }
        }
        Value::Object(object) => {
            object.remove("minLength");
            object.remove("maxLength");
            object.remove("pattern");
            for value in object.values_mut() {
                strip_revision_schema_constraints(value);
            }
        }
        _ => {}
    }
}

fn is_revision_field(name: &str) -> bool {
    name == "revision" || name.ends_with("Revision")
}

fn add_required_project_property(schema: &mut Value) -> Result<()> {
    let object = schema
        .as_object_mut()
        .context("Tool input schema is not an object.")?;
    let properties = object
        .entry("properties".to_owned())
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .context("Tool input schema has no properties object.")?;
    properties.insert(
        "project".to_owned(),
        json!({
            "description": "Registered project alias selected for this call.",
            "maxLength": 64,
            "minLength": 1,
            "pattern": "^[a-z0-9][a-z0-9._-]{0,63}$",
            "type": "string"
        }),
    );
    let required = object
        .entry("required".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .context("Tool input schema required field is not an array.")?;
    if !required
        .iter()
        .any(|value| value.as_str() == Some("project"))
    {
        required.push(Value::String("project".to_owned()));
    }
    Ok(())
}

fn catalog_mode(mode: WorkspaceMode) -> &'static str {
    match mode {
        WorkspaceMode::ReadOnly => "gateway-read-only",
        WorkspaceMode::Edit => "gateway-edit",
        WorkspaceMode::SandboxedExec => "gateway-sandboxed-exec",
    }
}

// Derive the dispatch allowlist from the same catalog as tools/list. A client
// can see the gateway's tool list while its access varies between projects.
fn project_allows(mode: WorkspaceMode, name: &str) -> bool {
    static CATALOG: std::sync::OnceLock<Option<forgemcp_protocol::ToolCatalog>> =
        std::sync::OnceLock::new();
    CATALOG
        .get_or_init(|| load_tool_catalog().ok())
        .as_ref()
        .and_then(|catalog| catalog.modes.get(catalog_mode(mode)))
        .is_some_and(|names| names.iter().any(|n| n == name))
}

fn tools_for_mode(mode_key: &str) -> Result<Vec<Tool>> {
    let catalog = load_tool_catalog().context("MCP tool catalog is invalid.")?;
    let mode = catalog
        .modes
        .get(mode_key)
        .with_context(|| format!("MCP catalog is missing mode {mode_key}."))?;
    mode.iter()
        .map(|name| {
            let tool = catalog
                .tools
                .get(name)
                .with_context(|| format!("MCP catalog is missing tool {name}."))?;
            let mut tool = serde_json::to_value(tool)?;
            tool.as_object_mut()
                .expect("serialized tool contract must be an object")
                .insert("name".to_owned(), Value::String(name.clone()));
            apply_mode_specific_tool_contract(&mut tool, name, mode_key)?;
            serde_json::from_value::<Tool>(tool)
                .with_context(|| format!("Schema for {name} is invalid."))
        })
        .collect()
}

#[cfg(test)]
fn tools_for_test_configuration(mode: WorkspaceMode) -> Result<Vec<Tool>> {
    let mode_key = catalog_mode(mode);
    let catalog = load_tool_catalog().context("MCP tool catalog is invalid.")?;
    let names = catalog
        .modes
        .get(mode_key)
        .with_context(|| format!("MCP catalog is missing mode {mode_key}."))?;
    names
        .iter()
        .filter(|name| !matches!(name.as_str(), "list_projects" | "get_project_capabilities"))
        .map(|name| {
            let tool = catalog
                .tools
                .get(name)
                .with_context(|| format!("MCP catalog is missing tool {name}."))?;
            let mut value = serde_json::to_value(tool)?;
            value
                .as_object_mut()
                .expect("serialized tool contract must be an object")
                .insert("name".to_owned(), Value::String(name.clone()));
            serde_json::from_value(value)
                .with_context(|| format!("Test schema for {name} is invalid."))
        })
        .collect()
}

#[derive(Clone)]
pub struct ForgeMcpHandler {
    reads: ReadLimiter,
    tools: Arc<Vec<Tool>>,
    tool_catalog_revision: [u8; 32],
    instructions: Arc<str>,
    #[cfg(not(test))]
    gateway: Arc<ProjectGateway>,
    #[cfg(test)]
    gateway: Option<Arc<ProjectGateway>>,
    #[cfg(test)]
    workspace: Option<Arc<SafeFs>>,
    #[cfg(test)]
    history: Option<Arc<ProjectHistory>>,
    #[cfg(test)]
    runner: Option<Arc<dyn IsolatedRunner>>,
    #[cfg(test)]
    tasks: Option<Arc<ExecutionTaskManager>>,
    #[cfg(test)]
    mutation_gate: Arc<Mutex<()>>,
    diagnostics: Diagnostics,
}

impl ForgeMcpHandler {
    #[cfg(test)]
    fn for_test_configuration(mode: WorkspaceMode) -> Result<Self> {
        let tools = tools_for_test_configuration(mode)?;
        let tool_catalog_revision = tool_catalog_revision(&tools);
        Ok(Self {
            reads: ReadLimiter::default(),
            tools: Arc::new(tools),
            tool_catalog_revision,
            instructions: Arc::from(MULTI_PROJECT_INSTRUCTIONS),
            gateway: None,
            workspace: None,
            history: None,
            runner: None,
            tasks: None,
            mutation_gate: Arc::new(Mutex::new(())),
            diagnostics: Diagnostics::default(),
        })
    }

    pub(crate) fn from_gateway_configuration(
        configuration: &GatewayConfiguration,
        gateway: Arc<ProjectGateway>,
    ) -> Result<Self> {
        let mode_key = catalog_mode(configuration.max_access);
        let mut tools = tools_for_mode(mode_key)?;
        // Some clients display only the first page. Keep the project selector
        // and common actions together, while preserving every catalog entry.
        tools.sort_by_key(|tool| match tool.name.as_ref() {
            "list_projects" => 0,
            "get_project_capabilities" => 1,
            "list_project_files" => 2,
            "read_project_text_file" => 3,
            "execute_project_shell" => 4,
            "execute_project_shell_write" => 5,
            "patch_project_text_file" => 6,
            _ => 7,
        });
        let tool_catalog_revision = tool_catalog_revision(&tools);
        Ok(Self {
            reads: ReadLimiter::default(),
            tools: Arc::new(tools),
            tool_catalog_revision,
            instructions: Arc::from(MULTI_PROJECT_INSTRUCTIONS),
            #[cfg(not(test))]
            gateway,
            #[cfg(test)]
            gateway: Some(gateway),
            #[cfg(test)]
            workspace: None,
            #[cfg(test)]
            history: None,
            #[cfg(test)]
            runner: None,
            #[cfg(test)]
            tasks: None,
            #[cfg(test)]
            mutation_gate: Arc::new(Mutex::new(())),
            diagnostics: Diagnostics::default(),
        })
    }

    #[cfg(test)]
    fn with_workspace(mut self, workspace: Arc<SafeFs>) -> Self {
        self.workspace = Some(workspace);
        self
    }

    pub(crate) fn with_diagnostics(mut self, diagnostics: Diagnostics) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    pub(crate) fn read_shutdown_token(&self) -> CancellationToken {
        self.reads.shutdown_token()
    }

    async fn execute_workspace_tool(
        &self,
        name: &str,
        mut arguments: Value,
        cancellation: CancellationToken,
    ) -> Result<CallToolResult, ErrorData> {
        let read_permit = if matches!(
            name,
            "list_project_files"
                | "inspect_project_path"
                | "inspect_project_image"
                | "read_project_image"
                | "read_project_text_file"
                | "read_project_text_files"
                | "search_project_text"
        ) {
            let _phase = diagnostics::phase("read_queue_wait");
            match self.reads.acquire(&cancellation).await {
                Ok(permit) => Some(permit),
                Err(error) => return Ok(tool_error(error.message())),
            }
        } else {
            None
        };
        #[cfg(not(test))]
        let gateway = Some(&self.gateway);
        #[cfg(test)]
        let gateway = self.gateway.as_ref();
        let (workspace, history, mutation_gate, tasks, runner, project_id, gateway_session) =
            if let Some(gateway) = gateway {
                if name == "list_projects" {
                    let _: NoArguments = parse_arguments(arguments)?;
                    return Ok(match gateway.list_projects() {
                        Ok((generation, projects)) => {
                            json_success(&ProjectList::new(generation, projects))
                                .unwrap_or_else(|error| tool_error(error.message()))
                        }
                        Err(error) => tool_error(error),
                    });
                }
                let project = take_project_argument(&mut arguments)?;
                let context_result = {
                    let _phase = diagnostics::phase("project_context");
                    gateway
                        .project_context(&project, &self.reads, read_permit.as_ref(), &cancellation)
                        .await
                };
                let context = match context_result {
                    Ok(context) => context,
                    Err(error) => return Ok(tool_error(error)),
                };
                if !project_allows(context.mode, name) {
                    return Ok(tool_error(
                        "This tool is unavailable with the client's project access.",
                    ));
                }
                if name == "get_project_capabilities" {
                    let _: NoArguments = parse_arguments(arguments)?;
                    return Ok(json_success(&ProjectCapabilities::new(
                        &context,
                        context.mode,
                        gateway.client(),
                        gateway.max_access(),
                    ))
                    .unwrap_or_else(|error| tool_error(error.message())));
                }
                // Validate tool schema syntax before initializing a cold execution
                // runtime so malformed arguments fail fast with INVALID_PARAMS.
                if matches!(
                    name,
                    "execute_project_shell" | "execute_project_shell_write"
                ) {
                    validate_public_arguments(name, &arguments)?;
                }
                let execution = if gateway_execution_tool(name) {
                    let execution_result = {
                        let _phase = diagnostics::phase("project_execution_context");
                        gateway.project_execution(&context).await
                    };
                    match execution_result {
                        Ok(execution) => Some(execution),
                        Err(error) => return Ok(tool_error(error)),
                    }
                } else if gateway_task_tool(name) {
                    match context.execution().cloned() {
                        Some(execution) => Some(execution),
                        None => {
                            return Ok(tool_error(
                                "Project has no initialized execution task runtime.",
                            ));
                        }
                    }
                } else {
                    None
                };
                unpack_project_revision_arguments(&mut arguments, context.record.project_id)?;
                (
                    context.workspace.clone(),
                    context.history.clone(),
                    context.mutation_gate.clone(),
                    execution.as_ref().map(|value| value.tasks.clone()),
                    execution.as_ref().map(|value| value.runner.clone()),
                    Some(context.record.project_id),
                    Some((gateway.client().to_owned(), gateway.max_access())),
                )
            } else {
                #[cfg(test)]
                {
                    let Some(workspace) = self.workspace.clone() else {
                        return Ok(tool_error("Workspace service is unavailable."));
                    };
                    (
                        workspace,
                        self.history.clone(),
                        self.mutation_gate.clone(),
                        self.tasks.clone(),
                        self.runner.clone(),
                        None,
                        None,
                    )
                }
                #[cfg(not(test))]
                {
                    unreachable!("The production handler always owns a project gateway.")
                }
            };
        validate_public_arguments(name, &arguments)?;
        let shutdown = self.reads.shutdown_token();
        let _phase = diagnostics::phase("tool_execution");
        let result = match name {
            "list_project_files" => {
                let input: ListProjectFilesInput = parse_arguments(arguments)?;
                read_permit
                    .unwrap()
                    .run(move |control| {
                        workspace
                            .list_project_files_with_cancellation(&input, control)
                            .and_then(|page| json_success(&page))
                    })
                    .await
            }
            "inspect_project_path" => {
                let input: PathInput = parse_arguments(arguments)?;
                read_permit
                    .unwrap()
                    .run(move |control| {
                        workspace
                            .inspect_path_with_cancellation(&input.path, control)
                            .and_then(|output| json_success(&output))
                    })
                    .await
            }
            "inspect_project_image" => {
                let input: PathInput = parse_arguments(arguments)?;
                read_permit
                    .unwrap()
                    .run(move |control| {
                        workspace
                            .inspect_image_with_cancellation(&input.path, control)
                            .and_then(|output| json_success(&output))
                    })
                    .await
            }
            "read_project_image" => {
                let input: PathInput = parse_arguments(arguments)?;
                read_permit
                    .unwrap()
                    .run(move |control| {
                        workspace
                            .read_image_with_cancellation(&input.path, control)
                            .and_then(image_success)
                    })
                    .await
            }
            "read_project_text_file" => {
                let input: ReadTextInput = parse_arguments(arguments)?;
                read_permit
                    .unwrap()
                    .run(move |control| {
                        workspace
                            .read_text_file_with_cancellation(&input, control)
                            .and_then(text_file_success)
                    })
                    .await
            }
            "read_project_text_files" => {
                let input: ReadFilesInput = parse_arguments(arguments)?;
                read_permit
                    .unwrap()
                    .run(move |control| {
                        workspace
                            .read_files_with_cancellation(&input, control)
                            .and_then(batch_success)
                    })
                    .await
            }
            "search_project_text" => {
                let input: SearchTextInput = parse_arguments(arguments)?;
                read_permit
                    .unwrap()
                    .run(move |control| {
                        workspace
                            .search_text_with_cancellation(&input, control)
                            .and_then(search_success)
                    })
                    .await
            }
            "execute_project_shell" | "execute_project_shell_write" => {
                let input: ShellInput = parse_arguments(arguments)?;
                let access = if name.ends_with("_write") {
                    NativeShellAccess::WorkspaceWrite
                } else {
                    NativeShellAccess::ReadOnly
                };
                let network_grant = match input.network {
                    Some(reference) => {
                        let Some((client, client_max_access)) = gateway_session else {
                            return Ok(tool_error(
                                "Shell network authorization requires a project gateway.",
                            ));
                        };
                        let grant = match parse_shell_network_grant_reference(
                            &reference,
                            client_max_access,
                        ) {
                            Ok(grant) => grant,
                            Err(error) => return Ok(tool_error(&error.to_string())),
                        };
                        if project_id != Some(grant.project_id) {
                            return Ok(tool_error(
                                "Shell network grant does not belong to this project.",
                            ));
                        }
                        if grant.client != client {
                            return Ok(tool_error(
                                "Shell network grant does not match this client session.",
                            ));
                        }
                        if grant.role != access.role() {
                            return Ok(tool_error(
                                "Shell network grant does not match this Shell role.",
                            ));
                        }
                        Some(grant)
                    }
                    None => None,
                };
                let tasks = Self::require_tasks(&tasks)?;
                match input.execution_mode {
                    ExecutionMode::Wait => tasks
                        .execute_shell_with_network(
                            input.command,
                            input.cwd,
                            access,
                            network_grant,
                            input.timeout_seconds,
                            cancellation,
                        )
                        .await
                        .map_err(WorkspaceError::denied)
                        .and_then(|result| match result {
                            ShellWaitResult::Completed(execution) => {
                                shell_execution_success(execution)
                            }
                            ShellWaitResult::Task(task) => task_success(task),
                        }),
                    ExecutionMode::Background => tasks
                        .start_shell_with_network(
                            input.command,
                            input.cwd,
                            access,
                            network_grant,
                            input.timeout_seconds,
                        )
                        .await
                        .map_err(WorkspaceError::denied)
                        .and_then(task_success),
                }
            }
            "get_project_task_status" => {
                let input: TaskInput = parse_arguments(arguments)?;
                Self::require_tasks(&tasks)?
                    .get(input.task_id)
                    .await
                    .map_err(WorkspaceError::denied)
                    .and_then(task_success)
            }
            "cancel_project_task" => {
                let input: TaskInput = parse_arguments(arguments)?;
                Self::require_tasks(&tasks)?
                    .cancel(input.task_id)
                    .await
                    .map_err(WorkspaceError::denied)
                    .and_then(task_success)
            }
            "git_status" => {
                let _: NoArguments = parse_arguments(arguments)?;
                Self::require_runner(&runner)?
                    .git_status(workspace, cancellation)
                    .await
                    .map_err(|error| WorkspaceError::denied(error.message()))
                    .and_then(|output| json_success(&output))
            }
            "git_diff" => {
                let input: GitDiffInput = parse_arguments(arguments)?;
                Self::require_runner(&runner)?
                    .git_diff(workspace, input.path.as_deref(), input.staged, cancellation)
                    .await
                    .map_err(|error| WorkspaceError::denied(error.message()))
                    .and_then(git_diff_success)
            }
            "git_stage" => {
                let input: GitStageInput = parse_arguments(arguments)?;
                let gate = mutation_gate.clone();
                let wait_phase = diagnostics::phase("mutation_lock_wait");
                let _guard = gate.lock().await;
                drop(wait_phase);
                Self::require_runner(&runner)?
                    .git_stage(workspace, input.paths, input.precondition, cancellation)
                    .await
                    .map_err(|error| WorkspaceError::denied(error.message()))
                    .and_then(|output| json_success(&output))
            }
            "git_unstage" => {
                let input: GitUnstageInput = parse_arguments(arguments)?;
                let gate = mutation_gate.clone();
                let wait_phase = diagnostics::phase("mutation_lock_wait");
                let _guard = gate.lock().await;
                drop(wait_phase);
                Self::require_runner(&runner)?
                    .git_unstage(input.paths, input.precondition, cancellation)
                    .await
                    .map_err(|error| WorkspaceError::denied(error.message()))
                    .and_then(|output| json_success(&output))
            }
            "git_commit" => {
                let input: GitCommitInput = parse_arguments(arguments)?;
                if input.message.trim().is_empty() || input.message.contains('\0') {
                    return Ok(tool_error("Git commit message is invalid."));
                }
                let gate = mutation_gate.clone();
                let wait_phase = diagnostics::phase("mutation_lock_wait");
                let _guard = gate.lock().await;
                drop(wait_phase);
                Self::require_runner(&runner)?
                    .git_commit(&input.message, input.precondition, cancellation)
                    .await
                    .map_err(|error| WorkspaceError::denied(error.message()))
                    .and_then(git_commit_success)
            }
            "create_project_directory" => {
                let input: CreateDirectoryInput = parse_arguments(arguments)?;
                validate_reason(input.reason.as_deref())?;
                if input.path == "." {
                    run_blocking(move || workspace.create_directory(&input.path))
                        .await
                        .and_then(|result| {
                            mutation_result_success(RecordedChange {
                                result,
                                change: None,
                            })
                        })
                } else {
                    let history = Self::require_history(&history)?;
                    let path = input.path.clone();
                    run_history(mutation_gate, cancellation, shutdown, move || {
                        history.record_change(
                            &workspace,
                            "create_project_directory",
                            std::slice::from_ref(&path),
                            input.reason.as_deref(),
                            || workspace.create_directory(&input.path),
                        )
                    })
                    .await
                    .and_then(mutation_result_success)
                }
            }
            "write_project_text_file" => {
                let input: WriteTextInput = parse_arguments(arguments)?;
                validate_reason(input.reason.as_deref())?;
                validate_optional_revision(input.expected_revision.as_deref())?;
                let history = Self::require_history(&history)?;
                let path = input.path.clone();
                run_history(mutation_gate, cancellation, shutdown, move || {
                    history.record_prepared_change(
                        &workspace,
                        "write_project_text_file",
                        std::slice::from_ref(&path),
                        input.reason.as_deref(),
                        |before| {
                            workspace.prepare_text_write(
                                &input.path,
                                &input.content,
                                input.expected_revision.as_deref(),
                                before,
                            )
                        },
                        |(), _| {
                            workspace.write_text_file_recorded(
                                &input.path,
                                &input.content,
                                input.expected_revision.as_deref(),
                            )
                        },
                    )
                })
                .await
                .and_then(mutation_result_success)
            }
            "write_project_image" => {
                let input: WriteImageInput = parse_arguments(arguments)?;
                validate_reason(input.reason.as_deref())?;
                validate_optional_revision(input.expected_revision.as_deref())?;
                let history = Self::require_history(&history)?;
                crate::image_write::execute_image_write(
                    workspace,
                    history,
                    mutation_gate,
                    input,
                    cancellation,
                    shutdown,
                )
                .await
                .and_then(|receipt| json_success(&receipt))
            }
            "patch_project_text_file" => {
                let input: PatchTextInput = parse_arguments(arguments)?;
                validate_reason(input.reason.as_deref())?;
                validate_revision(&input.expected_revision)?;
                let exact = input.old.is_some() || input.replacement.is_some();
                let lines = input.start_line.is_some()
                    || input.end_line.is_some()
                    || input.content.is_some();
                if exact == lines
                    || (exact && (input.old.is_none() || input.replacement.is_none()))
                    || (lines
                        && (input.start_line.is_none()
                            || input.end_line.is_none()
                            || input.content.is_none()))
                {
                    return Ok(tool_error(
                        "Provide exactly one complete patch mode: old/new or startLine/endLine/content.",
                    ));
                }
                let history = Self::require_history(&history)?;
                let path = input.path.clone();
                run_history(mutation_gate, cancellation, shutdown, move || {
                    history.record_prepared_change(
                        &workspace,
                        "patch_project_text_file",
                        std::slice::from_ref(&path),
                        input.reason.as_deref(),
                        |before| {
                            let old = input.old.as_deref().zip(input.replacement.as_deref()).map(
                                |(old, replacement)| (old, replacement, input.expected_occurrences),
                            );
                            let lines = input
                                .start_line
                                .zip(input.end_line)
                                .zip(input.content.as_deref())
                                .map(|((start, end), content)| (start, end, content));
                            workspace.prepare_text_patch(
                                &input.path,
                                &input.expected_revision,
                                old,
                                lines,
                                before,
                            )
                        },
                        |plan, _| workspace.apply_text_patch_plan(plan),
                    )
                })
                .await
                .and_then(mutation_result_success)
            }
            "delete_project_path" => {
                let input: DeleteInput = parse_arguments(arguments)?;
                validate_reason(input.reason.as_deref())?;
                validate_revision(&input.expected_revision)?;
                let history = Self::require_history(&history)?;
                let path = input.path.clone();
                run_history(mutation_gate, cancellation, shutdown, move || {
                    history.record_change(
                        &workspace,
                        "delete_project_path",
                        std::slice::from_ref(&path),
                        input.reason.as_deref(),
                        || {
                            workspace.delete_path(
                                &input.path,
                                input.recursive,
                                &input.expected_revision,
                            )
                        },
                    )
                })
                .await
                .and_then(mutation_result_success)
            }
            "move_project_path" => {
                let input: MoveInput = parse_arguments(arguments)?;
                validate_reason(input.reason.as_deref())?;
                validate_revision(&input.expected_source_revision)?;
                validate_optional_revision(input.expected_target_revision.as_deref())?;
                let history = Self::require_history(&history)?;
                let paths = vec![input.from.clone(), input.to.clone()];
                run_history(mutation_gate, cancellation, shutdown, move || {
                    history.record_change(
                        &workspace,
                        "move_project_path",
                        &paths,
                        input.reason.as_deref(),
                        || {
                            workspace.move_path(
                                &input.from,
                                &input.to,
                                &input.expected_source_revision,
                                input.expected_target_revision.as_deref(),
                            )
                        },
                    )
                })
                .await
                .and_then(mutation_result_success)
            }
            "copy_project_path" => {
                let input: CopyInput = parse_arguments(arguments)?;
                validate_reason(input.reason.as_deref())?;
                validate_revision(&input.expected_source_revision)?;
                validate_optional_revision(input.expected_target_revision.as_deref())?;
                let history = Self::require_history(&history)?;
                let path = input.to.clone();
                run_history(mutation_gate, cancellation, shutdown, move || {
                    history.record_change(
                        &workspace,
                        "copy_project_path",
                        std::slice::from_ref(&path),
                        input.reason.as_deref(),
                        || {
                            workspace.copy_path(
                                &input.from,
                                &input.to,
                                input.recursive,
                                &input.expected_source_revision,
                                input.expected_target_revision.as_deref(),
                            )
                        },
                    )
                })
                .await
                .and_then(mutation_result_success)
            }
            "apply_project_text_changes" => {
                let input: ApplyChangesInput = parse_arguments(arguments)?;
                validate_reason(input.reason.as_deref())?;
                let history = Self::require_history(&history)?;
                let paths = input
                    .operations
                    .iter()
                    .map(|operation| operation.path().to_owned())
                    .collect::<Vec<_>>();
                run_history(mutation_gate, cancellation, shutdown, move || {
                    history.record_prepared_change(
                        &workspace,
                        "apply_project_text_changes",
                        &paths,
                        input.reason.as_deref(),
                        |before| workspace.prepare_text_changes(&input.operations, before),
                        |plan, before| workspace.apply_text_changes_plan(plan, Some(before)),
                    )
                })
                .await
                .and_then(batch_mutation_success)
            }
            "list_project_changes" => {
                let input: ListChangesInput = parse_arguments(arguments)?;
                let history = Self::require_history(&history)?;
                run_history(mutation_gate, cancellation, shutdown, move || {
                    history.list_changes(&workspace, input.limit)
                })
                .await
                .and_then(|changes| json_success(&ChangesResponse { changes }))
            }
            "rollback_project_change" => {
                let input: RollbackInput = parse_arguments(arguments)?;
                let history = Self::require_history(&history)?;
                run_history(mutation_gate, cancellation, shutdown, move || {
                    history.rollback(&workspace, &input.change_id)
                })
                .await
                .and_then(|change| {
                    json_success(&MutationReceipt {
                        change_id: Some(change.id),
                    })
                })
            }
            _ => {
                return Ok(tool_error(
                    "Requested tool is not available in this workspace mode.",
                ));
            }
        };
        let mut result = result.unwrap_or_else(|error| tool_error(error.message()));
        if let Some(project_id) = project_id {
            scope_tool_result_revisions(&mut result, project_id);
        }
        Ok(result)
    }

    fn require_history(
        history: &Option<Arc<ProjectHistory>>,
    ) -> Result<Arc<ProjectHistory>, ErrorData> {
        history.clone().ok_or_else(|| {
            ErrorData::new(
                ErrorCode::INTERNAL_ERROR,
                "Edit history is unavailable.",
                None,
            )
        })
    }

    fn require_runner(
        runner: &Option<Arc<dyn IsolatedRunner>>,
    ) -> Result<Arc<dyn IsolatedRunner>, ErrorData> {
        runner.clone().ok_or_else(|| {
            ErrorData::new(
                ErrorCode::INTERNAL_ERROR,
                "Isolated runner is unavailable.",
                None,
            )
        })
    }

    fn require_tasks(
        tasks: &Option<Arc<ExecutionTaskManager>>,
    ) -> Result<Arc<ExecutionTaskManager>, ErrorData> {
        tasks.clone().ok_or_else(|| {
            ErrorData::new(
                ErrorCode::INTERNAL_ERROR,
                "Isolated task manager is unavailable.",
                None,
            )
        })
    }
}

impl ServerHandler for ForgeMcpHandler {
    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(&SUPPORTED_PROTOCOL_VERSIONS)
    }

    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(SERVER_NAME, SERVER_VERSION))
            .with_instructions(self.instructions.to_string())
            .with_protocol_version(ProtocolVersion::V_2026_07_28)
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let start = resolve_tool_cursor(
            self.tools.len(),
            &self.tool_catalog_revision,
            request
                .as_ref()
                .and_then(|request| request.cursor.as_deref()),
        )?;
        let end = tool_page_end(&self.tools, start);
        let mut result = ListToolsResult::with_all_items(self.tools[start..end].to_vec())
            .with_ttl_ms(TOOL_CATALOG_TTL_MS)
            .with_cache_scope(CacheScope::Private);
        if end < self.tools.len() {
            result.next_cursor = Some(tool_cursor(&self.tool_catalog_revision, end));
        }
        stamp_server_info(&mut result.meta);
        Ok(result)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|tool| tool.name == name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let call = self.diagnostics.start_call(
            &context.id,
            request.name.as_ref(),
            request.arguments.as_ref(),
        );
        let cancellation = context.ct;
        let result = diagnostics::run_call(call, &cancellation, async {
            if self.get_tool(&request.name).is_none() {
                return Err(ErrorData::new(
                    ErrorCode::METHOD_NOT_FOUND,
                    "Unknown tool.",
                    None,
                ));
            }
            let arguments = Value::Object(request.arguments.unwrap_or_default());
            let mut result = self
                .execute_workspace_tool(request.name.as_ref(), arguments, cancellation.clone())
                .await?;
            stamp_server_info(&mut result.meta);
            Ok(result)
        })
        .await?;
        Ok(result.into())
    }
}

fn resolve_tool_cursor(
    tool_count: usize,
    catalog_revision: &[u8; 32],
    cursor: Option<&str>,
) -> Result<usize, ErrorData> {
    let Some(cursor) = cursor else {
        return Ok(0);
    };
    (1..tool_count)
        .find(|index| tool_cursor(catalog_revision, *index) == cursor)
        .ok_or_else(|| {
            ErrorData::new(
                ErrorCode::INVALID_PARAMS,
                "The tools/list cursor is invalid or expired.",
                None,
            )
        })
}

fn tool_page_end(tools: &[Tool], start: usize) -> usize {
    let mut end = start;
    let mut encoded_bytes = 2;
    while end < tools.len() {
        let tool_bytes = serde_json::to_vec(&tools[end])
            .expect("registered MCP tools must serialize")
            .len();
        let separator = usize::from(end > start);
        if end > start && encoded_bytes + separator + tool_bytes > TOOL_LIST_PAGE_ITEMS_BYTES {
            break;
        }
        encoded_bytes += separator + tool_bytes;
        end += 1;
    }
    end
}

fn tool_catalog_revision(tools: &[Tool]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"forgemcp-v3-tool-catalog\0");
    for tool in tools {
        let encoded = serde_json::to_vec(tool).expect("registered MCP tools must serialize");
        digest.update((encoded.len() as u64).to_le_bytes());
        digest.update(encoded);
    }
    digest.finalize().into()
}

fn tool_cursor(catalog_revision: &[u8; 32], index: usize) -> String {
    let mut digest = Sha256::new();
    digest.update(b"forgemcp-v3-tool-page\0");
    digest.update(catalog_revision);
    digest.update((index as u64).to_le_bytes());
    URL_SAFE_NO_PAD.encode(&digest.finalize()[..18])
}

fn stamp_server_info(meta: &mut Option<MetaObject>) {
    meta.get_or_insert_with(MetaObject::new).insert(
        "io.modelcontextprotocol/serverInfo".to_owned(),
        serde_json::to_value(Implementation::new(SERVER_NAME, SERVER_VERSION))
            .expect("static server implementation must serialize"),
    );
}

fn take_project_argument(arguments: &mut Value) -> Result<String, ErrorData> {
    let project = arguments
        .as_object_mut()
        .and_then(|object| object.remove("project"))
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or_else(|| argument_contract_error("project"))?;
    let normalized =
        normalize_project_alias(&project).map_err(|_| argument_contract_error("project"))?;
    if normalized != project {
        return Err(argument_contract_error("project"));
    }
    Ok(project)
}

fn unpack_project_revision_arguments(
    arguments: &mut Value,
    project_id: Uuid,
) -> Result<(), ErrorData> {
    transform_project_revision_arguments(arguments, project_id)
}

fn transform_project_revision_arguments(
    value: &mut Value,
    project_id: Uuid,
) -> Result<(), ErrorData> {
    match value {
        Value::Array(values) => {
            for value in values {
                transform_project_revision_arguments(value, project_id)?;
            }
        }
        Value::Object(object) => {
            for (name, value) in object {
                if is_revision_field(name) && !value.is_null() {
                    let Some(revision) = value.as_str() else {
                        return Err(project_revision_error(name, "schemaMismatch"));
                    };
                    let Some(scoped) = revision.strip_prefix(PROJECT_REVISION_PREFIX) else {
                        return Err(project_revision_error(name, "projectScopeRequired"));
                    };
                    let Some((encoded_project_id, inner)) = scoped.split_once(':') else {
                        return Err(project_revision_error(name, "projectScopeInvalid"));
                    };
                    let encoded_project_id = Uuid::parse_str(encoded_project_id)
                        .map_err(|_| project_revision_error(name, "projectScopeInvalid"))?;
                    if encoded_project_id != project_id {
                        return Err(project_revision_error(name, "projectMismatch"));
                    }
                    if inner.is_empty() || inner.len() > 471 {
                        return Err(project_revision_error(name, "projectScopeInvalid"));
                    }
                    *value = Value::String(inner.to_owned());
                } else {
                    transform_project_revision_arguments(value, project_id)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn project_revision_error(field: &str, reason: &'static str) -> ErrorData {
    ErrorData::new(
        ErrorCode::INVALID_PARAMS,
        if reason == "projectMismatch" {
            format!("Tool argument revision field '{field}' belongs to another project.")
        } else {
            format!("Tool argument revision field '{field}' is not a valid project revision.")
        },
        Some(json!({ "field": field, "reason": reason })),
    )
}

fn scope_tool_result_revisions(result: &mut CallToolResult, project_id: Uuid) {
    if let Some(structured) = result.structured_content.as_mut() {
        scope_project_revision_values(structured, project_id);
    }
}

fn scope_project_revision_values(value: &mut Value, project_id: Uuid) {
    match value {
        Value::Array(values) => {
            for value in values {
                scope_project_revision_values(value, project_id);
            }
        }
        Value::Object(object) => {
            for (name, value) in object {
                if is_revision_field(name)
                    && let Some(revision) = value.as_str()
                {
                    *value = Value::String(format!("r1:{project_id}:{revision}"));
                } else {
                    scope_project_revision_values(value, project_id);
                }
            }
        }
        _ => {}
    }
}

fn parse_arguments<T: DeserializeOwned>(arguments: Value) -> Result<T, ErrorData> {
    serde_path_to_error::deserialize(arguments.into_deserializer()).map_err(|error| {
        let field = safe_argument_field(&error);
        let message = field.as_ref().map_or_else(
            || "Tool arguments do not match the published schema.".to_owned(),
            |field| format!("Tool argument field '{field}' does not match the published schema."),
        );
        ErrorData::new(
            ErrorCode::INVALID_PARAMS,
            message,
            field.map(|field| json!({ "field": field, "reason": "schemaMismatch" })),
        )
    })
}

fn validate_public_arguments(name: &str, arguments: &Value) -> Result<(), ErrorData> {
    let Some(arguments) = arguments.as_object() else {
        return Ok(());
    };

    match name {
        "inspect_project_image"
        | "inspect_project_path"
        | "read_project_image"
        | "read_project_text_file"
        | "create_project_directory"
        | "write_project_text_file"
        | "write_project_image"
        | "patch_project_text_file"
        | "delete_project_path" => validate_optional_path(arguments.get("path"), "path")?,
        "list_project_files" | "search_project_text" => {
            validate_optional_path(arguments.get("path"), "path")?;
        }
        "read_project_text_files" => {
            validate_path_array(arguments.get("paths"), "paths")?;
        }
        "move_project_path" | "copy_project_path" => {
            validate_optional_path(arguments.get("from"), "from")?;
            validate_optional_path(arguments.get("to"), "to")?;
        }
        "execute_project_shell" | "execute_project_shell_write" => {
            validate_optional_path(arguments.get("cwd"), "cwd")?;
            if let Some(network) = arguments.get("network")
                && !network.is_null()
            {
                let Some(reference) = network.as_str() else {
                    return Err(argument_contract_error("network"));
                };
                if !is_valid_shell_network_grant_reference_syntax(reference) {
                    return Err(argument_contract_error("network"));
                }
            }
        }
        "git_diff" => validate_optional_path(arguments.get("path"), "path")?,
        "git_stage" => validate_git_stage_paths(arguments.get("paths"))?,
        "git_unstage" => validate_path_array(arguments.get("paths"), "paths")?,
        "apply_project_text_changes" => {
            validate_text_change_operations(arguments.get("operations"))?;
        }
        _ => {}
    }

    if name == "patch_project_text_file"
        && let Some(expected) = arguments.get("expectedOccurrences").and_then(Value::as_u64)
        && !(1..=100).contains(&expected)
    {
        return Err(argument_contract_error("expectedOccurrences"));
    }

    if let Some(reason) = arguments.get("reason").and_then(Value::as_str) {
        validate_bounded_text(reason, "reason", MAX_REASON_CHARS)?;
    }
    Ok(())
}

fn validate_optional_path(value: Option<&Value>, field: &'static str) -> Result<(), ErrorData> {
    if let Some(value) = value.and_then(Value::as_str) {
        validate_bounded_text(value, field, MAX_PUBLIC_PATH_CHARS)?;
    }
    Ok(())
}

fn validate_path_array(value: Option<&Value>, field: &'static str) -> Result<(), ErrorData> {
    if let Some(values) = value.and_then(Value::as_array) {
        for value in values {
            validate_optional_path(Some(value), field)?;
        }
    }
    Ok(())
}

fn validate_git_stage_paths(value: Option<&Value>) -> Result<(), ErrorData> {
    if let Some(values) = value.and_then(Value::as_array) {
        for value in values.iter().filter_map(Value::as_object) {
            validate_optional_path(value.get("path"), "path")?;
            if value.get("path").and_then(Value::as_str) == Some(".")
                && value
                    .get("expectedRevision")
                    .is_some_and(|revision| !revision.is_null())
            {
                return Err(argument_contract_error("expectedRevision"));
            }
            validate_optional_revision_field(value.get("expectedRevision"), "expectedRevision")?;
        }
    }
    Ok(())
}

fn validate_text_change_operations(value: Option<&Value>) -> Result<(), ErrorData> {
    if let Some(values) = value.and_then(Value::as_array) {
        if values.is_empty() || values.len() > MAX_BATCH_FILE_OPERATIONS {
            return Err(argument_contract_error("operations"));
        }
        let mut replacement_steps = 0usize;
        for value in values.iter().filter_map(Value::as_object) {
            validate_optional_path(value.get("path"), "path")?;
            validate_optional_revision_field(value.get("expectedRevision"), "expectedRevision")?;
            if let Some(expected) = value.get("expectedOccurrences").and_then(Value::as_u64)
                && !(1..=100).contains(&expected)
            {
                return Err(argument_contract_error("expectedOccurrences"));
            }
            let steps = match value.get("type").and_then(Value::as_str) {
                Some("patch") => 1,
                Some("edit") => {
                    if let Some(edits) = value.get("edits").and_then(Value::as_array) {
                        if edits.is_empty() || edits.len() > MAX_FILE_EDITS {
                            return Err(argument_contract_error("edits"));
                        }
                        for edit in edits.iter().filter_map(Value::as_object) {
                            if edit.get("old").and_then(Value::as_str) == Some("") {
                                return Err(argument_contract_error("old"));
                            }
                            if let Some(expected) =
                                edit.get("expectedOccurrences").and_then(Value::as_u64)
                                && !(1..=100).contains(&expected)
                            {
                                return Err(argument_contract_error("expectedOccurrences"));
                            }
                        }
                        edits.len()
                    } else {
                        0 // Required field and element types are checked by serde.
                    }
                }
                _ => 0,
            };
            replacement_steps = replacement_steps
                .checked_add(steps)
                .filter(|count| *count <= MAX_BATCH_REPLACEMENT_STEPS)
                .ok_or_else(|| argument_contract_error("operations"))?;
        }
    }
    Ok(())
}

fn validate_optional_revision_field(
    value: Option<&Value>,
    field: &'static str,
) -> Result<(), ErrorData> {
    if let Some(value) = value.and_then(Value::as_str)
        && (value.len() != 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()))
    {
        return Err(argument_contract_error(field));
    }
    Ok(())
}

fn validate_bounded_text(
    value: &str,
    field: &'static str,
    maximum: usize,
) -> Result<(), ErrorData> {
    if value.is_empty() || value.chars().take(maximum + 1).count() > maximum {
        return Err(argument_contract_error(field));
    }
    Ok(())
}

fn argument_contract_error(field: &'static str) -> ErrorData {
    ErrorData::new(
        ErrorCode::INVALID_PARAMS,
        format!("Tool argument field '{field}' does not match the published schema."),
        Some(json!({ "field": field, "reason": "schemaMismatch" })),
    )
}

fn safe_argument_field(error: &serde_path_to_error::Error<serde_json::Error>) -> Option<String> {
    let detail = error.inner().to_string();
    for marker in [
        "unknown field `",
        "missing field `",
        "unknown field \"",
        "missing field \"",
    ] {
        if let Some(value) = detail
            .split_once(marker)
            .and_then(|(_, suffix)| suffix.split(['`', '\"']).next())
            .and_then(safe_field_name)
        {
            return Some(value);
        }
    }
    error
        .path()
        .to_string()
        .rsplit(['.', ']'])
        .find_map(safe_field_name)
}

fn safe_field_name(value: &str) -> Option<String> {
    let value = value.trim_start_matches('[');
    (!value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'))
    .then(|| value.to_owned())
}

#[derive(JsonSchema, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NoArguments {}

#[derive(JsonSchema, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectSelectionInput {
    #[allow(dead_code)]
    project: String,
}

#[derive(JsonSchema, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ShellInput {
    command: String,
    #[serde(default = "default_cwd")]
    cwd: String,
    /// Command execution limit, independent of the 30-second synchronous wait window.
    #[serde(default = "default_command_timeout")]
    timeout_seconds: u64,
    /// Wait up to 30 seconds, then return a task ID; background returns a task ID immediately.
    #[serde(default)]
    execution_mode: ExecutionMode,
    /// Optional Shell network grant reference returned by get_project_capabilities for this project and Shell role. Omit to run offline.
    #[serde(default)]
    network: Option<String>,
}

#[derive(Clone, Copy, Default, JsonSchema, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ExecutionMode {
    #[default]
    Wait,
    Background,
}

#[derive(JsonSchema, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TaskInput {
    task_id: Uuid,
}

#[derive(JsonSchema, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct GitDiffInput {
    path: Option<String>,
    #[serde(default)]
    staged: bool,
}

#[derive(JsonSchema, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct GitStageInput {
    paths: Vec<GitStagePath>,
    #[serde(flatten)]
    precondition: GitPrecondition,
}

#[derive(JsonSchema, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct GitUnstageInput {
    paths: Vec<String>,
    #[serde(flatten)]
    precondition: GitPrecondition,
}

#[derive(JsonSchema, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct GitCommitInput {
    message: String,
    #[serde(flatten)]
    precondition: GitPrecondition,
}

fn default_command_timeout() -> u64 {
    120
}

fn default_cwd() -> String {
    ".".to_owned()
}

async fn run_blocking<T, F>(operation: F) -> WorkspaceResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> WorkspaceResult<T> + Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|_| WorkspaceError::denied("The project operation stopped unexpectedly."))?
}

fn json_success<T: Serialize>(value: &T) -> WorkspaceResult<CallToolResult> {
    let structured = serialize_tool_output(value, "The tool result could not be encoded.")?;
    Ok(structured_success(
        structured,
        vec![ContentBlock::text("Structured result returned.")],
    ))
}

fn task_success(task: TaskToolResult) -> WorkspaceResult<CallToolResult> {
    Ok(structured_success(
        task.structured,
        vec![ContentBlock::text(
            "Task result returned in structuredContent.",
        )],
    ))
}

#[cfg(test)]
fn command_success(result: forgemcp_runner::CommandResult) -> WorkspaceResult<CallToolResult> {
    let structured = serialize_tool_output(
        CommandOutput::from(result),
        "The command result could not be encoded.",
    )?;
    Ok(structured_success(
        structured,
        vec![ContentBlock::text(
            "Command output returned in structuredContent.",
        )],
    ))
}

fn git_diff_success(result: forgemcp_runner::CommandResult) -> WorkspaceResult<CallToolResult> {
    let structured = serialize_tool_output(
        GitDiffOutput::from(result),
        "The Git diff result could not be encoded.",
    )?;
    Ok(structured_success(
        structured,
        vec![ContentBlock::text(
            "Git diff returned in structuredContent.",
        )],
    ))
}

fn shell_execution_success(
    execution: forgemcp_runner::ShellExecutionResult,
) -> WorkspaceResult<CallToolResult> {
    let output = ShellExecutionOutput {
        changes: execution.changes,
        changes_truncated: execution.truncated,
        command: CommandOutput::from(execution.result),
    };
    let structured = serialize_tool_output(output, "The shell result could not be encoded.")?;
    Ok(structured_success(
        structured,
        vec![ContentBlock::text(
            "Command output returned in structuredContent.",
        )],
    ))
}

fn git_commit_success(result: forgemcp_runner::GitCommitResult) -> WorkspaceResult<CallToolResult> {
    json_success(&GitCommitOutput {
        previous_head_revision: result.previous_head_revision,
        head_revision: result.head_revision,
        index_revision: result.index_revision,
    })
}

fn serialize_tool_output(
    value: impl Serialize,
    failure_message: &'static str,
) -> WorkspaceResult<Value> {
    let _phase = diagnostics::phase("serialization");
    let started = Instant::now();
    let result = serde_json::to_value(value).map_err(|_| WorkspaceError::denied(failure_message));
    log_server_phase("serialization", started);
    result
}

fn mutation_result_success<T>(recorded: RecordedChange<T>) -> WorkspaceResult<CallToolResult>
where
    T: Serialize,
{
    json_success(&MutationResultReceipt::new(
        recorded.change,
        recorded.result,
    ))
}

fn batch_mutation_success(
    recorded: RecordedChange<Vec<TextChangeResult>>,
) -> WorkspaceResult<CallToolResult> {
    json_success(&BatchMutationReceipt {
        change_id: recorded.change.map(|change| change.id),
        results: recorded.result,
    })
}

fn validate_reason(reason: Option<&str>) -> Result<(), ErrorData> {
    if let Some(reason) = reason {
        validate_bounded_text(reason, "reason", MAX_REASON_CHARS)?;
    }
    Ok(())
}

fn validate_revision(revision: &str) -> Result<(), ErrorData> {
    if revision.len() != 64
        || !revision
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(ErrorData::new(
            ErrorCode::INVALID_PARAMS,
            "Revision must be a lowercase SHA-256 digest.",
            None,
        ));
    }
    Ok(())
}

fn validate_optional_revision(revision: Option<&str>) -> Result<(), ErrorData> {
    if let Some(revision) = revision {
        validate_revision(revision)?;
    }
    Ok(())
}

#[derive(Clone, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<String>,
    timed_out: bool,
    truncated: bool,
    output_limit_exceeded: bool,
    termination_requested_by_server: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    termination_reason: Option<String>,
    duration_ms: u64,
    /// Standard output. An empty string means the command produced no standard output.
    /// Standard output and standard error are jointly limited to 1048576 UTF-8 bytes.
    stdout: String,
    /// Standard error. An empty string means the command produced no standard error.
    /// Standard output and standard error are jointly limited to 1048576 UTF-8 bytes.
    stderr: String,
}

impl From<&forgemcp_runner::CommandResult> for CommandOutput {
    fn from(result: &forgemcp_runner::CommandResult) -> Self {
        Self {
            exit_code: result.exit_code,
            signal: result.signal.clone(),
            timed_out: result.timed_out,
            truncated: result.truncated,
            output_limit_exceeded: result.output_limit_exceeded,
            termination_requested_by_server: result.termination_requested_by_server,
            termination_reason: result
                .termination_reason
                .map(|reason| reason.as_str().to_owned()),
            duration_ms: result.duration_ms,
            stdout: result.stdout.clone(),
            stderr: result.stderr.clone(),
        }
    }
}

impl From<forgemcp_runner::CommandResult> for CommandOutput {
    fn from(result: forgemcp_runner::CommandResult) -> Self {
        Self {
            exit_code: result.exit_code,
            signal: result.signal,
            timed_out: result.timed_out,
            truncated: result.truncated,
            output_limit_exceeded: result.output_limit_exceeded,
            termination_requested_by_server: result.termination_requested_by_server,
            termination_reason: result
                .termination_reason
                .map(|reason| reason.as_str().to_owned()),
            duration_ms: result.duration_ms,
            stdout: result.stdout,
            stderr: result.stderr,
        }
    }
}

pub(crate) fn command_output_value(result: &forgemcp_runner::CommandResult) -> Value {
    json!(CommandOutput::from(result))
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GitDiffOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    signal: Option<String>,
    timed_out: bool,
    truncated: bool,
    output_limit_exceeded: bool,
    termination_requested_by_server: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    termination_reason: Option<String>,
    duration_ms: u64,
    /// Git diff text. An empty string means there were no matching changes.
    /// The diff and standard error are jointly limited to 1048576 UTF-8 bytes.
    diff: String,
    /// Git standard error. An empty string means Git produced no standard error.
    /// The diff and standard error are jointly limited to 1048576 UTF-8 bytes.
    stderr: String,
}

impl From<forgemcp_runner::CommandResult> for GitDiffOutput {
    fn from(result: forgemcp_runner::CommandResult) -> Self {
        Self {
            exit_code: result.exit_code,
            signal: result.signal,
            timed_out: result.timed_out,
            truncated: result.truncated,
            output_limit_exceeded: result.output_limit_exceeded,
            termination_requested_by_server: result.termination_requested_by_server,
            termination_reason: result
                .termination_reason
                .map(|reason| reason.as_str().to_owned()),
            duration_ms: result.duration_ms,
            diff: result.stdout,
            stderr: result.stderr,
        }
    }
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShellExecutionOutput {
    changes: Vec<WorkspaceChange>,
    changes_truncated: bool,
    #[serde(flatten)]
    command: CommandOutput,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GitCommitOutput {
    previous_head_revision: String,
    head_revision: String,
    index_revision: String,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MutationReceipt {
    #[serde(skip_serializing_if = "Option::is_none")]
    change_id: Option<String>,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MutationResultReceipt<T> {
    #[serde(skip_serializing_if = "Option::is_none")]
    change_id: Option<String>,
    #[serde(flatten)]
    result: T,
}

impl<T> MutationResultReceipt<T> {
    fn new(change: Option<ChangeSummary>, result: T) -> Self {
        Self {
            change_id: change.map(|change| change.id),
            result,
        }
    }
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BatchMutationReceipt {
    #[serde(skip_serializing_if = "Option::is_none")]
    change_id: Option<String>,
    results: Vec<TextChangeResult>,
}

#[derive(JsonSchema, Serialize)]
#[serde(untagged)]
pub(crate) enum SearchOutput {
    Content(ContentSearchOutput),
    Files(FileSearchOutput),
    Count(CountSearchOutput),
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContentSearchOutput {
    output_mode: SearchOutputMode,
    files: Vec<ContentSearchFile>,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
    scanned_files: usize,
    scanned_entries: usize,
}

#[derive(JsonSchema, Serialize)]
pub(crate) struct ContentSearchFile {
    path: String,
    matches: Vec<ContentSearchLine>,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContentSearchLine {
    line: usize,
    text: String,
    suggested_read: SuggestedReadOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    before: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    after: Option<Vec<String>>,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SuggestedReadOutput {
    start_line: usize,
    end_line: usize,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileSearchOutput {
    output_mode: SearchOutputMode,
    paths: Vec<String>,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
    scanned_files: usize,
    scanned_entries: usize,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CountSearchOutput {
    output_mode: SearchOutputMode,
    files: Vec<CountSearchMatch>,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
    scanned_files: usize,
    scanned_entries: usize,
}

fn search_success(page: SearchPage) -> WorkspaceResult<CallToolResult> {
    let output = match page.output_mode {
        SearchOutputMode::Content => {
            let mut files: Vec<ContentSearchFile> = Vec::new();
            for result in page.matches {
                let SearchResult::Content(result) = result else {
                    return Err(WorkspaceError::denied(
                        "Search returned a result outside the requested output mode.",
                    ));
                };
                let path = result.path.clone();
                let line = content_search_line(result);
                if let Some(file) = files.last_mut()
                    && file.path == path
                {
                    file.matches.push(line);
                } else {
                    files.push(ContentSearchFile {
                        path,
                        matches: vec![line],
                    });
                }
            }
            SearchOutput::Content(ContentSearchOutput {
                output_mode: page.output_mode,
                files,
                truncated: page.truncated,
                next_cursor: page.next_cursor,
                scanned_files: page.scanned_files,
                scanned_entries: page.scanned_entries,
            })
        }
        SearchOutputMode::Files => {
            let paths = page
                .matches
                .into_iter()
                .map(|result| match result {
                    SearchResult::File(FileSearchMatch { path }) => Ok(path),
                    _ => Err(WorkspaceError::denied(
                        "Search returned a result outside the requested output mode.",
                    )),
                })
                .collect::<WorkspaceResult<Vec<_>>>()?;
            SearchOutput::Files(FileSearchOutput {
                output_mode: page.output_mode,
                paths,
                truncated: page.truncated,
                next_cursor: page.next_cursor,
                scanned_files: page.scanned_files,
                scanned_entries: page.scanned_entries,
            })
        }
        SearchOutputMode::Count => {
            let files = page
                .matches
                .into_iter()
                .map(|result| match result {
                    SearchResult::Count(result) => Ok(result),
                    _ => Err(WorkspaceError::denied(
                        "Search returned a result outside the requested output mode.",
                    )),
                })
                .collect::<WorkspaceResult<Vec<_>>>()?;
            SearchOutput::Count(CountSearchOutput {
                output_mode: page.output_mode,
                files,
                truncated: page.truncated,
                next_cursor: page.next_cursor,
                scanned_files: page.scanned_files,
                scanned_entries: page.scanned_entries,
            })
        }
    };
    json_success(&output)
}

fn content_search_line(result: ContentSearchMatch) -> ContentSearchLine {
    ContentSearchLine {
        line: result.line,
        text: result.text,
        suggested_read: SuggestedReadOutput {
            start_line: result.suggested_read.start_line,
            end_line: result.suggested_read.end_line,
        },
        before: result.before,
        after: result.after,
    }
}

#[derive(JsonSchema, Serialize)]
pub(crate) struct ChangesResponse {
    changes: Vec<ChangeSummary>,
}

fn structured_success(structured: Value, content: Vec<ContentBlock>) -> CallToolResult {
    let mut result = CallToolResult::success(content);
    result.structured_content = Some(structured);
    result.is_error = None;
    result
}

fn tool_error(message: &str) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(format!(
        "Denied or failed: {}",
        compact_message(message)
    ))])
}

fn compact_message(message: &str) -> String {
    let mut result = String::with_capacity(message.len().min(500));
    let mut previous_space = false;
    for character in message.chars() {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if character.is_whitespace() {
            if previous_space {
                continue;
            }
            previous_space = true;
            result.push(' ');
        } else {
            previous_space = false;
            result.push(character);
        }
        if result.len() >= 500 {
            break;
        }
    }
    let result = result.trim();
    if result.is_empty() {
        "The operation was denied or failed.".to_owned()
    } else {
        result.to_owned()
    }
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectList {
    generation: u64,
    projects: Vec<ProjectSummary>,
}

impl ProjectList {
    fn new(generation: u64, projects: Vec<ProjectRecord>) -> Self {
        Self {
            generation,
            projects: projects.into_iter().map(ProjectSummary::from).collect(),
        }
    }
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectSummary {
    project: String,
    git_available: bool,
    shell_state: &'static str,
}

impl From<ProjectRecord> for ProjectSummary {
    fn from(project: ProjectRecord) -> Self {
        Self {
            project: project.alias,
            git_available: project.git_available,
            shell_state: project.shell_state.as_str(),
        }
    }
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ShellNetworkGrantCapability {
    /// Verified combination identifier (`host-only` = bidirectional host loopback only, 001).
    mode: &'static str,
    /// Monotonic positive authorization version for this grant.
    grant_version: u64,
    /// Exact single-call `network` argument value for this project, client, and Shell role.
    grant: String,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectShellNetworkCapabilities {
    /// Active network grant for execute_project_shell (read-only role), or null when offline.
    read_only: Option<ShellNetworkGrantCapability>,
    /// Active network grant for execute_project_shell_write (workspace-write role), or null when offline.
    workspace_write: Option<ShellNetworkGrantCapability>,
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectCapabilities {
    project: String,
    max_access: &'static str,
    read: bool,
    edit: bool,
    shell: bool,
    git: bool,
    git_available: bool,
    shell_state: &'static str,
    runner_state: &'static str,
    shell_network: ProjectShellNetworkCapabilities,
}

impl ProjectCapabilities {
    fn new(
        context: &ProjectContext,
        max_access: WorkspaceMode,
        client: &str,
        client_max_access: WorkspaceMode,
    ) -> Self {
        let project = &context.record;
        let execution = context.execution();
        let runner_state = if max_access != WorkspaceMode::SandboxedExec {
            "unavailable"
        } else if project.shell_state == crate::project_registry::ProjectShellState::Quarantined
            || execution.is_some_and(|value| value.runner.is_quarantined())
        {
            "quarantined"
        } else if execution.is_some_and(|value| !value.runner.describe().available)
            || (execution.is_none() && context.execution_failed())
        {
            "unavailable"
        } else if project.shell_state == crate::project_registry::ProjectShellState::Ready {
            if execution.is_some() { "ready" } else { "idle" }
        } else {
            project.shell_state.as_str()
        };
        let shell = max_access == WorkspaceMode::SandboxedExec
            && project.shell_state == crate::project_registry::ProjectShellState::Ready
            && matches!(runner_state, "idle" | "ready");
        let shell_network_ready =
            shell && execution.is_none_or(|value| value.runner.host_loopback_available());
        let network_slot = |role: ShellNetworkRole| -> Option<ShellNetworkGrantCapability> {
            if !shell_network_ready {
                return None;
            }
            let state = project.shell_network_state(client, role);
            let version = state.grant_version?;
            let authorized = project
                .authorize_shell_network(
                    ShellNetworkAuthorizationCheck {
                        project_id: project.project_id,
                        client,
                        client_max_access,
                        role,
                        requested_switches: state.switches,
                        expected_grant_version: version,
                    },
                    VERIFIED_EXECUTION_NETWORK_COMBINATIONS,
                )
                .ok()?;
            let mode = shell_network_mode_name(authorized.switches())?;
            let grant = format_shell_network_grant_reference(&authorized)?;
            Some(ShellNetworkGrantCapability {
                mode,
                grant_version: authorized.version(),
                grant,
            })
        };
        Self {
            project: project.alias.clone(),
            max_access: max_access.as_str(),
            read: true,
            edit: max_access != WorkspaceMode::ReadOnly,
            shell,
            git: shell
                && execution.map_or_else(
                    || crate::mxc::controlled_git_available(project),
                    |value| value.runner.native_git_available(),
                ),
            git_available: project.git_available,
            shell_state: project.shell_state.as_str(),
            runner_state,
            shell_network: ProjectShellNetworkCapabilities {
                read_only: network_slot(ShellNetworkRole::ReadOnly),
                workspace_write: network_slot(ShellNetworkRole::WorkspaceWrite),
            },
        }
    }
}

fn text_file_success(file: TextFileResult) -> WorkspaceResult<CallToolResult> {
    let structured = TextReadOutput::from(file).into_value()?;
    Ok(structured_success(
        structured,
        vec![ContentBlock::text(
            "Text file returned in structuredContent.",
        )],
    ))
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TextReadOutput {
    path: String,
    revision: String,
    bytes: usize,
    start_line: usize,
    end_line: usize,
    /// Returned UTF-8 text. Read limits are measured in encoded UTF-8 bytes.
    content: String,
}

impl TextReadOutput {
    fn into_value(mut self) -> WorkspaceResult<Value> {
        // Serde's Value serializer copies strings even when it owns the input.
        // Keep the derived field contract, but move the large body separately.
        let content = std::mem::take(&mut self.content);
        let mut structured = serialize_tool_output(self, "The tool result could not be encoded.")?;
        structured["content"] = Value::String(content);
        Ok(structured)
    }
}

impl From<TextFileResult> for TextReadOutput {
    fn from(file: TextFileResult) -> Self {
        Self {
            path: file.path,
            revision: file.revision,
            bytes: file.bytes,
            start_line: file.start_line,
            end_line: file.end_line,
            content: file.content,
        }
    }
}

#[derive(JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BatchTextReadOutput {
    files: Vec<TextReadOutput>,
    /// Sum of returned UTF-8 content bytes across all files.
    total_bytes: usize,
}

impl BatchTextReadOutput {
    fn into_value(mut self) -> WorkspaceResult<Value> {
        let contents: Vec<_> = self
            .files
            .iter_mut()
            .map(|file| std::mem::take(&mut file.content))
            .collect();
        let mut structured = serialize_tool_output(self, "The tool result could not be encoded.")?;
        let files = structured
            .get_mut("files")
            .and_then(Value::as_array_mut)
            .filter(|files| files.len() == contents.len())
            .ok_or_else(|| WorkspaceError::denied("The tool result could not be encoded."))?;
        for (file, content) in files.iter_mut().zip(contents) {
            file["content"] = Value::String(content);
        }
        Ok(structured)
    }
}

fn batch_success(batch: BatchReadResult) -> WorkspaceResult<CallToolResult> {
    let output = BatchTextReadOutput {
        files: batch.files.into_iter().map(TextReadOutput::from).collect(),
        total_bytes: batch.total_bytes,
    };
    let structured = output.into_value()?;
    Ok(structured_success(
        structured,
        vec![ContentBlock::text(
            "Text files returned in structuredContent.",
        )],
    ))
}

fn image_success(image: forgemcp_workspace::ReadImageResult) -> WorkspaceResult<CallToolResult> {
    let structured =
        serialize_tool_output(&image.metadata, "The tool result could not be encoded.")?;
    let mime_type = image.metadata.mime_type.clone();
    Ok(structured_success(
        structured,
        vec![ContentBlock::image(STANDARD.encode(image.data), mime_type)],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgemcp_runner::{CommandResult, ShellExecutionResult};
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn handler(mode: WorkspaceMode) -> ForgeMcpHandler {
        ForgeMcpHandler::for_test_configuration(mode).expect("tool catalog should register")
    }

    #[tokio::test]
    async fn failed_execution_initialization_disables_reported_shell_but_not_read_or_edit() {
        let fixture = ContractFixture::create();
        let data_root = fixture.temporary.join("private-state");
        let mut registry = crate::project_registry::ProjectRegistry::open(&data_root).unwrap();
        for alias in ["alpha", "beta"] {
            let root = fixture.temporary.join(alias);
            fs::create_dir_all(&root).unwrap();
            registry
                .add(
                    &root,
                    Some(alias),
                    false,
                    &std::collections::BTreeMap::new(),
                )
                .unwrap();
            registry
                .set_sandbox_state(alias, crate::project_registry::ProjectShellState::Ready)
                .unwrap();
        }
        drop(registry);
        let gateway =
            Arc::new(ProjectGateway::open(&data_root, WorkspaceMode::SandboxedExec).unwrap());
        let reads = ReadLimiter::default();
        let cancellation = CancellationToken::new();
        let alpha = gateway
            .project_context("alpha", &reads, None, &cancellation)
            .await
            .unwrap();
        let before = serde_json::to_value(ProjectCapabilities::new(
            &alpha,
            WorkspaceMode::SandboxedExec,
            "local",
            WorkspaceMode::SandboxedExec,
        ))
        .unwrap();
        assert_eq!(before["runnerState"], "idle");
        assert_eq!(before["shell"], true);
        let error = gateway.project_execution(&alpha).await.err().unwrap();
        assert!(error.contains("forgemcp doctor"));
        assert!(!error.contains(&fixture.temporary.to_string_lossy().to_string()));
        let after = serde_json::to_value(ProjectCapabilities::new(
            &alpha,
            WorkspaceMode::SandboxedExec,
            "local",
            WorkspaceMode::SandboxedExec,
        ))
        .unwrap();
        assert_eq!(after["runnerState"], "unavailable");
        assert_eq!(after["shell"], false);
        assert_eq!(after["git"], false);
        assert_eq!(after["read"], true);
        assert_eq!(after["edit"], true);
        assert_eq!(after["shellState"], "ready");
        assert!(alpha.execution().is_none());
        let beta = gateway
            .project_context("beta", &reads, None, &cancellation)
            .await
            .unwrap();
        let other = serde_json::to_value(ProjectCapabilities::new(
            &beta,
            WorkspaceMode::SandboxedExec,
            "local",
            WorkspaceMode::SandboxedExec,
        ))
        .unwrap();
        assert_eq!(other["runnerState"], "idle");
        assert_eq!(other["shell"], true);
        // Errors are not published into the OnceCell or persisted as quarantine.
        assert!(gateway.project_execution(&alpha).await.is_err());
        assert!(alpha.execution().is_none());
        gateway.close().await.unwrap();
    }

    struct ContractFixture {
        temporary: PathBuf,
        root: PathBuf,
    }

    impl ContractFixture {
        fn create() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock")
                .as_nanos();
            let temporary = std::env::temp_dir().join(format!("forgemcp-rust-contract-{unique}"));
            let root = temporary.join("project");
            fs::create_dir_all(root.join("src")).expect("fixture directories");
            fs::write(root.join("hello.txt"), "first\nsecond\n").expect("fixture text");
            fs::write(root.join("src/main.ts"), "export const alpha = 42;\n")
                .expect("fixture source");
            fs::write(
                root.join("package.json"),
                "{\"name\":\"contract-project\",\"packageManager\":\"npm@11.0.0\",\"scripts\":{\"test\":\"node --test\",\"build\":\"tsc -p tsconfig.json\"}}\n",
            )
            .expect("fixture manifest");
            let pixel = STANDARD
                .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
                .expect("fixture image");
            fs::write(root.join("pixel.png"), pixel).expect("fixture image write");
            Self { temporary, root }
        }

        fn handler(&self) -> ForgeMcpHandler {
            handler(WorkspaceMode::ReadOnly)
        }
    }

    impl Drop for ContractFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.temporary);
        }
    }

    async fn contract_call(handler: &ForgeMcpHandler, name: &str, arguments: Value) -> Value {
        let result = serde_json::to_value(
            handler
                .execute_workspace_tool(name, arguments, CancellationToken::new())
                .await
                .expect("tool protocol result"),
        )
        .expect("serialized tool result");

        if let Some(structured) = result.get("structuredContent") {
            let tool = handler.get_tool(name).expect("registered tool");
            let output_schema = tool
                .output_schema
                .as_ref()
                .map(|schema| serde_json::to_value(schema).expect("serialized output schema"))
                .expect("tool output schema");
            if let Err(error) = jsonschema::draft202012::validate(&output_schema, structured) {
                panic!("{name} returned structuredContent outside outputSchema: {error}");
            }
        }

        result
    }

    fn assert_generated_output_schema(name: &str, result: &CallToolResult) {
        let result = serde_json::to_value(result).expect("serialized tool result");
        let structured = result
            .get("structuredContent")
            .expect("structured tool result");
        let schema = crate::contract::generated_tool_schemas()
            .remove(name)
            .unwrap_or_else(|| panic!("missing generated schema for {name}"))
            .output_schema;
        if let Err(error) = jsonschema::draft202012::validate(&schema, structured) {
            panic!("{name} returned structuredContent outside outputSchema: {error}");
        }
    }

    fn input_schema_accepts(handler: &ForgeMcpHandler, name: &str, arguments: &Value) -> bool {
        let tool = handler.get_tool(name).expect("registered tool");
        let input_schema = serde_json::to_value(&tool.input_schema)
            .expect("registered input schema should serialize");
        jsonschema::draft202012::is_valid(&input_schema, arguments)
    }

    fn runtime_input_accepts(name: &str, arguments: Value) -> bool {
        if validate_public_arguments(name, &arguments).is_err() {
            return false;
        }
        macro_rules! accepts {
            ($input:ty) => {
                parse_arguments::<$input>(arguments).is_ok()
            };
        }
        match name {
            "git_status" => accepts!(NoArguments),
            "list_project_files" => accepts!(ListProjectFilesInput),
            "inspect_project_image" | "inspect_project_path" | "read_project_image" => {
                accepts!(PathInput)
            }
            "read_project_text_file" => accepts!(ReadTextInput),
            "read_project_text_files" => accepts!(ReadFilesInput),
            "search_project_text" => accepts!(SearchTextInput),
            "execute_project_shell" | "execute_project_shell_write" => accepts!(ShellInput),
            "get_project_task_status" | "cancel_project_task" => accepts!(TaskInput),
            "git_diff" => accepts!(GitDiffInput),
            "git_stage" => accepts!(GitStageInput),
            "git_unstage" => accepts!(GitUnstageInput),
            "git_commit" => accepts!(GitCommitInput),
            "create_project_directory" => accepts!(CreateDirectoryInput),
            "write_project_text_file" => accepts!(WriteTextInput),
            "write_project_image" => accepts!(WriteImageInput),
            "patch_project_text_file" => accepts!(PatchTextInput),
            "delete_project_path" => accepts!(DeleteInput),
            "move_project_path" => accepts!(MoveInput),
            "copy_project_path" => accepts!(CopyInput),
            "apply_project_text_changes" => accepts!(ApplyChangesInput),
            "list_project_changes" => accepts!(ListChangesInput),
            "rollback_project_change" => accepts!(RollbackInput),
            _ => panic!("input contract test omitted {name}"),
        }
    }

    fn edit_input(edits: Value) -> Value {
        json!({ "operations": [{
            "type": "edit", "path": "a.txt", "expectedRevision": "a".repeat(64), "edits": edits
        }] })
    }

    #[test]
    fn batch_edit_schema_and_runtime_agree_on_nested_fields_and_limits() {
        let handler = handler(WorkspaceMode::Edit);
        let name = "apply_project_text_changes";
        let mut samples = vec![
            (edit_input(json!([{ "old": "A", "new": "B" }])), true),
            (
                edit_input(json!([{ "old": "A", "new": "", "expectedOccurrences": null }])),
                true,
            ),
            (edit_input(json!([{ "old": "", "new": "B" }])), false),
            (edit_input(json!([{ "old": "A" }])), false),
            (edit_input(json!([{ "new": "B" }])), false),
            (edit_input(json!([{ "old": null, "new": "B" }])), false),
            (edit_input(json!([{ "old": "A", "new": 1 }])), false),
            (edit_input(json!(null)), false),
        ];
        for count in [0, 1, 100, 101] {
            samples.push((
                edit_input(json!(vec![json!({ "old": "A", "new": "A" }); count])),
                (1..=100).contains(&count),
            ));
        }
        for expected in [
            json!(1),
            json!(100),
            json!(0),
            json!(101),
            json!(-1),
            json!(1.5),
            json!("1"),
        ] {
            let accepted = expected == json!(1) || expected == json!(100);
            samples.push((
                edit_input(json!([{ "old": "A", "new": "B", "expectedOccurrences": expected }])),
                accepted,
            ));
        }
        for field in [
            "path",
            "expectedRevision",
            "type",
            "startLine",
            "endLine",
            "content",
            "unknown",
        ] {
            let mut input = edit_input(json!([{ "old": "A", "new": "B" }]));
            input["operations"][0]["edits"][0][field] = json!("unexpected");
            samples.push((input, false));
        }
        for field in ["path", "expectedRevision", "edits"] {
            let mut input = edit_input(json!([{ "old": "A", "new": "B" }]));
            input["operations"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            samples.push((input, false));
        }
        for (input, accepted) in samples {
            assert_eq!(
                input_schema_accepts(&handler, name, &input),
                accepted,
                "schema: {input}"
            );
            assert_eq!(
                runtime_input_accepts(name, input.clone()),
                accepted,
                "runtime: {input}"
            );
        }
        for (count, accepted) in [(99, true), (100, false)] {
            let mut input = edit_input(json!(vec![json!({ "old": "A", "new": "A" }); count]));
            input["operations"].as_array_mut().unwrap().push(json!({
                "type": "patch", "path": "b.txt", "expectedRevision": "a".repeat(64), "old": "B", "new": "B"
            }));
            // The aggregate step budget, like path uniqueness, is a runtime constraint.
            assert!(input_schema_accepts(&handler, name, &input));
            assert_eq!(runtime_input_accepts(name, input), accepted);
        }
    }

    #[tokio::test]
    async fn client_scopes_filter_aliases_and_bound_every_dispatch_by_project_and_gateway() {
        let fixture = ContractFixture::create();
        let data_root = fixture.temporary.join("state");
        let other = fixture.temporary.join("private");
        fs::create_dir(&other).unwrap();
        let mut registry = crate::project_registry::ProjectRegistry::open(&data_root).unwrap();
        for (root, alias) in [(&fixture.root, "alpha"), (&other, "private")] {
            registry
                .add(root, Some(alias), false, &std::collections::BTreeMap::new())
                .unwrap();
        }
        let open = |max_access| {
            let gateway = Arc::new(
                ProjectGateway::open_for_client(&data_root, max_access, "remote").unwrap(),
            );
            ForgeMcpHandler::from_gateway_configuration(
                &GatewayConfiguration {
                    data_root: data_root.clone(),
                    client: "remote".to_owned(),
                    max_access,
                    diagnostics: Default::default(),
                },
                gateway,
            )
            .unwrap()
        };
        let handler = open(WorkspaceMode::SandboxedExec);
        let list = contract_call(&handler, "list_projects", json!({})).await;
        assert_eq!(list["structuredContent"]["projects"], json!([]));
        registry
            .change_client_access("alpha", "remote", Some(WorkspaceMode::ReadOnly))
            .unwrap();
        drop(registry);
        let list = contract_call(&handler, "list_projects", json!({})).await;
        assert_eq!(
            list["structuredContent"]["projects"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(!list.to_string().contains("private"));
        assert!(!list.to_string().contains("clientAccess"));
        let hidden = contract_call(
            &handler,
            "get_project_capabilities",
            json!({"project":"private"}),
        )
        .await;
        let absent = contract_call(
            &handler,
            "get_project_capabilities",
            json!({"project":"absent"}),
        )
        .await;
        assert_eq!(hidden, absent);
        assert_eq!(hidden["isError"], true);
        let caps = contract_call(
            &handler,
            "get_project_capabilities",
            json!({"project":"alpha"}),
        )
        .await;
        assert_eq!(caps["structuredContent"]["maxAccess"], "read-only");
        for name in ["edit", "shell", "git"] {
            assert_eq!(caps["structuredContent"][name], false);
        }
        let catalog = load_tool_catalog().unwrap();
        for tool in &catalog.modes["gateway-sandboxed-exec"] {
            if !catalog.modes["gateway-read-only"].contains(tool) {
                let blocked = contract_call(&handler, tool, json!({"project":"alpha"})).await;
                assert_eq!(blocked["isError"], true, "{tool}");
                assert!(
                    blocked.to_string().contains("client's project access"),
                    "{tool}"
                );
            }
        }
        drop(handler);
        let mut registry = crate::project_registry::ProjectRegistry::open(&data_root).unwrap();
        registry
            .change_client_access("alpha", "remote", Some(WorkspaceMode::SandboxedExec))
            .unwrap();
        drop(registry);
        let capped = open(WorkspaceMode::Edit);
        let caps = contract_call(
            &capped,
            "get_project_capabilities",
            json!({"project":"alpha"}),
        )
        .await;
        assert_eq!(caps["structuredContent"]["maxAccess"], "edit");
        assert_eq!(caps["structuredContent"]["edit"], true);
        assert_eq!(caps["structuredContent"]["shell"], false);
    }

    #[tokio::test]
    async fn gateway_batch_edits_preserve_project_revisions_history_and_rollback() {
        let fixture = ContractFixture::create();
        let data_root = fixture.temporary.join("private-state");
        let beta_root = fixture.temporary.join("beta");
        fs::create_dir(&beta_root).unwrap();
        fs::write(beta_root.join("hello.txt"), b"other project").unwrap();
        let mut registry = crate::project_registry::ProjectRegistry::open(&data_root).unwrap();
        for (root, alias) in [(&fixture.root, "alpha"), (&beta_root, "beta")] {
            registry
                .add(root, Some(alias), false, &std::collections::BTreeMap::new())
                .unwrap();
        }
        drop(registry);
        let gateway = Arc::new(ProjectGateway::open(&data_root, WorkspaceMode::Edit).unwrap());
        let handler = ForgeMcpHandler::from_gateway_configuration(
            &GatewayConfiguration {
                data_root,
                client: "local".to_owned(),
                max_access: WorkspaceMode::Edit,
                diagnostics: Default::default(),
            },
            gateway.clone(),
        )
        .unwrap();
        let first = contract_call(
            &handler,
            "read_project_text_file",
            json!({ "project": "alpha", "path": "hello.txt" }),
        )
        .await;
        let source = contract_call(
            &handler,
            "read_project_text_file",
            json!({ "project": "alpha", "path": "src/main.ts" }),
        )
        .await;
        let other = contract_call(
            &handler,
            "read_project_text_file",
            json!({ "project": "beta", "path": "hello.txt" }),
        )
        .await;
        assert!(
            first["structuredContent"]["revision"]
                .as_str()
                .unwrap()
                .starts_with("r1:")
        );
        let wrong_project = handler.execute_workspace_tool("apply_project_text_changes", json!({
            "project": "alpha", "operations": [{ "type": "edit", "path": "hello.txt", "expectedRevision": other["structuredContent"]["revision"], "edits": [{ "old": "first", "new": "changed" }] }]
        }), CancellationToken::new()).await.unwrap_err();
        assert!(wrong_project.message.contains("another project"));
        let failed = contract_call(&handler, "apply_project_text_changes", json!({
            "project": "alpha", "operations": [{ "type": "edit", "path": "hello.txt", "expectedRevision": first["structuredContent"]["revision"], "edits": [{ "old": "first", "new": "changed" }, { "old": "missing", "new": "bad" }] }]
        })).await;
        assert_eq!(failed["isError"], true);
        assert_eq!(
            fs::read(fixture.root.join("hello.txt")).unwrap(),
            b"first\nsecond\n"
        );
        let batch = contract_call(&handler, "apply_project_text_changes", json!({
            "project": "alpha", "operations": [
                { "type": "edit", "path": "hello.txt", "expectedRevision": first["structuredContent"]["revision"], "edits": [
                    { "old": "first", "new": "temporary" }, { "old": "temporary", "new": "FIRST" }, { "old": "second", "new": "SECOND", "expectedOccurrences": null }
                ] },
                { "type": "edit", "path": "src/main.ts", "expectedRevision": source["structuredContent"]["revision"], "edits": [{ "old": "alpha", "new": "beta" }] },
                { "type": "write", "path": "notes.txt", "content": "created" }
            ]
        })).await;
        assert_ne!(batch["isError"], true, "{batch}");
        let change_id = batch["structuredContent"]["changeId"].as_str().unwrap();
        let results = batch["structuredContent"]["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["type"], "edit");
        assert_eq!(results[1]["type"], "edit");
        assert_eq!(results[2]["type"], "write");
        assert!(results[0]["revision"].as_str().unwrap().starts_with("r1:"));
        assert_ne!(
            results[0]["revision"],
            first["structuredContent"]["revision"]
        );
        assert_eq!(
            fs::read(fixture.root.join("hello.txt")).unwrap(),
            b"FIRST\nSECOND\n"
        );
        let history = contract_call(
            &handler,
            "list_project_changes",
            json!({ "project": "alpha" }),
        )
        .await;
        assert_eq!(
            history["structuredContent"]["changes"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        contract_call(
            &handler,
            "rollback_project_change",
            json!({ "project": "alpha", "changeId": change_id }),
        )
        .await;
        assert_eq!(
            fs::read(fixture.root.join("hello.txt")).unwrap(),
            b"first\nsecond\n"
        );
        assert_eq!(
            fs::read(fixture.root.join("src/main.ts")).unwrap(),
            b"export const alpha = 42;\n"
        );
        assert!(!fixture.root.join("notes.txt").exists());
        let noop = contract_call(&handler, "apply_project_text_changes", json!({
            "project": "alpha", "operations": [{ "type": "edit", "path": "hello.txt", "expectedRevision": first["structuredContent"]["revision"], "edits": [{ "old": "first", "new": "temporary" }, { "old": "temporary", "new": "first" }] }]
        })).await;
        assert!(noop["structuredContent"].get("changeId").is_none());
        assert_eq!(noop["structuredContent"]["results"][0]["type"], "edit");
        assert_eq!(
            noop["structuredContent"]["results"][0]["revision"],
            first["structuredContent"]["revision"]
        );
        assert_eq!(
            fs::read(beta_root.join("hello.txt")).unwrap(),
            b"other project"
        );
        gateway.close().await.unwrap();
    }

    fn valid_input_samples() -> Vec<(&'static str, Value)> {
        let revision = "a".repeat(64);
        let other_revision = "b".repeat(64);
        let task_id = "00000000-0000-4000-8000-000000000001";
        let change_id = "00000000-0000-4000-8000-000000000002";
        vec![
            ("git_status", json!({})),
            ("list_project_files", json!({ "limit": 1 })),
            ("inspect_project_image", json!({ "path": "pixel.png" })),
            ("inspect_project_path", json!({ "path": "src/main.rs" })),
            ("read_project_image", json!({ "path": "pixel.png" })),
            (
                "read_project_text_file",
                json!({ "path": "src/main.rs", "startLine": 1, "endLine": 2 }),
            ),
            (
                "read_project_text_files",
                json!({ "paths": ["src/main.rs"], "maxTotalBytes": 1024 }),
            ),
            (
                "search_project_text",
                json!({ "query": "alpha", "contextLines": 1, "outputMode": "content" }),
            ),
            (
                "search_project_text",
                json!({ "query": "alpha", "outputMode": "files" }),
            ),
            ("execute_project_shell", json!({ "command": "$null" })),
            ("execute_project_shell_write", json!({ "command": "$null" })),
            ("get_project_task_status", json!({ "taskId": task_id })),
            ("cancel_project_task", json!({ "taskId": task_id })),
            ("git_diff", json!({ "staged": true })),
            (
                "git_stage",
                json!({
                    "paths": [{ "path": "src/main.rs", "expectedRevision": revision }],
                    "expectedHeadRevision": "unborn",
                    "expectedIndexRevision": other_revision
                }),
            ),
            (
                "git_unstage",
                json!({
                    "paths": ["src/main.rs"],
                    "expectedHeadRevision": "unborn",
                    "expectedIndexRevision": revision
                }),
            ),
            (
                "git_commit",
                json!({
                    "message": "contract test",
                    "expectedHeadRevision": "unborn",
                    "expectedIndexRevision": revision
                }),
            ),
            ("create_project_directory", json!({ "path": "generated" })),
            (
                "write_project_text_file",
                json!({ "path": "notes.txt", "content": "hello\n" }),
            ),
            (
                "write_project_image",
                json!({ "path": "pixel.png", "file": { "download_url": "https://files.example.com/pixel.png", "file_id": "file-test" } }),
            ),
            (
                "patch_project_text_file",
                json!({
                    "path": "notes.txt", "expectedRevision": revision,
                    "old": "hello", "new": "world"
                }),
            ),
            (
                "patch_project_text_file",
                json!({
                    "path": "notes.txt", "expectedRevision": revision,
                    "startLine": 1, "endLine": 1, "content": "world\n"
                }),
            ),
            (
                "delete_project_path",
                json!({ "path": "notes.txt", "expectedRevision": revision }),
            ),
            (
                "move_project_path",
                json!({ "from": "a.txt", "to": "b.txt", "expectedSourceRevision": revision }),
            ),
            (
                "copy_project_path",
                json!({ "from": "a.txt", "to": "b.txt", "expectedSourceRevision": revision }),
            ),
            (
                "apply_project_text_changes",
                json!({ "operations": [{ "type": "write", "path": "a.txt", "content": "a" }] }),
            ),
            (
                "apply_project_text_changes",
                json!({ "operations": [{
                    "type": "patch", "path": "a.txt", "old": "a", "new": "b",
                    "expectedRevision": revision
                }] }),
            ),
            (
                "apply_project_text_changes",
                json!({ "operations": [{
                    "type": "delete", "path": "a.txt", "expectedRevision": revision
                }] }),
            ),
            ("list_project_changes", json!({ "limit": 10 })),
            ("rollback_project_change", json!({ "changeId": change_id })),
        ]
    }

    fn assert_compact_structured_response(response: &Value) {
        let structured = response
            .get("structuredContent")
            .expect("structured response");
        let total_bytes = serde_json::to_vec(response)
            .expect("response encoding")
            .len();
        let structured_bytes = serde_json::to_vec(structured)
            .expect("structured encoding")
            .len();
        assert!(
            total_bytes <= structured_bytes * 5 / 4 + 512,
            "response {total_bytes} exceeds compact budget for {structured_bytes} structured bytes"
        );
    }

    #[test]
    fn image_write_descriptor_preserves_native_file_metadata_in_edit_modes() {
        for mode in ["gateway-edit", "gateway-sandboxed-exec"] {
            let tools = tools_for_mode(mode).unwrap();
            let tool = tools
                .iter()
                .find(|tool| tool.name == "write_project_image")
                .unwrap();
            let encoded = serde_json::to_value(tool).unwrap();
            assert_eq!(encoded["_meta"]["openai/fileParams"], json!(["file"]));
            assert_eq!(encoded["annotations"]["openWorldHint"], true);
            assert!(
                encoded["inputSchema"]["properties"]
                    .get("dataBase64")
                    .is_none()
            );
            assert!(jsonschema::draft202012::is_valid(
                &encoded["inputSchema"],
                &json!({
                    "project": "sample",
                    "path": "concept.png",
                    "file": { "download_url": "https://files.example.com/image", "file_id": "file-test" }
                }),
            ));
        }
    }

    #[test]
    fn image_write_accepts_native_files_and_rejects_inline_base64_without_fallback() {
        let handler = handler(WorkspaceMode::Edit);
        let valid = json!({
            "path": "concept.png",
            "file": { "download_url": "https://files.example.com/image?signature=secret", "file_id": "file-test" }
        });
        assert!(input_schema_accepts(
            &handler,
            "write_project_image",
            &valid
        ));
        let parsed = parse_arguments::<WriteImageInput>(valid.clone()).unwrap();
        assert!(parsed.file.mime_type.is_empty());
        assert!(parsed.file.file_name.is_empty());
        assert!(!format!("{parsed:?}").contains("signature=secret"));
        let mut with_metadata = valid.clone();
        with_metadata["file"]["mime_type"] = json!("image/png");
        with_metadata["file"]["file_name"] = json!("concept.png");
        assert!(input_schema_accepts(
            &handler,
            "write_project_image",
            &with_metadata
        ));
        assert!(parse_arguments::<WriteImageInput>(with_metadata).is_ok());
        let mut mixed = valid.clone();
        mixed["dataBase64"] = json!("aGVsbG8=");
        let mut null_metadata = valid.clone();
        null_metadata["file"]["mime_type"] = Value::Null;
        let missing_id = json!({ "path": "concept.png", "file": { "download_url": "https://files.example.com/image" } });
        for invalid in [
            json!({ "path": "concept.png", "dataBase64": "aGVsbG8=" }),
            json!({ "path": "concept.png", "file": "/mnt/data/concept.png" }),
            mixed,
            null_metadata,
            missing_id,
        ] {
            assert!(!input_schema_accepts(
                &handler,
                "write_project_image",
                &invalid
            ));
            assert!(parse_arguments::<WriteImageInput>(invalid).is_err());
        }
    }

    #[test]
    fn tool_surfaces_are_registered_without_runtime_schema_generation() {
        let cases = [
            (WorkspaceMode::ReadOnly, 7),
            (WorkspaceMode::Edit, 17),
            (WorkspaceMode::SandboxedExec, 26),
        ];
        for (mode, count) in cases {
            let handler = handler(mode);
            assert_eq!(handler.tools.len(), count);
        }
    }

    #[test]
    fn every_input_schema_matches_its_real_deserializer_for_public_shapes() {
        let handler = handler(WorkspaceMode::SandboxedExec);
        let samples = valid_input_samples();
        let covered = samples
            .iter()
            .map(|(name, _)| *name)
            .collect::<std::collections::BTreeSet<_>>();
        let registered = handler
            .tools
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            covered, registered,
            "input sample matrix must cover every tool"
        );

        for (name, arguments) in samples {
            assert!(
                input_schema_accepts(&handler, name, &arguments),
                "schema rejected {name}: {arguments}"
            );
            assert!(
                runtime_input_accepts(name, arguments.clone()),
                "deserializer rejected {name}: {arguments}"
            );

            let mut unknown = arguments;
            unknown
                .as_object_mut()
                .expect("tool arguments are objects")
                .insert("unexpectedContractField".to_owned(), Value::Bool(true));
            assert!(
                !input_schema_accepts(&handler, name, &unknown),
                "schema accepted unknown field for {name}"
            );
            assert!(
                !runtime_input_accepts(name, unknown),
                "deserializer accepted unknown field for {name}"
            );
        }
    }

    fn path_boundary_samples(value: &str) -> Vec<(&'static str, Value)> {
        let revision = "a".repeat(64);
        let other_revision = "b".repeat(64);
        let git_stage_path = if value == "." {
            json!({ "path": value })
        } else {
            json!({ "path": value, "expectedRevision": revision })
        };
        vec![
            ("inspect_project_image", json!({ "path": value })),
            ("inspect_project_path", json!({ "path": value })),
            ("read_project_image", json!({ "path": value })),
            ("read_project_text_file", json!({ "path": value })),
            ("list_project_files", json!({ "path": value })),
            (
                "search_project_text",
                json!({ "query": "x", "path": value }),
            ),
            ("read_project_text_files", json!({ "paths": [value] })),
            ("create_project_directory", json!({ "path": value })),
            (
                "write_project_text_file",
                json!({ "path": value, "content": "x" }),
            ),
            (
                "write_project_image",
                json!({ "path": value, "file": { "download_url": "https://files.example.com/pixel.png", "file_id": "file-test" } }),
            ),
            (
                "patch_project_text_file",
                json!({
                    "path": value, "expectedRevision": revision,
                    "old": "x", "new": "y"
                }),
            ),
            (
                "delete_project_path",
                json!({ "path": value, "expectedRevision": revision }),
            ),
            (
                "move_project_path",
                json!({ "from": value, "to": "target", "expectedSourceRevision": revision }),
            ),
            (
                "copy_project_path",
                json!({ "from": "source", "to": value, "expectedSourceRevision": revision }),
            ),
            (
                "execute_project_shell",
                json!({ "command": "$null", "cwd": value }),
            ),
            (
                "execute_project_shell_write",
                json!({
                    "command": "$null", "cwd": value
                }),
            ),
            ("git_diff", json!({ "path": value })),
            (
                "git_stage",
                json!({
                    "paths": [git_stage_path],
                    "expectedHeadRevision": "unborn",
                    "expectedIndexRevision": other_revision
                }),
            ),
            (
                "git_unstage",
                json!({
                    "paths": [value], "expectedHeadRevision": "unborn",
                    "expectedIndexRevision": other_revision
                }),
            ),
            (
                "apply_project_text_changes",
                json!({ "operations": [{ "type": "write", "path": value, "content": "x" }] }),
            ),
            (
                "apply_project_text_changes",
                json!({ "operations": [{
                    "type": "patch", "path": value, "old": "x", "new": "y",
                    "expectedRevision": revision, "expectedOccurrences": 1
                }] }),
            ),
            (
                "apply_project_text_changes",
                json!({ "operations": [{
                    "type": "delete", "path": value, "expectedRevision": revision
                }] }),
            ),
        ]
    }

    #[test]
    fn every_public_path_shape_matches_unicode_scalar_boundaries_at_runtime() {
        let handler = handler(WorkspaceMode::SandboxedExec);
        for (value, accepted) in [
            (".".to_owned(), true),
            ("src/main.rs".to_owned(), true),
            ("界".repeat(MAX_PUBLIC_PATH_CHARS), true),
            (String::new(), false),
            ("界".repeat(MAX_PUBLIC_PATH_CHARS + 1), false),
        ] {
            for (name, arguments) in path_boundary_samples(&value) {
                assert_eq!(
                    input_schema_accepts(&handler, name, &arguments),
                    accepted,
                    "schema path boundary for {name} with {} scalars",
                    value.chars().count()
                );
                assert_eq!(
                    runtime_input_accepts(name, arguments),
                    accepted,
                    "runtime path boundary for {name} with {} scalars",
                    value.chars().count()
                );
            }
        }
    }

    #[test]
    fn reason_nested_revision_and_occurrence_boundaries_match_runtime() {
        let handler = handler(WorkspaceMode::SandboxedExec);
        let reason_tools = [
            "create_project_directory",
            "write_project_text_file",
            "write_project_image",
            "patch_project_text_file",
            "delete_project_path",
            "move_project_path",
            "copy_project_path",
            "apply_project_text_changes",
        ];
        for (reason, accepted) in [
            ("界".repeat(MAX_REASON_CHARS), true),
            (String::new(), false),
            ("界".repeat(MAX_REASON_CHARS + 1), false),
        ] {
            for name in reason_tools {
                let mut arguments = valid_input_samples()
                    .into_iter()
                    .find_map(|(candidate, value)| (candidate == name).then_some(value))
                    .unwrap_or_else(|| panic!("missing input sample for {name}"));
                arguments["reason"] = json!(reason);
                assert_eq!(
                    input_schema_accepts(&handler, name, &arguments),
                    accepted,
                    "{name}"
                );
                assert_eq!(runtime_input_accepts(name, arguments), accepted, "{name}");
            }
        }

        let revision = "a".repeat(64);
        for (candidate, accepted) in [
            (revision.clone(), true),
            ("A".repeat(64), false),
            ("a".repeat(63), false),
            ("a".repeat(65), false),
        ] {
            for (name, arguments) in [
                (
                    "git_stage",
                    json!({
                        "paths": [{ "path": "a.txt", "expectedRevision": candidate }],
                        "expectedHeadRevision": "unborn",
                        "expectedIndexRevision": "b".repeat(64)
                    }),
                ),
                (
                    "apply_project_text_changes",
                    json!({ "operations": [{
                        "type": "delete", "path": "a.txt", "expectedRevision": candidate
                    }] }),
                ),
            ] {
                assert_eq!(
                    input_schema_accepts(&handler, name, &arguments),
                    accepted,
                    "{name}"
                );
                assert_eq!(runtime_input_accepts(name, arguments), accepted, "{name}");
            }
        }

        for (expected, accepted) in [(1, true), (100, true), (0, false), (101, false)] {
            for (name, arguments) in [
                (
                    "patch_project_text_file",
                    json!({
                        "path": "a.txt", "old": "x", "new": "y",
                        "expectedRevision": revision, "expectedOccurrences": expected
                    }),
                ),
                (
                    "apply_project_text_changes",
                    json!({ "operations": [{
                        "type": "patch", "path": "a.txt", "old": "x", "new": "y",
                        "expectedRevision": revision, "expectedOccurrences": expected
                    }] }),
                ),
            ] {
                assert_eq!(
                    input_schema_accepts(&handler, name, &arguments),
                    accepted,
                    "schema {name} expectedOccurrences={expected}"
                );
                assert_eq!(
                    runtime_input_accepts(name, arguments),
                    accepted,
                    "runtime {name} expectedOccurrences={expected}"
                );
            }
        }
    }

    #[test]
    fn git_stage_root_path_forbids_a_file_revision_precondition() {
        let handler = handler(WorkspaceMode::SandboxedExec);
        let base = json!({
            "paths": [{ "path": "." }],
            "expectedHeadRevision": "unborn",
            "expectedIndexRevision": "b".repeat(64)
        });
        assert!(input_schema_accepts(&handler, "git_stage", &base));
        assert!(runtime_input_accepts("git_stage", base.clone()));

        let mut with_revision = base;
        with_revision["paths"][0]["expectedRevision"] = Value::String("a".repeat(64));
        assert!(!input_schema_accepts(&handler, "git_stage", &with_revision));
        assert!(!runtime_input_accepts("git_stage", with_revision));
    }

    #[test]
    fn composed_input_schema_branches_reject_ambiguous_or_dependent_fields() {
        let handler = handler(WorkspaceMode::SandboxedExec);
        let revision = "a".repeat(64);
        for (name, invalid) in [
            (
                "patch_project_text_file",
                json!({
                    "path": "a.txt", "expectedRevision": revision,
                    "old": "a", "new": "b", "startLine": 1, "endLine": 1, "content": "b"
                }),
            ),
            (
                "patch_project_text_file",
                json!({ "path": "a.txt", "expectedRevision": "a".repeat(64) }),
            ),
            (
                "search_project_text",
                json!({ "query": "a", "outputMode": "files", "contextLines": 1 }),
            ),
            (
                "read_project_text_file",
                json!({ "path": "a.txt", "endLine": 2 }),
            ),
        ] {
            assert!(
                !input_schema_accepts(&handler, name, &invalid),
                "schema accepted invalid {name}: {invalid}"
            );
        }
    }

    #[test]
    fn shell_inputs_reject_invalid_modes() {
        let native = handler(WorkspaceMode::SandboxedExec);
        let read_only_shell = json!({
            "command": "Get-ChildItem",
            "executionMode": "background"
        });
        assert!(input_schema_accepts(
            &native,
            "execute_project_shell",
            &read_only_shell
        ));
        assert!(!input_schema_accepts(
            &native,
            "execute_project_shell",
            &json!({
                "command": "Get-ChildItem",
                "expectedWorkspaceRevision": "c".repeat(64)
            })
        ));
        assert!(input_schema_accepts(
            &native,
            "execute_project_shell_write",
            &json!({ "command": "Set-Content file.txt value" })
        ));
        assert!(!input_schema_accepts(
            &native,
            "execute_project_shell_write",
            &json!({
                "command": "Set-Content file.txt value",
                "expectedWorkspaceRevision": "c".repeat(64)
            })
        ));
        let shell: ShellInput = parse_arguments(read_only_shell).expect("background shell input");
        assert!(matches!(shell.execution_mode, ExecutionMode::Background));
        let invalid_shell = json!({
            "command": "Get-ChildItem",
            "executionMode": "later"
        });
        assert!(!input_schema_accepts(
            &native,
            "execute_project_shell",
            &invalid_shell
        ));
        assert!(parse_arguments::<ShellInput>(invalid_shell).is_err());
    }

    #[test]
    fn invalid_arguments_report_only_safe_field_names_and_the_invalid_params_code() {
        let unknown = parse_arguments::<ShellInput>(json!({
            "command": "Get-Location",
            "unexpectedField": true
        }))
        .err()
        .expect("unknown field must be rejected");
        assert_eq!(unknown.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(
            unknown.data,
            Some(json!({
                "field": "unexpectedField",
                "reason": "schemaMismatch"
            }))
        );
        assert!(unknown.message.contains("unexpectedField"));

        let missing = parse_arguments::<ShellInput>(json!({}))
            .err()
            .expect("missing field must be rejected");
        assert_eq!(missing.code, ErrorCode::INVALID_PARAMS);
        assert_eq!(
            missing
                .data
                .as_ref()
                .and_then(|data| data["field"].as_str()),
            Some("command")
        );

        let sensitive = "D:\\\\private\\\\state\\\\account";
        let mut arguments = serde_json::Map::new();
        arguments.insert(sensitive.to_owned(), Value::Bool(true));
        let unsafe_name = parse_arguments::<NoArguments>(Value::Object(arguments))
            .err()
            .expect("unsafe field must be rejected");
        let encoded = serde_json::to_string(&unsafe_name).expect("serialize safe error");
        assert_eq!(unsafe_name.code, ErrorCode::INVALID_PARAMS);
        assert!(!encoded.contains(sensitive));
        assert!(!encoded.contains("private"));
        assert!(unsafe_name.data.is_none());
    }

    #[tokio::test]
    async fn no_argument_tools_reject_unknown_fields_at_runtime() {
        let fixture = ContractFixture::create();
        let workspace = Arc::new(SafeFs::open(&fixture.root).expect("safe fixture"));
        let handler = fixture.handler().with_workspace(workspace);

        let result = handler
            .execute_workspace_tool(
                "git_status",
                json!({ "unexpected": true }),
                CancellationToken::new(),
            )
            .await;
        assert!(result.is_err(), "git_status accepted an unknown field");
    }

    #[test]
    fn shell_contract_has_no_workspace_revision() {
        let native = handler(WorkspaceMode::SandboxedExec);

        let schema = |handler: &ForgeMcpHandler, name: &str| {
            serde_json::to_value(
                &handler
                    .get_tool(name)
                    .unwrap_or_else(|| panic!("missing tool {name}"))
                    .input_schema,
            )
            .expect("tool input schema")
        };
        let read_shell = schema(&native, "execute_project_shell");
        assert!(
            read_shell["properties"]
                .get("expectedWorkspaceRevision")
                .is_none()
        );
        let write_shell = schema(&native, "execute_project_shell_write");
        assert!(
            write_shell["properties"]
                .get("expectedWorkspaceRevision")
                .is_none()
        );
    }

    #[test]
    fn gateway_sandboxed_exec_contract_is_project_scoped_and_revision_free() {
        fn contains_property(schema: &Value, name: &str) -> bool {
            match schema {
                Value::Array(values) => values.iter().any(|value| contains_property(value, name)),
                Value::Object(object) => {
                    object
                        .get("properties")
                        .and_then(Value::as_object)
                        .is_some_and(|properties| properties.contains_key(name))
                        || object.values().any(|value| contains_property(value, name))
                }
                _ => false,
            }
        }

        let tools = tools_for_mode("gateway-sandboxed-exec").expect("gateway tool catalog");
        assert!(!gateway_execution_tool("get_project_task_status"));
        assert!(!gateway_execution_tool("cancel_project_task"));
        assert!(gateway_task_tool("get_project_task_status"));
        assert!(gateway_task_tool("cancel_project_task"));
        for tool in &tools {
            if tool.name.as_ref() == "list_projects" {
                continue;
            }
            let input = serde_json::to_value(&tool.input_schema).expect("input schema");
            assert_eq!(
                input["properties"]["project"]["type"], "string",
                "{} must select a project",
                tool.name
            );
            assert!(
                input["required"].as_array().is_some_and(|required| required
                    .iter()
                    .any(|value| value.as_str() == Some("project"))),
                "{} must require project",
                tool.name
            );
        }

        for name in ["execute_project_shell", "execute_project_shell_write"] {
            let tool = tools
                .iter()
                .find(|tool| tool.name.as_ref() == name)
                .unwrap_or_else(|| panic!("missing gateway tool {name}"));
            let input = serde_json::to_value(&tool.input_schema).expect("input schema");
            assert!(!contains_property(&input, "expectedWorkspaceRevision"));
        }

        for name in [
            "execute_project_shell",
            "execute_project_shell_write",
            "get_project_task_status",
            "cancel_project_task",
        ] {
            let tool = tools
                .iter()
                .find(|tool| tool.name.as_ref() == name)
                .unwrap_or_else(|| panic!("missing gateway tool {name}"));
            let output = serde_json::to_value(
                tool.output_schema
                    .as_ref()
                    .unwrap_or_else(|| panic!("missing output schema for {name}")),
            )
            .expect("output schema");
            assert!(!contains_property(&output, "workspaceRevision"));
            assert!(!contains_property(&output, "newWorkspaceRevision"));
        }
    }

    #[test]
    fn discovery_prefers_current_protocol_and_supports_structured_session_clients() {
        let handler = handler(WorkspaceMode::ReadOnly);
        assert_eq!(
            handler.supported_protocol_versions().as_ref(),
            &[
                ProtocolVersion::V_2026_07_28,
                ProtocolVersion::V_2025_11_25,
                ProtocolVersion::V_2025_06_18,
            ]
        );
        assert_eq!(
            handler.get_info().protocol_version,
            ProtocolVersion::V_2026_07_28
        );
        let info = serde_json::to_value(handler.get_info()).expect("server info should serialize");
        assert!(
            info["capabilities"]["tools"].get("listChanged").is_none(),
            "the static tool catalog must not advertise change notifications"
        );
    }

    #[tokio::test]
    async fn read_line_ranges_preserve_newlines_in_structured_content() {
        let fixture = ContractFixture::create();
        let source = "甲\r\n\n🙂\r\n尾\r";
        std::fs::write(fixture.root.join("mixed.txt"), source).unwrap();
        let workspace = Arc::new(SafeFs::open(&fixture.root).expect("safe fixture"));
        let handler = fixture.handler().with_workspace(workspace);
        let full = contract_call(
            &handler,
            "read_project_text_file",
            json!({"path":"mixed.txt"}),
        )
        .await;
        assert_eq!(full["structuredContent"]["content"], source);
        for (start, end, expected) in [
            (1, 4, source),
            (1, 1, "甲\r\n"),
            (2, 2, "\n"),
            (2, 3, "\n🙂\r\n"),
            (3, 4, "🙂\r\n尾\r"),
            (4, 4, "尾\r"),
        ] {
            let read = contract_call(
                &handler,
                "read_project_text_file",
                json!({
                    "path":"mixed.txt", "startLine":start, "endLine":end,
                }),
            )
            .await;
            assert_eq!(
                read["structuredContent"]["content"], expected,
                "{start}-{end}"
            );
            assert_eq!(read["structuredContent"]["bytes"], expected.len());
            assert_eq!(read["structuredContent"]["startLine"], start);
            assert_eq!(read["structuredContent"]["endLine"], end);
            assert_eq!(
                read["structuredContent"]["revision"],
                full["structuredContent"]["revision"]
            );
            assert_compact_structured_response(&read);
        }
        let batch = contract_call(
            &handler,
            "read_project_text_files",
            json!({"paths":["mixed.txt"]}),
        )
        .await;
        assert_eq!(
            batch["structuredContent"]["files"][0],
            full["structuredContent"]
        );
        assert_eq!(batch["structuredContent"]["totalBytes"], source.len());
        assert_compact_structured_response(&batch);
    }

    #[tokio::test]
    async fn image_read_tools_reject_missing_pixels_and_preserve_original_valid_bytes() {
        let fixture = ContractFixture::create();
        let workspace = Arc::new(SafeFs::open(&fixture.root).expect("safe fixture"));
        let handler = fixture.handler().with_workspace(workspace);
        let png = fs::read(fixture.root.join("pixel.png")).unwrap();
        let empty_png = [&png[..33], &png[png.len() - 12..]].concat();
        let empty_webp = [
            b"RIFF".as_slice(),
            &22u32.to_le_bytes(),
            b"WEBPVP8X",
            &10u32.to_le_bytes(),
            &[0; 10],
        ]
        .concat();
        for (name, bytes) in [
            ("empty.png", empty_png),
            (
                "empty.gif",
                b"GIF89a\x01\x00\x01\x00\x00\x00\x00\x3b".to_vec(),
            ),
            (
                "empty.jpg",
                vec![0xff, 0xd8, 0xff, 0xc0, 0, 7, 8, 0, 2, 0, 1, 0xff, 0xd9],
            ),
            ("empty.webp", empty_webp),
        ] {
            fs::write(fixture.root.join(name), bytes).unwrap();
            for tool in ["inspect_project_image", "read_project_image"] {
                let error = contract_call(&handler, tool, json!({"path": name})).await;
                assert_eq!(error["isError"], true, "{tool}: {name}");
                assert!(error.get("structuredContent").is_none());
                assert!(
                    error["content"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|item| item["type"] == "text")
                );
            }
        }
        for (name, bytes) in [
            ("pixel.png", png.as_slice()),
            (
                "valid.jpg",
                include_bytes!("../../forgemcp-workspace/tests/fixtures/images/baseline.jpg"),
            ),
            (
                "valid.gif",
                include_bytes!("../../forgemcp-workspace/tests/fixtures/images/animated.gif"),
            ),
            (
                "valid.webp",
                include_bytes!("../../forgemcp-workspace/tests/fixtures/images/animated.webp"),
            ),
        ] {
            fs::write(fixture.root.join(name), bytes).unwrap();
            let inspected =
                contract_call(&handler, "inspect_project_image", json!({"path": name})).await;
            let read = contract_call(&handler, "read_project_image", json!({"path": name})).await;
            assert_ne!(read["isError"], true, "{name}");
            assert_eq!(read["structuredContent"], inspected["structuredContent"]);
            assert_eq!(read["structuredContent"]["bytes"], bytes.len());
            assert_eq!(read["content"].as_array().unwrap().len(), 1);
            assert_eq!(
                STANDARD
                    .decode(read["content"][0]["data"].as_str().unwrap())
                    .unwrap(),
                bytes
            );
        }
    }

    #[tokio::test]
    async fn read_tools_use_the_v3_public_shapes_without_payload_duplication() {
        let fixture = ContractFixture::create();
        let workspace = Arc::new(SafeFs::open(&fixture.root).expect("safe fixture"));
        let handler = fixture.handler().with_workspace(workspace);

        let list = contract_call(
            &handler,
            "list_project_files",
            json!({ "recursive": true, "limit": 50 }),
        )
        .await;
        assert_eq!(
            list["structuredContent"]["entries"]
                .as_array()
                .map(Vec::len),
            Some(5)
        );
        assert!(list["structuredContent"].get("root").is_none());
        assert_compact_structured_response(&list);

        let text = contract_call(
            &handler,
            "read_project_text_file",
            json!({ "path": "hello.txt", "startLine": 2, "endLine": 2 }),
        )
        .await;
        assert_eq!(
            text["content"][0]["text"],
            "Text file returned in structuredContent."
        );
        assert_eq!(text["structuredContent"]["path"], "hello.txt");
        assert_eq!(text["structuredContent"]["content"], "second\n");

        let search = contract_call(
            &handler,
            "search_project_text",
            json!({
                "query": "alpha",
                "path": ".",
                "caseSensitive": true,
                "includeGlobs": ["**/*.ts"]
            }),
        )
        .await;
        assert_eq!(
            search["structuredContent"]["files"][0]["path"],
            "src/main.ts"
        );
        assert_eq!(
            search["structuredContent"]["files"][0]["matches"][0]["line"],
            1
        );
        assert!(
            search["structuredContent"]["files"][0]["matches"][0]["suggestedRead"]
                .get("path")
                .is_none()
        );
        assert_compact_structured_response(&search);

        let image = contract_call(
            &handler,
            "read_project_image",
            json!({ "path": "pixel.png" }),
        )
        .await;
        assert_eq!(image["structuredContent"]["path"], "pixel.png");
        assert_eq!(image["content"].as_array().map(Vec::len), Some(1));
        assert_eq!(image["content"][0]["type"], "image");
        assert!(image["structuredContent"].get("data").is_none());

        let denied = contract_call(
            &handler,
            "read_project_text_file",
            json!({ "path": "../outside.txt" }),
        )
        .await;
        assert_eq!(denied["isError"], true);
        assert!(denied.get("structuredContent").is_none());
    }

    #[test]
    fn one_mebibyte_command_output_is_serialized_once() {
        let stdout = "z".repeat(1024 * 1024);
        let result = command_success(CommandResult {
            command: "hidden command".to_owned(),
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            truncated: false,
            output_limit_exceeded: false,
            termination_requested_by_server: false,
            termination_reason: None,
            duration_ms: 1,
            stdout: stdout.clone(),
            stderr: String::new(),
        })
        .expect("command response");
        let response = serde_json::to_value(result).expect("serialized command response");
        assert_eq!(response["structuredContent"]["stdout"], stdout);
        assert_eq!(response["structuredContent"]["stderr"], "");
        assert!(response["structuredContent"].get("command").is_none());
        assert_eq!(
            response["content"][0]["text"],
            "Command output returned in structuredContent."
        );
        assert!(
            serde_json::to_vec(&response)
                .expect("encoded command response")
                .len()
                < stdout.len() + 2_048
        );
    }

    #[test]
    fn command_output_keeps_empty_streams_and_terminal_states() {
        for (result, exit_code, timed_out, truncated, stdout, stderr) in [
            (
                CommandResult {
                    command: "no output".to_owned(),
                    exit_code: Some(0),
                    signal: None,
                    timed_out: false,
                    truncated: false,
                    output_limit_exceeded: false,
                    termination_requested_by_server: false,
                    termination_reason: None,
                    duration_ms: 1,
                    stdout: String::new(),
                    stderr: String::new(),
                },
                Some(0u32),
                false,
                false,
                "",
                "",
            ),
            (
                CommandResult {
                    command: "stderr only".to_owned(),
                    exit_code: Some(7),
                    signal: None,
                    timed_out: false,
                    truncated: false,
                    output_limit_exceeded: false,
                    termination_requested_by_server: false,
                    termination_reason: None,
                    duration_ms: 2,
                    stdout: String::new(),
                    stderr: "failure marker".to_owned(),
                },
                Some(7u32),
                false,
                false,
                "",
                "failure marker",
            ),
            (
                CommandResult {
                    command: "timed out".to_owned(),
                    exit_code: None,
                    signal: Some("terminated".to_owned()),
                    timed_out: true,
                    truncated: true,
                    output_limit_exceeded: false,
                    termination_requested_by_server: true,
                    termination_reason: Some(forgemcp_runner::CommandTerminationReason::Timeout),
                    duration_ms: 3,
                    stdout: "partial".to_owned(),
                    stderr: String::new(),
                },
                None,
                true,
                true,
                "partial",
                "",
            ),
        ] {
            let output = serde_json::to_value(CommandOutput::from(result))
                .expect("serialize command output");
            assert_eq!(
                output.get("exitCode").and_then(Value::as_u64),
                exit_code.map(u64::from)
            );
            assert_eq!(output["timedOut"], timed_out);
            assert_eq!(output["truncated"], truncated);
            assert_eq!(output["stdout"], stdout);
            assert_eq!(output["stderr"], stderr);
            assert!(output.get("command").is_none());
        }
    }

    #[test]
    fn wait_and_background_command_outputs_match_their_generated_schemas() {
        fn result(stdout: &str, stderr: &str) -> CommandResult {
            CommandResult {
                command: "hidden command".to_owned(),
                exit_code: Some(0),
                signal: None,
                timed_out: false,
                truncated: false,
                output_limit_exceeded: false,
                termination_requested_by_server: false,
                termination_reason: None,
                duration_ms: 1,
                stdout: stdout.to_owned(),
                stderr: stderr.to_owned(),
            }
        }

        let shell = shell_execution_success(ShellExecutionResult {
            changes: Vec::new(),
            truncated: false,
            history_recorded: false,
            result: result("shell marker", ""),
        })
        .expect("shell response");
        assert_generated_output_schema("execute_project_shell", &shell);
        assert_generated_output_schema("execute_project_shell_write", &shell);

        let task = task_success(TaskToolResult {
            structured: json!({
                "taskId": Uuid::new_v4(),
                "kind": "shell",
                "status": "succeeded",
                "createdAt": "2026-08-15T00:00:00.000Z",
                "finishedAt": "2026-08-15T00:00:00.001Z",
                "output": {
                    "exitCode": 0,
                    "timedOut": false,
                    "truncated": false,
                    "outputLimitExceeded": false,
                    "terminationRequestedByServer": false,
                    "durationMs": 1,
                    "stdout": "background marker",
                    "stderr": "",
                    "changes": [],
                    "changesTruncated": false
                }
            }),
        })
        .expect("task response");
        assert_generated_output_schema("get_project_task_status", &task);
        assert_generated_output_schema("cancel_project_task", &task);
        assert_generated_output_schema("execute_project_shell", &task);
        assert_generated_output_schema("execute_project_shell_write", &task);
    }

    #[test]
    fn text_value_preserves_derived_json_and_reuses_content_storage() {
        for content in [
            String::new(),
            "中文😀\r\n\"quoted\"\\path\t\u{0001}\nlast".to_owned(),
            "x".repeat(forgemcp_workspace::MAX_FILE_BYTES),
        ] {
            let output = TextReadOutput {
                path: "目录/text.txt".to_owned(),
                revision: "a".repeat(64),
                bytes: content.len(),
                start_line: 1,
                end_line: content.lines().count(),
                content,
            };
            let content_storage = output.content.as_ptr();
            let expected = serde_json::to_value(&output).expect("derived text output");
            let actual = output.into_value().expect("owned text output");
            assert_eq!(actual, expected);
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            assert_eq!(
                actual["content"].as_str().unwrap().as_ptr(),
                content_storage
            );
        }
    }

    #[test]
    fn batch_value_preserves_order_bytes_and_reuses_each_content_storage() {
        for contents in [
            Vec::new(),
            vec![
                "中文😀\r\n\"quoted\"\\path\t\u{0001}".to_owned(),
                String::new(),
                "z\n".repeat(64 * 1024),
            ],
        ] {
            let output = BatchTextReadOutput {
                total_bytes: contents.iter().map(String::len).sum(),
                files: contents
                    .into_iter()
                    .enumerate()
                    .map(|(index, content)| TextReadOutput {
                        path: format!("file-{}.txt", 3 - index),
                        revision: format!("revision-{index}"),
                        bytes: content.len(),
                        start_line: 1,
                        end_line: content.lines().count(),
                        content,
                    })
                    .collect(),
            };
            let content_storage: Vec<_> = output
                .files
                .iter()
                .map(|file| file.content.as_ptr())
                .collect();
            let expected = serde_json::to_value(&output).expect("derived batch output");
            let actual = output.into_value().expect("owned batch output");
            assert_eq!(actual, expected);
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&expected).unwrap()
            );
            for (file, storage) in actual["files"]
                .as_array()
                .unwrap()
                .iter()
                .zip(content_storage)
            {
                assert_eq!(file["content"].as_str().unwrap().as_ptr(), storage);
            }
        }
    }

    #[test]
    fn text_image_stdout_stderr_and_diff_payloads_appear_exactly_once() {
        fn encoded(result: CallToolResult) -> String {
            serde_json::to_string(&result).expect("serialize tool response")
        }
        fn assert_once(response: &str, marker: &str) {
            assert_eq!(response.match_indices(marker).count(), 1, "{marker}");
        }

        let text_marker = "FORGEMCP_UNIQUE_TEXT_PAYLOAD";
        let text = text_file_success(TextFileResult {
            path: "text.txt".to_owned(),
            content: text_marker.to_owned(),
            bytes: text_marker.len(),
            total_bytes: text_marker.len(),
            revision: "a".repeat(64),
            total_lines: 1,
            start_line: 1,
            end_line: 1,
            truncated: false,
        })
        .expect("text response");
        let text = serde_json::to_value(text).expect("serialize text response");
        assert_eq!(text["structuredContent"]["content"], text_marker);
        assert_eq!(
            text["content"][0]["text"],
            "Text file returned in structuredContent."
        );
        assert_once(
            &serde_json::to_string(&text).expect("encode text"),
            text_marker,
        );

        let image_data = b"FORGEMCP_UNIQUE_IMAGE_PAYLOAD".to_vec();
        let image_marker = STANDARD.encode(&image_data);
        let image = image_success(forgemcp_workspace::ReadImageResult {
            metadata: forgemcp_workspace::ImageResult {
                path: "image.png".to_owned(),
                mime_type: "image/png".to_owned(),
                width: 1,
                height: 1,
                bytes: image_data.len(),
                revision: "b".repeat(64),
            },
            data: image_data,
        })
        .expect("image response");
        assert_once(&encoded(image), &image_marker);

        let stdout_marker = "FORGEMCP_UNIQUE_STDOUT_PAYLOAD";
        let stderr_marker = "FORGEMCP_UNIQUE_STDERR_PAYLOAD";
        let command = command_success(CommandResult {
            command: "hidden command".to_owned(),
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            truncated: false,
            output_limit_exceeded: false,
            termination_requested_by_server: false,
            termination_reason: None,
            duration_ms: 1,
            stdout: stdout_marker.to_owned(),
            stderr: stderr_marker.to_owned(),
        })
        .expect("command and diff response");
        let command = serde_json::to_value(command).expect("serialize command response");
        assert_eq!(command["structuredContent"]["stdout"], stdout_marker);
        assert_eq!(command["structuredContent"]["stderr"], stderr_marker);
        assert_eq!(
            command["content"][0]["text"],
            "Command output returned in structuredContent."
        );
        let command = serde_json::to_string(&command).expect("encode command");
        assert_once(&command, stdout_marker);
        assert_once(&command, stderr_marker);

        let diff_marker = "FORGEMCP_UNIQUE_DIFF_PAYLOAD";
        let diff = git_diff_success(CommandResult {
            command: "hidden git command".to_owned(),
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            truncated: false,
            output_limit_exceeded: false,
            termination_requested_by_server: false,
            termination_reason: None,
            duration_ms: 1,
            stdout: diff_marker.to_owned(),
            stderr: String::new(),
        })
        .expect("diff response");
        assert_generated_output_schema("git_diff", &diff);
        let diff = serde_json::to_value(diff).expect("serialize diff response");
        assert_eq!(diff["structuredContent"]["diff"], diff_marker);
        assert_eq!(diff["structuredContent"]["stderr"], "");
        assert!(diff["structuredContent"].get("stdout").is_none());
        assert_eq!(
            diff["content"][0]["text"],
            "Git diff returned in structuredContent."
        );
        assert_once(
            &serde_json::to_string(&diff).expect("encode diff"),
            diff_marker,
        );
    }

    #[tokio::test]
    async fn remaining_batch_two_tools_return_revision_safe_shapes() {
        let fixture = ContractFixture::create();
        let workspace = Arc::new(SafeFs::open(&fixture.root).expect("safe fixture"));
        let handler = fixture.handler().with_workspace(workspace);

        let path = contract_call(
            &handler,
            "inspect_project_path",
            json!({ "path": "hello.txt" }),
        )
        .await;
        assert_eq!(path["structuredContent"]["type"], "file");
        assert_eq!(path["structuredContent"]["bytes"], 13);
        assert_eq!(
            path["structuredContent"]["revision"],
            "dbea9325179efe46ea2add94f7b6b745ca983fabb208dc6d34aa064623d7ee23"
        );

        let image = contract_call(
            &handler,
            "inspect_project_image",
            json!({ "path": "pixel.png" }),
        )
        .await;
        assert_eq!(image["structuredContent"]["path"], "pixel.png");
        assert_eq!(image["structuredContent"]["mimeType"], "image/png");
        assert_eq!(image["structuredContent"]["width"], 1);
        assert_eq!(image["structuredContent"]["height"], 1);
        assert_eq!(image["structuredContent"]["bytes"], 68);
        assert_eq!(
            image["structuredContent"]["revision"],
            "431ced6916a2a21a156e38701afe55bbd7f88969fbbfc56d7fe099d47f265460"
        );
        assert_eq!(image["content"].as_array().map(Vec::len), Some(1));

        let batch = contract_call(
            &handler,
            "read_project_text_files",
            json!({ "paths": ["hello.txt", "src/main.ts"] }),
        )
        .await;
        assert_eq!(
            batch["structuredContent"]["files"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(batch["structuredContent"]["totalBytes"], 38);
        assert_eq!(
            batch["structuredContent"]["files"][1]["content"],
            "export const alpha = 42;\n"
        );
        assert_eq!(
            batch["content"][0]["text"],
            "Text files returned in structuredContent."
        );
        assert_eq!(batch["content"].as_array().map(Vec::len), Some(1));
    }

    #[tokio::test]
    async fn pc5_capabilities_expose_only_authorized_client_grants_and_reject_invalid_shell_network()
     {
        use crate::project_registry::{ProjectRegistry, ProjectShellState};
        use forgemcp_protocol::shell_network::{NetworkSwitches, ShellNetworkRole};
        use std::collections::BTreeMap;

        let fixture = ContractFixture::create();
        let data_root = fixture.temporary.join("private-state");
        let beta_root = fixture.temporary.join("beta");
        fs::create_dir(&beta_root).unwrap();
        fs::write(beta_root.join("hello.txt"), b"beta").unwrap();

        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        let alpha_id = registry
            .add(&fixture.root, Some("alpha"), false, &BTreeMap::new())
            .unwrap()
            .record
            .project_id;
        let beta_id = registry
            .add(&beta_root, Some("beta"), false, &BTreeMap::new())
            .unwrap()
            .record
            .project_id;
        registry
            .set_sandbox_state("alpha", ProjectShellState::Ready)
            .unwrap();
        registry
            .set_sandbox_state("beta", ProjectShellState::Ready)
            .unwrap();
        registry
            .change_client_access("alpha", "gateway", Some(WorkspaceMode::SandboxedExec))
            .unwrap();
        registry
            .set_shell_network(
                alpha_id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                0,
            )
            .unwrap();
        drop(registry);

        let local_gateway = Arc::new(
            ProjectGateway::open_for_client(&data_root, WorkspaceMode::SandboxedExec, "local")
                .unwrap(),
        );
        let local_handler = ForgeMcpHandler::from_gateway_configuration(
            &GatewayConfiguration {
                data_root: data_root.clone(),
                max_access: WorkspaceMode::SandboxedExec,
                client: "local".to_owned(),
                diagnostics: crate::diagnostics::DiagnosticConfiguration::default(),
            },
            local_gateway.clone(),
        )
        .unwrap();

        let alpha_caps = contract_call(
            &local_handler,
            "get_project_capabilities",
            json!({"project": "alpha"}),
        )
        .await;
        assert_ne!(alpha_caps["isError"], true);
        let ro_cap = &alpha_caps["structuredContent"]["shellNetwork"]["readOnly"];
        assert_eq!(ro_cap["mode"], "host-only");
        assert_eq!(ro_cap["grantVersion"], 1);
        assert_eq!(
            ro_cap["grant"],
            format!("sn1:{alpha_id}:local:read-only:host-only:v1")
        );
        assert!(alpha_caps["structuredContent"]["shellNetwork"]["workspaceWrite"].is_null());

        let beta_caps = contract_call(
            &local_handler,
            "get_project_capabilities",
            json!({"project": "beta"}),
        )
        .await;
        assert!(beta_caps["structuredContent"]["shellNetwork"]["readOnly"].is_null());
        assert!(beta_caps["structuredContent"]["shellNetwork"]["workspaceWrite"].is_null());

        // Malformed network values fail fast with INVALID_PARAMS without leaking host paths.
        let temp_path = fixture.temporary.to_string_lossy().to_string();
        for bad in [
            json!(""),
            json!("host-only"),
            json!("001"),
            json!("custom"),
            json!("internet-only"),
            json!(format!("sn1:{alpha_id}:local:read-only:internet-only:v1")),
            json!(format!("sn1:{alpha_id}:local:read-only:host-only:v0")),
            json!({"mode": "host-only", "grantVersion": 1}),
            json!(true),
        ] {
            let err = local_handler
                .execute_workspace_tool(
                    "execute_project_shell",
                    json!({
                        "project": "alpha",
                        "command": "Write-Output hi",
                        "network": bad
                    }),
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::INVALID_PARAMS);
            assert!(!err.message.contains(&temp_path));
        }
        let _ = beta_id;
        local_gateway.close().await.unwrap();

        // Client "gateway" sees null shellNetwork (local's grant is isolated).
        let remote_gateway = Arc::new(
            ProjectGateway::open_for_client(&data_root, WorkspaceMode::SandboxedExec, "gateway")
                .unwrap(),
        );
        let remote_handler = ForgeMcpHandler::from_gateway_configuration(
            &GatewayConfiguration {
                data_root: data_root.clone(),
                max_access: WorkspaceMode::SandboxedExec,
                client: "gateway".to_owned(),
                diagnostics: crate::diagnostics::DiagnosticConfiguration::default(),
            },
            remote_gateway.clone(),
        )
        .unwrap();
        let gw_caps = contract_call(
            &remote_handler,
            "get_project_capabilities",
            json!({"project": "alpha"}),
        )
        .await;
        assert!(gw_caps["structuredContent"]["shellNetwork"]["readOnly"].is_null());
        assert!(gw_caps["structuredContent"]["shellNetwork"]["workspaceWrite"].is_null());
        remote_gateway.close().await.unwrap();
    }
}
