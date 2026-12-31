use anyhow::{Context, Result, bail};
use forgemcp_protocol::{ToolCatalog, load_tool_catalog};
use forgemcp_server::contract::generated_tool_schemas;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

fn main() -> Result<()> {
    // Resolve the workspace when Cargo runs the generator. A compile-time
    // manifest path would embed the builder's checkout in the executable.
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").context(
        "run this generator with cargo run -p forgemcp-server --bin generate-tool-catalog",
    )?;
    let path = PathBuf::from(manifest).join("../forgemcp-protocol/src/tool-catalog.json");
    let mut catalog = load_tool_catalog().context("existing tool catalog is invalid")?;
    apply_current_contract(&mut catalog)?;
    let schemas = generated_tool_schemas();
    let catalog_names = catalog.tools.keys().cloned().collect::<BTreeSet<_>>();
    let schema_names = schemas.keys().cloned().collect::<BTreeSet<_>>();
    if catalog_names != schema_names {
        bail!(
            "tool schema registry differs from the catalog: catalog-only={:?}, registry-only={:?}",
            catalog_names.difference(&schema_names).collect::<Vec<_>>(),
            schema_names.difference(&catalog_names).collect::<Vec<_>>()
        );
    }

    catalog.format_version = 3;
    for (name, schemas) in schemas {
        let tool = catalog
            .tools
            .get_mut(&name)
            .with_context(|| format!("catalog tool {name} disappeared"))?;
        tool.input_schema = schemas.input_schema;
        tool.output_schema = Some(schemas.output_schema);
    }
    let mut encoded = serde_json::to_string_pretty(&catalog)
        .context("generated tool catalog could not be encoded")?;
    encoded.push('\n');
    fs::write(&path, encoded).with_context(|| {
        format!(
            "generated tool catalog could not be written to {}",
            path.display()
        )
    })?;
    Ok(())
}

