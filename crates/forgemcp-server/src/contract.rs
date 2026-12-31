#![allow(dead_code)]

use crate::handler::{
    BatchMutationReceipt, BatchTextReadOutput, ChangesResponse, CommandOutput, GitCommitInput,
    GitCommitOutput, GitDiffInput, GitDiffOutput, GitStageInput, GitUnstageInput, MutationReceipt,
    MutationResultReceipt, NoArguments, ProjectCapabilities, ProjectList, ProjectSelectionInput,
    SearchOutput, ShellExecutionOutput, ShellInput, TaskInput, TextReadOutput,
};
use forgemcp_runner::{GitMutationResult, GitStatusResult};
use forgemcp_workspace::{
    ApplyChangesInput, CopyInput, CopyResult, CreateDirectoryInput, DeleteInput, DeleteResult,
    DirectoryCreateResult, DirectoryPage, ImageResult, ListChangesInput, ListProjectFilesInput,
    MAX_BATCH_FILE_OPERATIONS, MAX_FILE_EDITS, MoveInput, MoveResult, PatchResult, PatchTextInput,
    PathInput, PathInspection, ReadFilesInput, ReadTextInput, RollbackInput, SearchTextInput,
    WorkspaceChange, WriteImageInput, WriteResult, WriteTextInput,
};
use rmcp::handler::server::tool::{schema_for_input, schema_for_output};
use schemars::JsonSchema;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolSchemas {
    pub input_schema: Value,
    pub output_schema: Value,
}

#[derive(JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum TaskStatusContract {
    Queued,
    Running,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
    CleanupFailed,
}

#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum TaskKindContract {
    Shell,
}

#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TaskOutputContract {
    task_id: Uuid,
    kind: TaskKindContract,
    status: TaskStatusContract,
    created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<TaskCommandOutput>,
}

#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TaskCommandOutput {
    #[serde(flatten)]
    command: CommandOutput,
    changes: Vec<WorkspaceChange>,
    changes_truncated: bool,
}

#[derive(JsonSchema)]
#[serde(untagged)]
enum ShellToolOutput {
    Wait(ShellExecutionOutput),
    Background(TaskOutputContract),
}

pub fn generated_tool_schemas() -> BTreeMap<String, ToolSchemas> {
    let mut schemas = BTreeMap::new();
    macro_rules! register {
        ($name:literal, $input:ty, $output:ty) => {
            schemas.insert($name.to_owned(), schema_pair::<$input, $output>($name));
        };
    }

    register!(
        "get_project_capabilities",
        ProjectSelectionInput,
        ProjectCapabilities
    );
    register!("inspect_project_image", PathInput, ImageResult);
    register!("inspect_project_path", PathInput, PathInspection);
    register!("list_project_files", ListProjectFilesInput, DirectoryPage);
    register!("list_projects", NoArguments, ProjectList);
    register!(
        "read_project_text_files",
        ReadFilesInput,
        BatchTextReadOutput
    );
    register!("read_project_image", PathInput, ImageResult);
    register!("read_project_text_file", ReadTextInput, TextReadOutput);
    register!("search_project_text", SearchTextInput, SearchOutput);

    register!(
        "apply_project_text_changes",
        ApplyChangesInput,
        BatchMutationReceipt
    );
    register!(
        "copy_project_path",
        CopyInput,
        MutationResultReceipt<CopyResult>
    );
    register!(
        "create_project_directory",
        CreateDirectoryInput,
        MutationResultReceipt<DirectoryCreateResult>
    );
    register!(
        "delete_project_path",
        DeleteInput,
        MutationResultReceipt<DeleteResult>
    );
    register!("list_project_changes", ListChangesInput, ChangesResponse);
    register!(
        "move_project_path",
        MoveInput,
        MutationResultReceipt<MoveResult>
    );
    register!(
        "patch_project_text_file",
        PatchTextInput,
        MutationResultReceipt<PatchResult>
    );
    register!("rollback_project_change", RollbackInput, MutationReceipt);
    register!(
        "write_project_image",
        WriteImageInput,
        crate::image_write::ImageWriteReceipt
    );
    register!(
        "write_project_text_file",
        WriteTextInput,
        MutationResultReceipt<WriteResult>
    );

    register!("cancel_project_task", TaskInput, TaskOutputContract);
    register!("get_project_task_status", TaskInput, TaskOutputContract);
    register!("git_diff", GitDiffInput, GitDiffOutput);
    register!("git_status", NoArguments, GitStatusResult);
    register!("execute_project_shell", ShellInput, ShellToolOutput);
    register!("execute_project_shell_write", ShellInput, ShellToolOutput);
    register!("git_commit", GitCommitInput, GitCommitOutput);
    register!("git_stage", GitStageInput, GitMutationResult);
    register!("git_unstage", GitUnstageInput, GitMutationResult);
    apply_mutation_output_contracts(&mut schemas);
    apply_command_output_contracts(&mut schemas);
    schemas
}

