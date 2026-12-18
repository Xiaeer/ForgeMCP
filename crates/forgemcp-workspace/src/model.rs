use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_IMAGE_DIMENSION: u32 = 16_384;
pub const MAX_IMAGE_PIXELS: u64 = 64 * 1024 * 1024;
pub const MAX_LIST_ENTRIES: usize = 2_000;
pub const MAX_SEARCH_RESULTS: usize = 200;
pub const MAX_BATCH_FILES: usize = 50;
pub const DEFAULT_BATCH_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_BATCH_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_GLOB_PATTERNS: usize = 100;
pub const MAX_GLOB_PATTERN_CHARS: usize = 1_000;
pub const MAX_REGEX_PATTERN_CHARS: usize = 500;
pub const REGEX_MATCH_TIMEOUT_MS: u64 = 500;
pub const MAX_TREE_ENTRIES: usize = 50_000;
pub const MAX_TREE_FINGERPRINT_ENTRIES: usize = 5_000;
pub const MAX_TREE_FINGERPRINT_BYTES: usize = 50 * 1024 * 1024;
pub const MAX_SEARCH_RESPONSE_BYTES: usize = 1024 * 1024;
pub const MAX_SEARCH_LINE_CHARS: usize = 500;
pub const MAX_BATCH_MUTATION_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_BATCH_FILE_OPERATIONS: usize = 50;
pub const MAX_FILE_EDITS: usize = 100;
pub const MAX_BATCH_REPLACEMENT_STEPS: usize = 100;
pub const MAX_HISTORY_ENTRIES: usize = 5_000;
pub const MAX_HISTORY_BYTES: usize = 50 * 1024 * 1024;
pub const MAX_EXECUTION_FILE_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_EXECUTION_SNAPSHOT_ENTRIES: usize = 20_000;
pub const MAX_EXECUTION_SNAPSHOT_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct ExecutionSnapshot {
    pub path: PathBuf,
    pub entries: usize,
    pub bytes: usize,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListProjectFilesInput {
    #[serde(default = "dot")]
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default = "default_list_entries")]
    pub limit: usize,
    pub cursor: Option<String>,
    #[serde(default)]
    pub include_ignored: bool,
    #[serde(default)]
    pub include_globs: Vec<String>,
    #[serde(default)]
    pub exclude_globs: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PathInput {
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadTextInput {
    pub path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReadFilesInput {
    pub paths: Vec<String>,
    #[serde(default = "default_batch_bytes")]
    pub max_total_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchMode {
    #[default]
    Literal,
    Regex,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchOutputMode {
    #[default]
    Content,
    Files,
    Count,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SearchTextInput {
    pub query: String,
    #[serde(default = "dot")]
    pub path: String,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default = "default_search_results")]
    pub limit: usize,
    pub cursor: Option<String>,
    #[serde(default)]
    pub context_lines: usize,
    #[serde(default)]
    pub include_ignored: bool,
    #[serde(default)]
    pub match_mode: MatchMode,
    #[serde(default)]
    pub output_mode: SearchOutputMode,
    #[serde(default)]
    pub include_globs: Vec<String>,
    #[serde(default)]
    pub exclude_globs: Vec<String>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedEntry {
    pub path: String,
    #[serde(rename = "type")]
    pub entry_type: EntryType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntryType {
    File,
    Directory,
    BlockedLink,
    Other,
}

#[derive(Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryPage {
    pub entries: Vec<ListedEntry>,
    pub truncated: bool,
    pub next_cursor: Option<String>,
    pub scanned_entries: usize,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextFileResult {
    pub path: String,
    pub content: String,
    pub bytes: usize,
    pub total_bytes: usize,
    pub revision: String,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub truncated: bool,
}

#[derive(Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchReadResult {
    pub files: Vec<TextFileResult>,
    pub total_bytes: usize,
}

#[derive(Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PathInspection {
    pub path: String,
    #[serde(rename = "type")]
    pub path_type: InspectionType,
    pub bytes: usize,
    pub entries: usize,
    pub revision: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceChange {
    pub path: String,
    pub status: WorkspaceChangeStatus,
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkspaceChangeStatus {
    Created,
    Modified,
    Deleted,
}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InspectionType {
    File,
    Directory,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageResult {
    pub path: String,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub bytes: usize,
    pub revision: String,
}

#[derive(Debug)]
pub struct ReadImageResult {
    pub metadata: ImageResult,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SuggestedRead {
    pub path: String,
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContentSearchMatch {
    pub path: String,
    pub line: usize,
    pub text: String,
    pub suggested_read: SuggestedRead,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Vec<String>>,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
pub struct FileSearchMatch {
    pub path: String,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CountSearchMatch {
    pub path: String,
    pub matching_lines: usize,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(untagged)]
pub enum SearchResult {
    Content(ContentSearchMatch),
    File(FileSearchMatch),
    Count(CountSearchMatch),
}

#[derive(Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchPage {
    pub output_mode: SearchOutputMode,
    pub matches: Vec<SearchResult>,
    pub truncated: bool,
    pub next_cursor: Option<String>,
    pub scanned_files: usize,
    pub scanned_entries: usize,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateDirectoryInput {
    pub path: String,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteTextInput {
    pub path: String,
    pub content: String,
    pub expected_revision: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImageFileInput {
    pub download_url: String,
    pub file_id: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub file_name: String,
}

// Signed download URLs must not be exposed through Debug or error logging.
impl std::fmt::Debug for ImageFileInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ImageFileInput { <redacted> }")
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WriteImageInput {
    pub path: String,
    pub file: ImageFileInput,
    pub expected_revision: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PatchTextInput {
    pub path: String,
    pub expected_revision: String,
    pub old: Option<String>,
    #[serde(rename = "new")]
    pub replacement: Option<String>,
    #[serde(default = "default_expected_occurrences")]
    pub expected_occurrences: usize,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub content: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DeleteInput {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    pub expected_revision: String,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MoveInput {
    pub from: String,
    pub to: String,
    pub expected_source_revision: String,
    pub expected_target_revision: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CopyInput {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub recursive: bool,
    pub expected_source_revision: String,
    pub expected_target_revision: Option<String>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TextEdit {
    pub old: String,
    #[serde(rename = "new")]
    pub replacement: String,
    pub expected_occurrences: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum TextChangeOperation {
    Write {
        path: String,
        content: String,
        #[serde(rename = "expectedRevision")]
        expected_revision: Option<String>,
    },
    Patch {
        path: String,
        old: String,
        #[serde(rename = "new")]
        replacement: String,
        #[serde(rename = "expectedOccurrences")]
        expected_occurrences: Option<usize>,
        #[serde(rename = "expectedRevision")]
        expected_revision: String,
    },
    Edit {
        path: String,
        #[serde(rename = "expectedRevision")]
        expected_revision: String,
        edits: Vec<TextEdit>,
    },
    Delete {
        path: String,
        #[serde(rename = "expectedRevision")]
        expected_revision: String,
    },
}

impl TextChangeOperation {
    pub fn path(&self) -> &str {
        match self {
            Self::Write { path, .. }
            | Self::Patch { path, .. }
            | Self::Edit { path, .. }
            | Self::Delete { path, .. } => path,
        }
    }

    pub fn operation_type(&self) -> &'static str {
        match self {
            Self::Write { .. } => "write",
            Self::Patch { .. } => "patch",
            Self::Edit { .. } => "edit",
            Self::Delete { .. } => "delete",
        }
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApplyChangesInput {
    pub operations: Vec<TextChangeOperation>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ListChangesInput {
    #[serde(default = "default_history_limit")]
    pub limit: usize,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RollbackInput {
    pub change_id: String,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteResult {
    pub path: String,
    pub bytes: usize,
    pub created: bool,
    pub revision: String,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryCreateResult {
    pub path: String,
    pub created: bool,
    pub revision: String,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchResult {
    pub path: String,
    pub mode: PatchMode,
    pub replacements: usize,
    pub bytes: usize,
    pub revision: String,
}

#[derive(Clone, Copy, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PatchMode {
    Replace,
    Lines,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeleteResult {
    pub path: String,
    #[serde(rename = "type")]
    pub path_type: InspectionType,
    pub recursive: bool,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveResult {
    pub from: String,
    pub to: String,
    #[serde(rename = "type")]
    pub path_type: InspectionType,
    pub overwritten: bool,
    pub revision: String,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyResult {
    pub from: String,
    pub to: String,
    #[serde(rename = "type")]
    pub path_type: InspectionType,
    pub overwritten: bool,
    pub recursive: bool,
    pub revision: String,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextChangeResult {
    #[serde(rename = "type")]
    pub operation_type: String,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<usize>,
}

#[derive(Clone, Debug)]
pub enum SnapshotTree {
    Missing,
    File(Vec<u8>),
    Directory(Vec<(String, SnapshotTree)>),
}

#[derive(Clone, Debug)]
pub struct HistorySnapshot {
    pub path: String,
    pub fingerprint: String,
    pub tree: SnapshotTree,
    pub entries: usize,
    pub bytes: usize,
}

impl HistorySnapshot {
    pub fn kind(&self) -> &'static str {
        match self.tree {
            SnapshotTree::Missing => "missing",
            SnapshotTree::File(_) => "file",
            SnapshotTree::Directory(_) => "directory",
        }
    }
}

fn default_expected_occurrences() -> usize {
    1
}

fn default_history_limit() -> usize {
    20
}

fn dot() -> String {
    ".".to_owned()
}

fn default_list_entries() -> usize {
    500
}

fn default_search_results() -> usize {
    50
}

fn default_batch_bytes() -> usize {
    DEFAULT_BATCH_BYTES
}