fn apply_current_contract(catalog: &mut ToolCatalog) -> Result<()> {
    catalog.modes = BTreeMap::from([
        (
            "gateway-sandboxed-exec".to_owned(),
            names(&[
                "apply_project_text_changes",
                "cancel_project_task",
                "copy_project_path",
                "create_project_directory",
                "delete_project_path",
                "execute_project_shell",
                "execute_project_shell_write",
                "get_project_capabilities",
                "get_project_task_status",
                "git_commit",
                "git_diff",
                "git_stage",
                "git_status",
                "git_unstage",
                "inspect_project_image",
                "inspect_project_path",
                "list_project_changes",
                "list_project_files",
                "list_projects",
                "move_project_path",
                "patch_project_text_file",
                "read_project_image",
                "read_project_text_file",
                "read_project_text_files",
                "rollback_project_change",
                "search_project_text",
                "write_project_image",
                "write_project_text_file",
            ]),
        ),
        (
            "gateway-edit".to_owned(),
            names(&[
                "apply_project_text_changes",
                "copy_project_path",
                "create_project_directory",
                "delete_project_path",
                "get_project_capabilities",
                "inspect_project_image",
                "inspect_project_path",
                "list_project_changes",
                "list_project_files",
                "list_projects",
                "move_project_path",
                "patch_project_text_file",
                "read_project_image",
                "read_project_text_file",
                "read_project_text_files",
                "rollback_project_change",
                "search_project_text",
                "write_project_image",
                "write_project_text_file",
            ]),
        ),
        (
            "gateway-read-only".to_owned(),
            names(&[
                "get_project_capabilities",
                "inspect_project_image",
                "inspect_project_path",
                "list_project_files",
                "list_projects",
                "read_project_image",
                "read_project_text_file",
                "read_project_text_files",
                "search_project_text",
            ]),
        ),
    ]);

    catalog
        .tools
        .get_mut("execute_project_shell")
        .context("catalog is missing execute_project_shell")?
        .title = "Execute read-only isolated project shell".to_owned();
    catalog
        .tools
        .get_mut("execute_project_shell_write")
        .context("catalog is missing execute_project_shell_write")?
        .title = "Execute writable isolated project shell".to_owned();

    for (name, tool) in &mut catalog.tools {
        tool.annotations = annotations(name);
        if name == "write_project_image" {
            tool.meta = Some(json!({ "openai/fileParams": ["file"] }));
        }
        if let Some(description) = description(name) {
            tool.description = description.to_owned();
        }
    }
    Ok(())
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn annotations(name: &str) -> serde_json::Value {
    if matches!(
        name,
        "get_project_capabilities"
            | "get_project_task_status"
            | "git_diff"
            | "git_status"
            | "inspect_project_image"
            | "inspect_project_path"
            | "list_project_changes"
            | "list_project_files"
            | "list_projects"
            | "read_project_image"
            | "read_project_text_file"
            | "read_project_text_files"
            | "search_project_text"
    ) {
        return json!({
            "readOnlyHint": true,
            "idempotentHint": true,
            "openWorldHint": false
        });
    }
    if name == "write_project_image" {
        return json!({
            "readOnlyHint": false,
            "destructiveHint": true,
            "idempotentHint": false,
            "openWorldHint": true
        });
    }
    if matches!(name, "create_project_directory" | "write_project_text_file") {
        return json!({ "idempotentHint": true, "openWorldHint": false });
    }
    if matches!(
        name,
        "apply_project_text_changes"
            | "cancel_project_task"
            | "copy_project_path"
            | "delete_project_path"
            | "git_commit"
            | "git_stage"
            | "git_unstage"
            | "move_project_path"
            | "patch_project_text_file"
            | "rollback_project_change"
    ) {
        return json!({ "openWorldHint": false });
    }
    json!({})
}

fn description(name: &str) -> Option<&'static str> {
    Some(match name {
        "apply_project_text_changes" => {
            "Prevalidate and apply 1 through 50 revision-checked UTF-8 write, patch, edit, or delete file operations as one guarded batch. Each path appears once. An edit contains 1 through 100 sequential old/new replacements against an existing file, with one original expectedRevision. At most 100 replacement steps per batch (each patch counts once). Each intermediate file and all final write/patch/edit content together are limited to 2097152 bytes. Return one changeId when content changes and per-path final results. Commit uses individual guarded writes with compensating restore, not a cross-file atomic transaction."
        }
        "cancel_project_task" => {
            "Request cancellation of one queued or running isolated task and attempt cleanup of its process tree or task container."
        }
        "copy_project_path" => {
            "Copy a revision-checked project file or directory. Supplying expectedTargetRevision authorizes replacement; omission requires the target to be absent. Return the copied path metadata, resulting revision, and recorded changeId."
        }
        "create_project_directory" => {
            "Create a project directory and return its path, creation status, revision, and recorded changeId when a change was required."
        }
        "delete_project_path" => {
            "Delete a revision-checked project file or directory and return its path, type, recursive flag, and recorded changeId."
        }
        "execute_project_shell" => {
            "Run one PowerShell command in the selected project's read-only Microsoft MXC role with private scratch, bounded output, and process-tree cleanup on cancellation or forced termination. Wait mode returns the command result if it finishes within 30 seconds; otherwise it returns a cancellable task ID without restarting the command. Background mode returns a task ID immediately. Poll get_project_task_status for the final output; timeoutSeconds still limits command execution, independently of the wait window. Shell networking is disabled by default; pass the exact network grant reference from get_project_capabilities for this project and read-only role to request locally authorized host-loopback networking (host-only) for this call."
        }
        "execute_project_shell_write" => {
            "Run one PowerShell command in the selected project's workspace-write Microsoft MXC role. The command can modify the worktree but cannot write registered Git metadata, and it does not provide file-history rollback. Wait mode returns the command result if it finishes within 30 seconds; otherwise it returns a cancellable task ID without restarting the command. Background mode returns a task ID immediately. Poll get_project_task_status for the final output; timeoutSeconds still limits command execution, independently of the wait window. Shell networking is disabled by default; pass the exact network grant reference from get_project_capabilities for this project and workspace-write role to request locally authorized host-loopback networking (host-only) for this call."
        }
        "get_project_capabilities" => {
            "Return the effective read, edit, Shell, Shell network grant references, and Git capabilities for one registered project alias without exposing its host path."
        }
        "git_commit" => {
            "Commit the current staged tree after matching HEAD and logical staged-tree revisions. Call git_diff with staged=true immediately before this tool. An unchanged staged tree is rejected. Repository identity takes precedence. Missing fields use the local user's global Git user.name and user.email. If identity is unavailable, ask the local user to configure it before retrying."
        }
        "git_stage" => {
            "Stage at most 100 revision-pinned project files after matching HEAD and logical index revisions. Built-in Git text, line-ending, and working-tree-encoding normalization is applied; repository-controlled clean and process filters are rejected before any object is written."
        }
        "list_project_files" => {
            "List project paths with cursor pagination, include/exclude globs, and a per-page limit."
        }
        "list_projects" => {
            "List registered project aliases and their current project-level states without opening or scanning their ProjectRoots."
        }
        "move_project_path" => {
            "Move a revision-checked project file or directory. Supplying expectedTargetRevision authorizes replacement; omission requires the target to be absent. Return the moved path metadata, resulting revision, and recorded changeId."
        }
        "patch_project_text_file" => {
            "Apply exactly one revision-checked UTF-8 patch mode: old/new replacement or a startLine/endLine/content range. Return the path, mode, replacement count, bytes, revision, and recorded changeId."
        }
        "read_project_text_files" => {
            "Read up to 50 UTF-8 project files. Each body is returned once in structuredContent with its path and revision metadata."
        }
        "search_project_text" => {
            "Search project text with cursor pagination and include/exclude globs. Content results are grouped by file and files mode returns paths directly."
        }
        "write_project_image" => {
            "Download the native file input over public HTTPS (10 MiB, 60-second transfer limit), validate and save it at the project-relative path. expectedRevision authorizes replacement. Return path, bytes, creation status, revision, changeId and timings. Inline image data and Base64 are not accepted. Uses Core environment or system proxy settings by default, independently of Shell sandbox networking. Redirects are disabled."
        }
        "write_project_text_file" => {
            "Create a UTF-8 file when expectedRevision is absent, or replace the exact previously read revision when it is present. Return the path, bytes, creation status, revision, and recorded changeId."
        }
        _ => return None,
    })
}