fn apply_command_output_contracts(schemas: &mut BTreeMap<String, ToolSchemas>) {
    for tool_schemas in schemas.values_mut() {
        constrain_termination_reason(&mut tool_schemas.output_schema);
    }
}

fn constrain_termination_reason(value: &mut Value) {
    match value {
        Value::Array(values) => {
            for value in values {
                constrain_termination_reason(value);
            }
        }
        Value::Object(object) => {
            if let Some(property) = object
                .get_mut("terminationReason")
                .and_then(Value::as_object_mut)
            {
                property.insert("enum".to_owned(), json!(["timeout", "output-limit", null]));
            }
            for value in object.values_mut() {
                constrain_termination_reason(value);
            }
        }
        _ => {}
    }
}

fn apply_mutation_output_contracts(schemas: &mut BTreeMap<String, ToolSchemas>) {
    let write_result_schema = json!({
        "additionalProperties": false,
        "properties": {
            "changeId": { "type": ["string", "null"] },
            "path": { "type": "string" },
            "bytes": { "format": "uint", "minimum": 0, "type": "integer" },
            "created": { "type": "boolean" },
            "revision": { "type": "string" }
        },
        "required": ["path", "bytes", "created", "revision"],
        "type": "object"
    });
    replace_output_schema(
        schemas,
        "write_project_text_file",
        write_result_schema.clone(),
    );
    let mut image_result_schema = write_result_schema;
    let timings = json!({
        "additionalProperties": false,
        "properties": {
            "preflightMs": { "format": "uint64", "minimum": 0, "type": "integer" },
            "downloadMs": { "format": "uint64", "minimum": 0, "type": "integer" },
            "lockWaitMs": { "format": "uint64", "minimum": 0, "type": "integer" },
            "mutationMs": { "format": "uint64", "minimum": 0, "type": "integer" },
            "totalMs": { "format": "uint64", "minimum": 0, "type": "integer" }
        },
        "required": ["preflightMs", "downloadMs", "lockWaitMs", "mutationMs", "totalMs"],
        "type": "object"
    });
    image_result_schema["properties"]["timings"] = timings;
    image_result_schema["required"]
        .as_array_mut()
        .expect("write result required fields")
        .push(json!("timings"));
    replace_output_schema(schemas, "write_project_image", image_result_schema);
    replace_output_schema(
        schemas,
        "create_project_directory",
        json!({
            "additionalProperties": false,
            "properties": {
                "changeId": { "type": ["string", "null"] },
                "path": { "type": "string" },
                "created": { "type": "boolean" },
                "revision": { "type": "string" }
            },
            "required": ["path", "created", "revision"],
            "type": "object"
        }),
    );
    replace_output_schema(
        schemas,
        "patch_project_text_file",
        json!({
            "$defs": { "0": { "enum": ["replace", "lines"] } },
            "additionalProperties": false,
            "properties": {
                "changeId": { "type": ["string", "null"] },
                "path": { "type": "string" },
                "mode": { "$ref": "#/$defs/0" },
                "replacements": { "format": "uint", "minimum": 0, "type": "integer" },
                "bytes": { "format": "uint", "minimum": 0, "type": "integer" },
                "revision": { "type": "string" }
            },
            "required": ["path", "mode", "replacements", "bytes", "revision"],
            "type": "object"
        }),
    );
    replace_output_schema(
        schemas,
        "delete_project_path",
        json!({
            "$defs": { "0": { "enum": ["file", "directory"] } },
            "additionalProperties": false,
            "properties": {
                "changeId": { "type": ["string", "null"] },
                "path": { "type": "string" },
                "type": { "$ref": "#/$defs/0" },
                "recursive": { "type": "boolean" }
            },
            "required": ["path", "type", "recursive"],
            "type": "object"
        }),
    );
    replace_output_schema(
        schemas,
        "move_project_path",
        json!({
            "$defs": { "0": { "enum": ["file", "directory"] } },
            "additionalProperties": false,
            "properties": {
                "changeId": { "type": ["string", "null"] },
                "from": { "type": "string" },
                "to": { "type": "string" },
                "type": { "$ref": "#/$defs/0" },
                "overwritten": { "type": "boolean" },
                "revision": { "type": "string" }
            },
            "required": ["from", "to", "type", "overwritten", "revision"],
            "type": "object"
        }),
    );
    replace_output_schema(
        schemas,
        "copy_project_path",
        json!({
            "$defs": { "0": { "enum": ["file", "directory"] } },
            "additionalProperties": false,
            "properties": {
                "changeId": { "type": ["string", "null"] },
                "from": { "type": "string" },
                "to": { "type": "string" },
                "type": { "$ref": "#/$defs/0" },
                "overwritten": { "type": "boolean" },
                "recursive": { "type": "boolean" },
                "revision": { "type": "string" }
            },
            "required": ["from", "to", "type", "overwritten", "recursive", "revision"],
            "type": "object"
        }),
    );
}

fn replace_output_schema(
    schemas: &mut BTreeMap<String, ToolSchemas>,
    name: &str,
    output_schema: Value,
) {
    schemas
        .get_mut(name)
        .unwrap_or_else(|| panic!("missing generated schema for {name}"))
        .output_schema = output_schema;
}

fn schema_pair<I, O>(name: &str) -> ToolSchemas
where
    I: JsonSchema + 'static,
    O: JsonSchema + 'static,
{
    let input = schema_for_input::<I>()
        .unwrap_or_else(|error| panic!("input schema for {name} is invalid: {error}"));
    let mut input_schema = Value::Object(input.as_ref().clone());
    normalize_schema(&mut input_schema, true, false);
    assert_closed_input(name, &input_schema);
    apply_input_constraints(name, &mut input_schema);
    compact_schema(&mut input_schema);

    let output = schema_for_output::<O>();
    let mut output_schema = Value::Object(output.as_ref().clone());
    normalize_schema(&mut output_schema, true, true);
    compact_schema(&mut output_schema);
    ToolSchemas {
        input_schema,
        output_schema,
    }
}

fn compact_schema(schema: &mut Value) {
    let definition_names = schema
        .get("$defs")
        .and_then(Value::as_object)
        .map(|definitions| definitions.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    if !definition_names.is_empty() {
        let replacements = definition_names
            .into_iter()
            .enumerate()
            .map(|(index, name)| (name, short_schema_name(index)))
            .collect::<BTreeMap<_, _>>();
        replace_schema_references(schema, &replacements);
        let definitions = schema
            .as_object_mut()
            .and_then(|object| object.remove("$defs"))
            .and_then(|value| value.as_object().cloned())
            .expect("schema definitions");
        let compact = definitions
            .into_iter()
            .map(|(name, definition)| {
                (
                    replacements
                        .get(&name)
                        .expect("definition replacement")
                        .clone(),
                    definition,
                )
            })
            .collect();
        schema
            .as_object_mut()
            .expect("schema object")
            .insert("$defs".to_owned(), Value::Object(compact));
    }
    remove_redundant_enum_types(schema);
}

fn short_schema_name(mut index: usize) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut result = Vec::new();
    loop {
        result.push(DIGITS[index % DIGITS.len()] as char);
        index /= DIGITS.len();
        if index == 0 {
            break;
        }
    }
    result.iter().rev().collect()
}

fn replace_schema_references(value: &mut Value, replacements: &BTreeMap<String, String>) {
    match value {
        Value::Array(values) => {
            for value in values {
                replace_schema_references(value, replacements);
            }
        }
        Value::Object(object) => {
            let replacement = object
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(|reference| reference.strip_prefix("#/$defs/"))
                .and_then(|name| replacements.get(name))
                .map(|name| format!("#/$defs/{name}"));
            if let Some(replacement) = replacement {
                object.insert("$ref".to_owned(), Value::String(replacement));
            }
            for value in object.values_mut() {
                replace_schema_references(value, replacements);
            }
        }
        _ => {}
    }
}

fn remove_redundant_enum_types(value: &mut Value) {
    match value {
        Value::Array(values) => {
            for value in values {
                remove_redundant_enum_types(value);
            }
        }
        Value::Object(object) => {
            if object.contains_key("enum") || object.contains_key("const") {
                object.remove("type");
            }
            for value in object.values_mut() {
                remove_redundant_enum_types(value);
            }
        }
        _ => {}
    }
}

fn normalize_schema(value: &mut Value, root: bool, close_objects: bool) {
    match value {
        Value::Array(values) => {
            for value in values {
                normalize_schema(value, false, close_objects);
            }
        }
        Value::Object(object) => {
            if root {
                object.remove("$schema");
                object.remove("title");
                object.remove("description");
            }
            let object_schema = object.get("type") == Some(&Value::String("object".to_owned()))
                || object.contains_key("properties");
            let composed = object.contains_key("allOf")
                || object.contains_key("anyOf")
                || object.contains_key("oneOf");
            if close_objects && object_schema && composed {
                object.insert("unevaluatedProperties".to_owned(), Value::Bool(false));
            } else if close_objects && object_schema && !object.contains_key("additionalProperties")
            {
                object.insert("additionalProperties".to_owned(), Value::Bool(false));
            }
            for value in object.values_mut() {
                normalize_schema(value, false, close_objects);
            }
        }
        _ => {}
    }
}

fn assert_closed_input(name: &str, schema: &Value) {
    let closed = schema.get("additionalProperties") == Some(&Value::Bool(false))
        || schema.get("unevaluatedProperties") == Some(&Value::Bool(false));
    assert!(closed, "input schema for {name} must reject unknown fields");
}

fn apply_input_constraints(name: &str, schema: &mut Value) {
    match name {
        "get_project_capabilities" => {
            string_property(
                schema,
                "project",
                Some(1),
                Some(64),
                Some("^[a-z0-9][a-z0-9._-]{0,63}$"),
            );
        }
        "inspect_project_image" | "inspect_project_path" | "read_project_image" => {
            path_property(schema, "path");
        }
        "read_project_text_file" => {
            path_property(schema, "path");
            integer_property(schema, "startLine", Some(1), Some(9_007_199_254_740_991));
            integer_property(schema, "endLine", Some(1), Some(9_007_199_254_740_991));
            schema.as_object_mut().expect("input object").insert(
                "dependentRequired".to_owned(),
                json!({
                    "startLine": ["endLine"],
                    "endLine": ["startLine"]
                }),
            );
        }
        "list_project_files" => {
            path_property(schema, "path");
            integer_property(schema, "limit", Some(1), Some(2_000));
            string_property(schema, "cursor", Some(1), Some(4_096), None);
            array_property(schema, "includeGlobs", None, Some(100), true);
            array_property(schema, "excludeGlobs", None, Some(100), true);
        }
        "read_project_text_files" => {
            path_array_property(schema, "paths", Some(1), Some(50));
            integer_property(schema, "maxTotalBytes", Some(1), Some(10_485_760));
        }
        "search_project_text" => {
            string_property(schema, "query", Some(1), Some(500), None);
            path_property(schema, "path");
            integer_property(schema, "limit", Some(1), Some(200));
            string_property(schema, "cursor", Some(1), Some(4_096), None);
            integer_property(schema, "contextLines", Some(0), Some(5));
            for property in ["includeGlobs", "excludeGlobs"] {
                array_property(schema, property, None, Some(100), true);
            }
            require_content_for_context(schema);
        }
        "create_project_directory" => {
            path_property(schema, "path");
            string_property(schema, "reason", Some(1), Some(500), None);
        }
        "write_project_text_file" => {
            path_property(schema, "path");
            describe_property(
                schema,
                "content",
                "UTF-8 text whose encoded size must not exceed 2097152 bytes.",
            );
            revision_property(schema, "expectedRevision");
            string_property(schema, "reason", Some(1), Some(500), None);
        }
        "write_project_image" => {
            path_property(schema, "path");
            visit_object_properties(schema, &mut |properties| {
                if properties.contains_key("download_url") && properties.contains_key("file_id") {
                    constrain_string_property(
                        properties,
                        "download_url",
                        Some(1),
                        Some(16_384),
                        None,
                    );
                    constrain_string_property(properties, "file_id", Some(1), Some(1_024), None);
                    constrain_string_property(properties, "mime_type", None, Some(256), None);
                    constrain_string_property(properties, "file_name", None, Some(1_000), None);
                }
            });
            revision_property(schema, "expectedRevision");
            string_property(schema, "reason", Some(1), Some(500), None);
        }
        "patch_project_text_file" => {
            path_property(schema, "path");
            revision_property(schema, "expectedRevision");
            integer_property(schema, "expectedOccurrences", Some(1), Some(100));
            integer_property(schema, "startLine", Some(1), Some(9_007_199_254_740_991));
            integer_property(schema, "endLine", Some(1), Some(9_007_199_254_740_991));
            for property in ["new", "content"] {
                describe_property(
                    schema,
                    property,
                    "UTF-8 replacement text; the resulting file must not exceed 2097152 bytes.",
                );
            }
            string_property(schema, "reason", Some(1), Some(500), None);
            patch_mode_constraints(schema);
        }
        "delete_project_path" => {
            path_property(schema, "path");
            revision_property(schema, "expectedRevision");
            string_property(schema, "reason", Some(1), Some(500), None);
        }
        "move_project_path" | "copy_project_path" => {
            path_property(schema, "from");
            path_property(schema, "to");
            revision_property(schema, "expectedSourceRevision");
            revision_property(schema, "expectedTargetRevision");
            string_property(schema, "reason", Some(1), Some(500), None);
        }
        "apply_project_text_changes" => {
            array_property(
                schema,
                "operations",
                Some(1),
                Some(MAX_BATCH_FILE_OPERATIONS as u64),
                true,
            );
            string_property(schema, "reason", Some(1), Some(500), None);
            constrain_text_change_operations(schema);
        }
        "list_project_changes" => {
            integer_property(schema, "limit", Some(1), Some(100));
        }
        "execute_project_shell" | "execute_project_shell_write" => {
            string_property(schema, "command", Some(1), Some(16_384), None);
            string_property(schema, "cwd", Some(1), Some(1_000), None);
            integer_property(schema, "timeoutSeconds", Some(1), Some(300));
            execution_mode_property(schema);
            string_property(
                schema,
                "network",
                Some(1),
                Some(
                    crate::project_registry::shell_network::MAX_SHELL_NETWORK_GRANT_REF_CHARS
                        as u64,
                ),
                Some(crate::project_registry::shell_network::SHELL_NETWORK_GRANT_PATTERN),
            );
        }
        "git_diff" => {
            string_property(schema, "path", Some(1), Some(1_000), None);
        }
        "git_stage" => {
            array_property(schema, "paths", Some(1), Some(100), true);
            git_precondition_constraints(schema);
            constrain_git_stage_paths(schema);
        }
        "git_unstage" => {
            path_array_property(schema, "paths", Some(1), Some(100));
            git_precondition_constraints(schema);
        }
        "git_commit" => {
            string_property(schema, "message", Some(1), Some(10_000), None);
            git_precondition_constraints(schema);
        }
        _ => {}
    }
}

fn properties(schema: &mut Value) -> Option<&mut Map<String, Value>> {
    schema.get_mut("properties")?.as_object_mut()
}

fn property<'a>(schema: &'a mut Value, name: &str) -> Option<&'a mut Map<String, Value>> {
    properties(schema)?.get_mut(name)?.as_object_mut()
}

fn string_property(
    schema: &mut Value,
    name: &str,
    minimum: Option<u64>,
    maximum: Option<u64>,
    pattern: Option<&str>,
) {
    let Some(property) = property(schema, name) else {
        return;
    };
    if let Some(value) = minimum {
        property.insert("minLength".to_owned(), json!(value));
    }
    if let Some(value) = maximum {
        property.insert("maxLength".to_owned(), json!(value));
    }
    if let Some(value) = pattern {
        property.insert("pattern".to_owned(), json!(value));
    }
}

fn path_property(schema: &mut Value, name: &str) {
    string_property(schema, name, Some(1), Some(1_000), None);
}

fn constrain_text_change_operations(schema: &mut Value) {
    visit_object_properties(schema, &mut |properties| {
        if properties.contains_key("path") && properties.contains_key("type") {
            constrain_string_property(properties, "path", Some(1), Some(1_000), None);
            constrain_string_property(
                properties,
                "expectedRevision",
                None,
                None,
                Some("^[0-9a-f]{64}$"),
            );
            if let Some(edits) = properties.get_mut("edits").and_then(Value::as_object_mut) {
                edits.insert("minItems".to_owned(), json!(1));
                edits.insert("maxItems".to_owned(), json!(MAX_FILE_EDITS));
                edits.insert("description".to_owned(), json!(
                    "Apply in array order to the preceding edit's in-memory result. The outer expectedRevision identifies the original file. Each intermediate result is limited to 2097152 UTF-8 bytes."
                ));
            }
            if let Some(expected) = properties
                .get_mut("expectedOccurrences")
                .and_then(Value::as_object_mut)
            {
                expected.insert("minimum".to_owned(), json!(1));
                expected.insert("maximum".to_owned(), json!(100));
            }
            if let Some(content) = properties.get_mut("content").and_then(Value::as_object_mut) {
                content.insert(
                    "description".to_owned(),
                    json!(
                        "UTF-8 text; each resulting file and the batch's total resulting content are limited to 2097152 bytes."
                    ),
                );
            }
            if let Some(replacement) = properties.get_mut("new").and_then(Value::as_object_mut) {
                replacement.insert(
                    "description".to_owned(),
                    json!(
                        "UTF-8 replacement text; each resulting file and the batch's total resulting content are limited to 2097152 bytes."
                    ),
                );
            }
        }
        if properties.contains_key("old")
            && properties.contains_key("new")
            && !properties.contains_key("path")
        {
            constrain_string_property(properties, "old", Some(1), None, None);
            if let Some(expected) = properties
                .get_mut("expectedOccurrences")
                .and_then(Value::as_object_mut)
            {
                expected.insert("minimum".to_owned(), json!(1));
                expected.insert("maximum".to_owned(), json!(100));
                expected.insert("description".to_owned(), json!("Expected exact-text matches in the preceding result; omitted or null means 1."));
            }
        }
    });
}

fn constrain_git_stage_paths(schema: &mut Value) {
    constrain_git_stage_path_objects(schema);
}

fn constrain_git_stage_path_objects(value: &mut Value) {
    match value {
        Value::Array(values) => {
            for value in values {
                constrain_git_stage_path_objects(value);
            }
        }
        Value::Object(object) => {
            let is_stage_path = object
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|properties| {
                    properties.contains_key("path") && properties.contains_key("expectedRevision")
                });
            if is_stage_path {
                let properties = object
                    .get_mut("properties")
                    .and_then(Value::as_object_mut)
                    .expect("Git stage path properties");
                constrain_string_property(properties, "path", Some(1), Some(1_000), None);
                constrain_string_property(
                    properties,
                    "expectedRevision",
                    None,
                    None,
                    Some("^[0-9a-f]{64}$"),
                );
                object.insert(
                    "allOf".to_owned(),
                    json!([{
                        "if": {
                            "properties": { "path": { "const": "." } },
                            "required": ["path"]
                        },
                        "then": {
                            "properties": { "expectedRevision": { "type": "null" } }
                        }
                    }]),
                );
            }
            for value in object.values_mut() {
                constrain_git_stage_path_objects(value);
            }
        }
        _ => {}
    }
}

fn visit_object_properties(value: &mut Value, visitor: &mut impl FnMut(&mut Map<String, Value>)) {
    match value {
        Value::Array(values) => {
            for value in values {
                visit_object_properties(value, visitor);
            }
        }
        Value::Object(object) => {
            if let Some(properties) = object.get_mut("properties").and_then(Value::as_object_mut) {
                visitor(properties);
            }
            for value in object.values_mut() {
                visit_object_properties(value, visitor);
            }
        }
        _ => {}
    }
}

fn constrain_string_property(
    properties: &mut Map<String, Value>,
    name: &str,
    minimum: Option<u64>,
    maximum: Option<u64>,
    pattern: Option<&str>,
) {
    let Some(property) = properties.get_mut(name).and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(value) = minimum {
        property.insert("minLength".to_owned(), json!(value));
    }
    if let Some(value) = maximum {
        property.insert("maxLength".to_owned(), json!(value));
    }
    if let Some(value) = pattern {
        property.insert("pattern".to_owned(), json!(value));
    }
}

fn describe_property(schema: &mut Value, name: &str, description: &str) {
    if let Some(property) = property(schema, name) {
        property.insert("description".to_owned(), json!(description));
    }
}

fn integer_property(schema: &mut Value, name: &str, minimum: Option<u64>, maximum: Option<u64>) {
    let Some(property) = property(schema, name) else {
        return;
    };
    if let Some(value) = minimum {
        property.insert("minimum".to_owned(), json!(value));
    }
    if let Some(value) = maximum {
        property.insert("maximum".to_owned(), json!(value));
    }
}

fn array_property(
    schema: &mut Value,
    name: &str,
    minimum: Option<u64>,
    maximum: Option<u64>,
    unique: bool,
) {
    let Some(property) = property(schema, name) else {
        return;
    };
    if let Some(value) = minimum {
        property.insert("minItems".to_owned(), json!(value));
    }
    if let Some(value) = maximum {
        property.insert("maxItems".to_owned(), json!(value));
    }
    if unique {
        property.insert("uniqueItems".to_owned(), Value::Bool(true));
    }
}

fn path_array_property(schema: &mut Value, name: &str, minimum: Option<u64>, maximum: Option<u64>) {
    array_property(schema, name, minimum, maximum, true);
    if let Some(items) = property(schema, name).and_then(|value| value.get_mut("items"))
        && let Some(items) = items.as_object_mut()
    {
        items.insert("minLength".to_owned(), json!(1));
        items.insert("maxLength".to_owned(), json!(1_000));
    }
}

fn revision_property(schema: &mut Value, name: &str) {
    string_property(schema, name, None, None, Some("^[0-9a-f]{64}$"));
}

fn execution_mode_property(schema: &mut Value) {
    let Some(property) = property(schema, "executionMode") else {
        return;
    };
    property.insert("default".to_owned(), json!("wait"));
    property.insert("enum".to_owned(), json!(["wait", "background"]));
}

fn require_content_for_context(schema: &mut Value) {
    schema
        .as_object_mut()
        .expect("input schema object")
        .entry("allOf")
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .expect("allOf array")
        .push(json!({
            "if": {
                "properties": { "contextLines": { "minimum": 1 } },
                "required": ["contextLines"]
            },
            "then": {
                "properties": { "outputMode": { "const": "content" } }
            }
        }));
}

fn patch_mode_constraints(schema: &mut Value) {
    schema.as_object_mut().expect("input schema object").insert(
        "oneOf".to_owned(),
        json!([
            {
                "required": ["old", "new"],
                "not": {
                    "anyOf": [
                        { "required": ["startLine"] },
                        { "required": ["endLine"] },
                        { "required": ["content"] }
                    ]
                }
            },
            {
                "required": ["startLine", "endLine", "content"],
                "not": {
                    "anyOf": [
                        { "required": ["old"] },
                        { "required": ["new"] },
                        { "required": ["expectedOccurrences"] }
                    ]
                }
            }
        ]),
    );
    schema
        .as_object_mut()
        .expect("input schema object")
        .insert("unevaluatedProperties".to_owned(), Value::Bool(false));
    schema
        .as_object_mut()
        .expect("input schema object")
        .remove("additionalProperties");
}

fn git_precondition_constraints(schema: &mut Value) {
    string_property(
        schema,
        "expectedHeadRevision",
        None,
        None,
        Some("^(?:unborn|[0-9a-f]{40}|[0-9a-f]{64})$"),
    );
    revision_property(schema, "expectedIndexRevision");
}

fn require_property(schema: &mut Value, name: &str) {
    let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut) else {
        return;
    };
    if !required.iter().any(|value| value == name) {
        required.push(Value::String(name.to_owned()));
        required.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgemcp_protocol::load_tool_catalog;

    #[test]
    fn generated_schemas_are_valid_2020_12_and_match_the_snapshot() {
        let catalog = load_tool_catalog().expect("tool catalog snapshot");
        let generated = generated_tool_schemas();
        assert_eq!(catalog.format_version, 3);
        assert_eq!(generated.len(), catalog.tools.len());

        for (name, schemas) in generated {
            let tool = &catalog.tools[&name];
            assert_eq!(
                schemas.input_schema, tool.input_schema,
                "{name} inputSchema"
            );
            assert_eq!(
                Some(&schemas.output_schema),
                tool.output_schema.as_ref(),
                "{name} outputSchema"
            );
            for (kind, schema) in [
                ("inputSchema", &schemas.input_schema),
                ("outputSchema", &schemas.output_schema),
            ] {
                jsonschema::draft202012::meta::validate(schema)
                    .unwrap_or_else(|error| panic!("{name} {kind} is invalid: {error}"));
                assert!(
                    !schema.to_string().contains("\"$schema\""),
                    "{name} {kind} must use the MCP default 2020-12 dialect"
                );
            }
            assert_closed_input(&name, &schemas.input_schema);
            assert_all_object_schemas_closed(&name, "$", &schemas.input_schema);
        }
    }

    fn assert_all_object_schemas_closed(name: &str, path: &str, value: &Value) {
        match value {
            Value::Array(values) => {
                for (index, value) in values.iter().enumerate() {
                    assert_all_object_schemas_closed(name, &format!("{path}/{index}"), value);
                }
            }
            Value::Object(object) => {
                let object_type = object.get("type").is_some_and(|schema_type| {
                    schema_type == "object"
                        || schema_type
                            .as_array()
                            .is_some_and(|types| types.iter().any(|value| value == "object"))
                });
                if object_type {
                    let closed = object.get("additionalProperties") == Some(&Value::Bool(false))
                        || object.get("unevaluatedProperties") == Some(&Value::Bool(false));
                    assert!(closed, "{name} has an open input object at {path}");
                }
                for (key, value) in object {
                    assert_all_object_schemas_closed(name, &format!("{path}/{key}"), value);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn no_argument_tools_accept_only_an_empty_object() {
        let schemas = generated_tool_schemas();
        let name = "git_status";
        let schema = &schemas[name].input_schema;
        let validator = jsonschema::draft202012::new(schema)
            .unwrap_or_else(|error| panic!("{name} inputSchema: {error}"));
        assert!(validator.is_valid(&json!({})), "{name}");
        assert!(
            !validator.is_valid(&json!({ "unexpected": true })),
            "{name}"
        );
    }
}
