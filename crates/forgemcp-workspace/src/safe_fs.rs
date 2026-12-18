use crate::error::{WorkspaceError, WorkspaceResult};
use crate::glob::ProjectFilter;
use crate::image::validate_project_image_with_cancellation;
use crate::model::{
    BatchReadResult, DirectoryPage, EntryType, ImageResult, InspectionType, ListProjectFilesInput,
    ListedEntry, MAX_BATCH_BYTES, MAX_BATCH_FILES, MAX_EXECUTION_FILE_BYTES, MAX_FILE_BYTES,
    MAX_HISTORY_BYTES, MAX_IMAGE_BYTES, MAX_LIST_ENTRIES, MAX_TREE_ENTRIES,
    MAX_TREE_FINGERPRINT_BYTES, MAX_TREE_FINGERPRINT_ENTRIES, PathInspection, ReadFilesInput,
    ReadImageResult, ReadTextInput, TextFileResult,
};
use crate::path::{ProjectPath, is_internal_reserved_segment};
use crate::read_cancellation::{ReadCancellation, ReadCompletion, ReadScope};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt, OpenOptionsMaybeDirExt};
use cap_std::fs::{Dir, File, OpenOptions};
use forgemcp_platform::{
    FileIdentity, ProjectFileLinks, file_identity, file_inspection, open_directory_no_follow,
    project_file_links,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::Duration;

const MAX_QUEUED_TEXT_READS: usize = 64;
const READ_POLL_INTERVAL: Duration = Duration::from_millis(10);

const DEFAULT_IGNORED_DIRECTORIES: [&str; 2] = [".hg", ".svn"];
const RESERVED_NAMESPACES: [&str; 3] = [".git", ".godot", ".forgemcp"];

pub struct SafeFs {
    pub(crate) root_path: PathBuf,
    pub(crate) root: Dir,
    root_identity: FileIdentity,
    read_root: Arc<std::fs::File>,
    display_root: String,
}

impl SafeFs {
    pub fn open(root_path: impl AsRef<Path>) -> WorkspaceResult<Self> {
        let root_path = normalize_absolute(root_path.as_ref())?;
        let root = open_absolute_directory_no_links(&root_path)?;
        let root_file = root.try_clone().map(Dir::into_std_file).map_err(|error| {
            WorkspaceError::io("Configured project root could not be opened.", error)
        })?;
        let metadata = root_file.metadata().map_err(|error| {
            WorkspaceError::io("Configured project root could not be inspected.", error)
        })?;
        let identity = file_identity(&root_file).map_err(|error| {
            WorkspaceError::io("Configured project root identity is unavailable.", error)
        })?;
        if !metadata.is_dir() || identity.reparse_point {
            return Err(WorkspaceError::denied(
                "Configured project root must be a real directory, not a link or junction.",
            ));
        }
        let display_root = root_path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("project")
            .to_owned();
        Ok(Self {
            root_path,
            root,
            root_identity: identity,
            read_root: Arc::new(root_file),
            display_root,
        })
    }

    pub fn display_root(&self) -> &str {
        &self.display_root
    }

    pub fn authorization_root(&self) -> &Path {
        &self.root_path
    }

    pub fn root_identity(&self) -> (u64, u64) {
        (self.root_identity.device, self.root_identity.file)
    }

    pub fn verify_root_identity(&self) -> WorkspaceResult<()> {
        let current = open_absolute_directory_no_links(&self.root_path).map_err(|_| {
            WorkspaceError::denied("Configured project root was replaced after startup.")
        })?;
        let current = current.into_std_file();
        let metadata = current.metadata().map_err(|_| {
            WorkspaceError::denied("Configured project root was replaced after startup.")
        })?;
        let identity = file_identity(&current).map_err(|_| {
            WorkspaceError::denied("Configured project root was replaced after startup.")
        })?;
        if !metadata.is_dir()
            || identity.reparse_point
            || !same_file(&identity, &self.root_identity)
        {
            return Err(WorkspaceError::denied(
                "Configured project root was replaced after startup.",
            ));
        }
        Ok(())
    }

    pub fn inspect_file_revision(&self, input: &str) -> WorkspaceResult<Option<String>> {
        let path = ProjectPath::parse(input)?;
        match self.read_file(&path, MAX_EXECUTION_FILE_BYTES) {
            Ok(opened) => Ok(Some(sha256_hex(&opened.data))),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn read_text_file(&self, input: &ReadTextInput) -> WorkspaceResult<TextFileResult> {
        self.read_text_file_with_cancellation(input, &ReadCancellation::default())
    }

    pub fn read_text_file_with_cancellation(
        &self,
        input: &ReadTextInput,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<TextFileResult> {
        cancellation.check()?;
        if input.start_line.is_some() != input.end_line.is_some() {
            return Err(WorkspaceError::denied(
                "Provide both startLine and endLine, or neither.",
            ));
        }
        let path = ProjectPath::parse(&input.path)?;
        let opened = self.read_file_with_cancellation(&path, MAX_FILE_BYTES, cancellation)?;
        text_result(
            path.portable(),
            opened.data,
            input.start_line,
            input.end_line,
            cancellation,
        )
    }

    pub fn read_files(&self, input: &ReadFilesInput) -> WorkspaceResult<BatchReadResult> {
        self.read_files_with_cancellation(input, &ReadCancellation::default())
    }

    pub fn read_files_with_cancellation(
        &self,
        input: &ReadFilesInput,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<BatchReadResult> {
        cancellation.check()?;
        if input.paths.is_empty() || input.paths.len() > MAX_BATCH_FILES {
            return Err(WorkspaceError::denied(format!(
                "Batch reads require 1 through {MAX_BATCH_FILES} file paths."
            )));
        }
        if input.max_total_bytes == 0 || input.max_total_bytes > MAX_BATCH_BYTES {
            return Err(WorkspaceError::denied(format!(
                "maxTotalBytes must be an integer from 1 through {MAX_BATCH_BYTES}."
            )));
        }
        let mut identities = HashSet::new();
        let mut jobs = Vec::with_capacity(input.paths.len());
        let mut preflight_bytes = 0usize;
        for raw_path in &input.paths {
            cancellation.check()?;
            let path = ProjectPath::parse(raw_path)?;
            let file = match self.open_node(&path)? {
                OpenNode::File(file) => file.into_std(),
                OpenNode::Directory(_) => {
                    return Err(WorkspaceError::denied(
                        "Requested path is not a regular unlinked file.",
                    ));
                }
            };
            let checked = checked_regular_file(&file, Some(&self.read_root))?;
            if !identities.insert((checked.identity.device, checked.identity.file)) {
                return Err(WorkspaceError::denied(
                    "Batch reads do not accept duplicate or aliased paths.",
                ));
            }
            let bytes = checked.bytes;
            if bytes > MAX_FILE_BYTES as u64 {
                return Err(WorkspaceError::denied(format!(
                    "Project text files are limited to {MAX_FILE_BYTES} bytes."
                )));
            }
            preflight_bytes = preflight_bytes
                .checked_add(bytes as usize)
                .ok_or_else(|| WorkspaceError::denied("Batch content byte count overflowed."))?;
            if preflight_bytes > input.max_total_bytes {
                return Err(WorkspaceError::denied(format!(
                    "Batch content exceeds the {}-byte total limit; no partial result was returned.",
                    input.max_total_bytes
                )));
            }
            jobs.push(BatchReadJob {
                root: self.read_root.clone(),
                path: path.portable(),
                file,
            });
        }
        let files = read_batch_jobs(jobs, cancellation)?;
        let total_bytes = files.iter().try_fold(0usize, |total, file| {
            total
                .checked_add(file.bytes)
                .ok_or_else(|| WorkspaceError::denied("Batch content byte count overflowed."))
        })?;
        if total_bytes > input.max_total_bytes {
            return Err(WorkspaceError::denied(format!(
                "Batch content exceeds the {}-byte total limit; no partial result was returned.",
                input.max_total_bytes
            )));
        }
        self.verify_root_identity()?;
        cancellation.check()?;
        Ok(BatchReadResult { files, total_bytes })
    }

    pub fn inspect_image(&self, input: &str) -> WorkspaceResult<ImageResult> {
        self.inspect_image_with_cancellation(input, &ReadCancellation::default())
    }

    pub fn inspect_image_with_cancellation(
        &self,
        input: &str,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<ImageResult> {
        let image = self.read_image_with_cancellation(input, cancellation)?;
        Ok(image.metadata)
    }

    pub fn read_image(&self, input: &str) -> WorkspaceResult<ReadImageResult> {
        self.read_image_with_cancellation(input, &ReadCancellation::default())
    }

    pub fn read_image_with_cancellation(
        &self,
        input: &str,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<ReadImageResult> {
        cancellation.check()?;
        let path = ProjectPath::parse(input)?;
        let file = self.read_file_with_cancellation(&path, MAX_IMAGE_BYTES, cancellation)?;
        let metadata =
            validate_project_image_with_cancellation(&path.portable(), &file.data, cancellation)?;
        Ok(ReadImageResult {
            metadata: ImageResult {
                path: path.portable(),
                mime_type: metadata.mime_type.to_owned(),
                width: metadata.width,
                height: metadata.height,
                bytes: file.data.len(),
                revision: cancellable_sha256(&file.data, cancellation)?,
            },
            data: file.data,
        })
    }

    pub fn list_project_files(
        &self,
        input: &ListProjectFilesInput,
    ) -> WorkspaceResult<DirectoryPage> {
        self.list_project_files_with_cancellation(input, &ReadCancellation::default())
    }

    pub fn list_project_files_with_cancellation(
        &self,
        input: &ListProjectFilesInput,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<DirectoryPage> {
        cancellation.check()?;
        if input.limit == 0 || input.limit > MAX_LIST_ENTRIES {
            return Err(WorkspaceError::denied(format!(
                "limit must be an integer from 1 through {MAX_LIST_ENTRIES}."
            )));
        }
        let path = ProjectPath::parse(&input.path)?;
        let start = self.open_directory(&path)?;
        let filter = ProjectFilter::compile(&[], &[], &input.include_globs, &input.exclude_globs)?;
        let fingerprint = list_request_fingerprint(input, &path.portable());
        let cursor = decode_list_cursor(input.cursor.as_deref(), &fingerprint)?;
        let listing_cursor = cursor.as_ref().map_or(Bound::Unbounded, |cursor| {
            Bound::Excluded(cursor.path.as_str())
        });
        let mut pending = DirectoryTraversal::default();
        if filter.may_match_descendant(&path.portable()) {
            push_directory_entries(
                &mut pending,
                start,
                path.portable(),
                listing_cursor,
                cancellation,
            )?;
        }
        let mut collected = Vec::with_capacity(input.limit.saturating_add(1));
        let mut scanned_entries = 0usize;
        let mut scan_truncated = false;
        let mut last_processed_path = None;

        while let Some(item) = pending.pop() {
            cancellation.check()?;
            let after_cursor = cursor_includes_path(listing_cursor, &item.listing_path);
            if !after_cursor && !(input.recursive && item.contains_cursor(listing_cursor)) {
                continue;
            }
            if after_cursor {
                if scanned_entries == MAX_TREE_ENTRIES {
                    scan_truncated = true;
                    break;
                }
                scanned_entries += 1;
                last_processed_path = Some(item.listing_path.clone());
            }
            if is_reserved(&item.name) {
                continue;
            }
            let valid_path = ProjectPath::parse(&item.relative).is_ok();
            let mut child = None;
            let candidate = if !valid_path {
                after_cursor.then(|| ListedEntry {
                    path: item.relative.clone(),
                    entry_type: EntryType::Other,
                    size: None,
                })
            } else {
                match item.kind {
                    TraversalEntryKind::Symlink => after_cursor
                        .then(|| {
                            listed_if_matching(
                                &filter,
                                &item.relative,
                                EntryType::BlockedLink,
                                None,
                            )
                        })
                        .flatten(),
                    TraversalEntryKind::Directory => {
                        if is_ignored(&item.name) && !input.include_ignored {
                            continue;
                        }
                        let descend =
                            input.recursive && filter.may_match_descendant(&item.relative);
                        if !filter.matches_path(&item.relative) && !descend {
                            continue;
                        }
                        match open_directory_entry(&item.entry) {
                            Ok(directory) => {
                                if descend {
                                    child = Some(directory);
                                }
                                after_cursor
                                    .then(|| {
                                        listed_if_matching(
                                            &filter,
                                            &item.listing_path,
                                            EntryType::Directory,
                                            None,
                                        )
                                    })
                                    .flatten()
                            }
                            Err(error) if error.message().contains("link or junction") => {
                                after_cursor
                                    .then(|| {
                                        listed_if_matching(
                                            &filter,
                                            &item.relative,
                                            EntryType::BlockedLink,
                                            None,
                                        )
                                    })
                                    .flatten()
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    TraversalEntryKind::File => {
                        if !after_cursor
                            || !filter.matches_path(&item.relative)
                            || !filter.matches_extension(&item.name)
                        {
                            None
                        } else {
                            let file = open_file_entry(&item.entry)?.into_std();
                            let inspection = file_inspection(&file).map_err(|error| {
                                WorkspaceError::io("Project file identity is unavailable.", error)
                            })?;
                            if !inspection.is_file
                                || inspection.identity.reparse_point
                                || check_hard_links(
                                    &file,
                                    Some(&self.read_root),
                                    inspection.identity,
                                )
                                .is_err()
                            {
                                Some(ListedEntry {
                                    path: item.relative.clone(),
                                    entry_type: EntryType::BlockedLink,
                                    size: None,
                                })
                            } else {
                                Some(ListedEntry {
                                    path: item.relative.clone(),
                                    entry_type: EntryType::File,
                                    size: Some(inspection.bytes),
                                })
                            }
                        }
                    }
                    TraversalEntryKind::Other => after_cursor
                        .then(|| {
                            listed_if_matching(&filter, &item.relative, EntryType::Other, None)
                        })
                        .flatten(),
                }
            };
            if let Some(candidate) = candidate {
                collected.push(candidate);
                if collected.len() > input.limit {
                    break;
                }
            }
            if input.recursive
                && let Some(child) = child
            {
                push_directory_entries(
                    &mut pending,
                    child,
                    item.relative,
                    listing_cursor,
                    cancellation,
                )?;
            }
        }
        self.verify_root_identity()?;
        let has_more = collected.len() > input.limit;
        collected.truncate(input.limit);
        let truncated = scan_truncated || has_more;
        let next_path = if has_more {
            collected.last().map(|entry| entry.path.as_str())
        } else if scan_truncated {
            last_processed_path.as_deref()
        } else {
            None
        };
        let next_cursor = next_path.map(|path| encode_list_cursor(&fingerprint, path));
        cancellation.check()?;
        Ok(DirectoryPage {
            entries: collected,
            truncated,
            next_cursor,
            scanned_entries: scanned_entries.min(MAX_TREE_ENTRIES),
        })
    }

    pub fn inspect_path(&self, input: &str) -> WorkspaceResult<PathInspection> {
        self.inspect_path_with_cancellation(input, &ReadCancellation::default())
    }

    pub fn inspect_path_with_cancellation(
        &self,
        input: &str,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<PathInspection> {
        cancellation.check()?;
        let path = ProjectPath::parse(input)?;
        match self.open_node(&path)? {
            OpenNode::File(file) => {
                let opened = read_open_std_file(
                    file.into_std(),
                    MAX_HISTORY_BYTES,
                    Some(&self.read_root),
                    cancellation,
                )?;
                let inspection = PathInspection {
                    path: path.portable(),
                    path_type: InspectionType::File,
                    bytes: opened.data.len(),
                    entries: 1,
                    revision: cancellable_sha256(&opened.data, cancellation)?,
                };
                self.verify_root_identity()?;
                cancellation.check()?;
                Ok(inspection)
            }
            OpenNode::Directory(directory) => {
                let mut hasher = Sha256::new();
                let mut budget = FingerprintBudget::default();
                fingerprint_directory(
                    directory,
                    &self.read_root,
                    &path.portable(),
                    &mut hasher,
                    &mut budget,
                    cancellation,
                )?;
                self.verify_root_identity()?;
                cancellation.check()?;
                Ok(PathInspection {
                    path: path.portable(),
                    path_type: InspectionType::Directory,
                    bytes: budget.bytes,
                    entries: budget.entries,
                    revision: hex::encode(hasher.finalize()),
                })
            }
        }
    }

    pub(crate) fn start_text_file_search(
        &self,
        input: &ListProjectFilesInput,
        listing_cursor: Bound<&str>,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<SearchFileWalker> {
        cancellation.check()?;
        let path = ProjectPath::parse(&input.path)?;
        let start = self.open_directory(&path)?;
        let filter = ProjectFilter::compile(&[], &[], &input.include_globs, &input.exclude_globs)?;
        let mut pending = DirectoryTraversal::default();
        if filter.may_match_descendant(&path.portable()) {
            push_directory_entries(
                &mut pending,
                start,
                path.portable(),
                listing_cursor,
                cancellation,
            )?;
        }
        let _ = text_read_pool();
        Ok(SearchFileWalker {
            cancellation: cancellation.clone(),
            root: self.read_root.clone(),
            pending,
            filter,
            listing_cursor: listing_cursor.map(str::to_owned),
            include_ignored: input.include_ignored,
            scanned_entries: 0,
            eligible_entries: 0,
            truncated: false,
            next_path: None,
            last_processed_path: None,
            last_eligible_path: None,
        })
    }

    pub(crate) fn finish_text_file_search(
        &self,
        walker: SearchFileWalker,
    ) -> WorkspaceResult<SearchFileScan> {
        walker.cancellation.check()?;
        self.verify_root_identity()?;
        Ok(SearchFileScan {
            truncated: walker.truncated,
            last_entry_path: walker.next_path,
            scanned_entries: walker.scanned_entries,
        })
    }

    fn read_file(&self, path: &ProjectPath, max_bytes: usize) -> WorkspaceResult<OpenedFile> {
        self.read_file_with_cancellation(path, max_bytes, &ReadCancellation::default())
    }

    fn read_file_with_cancellation(
        &self,
        path: &ProjectPath,
        max_bytes: usize,
        cancellation: &ReadCancellation,
    ) -> WorkspaceResult<OpenedFile> {
        cancellation.check()?;
        let file = match self.open_node(path)? {
            OpenNode::File(file) => file,
            OpenNode::Directory(_) => {
                return Err(WorkspaceError::denied(
                    "Requested path is not a regular unlinked file.",
                ));
            }
        };
        let opened = read_open_std_file(
            file.into_std(),
            max_bytes,
            Some(&self.read_root),
            cancellation,
        )?;
        self.verify_root_identity()?;
        cancellation.check()?;
        Ok(opened)
    }

    pub(crate) fn open_node(&self, path: &ProjectPath) -> WorkspaceResult<OpenNode> {
        self.verify_root_identity()?;
        if path.segments().is_empty() {
            return self
                .root
                .try_clone()
                .map(OpenNode::Directory)
                .map_err(|error| WorkspaceError::io("Project root could not be opened.", error));
        }
        let (parent, leaf) = path.parent_and_leaf()?;
        let directory = self.open_directory_unverified(&parent)?;
        let metadata = directory.symlink_metadata(leaf).map_err(|error| {
            WorkspaceError::io("Requested project path could not be inspected.", error)
        })?;
        if metadata.is_symlink() {
            return Err(WorkspaceError::denied(
                "Symbolic links and junctions are blocked.",
            ));
        }
        if metadata.is_dir() {
            let file = open_node_handle(&directory, leaf, true)?;
            let std_file = file.into_std();
            let inspection = file_inspection(&std_file).map_err(|error| {
                WorkspaceError::io("Project directory identity is unavailable.", error)
            })?;
            if !inspection.is_directory || inspection.identity.reparse_point {
                return Err(WorkspaceError::denied(
                    "Symbolic links and junctions are blocked.",
                ));
            }
            Ok(OpenNode::Directory(Dir::from_std_file(std_file)))
        } else if metadata.is_file() {
            Ok(OpenNode::File(open_node_handle(&directory, leaf, false)?))
        } else {
            Err(WorkspaceError::denied(
                "Only regular files and directories can be accessed.",
            ))
        }
    }

    fn open_directory(&self, path: &ProjectPath) -> WorkspaceResult<Dir> {
        self.verify_root_identity()?;
        self.open_directory_unverified(path)
    }

    pub(crate) fn open_directory_unverified(&self, path: &ProjectPath) -> WorkspaceResult<Dir> {
        let mut current = self
            .root
            .try_clone()
            .map_err(|error| WorkspaceError::io("Project root could not be opened.", error))?;
        for segment in path.segments() {
            let metadata = current.symlink_metadata(segment).map_err(|error| {
                WorkspaceError::io("Requested project directory does not exist.", error)
            })?;
            if metadata.is_symlink() {
                return Err(WorkspaceError::denied(
                    "Symbolic links and junctions are blocked.",
                ));
            }
            if !metadata.is_dir() {
                return Err(WorkspaceError::denied(
                    "Requested path is not a real directory.",
                ));
            }
            let file = open_node_handle(&current, segment, true)?;
            let std_file = file.into_std();
            let inspection = file_inspection(&std_file).map_err(|error| {
                WorkspaceError::io("Project directory identity is unavailable.", error)
            })?;
            if !inspection.is_directory || inspection.identity.reparse_point {
                return Err(WorkspaceError::denied(
                    "Symbolic links and junctions are blocked.",
                ));
            }
            current = Dir::from_std_file(std_file);
        }
        Ok(current)
    }
}

pub(crate) struct SearchFileScan {
    pub(crate) truncated: bool,
    pub(crate) last_entry_path: Option<String>,
    pub(crate) scanned_entries: usize,
}

pub(crate) struct SearchFileWalker {
    cancellation: ReadCancellation,
    root: Arc<std::fs::File>,
    pending: DirectoryTraversal,
    filter: ProjectFilter,
    listing_cursor: Bound<String>,
    include_ignored: bool,
    scanned_entries: usize,
    eligible_entries: usize,
    truncated: bool,
    next_path: Option<String>,
    last_processed_path: Option<String>,
    last_eligible_path: Option<String>,
}

struct TraversalWorkItem {
    entry: cap_std::fs::DirEntry,
    name: String,
    relative: String,
    listing_path: String,
    kind: TraversalEntryKind,
}

impl TraversalWorkItem {
    fn contains_cursor(&self, cursor: Bound<&str>) -> bool {
        matches!(self.kind, TraversalEntryKind::Directory)
            && match cursor {
                // Directory listing paths end in '/', separating ancestors from sibling prefixes.
                Bound::Included(cursor) | Bound::Excluded(cursor) => {
                    cursor.starts_with(&self.listing_path)
                }
                Bound::Unbounded => false,
            }
    }
}

fn cursor_includes_path(cursor: Bound<&str>, path: &str) -> bool {
    match cursor {
        Bound::Included(cursor) => path >= cursor,
        Bound::Excluded(cursor) => path > cursor,
        Bound::Unbounded => true,
    }
}

#[derive(Clone, Copy)]
enum TraversalEntryKind {
    Symlink,
    Directory,
    File,
    Other,
}

pub(crate) struct SearchFileJob {
    root: Arc<std::fs::File>,
    path: String,
    file: std::fs::File,
}

pub(crate) struct SearchReadTicket {
    response: mpsc::Receiver<WorkspaceResult<SearchTextFile>>,
    cancellation: ReadCancellation,
}

#[derive(Debug)]
pub(crate) struct SearchTextFile {
    pub(crate) path: String,
    pub(crate) content: String,
}

impl SearchFileWalker {
    pub(crate) fn next_job(&mut self) -> WorkspaceResult<Option<SearchFileJob>> {
        self.cancellation.check()?;
        while let Some(item) = self.pending.pop() {
            self.cancellation.check()?;
            let cursor = self.listing_cursor.as_ref().map(String::as_str);
            let after_cursor = cursor_includes_path(cursor, &item.listing_path);
            if !after_cursor && !item.contains_cursor(cursor) {
                continue;
            }
            if after_cursor {
                if self.scanned_entries == MAX_TREE_ENTRIES {
                    self.truncated = true;
                    self.next_path = self.last_processed_path.clone();
                    self.pending.clear();
                    return Ok(None);
                }
                self.scanned_entries += 1;
                self.last_processed_path = Some(item.listing_path.clone());
            }
            if is_reserved(&item.name) {
                continue;
            }
            if ProjectPath::parse(&item.relative).is_err() {
                self.record_entry(&item.relative, self.filter.matches_path(&item.relative));
                if self.truncated {
                    return Ok(None);
                }
                continue;
            }
            match item.kind {
                TraversalEntryKind::Symlink | TraversalEntryKind::Other => {
                    self.record_entry(&item.relative, self.filter.matches_path(&item.relative));
                    if self.truncated {
                        return Ok(None);
                    }
                }
                TraversalEntryKind::Directory => {
                    if is_ignored(&item.name) && !self.include_ignored {
                        continue;
                    }
                    let descend = self.filter.may_match_descendant(&item.relative);
                    if !self.filter.matches_path(&item.relative) && !descend {
                        continue;
                    }
                    let child = match open_directory_entry(&item.entry) {
                        Ok(child) => child,
                        Err(error) if error.message().contains("link or junction") => {
                            self.record_entry(
                                &item.relative,
                                self.filter.matches_path(&item.relative),
                            );
                            if self.truncated {
                                return Ok(None);
                            }
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    self.record_entry(&item.listing_path, self.filter.matches_path(&item.relative));
                    if self.truncated {
                        return Ok(None);
                    }
                    if descend {
                        let cursor = self.listing_cursor.as_ref().map(String::as_str);
                        push_directory_entries(
                            &mut self.pending,
                            child,
                            item.relative,
                            cursor,
                            &self.cancellation,
                        )?;
                    }
                }
                TraversalEntryKind::File => {
                    let eligible = self.filter.matches_path(&item.relative)
                        && self.filter.matches_extension(&item.name);
                    if !self.record_entry(&item.relative, eligible) {
                        if self.truncated {
                            return Ok(None);
                        }
                        continue;
                    }
                    let file = open_file_entry(&item.entry)?.into_std();
                    let inspection = file_inspection(&file).map_err(|error| {
                        WorkspaceError::io("Project file identity is unavailable.", error)
                    })?;
                    if !inspection.is_file
                        || inspection.identity.reparse_point
                        || inspection.bytes > MAX_FILE_BYTES as u64
                        || check_hard_links(&file, Some(&self.root), inspection.identity).is_err()
                    {
                        continue;
                    }
                    return Ok(Some(SearchFileJob {
                        root: self.root.clone(),
                        path: item.relative,
                        file,
                    }));
                }
            }
        }
        Ok(None)
    }

    fn record_entry(&mut self, path: &str, matches_filter: bool) -> bool {
        if !matches_filter
            || !cursor_includes_path(self.listing_cursor.as_ref().map(String::as_str), path)
        {
            return false;
        }
        self.eligible_entries += 1;
        if self.eligible_entries > MAX_LIST_ENTRIES {
            self.truncated = true;
            self.next_path = self.last_eligible_path.clone();
            self.pending.clear();
            return false;
        }
        self.last_eligible_path = Some(path.to_owned());
        true
    }
}

struct TextReadRequest {
    root: Arc<std::fs::File>,
    path: String,
    file: std::fs::File,
    max_bytes: usize,
    response: TextReadResponse,
    cancellation: ReadCancellation,
    _completion: ReadCompletion,
}

enum TextReadResponse {
    Full(mpsc::SyncSender<WorkspaceResult<TextFileResult>>),
    Search(mpsc::SyncSender<WorkspaceResult<SearchTextFile>>),
}

struct TextReadQueue {
    jobs: Mutex<VecDeque<TextReadRequest>>,
    ready: Condvar,
    space: Condvar,
}

struct TextReadPool {
    queue: Arc<TextReadQueue>,
    workers: usize,
}

static TEXT_READ_POOL: OnceLock<TextReadPool> = OnceLock::new();

fn text_read_pool() -> &'static TextReadPool {
    TEXT_READ_POOL.get_or_init(|| {
        let queue = Arc::new(TextReadQueue {
            jobs: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            space: Condvar::new(),
        });
        let requested_workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8);
        let mut workers = 0;
        for index in 0..requested_workers {
            let queue = queue.clone();
            if std::thread::Builder::new()
                .name(format!("forgemcp-read-{index}"))
                .spawn(move || text_read_worker(queue))
                .is_ok()
            {
                workers += 1;
            }
        }
        TextReadPool { queue, workers }
    })
}

fn text_read_worker(queue: Arc<TextReadQueue>) {
    loop {
        let request = {
            let mut jobs = queue
                .jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while jobs.is_empty() {
                jobs = queue
                    .ready
                    .wait(jobs)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            let request = jobs.pop_front().expect("text read queue was non-empty");
            queue.space.notify_one();
            request
        };
        perform_text_read(request);
    }
}

pub(crate) fn search_read_pipeline_width() -> usize {
    text_read_pool().workers.max(1).saturating_mul(2)
}

pub(crate) fn submit_search_read(
    job: SearchFileJob,
    scope: &ReadScope,
) -> WorkspaceResult<SearchReadTicket> {
    let (response, receiver) = mpsc::sync_channel(1);
    enqueue_text_read(
        job.root,
        job.path,
        job.file,
        MAX_FILE_BYTES,
        TextReadResponse::Search(response),
        scope,
    )?;
    Ok(SearchReadTicket {
        response: receiver,
        cancellation: scope.cancellation.clone(),
    })
}

fn submit_text_read(
    root: Arc<std::fs::File>,
    path: String,
    file: std::fs::File,
    max_bytes: usize,
    scope: &ReadScope,
) -> WorkspaceResult<mpsc::Receiver<WorkspaceResult<TextFileResult>>> {
    let (response, receiver) = mpsc::sync_channel(1);
    enqueue_text_read(
        root,
        path,
        file,
        max_bytes,
        TextReadResponse::Full(response),
        scope,
    )?;
    Ok(receiver)
}

fn enqueue_text_read(
    root: Arc<std::fs::File>,
    path: String,
    file: std::fs::File,
    max_bytes: usize,
    response: TextReadResponse,
    scope: &ReadScope,
) -> WorkspaceResult<()> {
    scope.cancellation.check()?;
    let pool = text_read_pool();
    let request = TextReadRequest {
        root,
        path,
        file,
        max_bytes,
        response,
        cancellation: scope.cancellation.clone(),
        _completion: scope.track(),
    };
    if pool.workers == 0 {
        perform_text_read(request);
    } else {
        pool.queue.submit(request)?;
    }
    Ok(())
}

impl TextReadQueue {
    fn submit(&self, request: TextReadRequest) -> WorkspaceResult<()> {
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while jobs.len() >= MAX_QUEUED_TEXT_READS {
            request.cancellation.check()?;
            jobs = self
                .space
                .wait_timeout(jobs, READ_POLL_INTERVAL)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        request.cancellation.check()?;
        jobs.push_back(request);
        self.ready.notify_one();
        Ok(())
    }

    fn discard_cancelled(&self) {
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        jobs.retain(|job| !job.cancellation.is_cancelled());
        self.space.notify_all();
    }
}

pub(crate) fn discard_cancelled_reads() {
    if let Some(pool) = TEXT_READ_POOL.get() {
        pool.queue.discard_cancelled();
    }
}

fn perform_text_read(request: TextReadRequest) {
    let result = read_open_std_file(
        request.file,
        request.max_bytes,
        Some(&request.root),
        &request.cancellation,
    );
    match request.response {
        TextReadResponse::Full(response) => {
            let result = result.and_then(|opened| {
                text_result(request.path, opened.data, None, None, &request.cancellation)
            });
            let _ = response.send(result);
        }
        TextReadResponse::Search(response) => {
            let result = result
                .and_then(|opened| decode_text(opened.data, &request.cancellation))
                .map(|content| SearchTextFile {
                    path: request.path,
                    content,
                });
            let _ = response.send(result);
        }
    }
    // Keep the completion guard until the read, validation and response send finish.
    drop(request._completion);
}

fn receive_text_read<T>(
    receiver: &mpsc::Receiver<WorkspaceResult<T>>,
    cancellation: &ReadCancellation,
) -> WorkspaceResult<WorkspaceResult<T>> {
    loop {
        cancellation.check()?;
        match receiver.recv_timeout(READ_POLL_INTERVAL) {
            Ok(result) => {
                cancellation.check()?;
                return Ok(result);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                cancellation.check()?;
                return Err(WorkspaceError::denied(
                    "A bounded text-read worker stopped unexpectedly.",
                ));
            }
        }
    }
}

impl SearchReadTicket {
    pub(crate) fn receive(self) -> WorkspaceResult<Option<SearchTextFile>> {
        match receive_text_read(&self.response, &self.cancellation)? {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.is_cancelled() => Err(error),
            Err(_) => Ok(None),
        }
    }
}

struct BatchReadJob {
    root: Arc<std::fs::File>,
    path: String,
    file: std::fs::File,
}

#[derive(Default)]
struct DirectoryTraversal {
    directories: Vec<PendingDirectory>,
}

struct PendingDirectory {
    prefix: String,
    entries: BinaryHeap<PendingDirectoryEntry>,
}

struct PendingDirectoryEntry {
    entry: cap_std::fs::DirEntry,
    listing_name: String,
    kind: TraversalEntryKind,
}

impl PartialEq for PendingDirectoryEntry {
    fn eq(&self, other: &Self) -> bool {
        self.listing_name == other.listing_name
    }
}

impl Eq for PendingDirectoryEntry {}

impl PartialOrd for PendingDirectoryEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for PendingDirectoryEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // BinaryHeap is a max-heap; reverse the key to visit the smallest name
        // first. Keep the directory '/' in the key, just as in public cursors.
        other.listing_name.cmp(&self.listing_name)
    }
}

impl DirectoryTraversal {
    fn pop(&mut self) -> Option<TraversalWorkItem> {
        loop {
            let directory = self.directories.last_mut()?;
            if let Some(item) = directory.entries.pop() {
                // Only materialize full paths for entries this page consumes.
                let listing_path = format!("{}{}", directory.prefix, item.listing_name);
                let mut name = item.listing_name;
                if matches!(item.kind, TraversalEntryKind::Directory) {
                    name.pop();
                }
                let relative = format!("{}{name}", directory.prefix);
                return Some(TraversalWorkItem {
                    entry: item.entry,
                    name,
                    relative,
                    listing_path,
                    kind: item.kind,
                });
            }
            self.directories.pop();
        }
    }

    fn clear(&mut self) {
        self.directories.clear();
    }
}

fn push_directory_entries(
    pending: &mut DirectoryTraversal,
    directory: Dir,
    base: String,
    cursor: Bound<&str>,
    cancellation: &ReadCancellation,
) -> WorkspaceResult<()> {
    cancellation.check()?;
    let prefix = if base == "." {
        String::new()
    } else {
        format!("{base}/")
    };
    let local_cursor = match cursor {
        Bound::Included(path) | Bound::Excluded(path) => {
            if let Some(relative) = path.strip_prefix(&prefix) {
                match cursor {
                    Bound::Included(_) => Bound::Included(relative),
                    _ => Bound::Excluded(relative),
                }
            } else if prefix.as_str() > path {
                Bound::Unbounded
            } else {
                return Ok(());
            }
        }
        Bound::Unbounded => Bound::Unbounded,
    };
    let entries = directory
        .entries()
        .map_err(|error| WorkspaceError::io("Project directory could not be listed.", error))?;
    let mut items = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|error| WorkspaceError::io("Project directory could not be listed.", error))?;
        cancellation.check()?;
        let mut listing_name = entry
            .file_name()
            .into_string()
            .map_err(|_| WorkspaceError::denied("Project paths must be valid Unicode text."))?;
        let file_type = entry
            .file_type()
            .map_err(|error| WorkspaceError::io("Project entry could not be inspected.", error))?;
        let kind = if file_type.is_symlink() {
            TraversalEntryKind::Symlink
        } else if file_type.is_dir() {
            listing_name.push('/');
            TraversalEntryKind::Directory
        } else if file_type.is_file() {
            TraversalEntryKind::File
        } else {
            TraversalEntryKind::Other
        };
        let contains_cursor = matches!(kind, TraversalEntryKind::Directory)
            && match local_cursor {
                Bound::Included(path) | Bound::Excluded(path) => path.starts_with(&listing_name),
                Bound::Unbounded => false,
            };
        if cursor_includes_path(local_cursor, &listing_name) || contains_cursor {
            items.push(PendingDirectoryEntry {
                entry,
                listing_name,
                kind,
            });
        }
    }
    // Filesystems do not promise lexical enumeration. Linear-time heapify
    // avoids sorting the entire directory before returning a small first page.
    pending.directories.push(PendingDirectory {
        prefix,
        entries: BinaryHeap::from(items),
    });
    cancellation.check()?;
    Ok(())
}

fn listed_if_matching(
    filter: &ProjectFilter,
    path: &str,
    entry_type: EntryType,
    size: Option<u64>,
) -> Option<ListedEntry> {
    filter.matches_path(path).then(|| ListedEntry {
        path: path.to_owned(),
        entry_type,
        size,
    })
}

fn read_batch_jobs(
    jobs: Vec<BatchReadJob>,
    cancellation: &ReadCancellation,
) -> WorkspaceResult<Vec<TextFileResult>> {
    let scope = ReadScope::new(cancellation);
    const INLINE_BATCH_READ_FILES: usize = 2;
    if jobs.len() <= INLINE_BATCH_READ_FILES {
        return jobs
            .into_iter()
            .map(|job| {
                read_open_std_file(job.file, MAX_FILE_BYTES, Some(&job.root), cancellation)
                    .and_then(|opened| text_result(job.path, opened.data, None, None, cancellation))
            })
            .collect();
    }
    let tickets = jobs
        .into_iter()
        .map(|job| submit_text_read(job.root, job.path, job.file, MAX_FILE_BYTES, &scope))
        .collect::<WorkspaceResult<Vec<_>>>()?;
    tickets
        .into_iter()
        .map(|ticket| receive_text_read(&ticket, cancellation)?)
        .collect()
}

pub(crate) fn directory_identity(directory: &Dir) -> WorkspaceResult<FileIdentity> {
    let file = directory
        .try_clone()
        .map(Dir::into_std_file)
        .map_err(|error| WorkspaceError::io("Project directory could not be opened.", error))?;
    file_identity(&file)
        .map_err(|error| WorkspaceError::io("Project directory identity is unavailable.", error))
}

fn normalize_absolute(path: &Path) -> WorkspaceResult<PathBuf> {
    let source = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|error| WorkspaceError::io("Current directory is unavailable.", error))?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in source.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(WorkspaceError::denied(
                        "Configured project root is invalid.",
                    ));
                }
            }
            Component::Normal(segment) => normalized.push(segment),
        }
    }
    if !normalized.is_absolute() {
        return Err(WorkspaceError::denied(
            "Configured project root must be absolute.",
        ));
    }
    Ok(normalized)
}

#[cfg(not(windows))]
fn open_absolute_directory_no_links(path: &Path) -> WorkspaceResult<Dir> {
    let mut anchor = PathBuf::new();
    let mut segments = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => anchor.push(prefix.as_os_str()),
            Component::RootDir => anchor.push(component.as_os_str()),
            Component::Normal(segment) => segments.push(segment.to_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(WorkspaceError::denied(
                    "Configured project root is invalid.",
                ));
            }
        }
    }
    if anchor.as_os_str().is_empty() || segments.is_empty() {
        return Err(WorkspaceError::denied(
            "Configured project root cannot be a filesystem root.",
        ));
    }
    let anchor_file = open_directory_no_follow(&anchor).map_err(|error| {
        WorkspaceError::io("Configured project root anchor could not be opened.", error)
    })?;
    let mut current = Dir::from_std_file(anchor_file);
    for segment in segments {
        let segment = segment.to_str().ok_or_else(|| {
            WorkspaceError::denied("Configured project root must be valid Unicode text.")
        })?;
        let metadata = current.symlink_metadata(segment).map_err(|error| {
            WorkspaceError::io("Configured project root could not be inspected.", error)
        })?;
        if metadata.is_symlink() || !metadata.is_dir() {
            return Err(WorkspaceError::denied(
                "Configured project root must not contain a link or junction.",
            ));
        }
        let file = open_node_handle(&current, segment, true)?;
        let std_file = file.into_std();
        let inspection = file_inspection(&std_file).map_err(|error| {
            WorkspaceError::io("Configured project root identity is unavailable.", error)
        })?;
        if inspection.identity.reparse_point || !inspection.is_directory {
            return Err(WorkspaceError::denied(
                "Configured project root must not contain a link or junction.",
            ));
        }
        current = Dir::from_std_file(std_file);
    }
    Ok(current)
}

#[cfg(windows)]
fn open_absolute_directory_no_links(path: &Path) -> WorkspaceResult<Dir> {
    // Windows permits traversing a directory without granting permission to
    // enumerate it, so opening every ancestor as a readable capability would
    // incorrectly reject private but valid workspace paths. Inspect every
    // component before and after opening the final non-share-delete handle;
    // the final handle pins the workspace identity for subsequent operations.
    verify_windows_root_components(path)?;
    let file = open_directory_no_follow(path).map_err(|error| {
        WorkspaceError::io("Configured project root could not be opened.", error)
    })?;
    let inspection = file_inspection(&file).map_err(|error| {
        WorkspaceError::io("Configured project root identity is unavailable.", error)
    })?;
    if !inspection.is_directory || inspection.identity.reparse_point {
        return Err(WorkspaceError::denied(
            "Configured project root must not contain a link or junction.",
        ));
    }
    verify_windows_root_components(path)?;
    Ok(Dir::from_std_file(file))
}

#[cfg(windows)]
fn verify_windows_root_components(path: &Path) -> WorkspaceResult<()> {
    let mut current = PathBuf::new();
    let mut saw_normal = false;
    for component in path.components() {
        current.push(component.as_os_str());
        if !matches!(component, Component::Normal(_)) {
            continue;
        }
        saw_normal = true;
        let metadata = std::fs::symlink_metadata(&current).map_err(|error| {
            WorkspaceError::io("Configured project root could not be inspected.", error)
        })?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(WorkspaceError::denied(
                "Configured project root must not contain a link or junction.",
            ));
        }
    }
    if !saw_normal {
        return Err(WorkspaceError::denied(
            "Configured project root cannot be a filesystem root.",
        ));
    }
    Ok(())
}

pub(crate) enum OpenNode {
    File(File),
    Directory(Dir),
}

pub(crate) struct OpenedFile {
    pub(crate) data: Vec<u8>,
}

fn open_node_handle(parent: &Dir, leaf: &str, maybe_directory: bool) -> WorkspaceResult<File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    if maybe_directory {
        options.maybe_dir(true);
    }
    parent.open_with(leaf, &options).map_err(|error| {
        WorkspaceError::io("Requested project path could not be opened safely.", error)
    })
}

pub(crate) fn open_file_entry(entry: &cap_std::fs::DirEntry) -> WorkspaceResult<File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    entry
        .open_with(&options)
        .map_err(|error| WorkspaceError::io("Project file could not be opened safely.", error))
}

pub(crate) fn open_directory_entry(entry: &cap_std::fs::DirEntry) -> WorkspaceResult<Dir> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .follow(FollowSymlinks::No)
        .maybe_dir(true);
    let file = entry.open_with(&options).map_err(|error| {
        WorkspaceError::io("Project directory could not be opened safely.", error)
    })?;
    let std_file = file.into_std();
    let inspection = file_inspection(&std_file)
        .map_err(|error| WorkspaceError::io("Project directory identity is unavailable.", error))?;
    if inspection.identity.reparse_point || !inspection.is_directory {
        return Err(WorkspaceError::denied(
            "Project directory is a link or junction.",
        ));
    }
    Ok(Dir::from_std_file(std_file))
}

pub(crate) fn read_open_file(
    workspace: &SafeFs,
    file: File,
    max_bytes: usize,
) -> WorkspaceResult<OpenedFile> {
    read_open_std_file(
        file.into_std(),
        max_bytes,
        Some(&workspace.read_root),
        &ReadCancellation::default(),
    )
}

fn read_open_std_file(
    mut file: std::fs::File,
    max_bytes: usize,
    root: Option<&std::fs::File>,
    cancellation: &ReadCancellation,
) -> WorkspaceResult<OpenedFile> {
    cancellation.check()?;
    let before = checked_regular_file(&file, root)?;
    if before.bytes > max_bytes as u64 {
        return Err(WorkspaceError::denied(format!(
            "File exceeds the {max_bytes}-byte read limit."
        )));
    }
    file.seek(SeekFrom::Start(0))
        .map_err(|error| WorkspaceError::io("Project file could not be read.", error))?;
    let mut data = Vec::with_capacity(before.bytes as usize);
    CancellableReader {
        reader: &mut file,
        cancellation,
    }
    .take(max_bytes as u64 + 1)
    .read_to_end(&mut data)
    .map_err(|error| {
        if cancellation.is_cancelled() {
            WorkspaceError::cancelled()
        } else {
            WorkspaceError::io("Project file could not be read.", error)
        }
    })?;
    cancellation.check()?;
    if data.len() > max_bytes {
        return Err(WorkspaceError::denied(format!(
            "File exceeds the {max_bytes}-byte read limit."
        )));
    }
    let after = checked_regular_file(&file, root)?;
    cancellation.check()?;
    if !same_file(&before.identity, &after.identity)
        || before.identity.links != after.identity.links
        || before.bytes != after.bytes
    {
        return Err(WorkspaceError::denied(
            "File changed identity while it was being read.",
        ));
    }
    Ok(OpenedFile { data })
}

struct CancellableReader<'a, R> {
    reader: R,
    cancellation: &'a ReadCancellation,
}

impl<R: Read> Read for CancellableReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.cancellation.is_cancelled() {
            return Err(std::io::Error::other("Project read cancelled."));
        }
        let length = buffer.len().min(64 * 1024);
        self.reader.read(&mut buffer[..length])
    }
}

struct CheckedRegularFile {
    identity: FileIdentity,
    bytes: u64,
    _links: Option<ProjectFileLinks>,
}

fn checked_regular_file(
    file: &std::fs::File,
    root: Option<&std::fs::File>,
) -> WorkspaceResult<CheckedRegularFile> {
    let inspection = file_inspection(file)
        .map_err(|error| WorkspaceError::io("Project file identity is unavailable.", error))?;
    if !inspection.is_file || inspection.identity.reparse_point {
        return Err(WorkspaceError::denied(
            "Requested path is not a regular unlinked file.",
        ));
    }
    let links = check_hard_links(file, root, inspection.identity)?;
    Ok(CheckedRegularFile {
        identity: inspection.identity,
        bytes: inspection.bytes,
        _links: links,
    })
}

fn check_hard_links(
    file: &std::fs::File,
    root: Option<&std::fs::File>,
    identity: FileIdentity,
) -> WorkspaceResult<Option<ProjectFileLinks>> {
    if identity.links == 1 {
        return Ok(None);
    }
    let root = root.ok_or_else(|| WorkspaceError::denied("Hard-linked files are blocked."))?;
    let links = project_file_links(root, file, identity).map_err(|_| {
        WorkspaceError::denied("Hard-linked file has an external, changed, or unverifiable link.")
    })?;
    for relative in links.relative_paths() {
        let allowed = relative
            .to_str()
            .is_some_and(|path| ProjectPath::parse(path).is_ok());
        if !allowed {
            return Err(WorkspaceError::denied(
                "Hard-linked file has an inaccessible project alias.",
            ));
        }
    }
    Ok(Some(links))
}

#[derive(Default)]
struct FingerprintBudget {
    entries: usize,
    bytes: usize,
}

fn fingerprint_directory(
    directory: Dir,
    root: &std::fs::File,
    relative: &str,
    hasher: &mut Sha256,
    budget: &mut FingerprintBudget,
    cancellation: &ReadCancellation,
) -> WorkspaceResult<()> {
    cancellation.check()?;
    budget.entries += 1;
    if budget.entries > MAX_TREE_FINGERPRINT_ENTRIES {
        return Err(WorkspaceError::denied(
            "Path inspection exceeds the bounded tree fingerprint limit.",
        ));
    }
    hasher.update(format!("directory:{relative}\0"));
    let mut entries = Vec::new();
    for entry in directory
        .entries()
        .map_err(|error| WorkspaceError::io("Project directory could not be inspected.", error))?
    {
        cancellation.check()?;
        entries.push(entry.map_err(|error| {
            WorkspaceError::io("Project directory could not be inspected.", error)
        })?);
        if entries.len() + budget.entries > MAX_TREE_FINGERPRINT_ENTRIES {
            return Err(WorkspaceError::denied(
                "Path inspection exceeds the bounded tree fingerprint limit.",
            ));
        }
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        cancellation.check()?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| WorkspaceError::denied("Project paths must be valid Unicode text."))?;
        if is_reserved(&name) {
            return Err(WorkspaceError::denied(
                "Path inspection refuses protected project namespaces.",
            ));
        }
        let child_relative = if relative == "." {
            name.clone()
        } else {
            format!("{relative}/{name}")
        };
        ProjectPath::parse(&child_relative)?;
        let file_type = entry
            .file_type()
            .map_err(|error| WorkspaceError::io("Project entry could not be inspected.", error))?;
        if file_type.is_symlink() {
            return Err(WorkspaceError::denied(
                "Path inspection refuses a path that contains a link or junction.",
            ));
        }
        if file_type.is_dir() {
            fingerprint_directory(
                open_directory_entry(&entry)?,
                root,
                &child_relative,
                hasher,
                budget,
                cancellation,
            )?;
        } else if file_type.is_file() {
            let opened = read_open_std_file(
                open_file_entry(&entry)?.into_std(),
                MAX_HISTORY_BYTES,
                Some(root),
                cancellation,
            )?;
            budget.entries += 1;
            budget.bytes = budget
                .bytes
                .checked_add(opened.data.len())
                .ok_or_else(|| WorkspaceError::denied("Path inspection byte count overflowed."))?;
            if budget.entries > MAX_TREE_FINGERPRINT_ENTRIES
                || budget.bytes > MAX_TREE_FINGERPRINT_BYTES
            {
                return Err(WorkspaceError::denied(
                    "Path inspection exceeds the bounded tree fingerprint limit.",
                ));
            }
            hasher.update(format!("file:{child_relative}:{}\0", opened.data.len()));
            cancellable_hash_update(hasher, &opened.data, cancellation)?;
        } else {
            return Err(WorkspaceError::denied(
                "Only regular files and directories can be inspected.",
            ));
        }
    }
    Ok(())
}

fn text_result(
    path: String,
    data: Vec<u8>,
    requested_start: Option<usize>,
    requested_end: Option<usize>,
    cancellation: &ReadCancellation,
) -> WorkspaceResult<TextFileResult> {
    let total_bytes = data.len();
    let content = decode_text(data, cancellation)?;
    let revision = cancellable_sha256(content.as_bytes(), cancellation)?;
    let total_lines = count_text_lines(&content, cancellation)?;
    let start_line = requested_start.unwrap_or(if total_lines == 0 { 0 } else { 1 });
    let end_line = requested_end.unwrap_or(total_lines);
    let minimum_start = usize::from(total_lines > 0);
    if start_line < minimum_start || end_line < start_line || end_line > total_lines {
        return Err(WorkspaceError::denied(format!(
            "Requested line range is outside the file's {total_lines} line(s)."
        )));
    }
    let selected = if start_line == minimum_start && end_line == total_lines {
        content
    } else {
        let mut start_byte = 0;
        let mut end_byte = 0;
        for (index, line) in content.split_inclusive('\n').take(end_line).enumerate() {
            if index % 256 == 0 {
                cancellation.check()?;
            }
            if index + 1 == start_line {
                start_byte = end_byte;
            }
            end_byte += line.len();
        }
        content[start_byte..end_byte].to_owned()
    };
    let bytes = selected.len();
    cancellation.check()?;
    Ok(TextFileResult {
        path,
        content: selected,
        bytes,
        total_bytes,
        revision,
        total_lines,
        start_line,
        end_line,
        truncated: start_line > minimum_start || end_line < total_lines,
    })
}

fn decode_text(data: Vec<u8>, cancellation: &ReadCancellation) -> WorkspaceResult<String> {
    cancellation.check()?;
    if data.contains(&0) {
        return Err(WorkspaceError::denied(
            "Binary files are not exposed by this MCP server.",
        ));
    }
    let content = String::from_utf8(data)
        .map_err(|_| WorkspaceError::denied("File is not valid UTF-8 text."))?;
    cancellation.check()?;
    Ok(content)
}

pub(crate) fn count_text_lines(
    content: &str,
    cancellation: &ReadCancellation,
) -> WorkspaceResult<usize> {
    let mut count = 0;
    // Count bytes in bounded chunks instead of splitting/visiting every line.
    for chunk in content.as_bytes().chunks(64 * 1024) {
        cancellation.check()?;
        count += chunk.iter().filter(|&&byte| byte == b'\n').count();
    }
    cancellation.check()?;
    Ok(count + usize::from(!content.is_empty() && !content.ends_with('\n')))
}

fn same_file(left: &FileIdentity, right: &FileIdentity) -> bool {
    left.device == right.device && left.file == right.file
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn cancellable_sha256(data: &[u8], cancellation: &ReadCancellation) -> WorkspaceResult<String> {
    let mut hasher = Sha256::new();
    cancellable_hash_update(&mut hasher, data, cancellation)?;
    Ok(hex::encode(hasher.finalize()))
}

fn cancellable_hash_update(
    hasher: &mut Sha256,
    data: &[u8],
    cancellation: &ReadCancellation,
) -> WorkspaceResult<()> {
    for chunk in data.chunks(64 * 1024) {
        cancellation.check()?;
        hasher.update(chunk);
    }
    cancellation.check()
}

fn is_reserved(name: &str) -> bool {
    is_internal_reserved_segment(name)
        || RESERVED_NAMESPACES
            .iter()
            .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

fn is_ignored(name: &str) -> bool {
    DEFAULT_IGNORED_DIRECTORIES
        .iter()
        .any(|ignored| name.eq_ignore_ascii_case(ignored))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListCursor {
    fingerprint: String,
    path: String,
}

fn list_request_fingerprint(input: &ListProjectFilesInput, normalized_path: &str) -> String {
    let request = serde_json::json!({
        "path": normalized_path,
        "recursive": input.recursive,
        "includeIgnored": input.include_ignored,
        "includeGlobs": input.include_globs,
        "excludeGlobs": input.exclude_globs,
    });
    hex::encode(Sha256::digest(
        serde_json::to_vec(&request).expect("list request fingerprint must serialize"),
    ))
}

fn encode_list_cursor(fingerprint: &str, path: &str) -> String {
    URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&ListCursor {
            fingerprint: fingerprint.to_owned(),
            path: path.to_owned(),
        })
        .expect("list cursor must serialize"),
    )
}

fn decode_list_cursor(
    cursor: Option<&str>,
    expected_fingerprint: &str,
) -> WorkspaceResult<Option<ListCursor>> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    if cursor.is_empty()
        || cursor.len() > 4096
        || !cursor
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return Err(WorkspaceError::denied("Invalid pagination cursor."));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| WorkspaceError::denied("Invalid pagination cursor."))?;
    let value: ListCursor = serde_json::from_slice(&bytes)
        .map_err(|_| WorkspaceError::denied("Invalid pagination cursor."))?;
    if value.fingerprint != expected_fingerprint
        || value.path.is_empty()
        || value.path.len() > 1_000
        || value.path.contains('\0')
    {
        return Err(WorkspaceError::denied("Invalid pagination cursor."));
    }
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MatchMode, SearchOutputMode, SearchTextInput};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Fixture {
        root: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = std::env::temp_dir().join(format!("forgemcp-rust-safe-fs-{unique}"));
            fs::create_dir(&root).unwrap();
            Self { root }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn search_input(query: &str) -> SearchTextInput {
        SearchTextInput {
            query: query.to_owned(),
            path: ".".to_owned(),
            case_sensitive: false,
            limit: 50,
            cursor: None,
            context_lines: 0,
            include_ignored: false,
            match_mode: MatchMode::Literal,
            output_mode: SearchOutputMode::Content,
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
        }
    }

    #[test]
    fn cancelled_requests_stop_before_accessing_paths_for_all_seven_reads() {
        let fixture = Fixture::new();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let cancellation = ReadCancellation::default();
        cancellation.cancel();
        let path = "missing.txt";
        let results = [
            safe.read_text_file_with_cancellation(
                &ReadTextInput {
                    path: path.to_owned(),
                    start_line: None,
                    end_line: None,
                },
                &cancellation,
            )
            .map(|_| ()),
            safe.read_files_with_cancellation(
                &ReadFilesInput {
                    paths: vec![path.to_owned()],
                    max_total_bytes: MAX_BATCH_BYTES,
                },
                &cancellation,
            )
            .map(|_| ()),
            safe.inspect_path_with_cancellation(path, &cancellation)
                .map(|_| ()),
            safe.inspect_image_with_cancellation(path, &cancellation)
                .map(|_| ()),
            safe.read_image_with_cancellation(path, &cancellation)
                .map(|_| ()),
            safe.search_text_with_cancellation(&search_input("match"), &cancellation)
                .map(|_| ()),
            safe.list_project_files_with_cancellation(
                &ListProjectFilesInput {
                    path: path.to_owned(),
                    recursive: true,
                    limit: 1,
                    cursor: None,
                    include_ignored: false,
                    include_globs: Vec::new(),
                    exclude_globs: Vec::new(),
                },
                &cancellation,
            )
            .map(|_| ()),
        ];
        for result in results {
            assert!(result.unwrap_err().is_cancelled());
        }
    }

    #[test]
    fn file_reader_limits_each_read_and_stops_after_cancellation() {
        struct CancelAfterRead {
            control: ReadCancellation,
            calls: usize,
        }
        impl Read for CancelAfterRead {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                self.calls += 1;
                assert!(buffer.len() <= 64 * 1024);
                buffer.fill(b'x');
                self.control.cancel();
                Ok(buffer.len())
            }
        }
        let control = ReadCancellation::default();
        let mut input = CancelAfterRead {
            control: control.clone(),
            calls: 0,
        };
        let mut reader = CancellableReader {
            reader: &mut input,
            cancellation: &control,
        };
        let mut bytes = vec![0; 128 * 1024];
        assert_eq!(reader.read(&mut bytes).unwrap(), 64 * 1024);
        assert!(reader.read(&mut bytes).is_err());
        assert_eq!(input.calls, 1);
    }

    #[test]
    fn full_text_queue_is_bounded_and_cancellation_unblocks_submission() {
        let fixture = Fixture::new();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let path = fixture.root.join("one.txt");
        fs::write(&path, b"one\n").unwrap();
        let queue = Arc::new(TextReadQueue {
            jobs: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            space: Condvar::new(),
        });
        let control = ReadCancellation::default();
        let scope = ReadScope::new(&control);
        struct QueueCleanup(Arc<TextReadQueue>, ReadCancellation);
        impl Drop for QueueCleanup {
            fn drop(&mut self) {
                self.1.cancel();
                self.0.discard_cancelled();
            }
        }
        let _cleanup = QueueCleanup(queue.clone(), control.clone());
        let make_request = || TextReadRequest {
            root: safe.read_root.clone(),
            path: "one.txt".to_owned(),
            file: std::fs::File::open(&path).unwrap(),
            max_bytes: MAX_FILE_BYTES,
            response: TextReadResponse::Full(mpsc::sync_channel(1).0),
            cancellation: scope.cancellation.clone(),
            _completion: scope.track(),
        };
        for _ in 0..MAX_QUEUED_TEXT_READS {
            queue.submit(make_request()).unwrap();
        }
        let overflow = make_request();
        let waiting_queue = queue.clone();
        let (finished, receive) = mpsc::sync_channel(1);
        let waiter = std::thread::spawn(move || {
            finished.send(waiting_queue.submit(overflow)).unwrap();
        });
        assert!(matches!(
            receive.recv_timeout(Duration::from_millis(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert_eq!(queue.jobs.lock().unwrap().len(), MAX_QUEUED_TEXT_READS);
        control.cancel();
        assert!(
            receive
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap_err()
                .is_cancelled()
        );
        waiter.join().unwrap();
        queue.discard_cancelled();
        assert!(queue.jobs.lock().unwrap().is_empty());
    }

    #[test]
    fn search_does_not_swallow_cancellation_or_worker_disconnect() {
        let ticket = |error| {
            let (sender, response) = mpsc::sync_channel(1);
            sender.send(Err(error)).unwrap();
            SearchReadTicket {
                response,
                cancellation: ReadCancellation::default(),
            }
        };
        assert!(
            ticket(WorkspaceError::cancelled())
                .receive()
                .unwrap_err()
                .is_cancelled()
        );
        assert!(
            ticket(WorkspaceError::denied("unreadable file"))
                .receive()
                .unwrap()
                .is_none()
        );
        let (sender, response) = mpsc::sync_channel(1);
        drop(sender);
        assert!(
            SearchReadTicket {
                response,
                cancellation: ReadCancellation::default()
            }
            .receive()
            .is_err()
        );
    }

    #[test]
    fn reads_ranges_and_treats_build_directories_as_ordinary_content() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("src")).unwrap();
        fs::write(fixture.root.join("hello.txt"), "first\nsecond\n").unwrap();
        fs::write(
            fixture.root.join("src/main.ts"),
            "export const alpha = 42;\n",
        )
        .unwrap();
        fs::create_dir(fixture.root.join("node_modules")).unwrap();
        fs::write(fixture.root.join("node_modules/ordinary.js"), "ordinary").unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let read = safe
            .read_text_file(&ReadTextInput {
                path: "hello.txt".to_owned(),
                start_line: Some(2),
                end_line: Some(2),
            })
            .unwrap();
        assert_eq!(read.content, "second\n");
        assert_eq!(read.total_lines, 2);
        assert!(read.truncated);

        let page = safe
            .list_project_files(&ListProjectFilesInput {
                path: ".".to_owned(),
                recursive: true,
                limit: 500,
                cursor: None,
                include_ignored: false,
                include_globs: Vec::new(),
                exclude_globs: Vec::new(),
            })
            .unwrap();
        assert_eq!(
            page.entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec![
                "hello.txt",
                "node_modules/",
                "node_modules/ordinary.js",
                "src/",
                "src/main.ts"
            ]
        );
        assert_eq!(page.scanned_entries, 5);
        assert_eq!(safe.inspect_file_revision("missing.rs").unwrap(), None);
        assert!(safe.inspect_file_revision("hello.txt").unwrap().is_some());
    }

    #[test]
    fn line_ranges_preserve_original_bytes_and_full_file_metadata() {
        let fixture = Fixture::new();
        let cases: &[(&str, &[&str])] = &[
            ("mixed.txt", &["alpha\r\n", "beta\n", "gamma\r\n"]),
            ("unicode.txt", &["\u{feff}甲\r\n", "β\n", "🙂\r\n", "终"]),
            ("lf.txt", &["first\n", "second\n"]),
            ("crlf.txt", &["first\r\n", "second\r\n"]),
            ("blank.txt", &["\r\n", "\n", "\r\n"]),
            ("single-blank.txt", &["\n"]),
            ("unterminated.txt", &["first\r\n", "last"]),
            ("bare-cr.txt", &["first\rlast\r"]),
            ("extra-cr.txt", &["first\r\r\n", "last\r"]),
            ("empty.txt", &[]),
        ];
        for (path, lines) in cases {
            fs::write(fixture.root.join(path), lines.concat()).unwrap();
        }
        let safe = SafeFs::open(&fixture.root).unwrap();
        let batch = safe
            .read_files(&ReadFilesInput {
                paths: cases.iter().map(|(path, _)| (*path).to_owned()).collect(),
                max_total_bytes: 1024,
            })
            .unwrap();
        assert_eq!(batch.files.len(), cases.len());
        for ((path, lines), batch_file) in cases.iter().zip(&batch.files) {
            let source = lines.concat();
            let full = safe
                .read_text_file(&ReadTextInput {
                    path: (*path).to_owned(),
                    start_line: None,
                    end_line: None,
                })
                .unwrap();
            assert_eq!(full.content.as_bytes(), source.as_bytes(), "{path}");
            assert_eq!(full.total_lines, lines.len(), "{path}");
            assert_eq!(full.bytes, source.len());
            assert_eq!(full.total_bytes, source.len());
            assert!(!full.truncated);
            assert_eq!(batch_file.content.as_bytes(), source.as_bytes(), "{path}");
            assert_eq!(batch_file.total_lines, lines.len());
            assert_eq!(batch_file.bytes, source.len());
            assert_eq!(batch_file.revision, full.revision);
            for start in 0..lines.len() {
                for end in start..lines.len() {
                    let expected = lines[start..=end].concat();
                    let read = safe
                        .read_text_file(&ReadTextInput {
                            path: (*path).to_owned(),
                            start_line: Some(start + 1),
                            end_line: Some(end + 1),
                        })
                        .unwrap();
                    assert_eq!(
                        read.content.as_bytes(),
                        expected.as_bytes(),
                        "{path}: {}-{}",
                        start + 1,
                        end + 1
                    );
                    assert_eq!(read.bytes, expected.len());
                    assert_eq!(read.total_bytes, source.len());
                    assert_eq!(read.total_lines, lines.len());
                    assert_eq!((read.start_line, read.end_line), (start + 1, end + 1));
                    assert_eq!(
                        read.revision, full.revision,
                        "revision belongs to the whole file"
                    );
                    assert_eq!(read.truncated, start != 0 || end + 1 != lines.len());
                }
            }
        }
        assert_eq!(
            batch.total_bytes,
            cases
                .iter()
                .map(|(_, lines)| lines.concat().len())
                .sum::<usize>()
        );
    }

    #[test]
    fn line_ranges_reject_invalid_or_incomplete_bounds() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("text.txt"), "first\r\nsecond\n").unwrap();
        fs::write(fixture.root.join("empty.txt"), []).unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        for (path, start_line, end_line) in [
            ("text.txt", Some(0), Some(1)),
            ("text.txt", Some(2), Some(1)),
            ("text.txt", Some(1), Some(3)),
            ("text.txt", Some(usize::MAX), Some(usize::MAX)),
            ("text.txt", Some(1), None),
            ("text.txt", None, Some(1)),
            ("empty.txt", Some(1), Some(1)),
            ("empty.txt", Some(0), Some(1)),
        ] {
            assert!(
                safe.read_text_file(&ReadTextInput {
                    path: path.to_owned(),
                    start_line,
                    end_line,
                })
                .is_err(),
                "{path}: {start_line:?}-{end_line:?}"
            );
        }
        let empty = safe
            .read_text_file(&ReadTextInput {
                path: "empty.txt".to_owned(),
                start_line: Some(0),
                end_line: Some(0),
            })
            .unwrap();
        assert!(empty.content.is_empty());
        assert_eq!((empty.bytes, empty.total_lines), (0, 0));
        assert!(!empty.truncated);
    }

    #[test]
    fn text_line_counts_and_ranges_cross_byte_chunks_without_changing_content() {
        let fixture = Fixture::new();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let cases = [
            "\n".repeat(2 * 64 * 1024),
            format!("{}\r\n中\n末\r", "a".repeat(64 * 1024 - 1)),
            format!("{}中文\r\n\n尾", "a".repeat(64 * 1024 - 1)),
        ];
        for content in cases {
            fs::write(fixture.root.join("text.txt"), &content).unwrap();
            let lines: Vec<_> = content.split_inclusive('\n').collect();
            for (start, end) in [(1, 1), (1, lines.len()), (lines.len(), lines.len())] {
                let read = safe
                    .read_text_file(&ReadTextInput {
                        path: "text.txt".to_owned(),
                        start_line: Some(start),
                        end_line: Some(end),
                    })
                    .unwrap();
                assert_eq!(read.content, lines[start - 1..end].concat());
                assert_eq!(read.total_lines, lines.len());
                assert_eq!(read.revision, sha256_hex(content.as_bytes()));
                assert_eq!(read.total_bytes, content.len());
            }
        }
    }

    #[test]
    fn streamed_search_keeps_context_and_absolute_lines_across_pages() {
        let fixture = Fixture::new();
        fs::write(
            fixture.root.join("text.txt"),
            "a\r\r\n\nneedle\r\n\nneedle末\r",
        )
        .unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        for mode in [MatchMode::Literal, MatchMode::Regex] {
            let mut input = search_input("needle");
            input.match_mode = mode;
            input.case_sensitive = true;
            input.context_lines = 2;
            input.limit = 1;
            let mut actual = Vec::new();
            let mut cursors = HashSet::new();
            for _ in 0..3 {
                let page = safe.search_text(&input).unwrap();
                for item in page.matches {
                    let crate::model::SearchResult::Content(hit) = item else {
                        panic!("content match");
                    };
                    assert_eq!(
                        (hit.suggested_read.start_line, hit.suggested_read.end_line),
                        (1, 5)
                    );
                    actual.push((hit.line, hit.text, hit.before.unwrap(), hit.after.unwrap()));
                }
                let Some(cursor) = page.next_cursor else {
                    break;
                };
                assert!(cursors.insert(cursor.clone()));
                input.cursor = Some(cursor);
            }
            assert_eq!(
                actual,
                vec![
                    (
                        3,
                        "needle".to_owned(),
                        vec!["a\r".to_owned(), String::new()],
                        vec![String::new(), "needle末".to_owned()]
                    ),
                    (
                        5,
                        "needle末".to_owned(),
                        vec!["needle".to_owned(), String::new()],
                        Vec::new()
                    ),
                ]
            );
        }
    }

    #[test]
    fn search_validates_the_entire_file_before_returning_an_early_match() {
        let fixture = Fixture::new();
        for (name, invalid) in [("nul.txt", 0), ("utf8.txt", 0xff)] {
            let mut data = b"needle\n".to_vec();
            data.extend(vec![b'a'; 64 * 1024]);
            data.push(invalid);
            fs::write(fixture.root.join(name), data).unwrap();
        }
        fs::write(fixture.root.join("valid.txt"), "needle\n").unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        for mode in [
            SearchOutputMode::Content,
            SearchOutputMode::Files,
            SearchOutputMode::Count,
        ] {
            let mut input = search_input("needle");
            input.output_mode = mode;
            input.case_sensitive = true;
            let page = safe.search_text(&input).unwrap();
            assert_eq!(page.scanned_files, 1);
            assert_eq!(page.matches.len(), 1);
            assert!(!page.truncated);
            let path = match &page.matches[0] {
                crate::model::SearchResult::Content(hit) => &hit.path,
                crate::model::SearchResult::File(hit) => &hit.path,
                crate::model::SearchResult::Count(hit) => &hit.path,
            };
            assert_eq!(path, "valid.txt");
        }
    }

    #[test]
    fn streamed_content_resumes_from_the_last_returned_match_at_the_byte_limit() {
        let fixture = Fixture::new();
        let line = format!("needle{}\r\n", "界".repeat(490));
        fs::write(fixture.root.join("text.txt"), line.repeat(240)).unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let mut input = search_input("needle");
        input.limit = crate::model::MAX_SEARCH_RESULTS;
        input.case_sensitive = true;
        input.context_lines = 5;
        let mut seen = Vec::new();
        let mut cursors = HashSet::new();
        let mut finished = false;
        for page_index in 0..10 {
            let page = safe.search_text(&input).unwrap();
            if page_index == 0 {
                assert!(page.truncated);
                assert!(
                    page.matches.len() < input.limit,
                    "byte budget must stop the page first"
                );
            }
            for item in page.matches {
                let crate::model::SearchResult::Content(hit) = item else {
                    panic!("content match");
                };
                assert_eq!(hit.text, line.trim_end_matches("\r\n"));
                assert_eq!(hit.before.unwrap().len(), (hit.line - 1).min(5));
                assert_eq!(hit.after.unwrap().len(), (240 - hit.line).min(5));
                seen.push(hit.line);
            }
            let Some(cursor) = page.next_cursor else {
                finished = true;
                break;
            };
            assert!(cursors.insert(cursor.clone()));
            input.cursor = Some(cursor);
        }
        assert!(finished);
        assert_eq!(seen, (1..=240).collect::<Vec<_>>());
    }

    #[test]
    fn rejects_binary_and_duplicate_aliases() {
        let fixture = Fixture::new();
        fs::write(fixture.root.join("binary.bin"), [0, 1, 2]).unwrap();
        fs::write(fixture.root.join("text.txt"), "hello").unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        assert!(
            safe.read_text_file(&ReadTextInput {
                path: "binary.bin".to_owned(),
                start_line: None,
                end_line: None,
            })
            .is_err()
        );
        assert!(
            safe.read_files(&ReadFilesInput {
                paths: vec!["text.txt".to_owned(), "./text.txt".to_owned()],
                max_total_bytes: 1024,
            })
            .is_err()
        );
    }

    #[test]
    fn fixed_batch_read_pool_preserves_order_and_propagates_file_errors() {
        let fixture = Fixture::new();
        let paths = (0..10)
            .map(|index| {
                let path = format!("batch-{index:02}.txt");
                fs::write(fixture.root.join(&path), index.to_string()).unwrap();
                path
            })
            .collect::<Vec<_>>();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let input = ReadFilesInput {
            paths: paths.clone(),
            max_total_bytes: 1024,
        };
        let result = safe.read_files(&input).unwrap();
        assert_eq!(
            result
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            paths.iter().map(String::as_str).collect::<Vec<_>>()
        );

        fs::write(fixture.root.join(&paths[5]), [0, 1, 2]).unwrap();
        assert!(safe.read_files(&input).is_err());
    }

    #[test]
    fn paginates_and_filters_without_dropping_entries() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("src")).unwrap();
        for index in 0..5 {
            fs::write(
                fixture.root.join(format!("src/page-{index}.ts")),
                index.to_string(),
            )
            .unwrap();
        }
        fs::write(fixture.root.join("src/skip.js"), "skip").unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let mut input = ListProjectFilesInput {
            path: "src".to_owned(),
            recursive: true,
            limit: 2,
            cursor: None,
            include_ignored: false,
            include_globs: vec!["src/**/*.ts".to_owned()],
            exclude_globs: Vec::new(),
        };
        let first = safe.list_project_files(&input).unwrap();
        assert!(first.truncated);
        assert_eq!(first.entries.len(), 2);
        input.cursor = first.next_cursor;
        input.limit = 10;
        let second = safe.list_project_files(&input).unwrap();
        let paths = first
            .entries
            .iter()
            .chain(&second.entries)
            .map(|entry| entry.path.as_str())
            .collect::<HashSet<_>>();
        assert_eq!(paths.len(), 5);
        assert!(paths.iter().all(|path| path.ends_with(".ts")));
    }

    #[test]
    fn listing_stops_after_limit_plus_one_and_binds_cursor_to_filters() {
        let fixture = Fixture::new();
        for index in 0..100 {
            fs::write(
                fixture.root.join(format!("file-{index:03}.txt")),
                index.to_string(),
            )
            .unwrap();
        }
        let safe = SafeFs::open(&fixture.root).unwrap();
        let mut input = ListProjectFilesInput {
            path: ".".to_owned(),
            recursive: true,
            limit: 1,
            cursor: None,
            include_ignored: false,
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
        };
        let first = safe.list_project_files(&input).unwrap();
        assert_eq!(first.entries.len(), 1);
        assert_eq!(first.scanned_entries, 2);
        assert!(first.truncated);

        input.cursor = first.next_cursor.clone();
        input.limit = 10;
        let second = safe.list_project_files(&input).unwrap();
        assert_eq!(second.entries[0].path, "file-001.txt");

        input.include_globs = vec!["**/*.rs".to_owned()];
        assert!(safe.list_project_files(&input).is_err());
    }

    #[test]
    fn listing_preserves_emitted_path_order_across_directory_pages() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("a")).unwrap();
        fs::create_dir(fixture.root.join("a/nested")).unwrap();
        fs::create_dir(fixture.root.join("aa")).unwrap();
        fs::write(fixture.root.join("a.txt"), "file").unwrap();
        fs::write(fixture.root.join("a/nested/file.txt"), "deep").unwrap();
        fs::write(fixture.root.join("a/z.txt"), "nested").unwrap();
        fs::write(fixture.root.join("aa/file.txt"), "sibling").unwrap();
        fs::write(fixture.root.join("b.txt"), "last").unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let mut input = ListProjectFilesInput {
            path: ".".to_owned(),
            recursive: true,
            limit: 1,
            cursor: None,
            include_ignored: false,
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
        };
        let mut paths = Vec::new();
        loop {
            let page = safe.list_project_files(&input).unwrap();
            assert!(
                page.scanned_entries <= 2,
                "only new entries use the scan budget"
            );
            paths.extend(page.entries.into_iter().map(|entry| entry.path));
            let Some(cursor) = page.next_cursor else {
                break;
            };
            input.cursor = Some(cursor);
        }
        assert_eq!(
            paths,
            [
                "a.txt",
                "a/",
                "a/nested/",
                "a/nested/file.txt",
                "a/z.txt",
                "aa/",
                "aa/file.txt",
                "b.txt",
            ]
        );
    }

    #[test]
    fn listing_and_search_resume_after_a_directory_at_the_tree_scan_budget() {
        let fixture = Fixture::new();
        for index in 0..MAX_TREE_ENTRIES - 1 {
            fs::write(fixture.root.join(format!("f{index:05}.txt")), []).unwrap();
        }
        fs::create_dir_all(fixture.root.join("z/nested")).unwrap();
        fs::write(
            fixture.root.join("z/nested/a.txt"),
            "needle\nother\nneedle\n",
        )
        .unwrap();
        fs::write(fixture.root.join("z/tail.txt"), "needle\n").unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let include_globs = vec!["z/**/*.txt".to_owned()];
        let mut listing = ListProjectFilesInput {
            path: ".".to_owned(),
            recursive: true,
            limit: 1,
            cursor: None,
            include_ignored: false,
            include_globs: include_globs.clone(),
            exclude_globs: Vec::new(),
        };
        let first = safe.list_project_files(&listing).unwrap();
        assert!(first.entries.is_empty());
        assert!(first.truncated);
        assert_eq!(first.scanned_entries, MAX_TREE_ENTRIES);
        let cursor = first.next_cursor.unwrap();
        let decoded: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(&cursor).unwrap()).unwrap();
        assert_eq!(decoded["path"], "z/");
        listing.cursor = Some(cursor.clone());
        let second = safe.list_project_files(&listing).unwrap();
        assert_ne!(
            second.next_cursor.as_ref(),
            Some(&cursor),
            "listing cursor stalled"
        );
        assert_eq!(second.entries[0].path, "z/nested/a.txt");
        assert_eq!(second.scanned_entries, 3);
        listing.cursor = second.next_cursor;
        let last = safe.list_project_files(&listing).unwrap();
        assert_eq!(last.entries.len(), 1);
        assert_eq!(last.entries[0].path, "z/tail.txt");
        assert_eq!(last.scanned_entries, 1);
        assert!(!last.truncated);
        assert!(last.next_cursor.is_none());

        for mode in [
            SearchOutputMode::Content,
            SearchOutputMode::Files,
            SearchOutputMode::Count,
        ] {
            let mut input = search_input("needle");
            input.limit = 1;
            input.output_mode = mode;
            input.include_globs = include_globs.clone();
            let mut cursors = HashSet::new();
            let mut matches = Vec::new();
            let mut finished = false;
            for page_index in 0..5 {
                let page = safe.search_text(&input).unwrap();
                if page_index == 0 {
                    assert!(page.matches.is_empty());
                    assert_eq!(page.scanned_entries, MAX_TREE_ENTRIES);
                    let decoded: serde_json::Value = serde_json::from_slice(
                        &URL_SAFE_NO_PAD
                            .decode(page.next_cursor.as_ref().unwrap())
                            .unwrap(),
                    )
                    .unwrap();
                    assert_eq!(decoded["path"], "z/");
                } else {
                    assert!(page.scanned_entries <= 3);
                }
                matches.extend(page.matches.into_iter().map(|value| match value {
                    crate::model::SearchResult::Content(value) => (value.path, value.line),
                    crate::model::SearchResult::File(value) => (value.path, 0),
                    crate::model::SearchResult::Count(value) => (value.path, value.matching_lines),
                }));
                let Some(cursor) = page.next_cursor else {
                    assert!(!page.truncated);
                    finished = true;
                    break;
                };
                assert!(
                    cursors.insert(cursor.clone()),
                    "search cursor stalled: {mode:?}"
                );
                input.cursor = Some(cursor);
            }
            assert!(finished, "search must finish: {mode:?}");
            let expected = match mode {
                SearchOutputMode::Content => vec![
                    ("z/nested/a.txt", 1),
                    ("z/nested/a.txt", 3),
                    ("z/tail.txt", 1),
                ],
                SearchOutputMode::Files => vec![("z/nested/a.txt", 0), ("z/tail.txt", 0)],
                SearchOutputMode::Count => vec![("z/nested/a.txt", 2), ("z/tail.txt", 1)],
            };
            assert_eq!(
                matches
                    .iter()
                    .map(|(path, value)| (path.as_str(), *value))
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn search_scan_budget_skips_completed_subtrees_and_keeps_sibling_prefixes() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.root.join("a/nested")).unwrap();
        fs::create_dir(fixture.root.join("aa")).unwrap();
        fs::write(fixture.root.join("a/nested/file.txt"), "needle\nneedle\n").unwrap();
        fs::write(fixture.root.join("aa/file.txt"), "needle\n").unwrap();
        fs::write(fixture.root.join("b.txt"), "needle\n").unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let mut input = search_input("needle");
        input.limit = 1;
        let mut matches = Vec::new();
        for _ in 0..5 {
            let page = safe.search_text(&input).unwrap();
            for value in page.matches {
                let crate::model::SearchResult::Content(value) = value else {
                    panic!("content result")
                };
                matches.push((value.path, value.line));
            }
            let Some(cursor) = page.next_cursor else {
                assert!(!page.truncated);
                assert_eq!(
                    page.scanned_entries, 1,
                    "completed subtrees are outside this page"
                );
                assert_eq!(
                    matches,
                    [
                        ("a/nested/file.txt".to_owned(), 1),
                        ("a/nested/file.txt".to_owned(), 2),
                        ("aa/file.txt".to_owned(), 1),
                        ("b.txt".to_owned(), 1),
                    ]
                );
                return;
            };
            input.cursor = Some(cursor);
        }
        panic!("search pagination must finish");
    }

    #[test]
    fn searches_literal_regex_context_and_compact_modes() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("src")).unwrap();
        fs::write(
            fixture.root.join("src/events.ts"),
            "event-42\nevent-other\nneedle\nneedle\n",
        )
        .unwrap();
        fs::write(fixture.root.join("src/other.log"), "needle\n").unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();

        let mut regex = search_input(r"^event-\d+$");
        regex.match_mode = MatchMode::Regex;
        regex.case_sensitive = true;
        regex.include_globs = vec!["src/**/*.ts".to_owned()];
        let content = safe.search_text(&regex).unwrap();
        assert_eq!(content.matches.len(), 1);
        let crate::model::SearchResult::Content(first) = &content.matches[0] else {
            panic!("content result")
        };
        assert_eq!((first.path.as_str(), first.line), ("src/events.ts", 1));

        let mut files = search_input("needle");
        files.output_mode = SearchOutputMode::Files;
        files.include_globs = vec!["src/**/*".to_owned()];
        files.exclude_globs = vec!["**/*.log".to_owned()];
        let page = safe.search_text(&files).unwrap();
        assert_eq!(page.matches.len(), 1);
        assert!(matches!(
            &page.matches[0],
            crate::model::SearchResult::File(value) if value.path == "src/events.ts"
        ));

        files.output_mode = SearchOutputMode::Count;
        let page = safe.search_text(&files).unwrap();
        assert!(matches!(
            &page.matches[0],
            crate::model::SearchResult::Count(value)
                if value.path == "src/events.ts" && value.matching_lines == 2
        ));

        let mut contextual = search_input("needle");
        contextual.context_lines = 1;
        contextual.limit = 1;
        contextual.include_globs = vec!["src/**/*.ts".to_owned()];
        let first_page = safe.search_text(&contextual).unwrap();
        assert!(first_page.truncated);
        assert!(first_page.next_cursor.is_some());
        contextual.cursor = first_page.next_cursor;
        let second_page = safe.search_text(&contextual).unwrap();
        let crate::model::SearchResult::Content(second) = &second_page.matches[0] else {
            panic!("content result")
        };
        assert_eq!(second.line, 4);
    }

    #[test]
    fn search_stops_after_a_bounded_read_ahead_and_binds_its_cursor() {
        let fixture = Fixture::new();
        for index in 0..100 {
            fs::write(
                fixture.root.join(format!("file-{index:03}.txt")),
                "needle\n",
            )
            .unwrap();
        }
        let safe = SafeFs::open(&fixture.root).unwrap();
        let mut input = search_input("needle");
        input.case_sensitive = true;
        input.limit = 1;
        let first = safe.search_text(&input).unwrap();
        assert_eq!(first.scanned_files, 1);
        assert!(first.scanned_entries <= search_read_pipeline_width());
        assert!(first.truncated);

        input.cursor = first.next_cursor.clone();
        input.limit = 10;
        let second = safe.search_text(&input).unwrap();
        assert!(!second.matches.is_empty());

        input.query = "changed".to_owned();
        assert!(safe.search_text(&input).is_err());
    }

    #[test]
    fn content_search_resumes_beyond_the_candidate_budget() {
        let fixture = Fixture::new();
        for index in 0..2_100 {
            let content = match index {
                2_050 => "prefix-needle\nunmatched\nprefix-needle\n",
                2_051 | 2_099 => "prefix-needle\n",
                _ => "unmatched\n",
            };
            fs::write(fixture.root.join(format!("f{index:05}.txt")), content).unwrap();
        }
        let safe = SafeFs::open(&fixture.root).unwrap();

        for mode in [MatchMode::Literal, MatchMode::Regex] {
            let mut input = search_input("needle");
            input.case_sensitive = true;
            input.match_mode = mode;
            input.limit = 1;
            let mut cursors = HashSet::new();
            let mut matches = Vec::new();
            let mut finished = false;
            for page_index in 0..6 {
                let page = safe.search_text(&input).unwrap();
                if page_index == 0 {
                    assert!(page.matches.is_empty());
                    assert!(page.truncated);
                }
                for result in page.matches {
                    let crate::model::SearchResult::Content(value) = result else {
                        panic!("content result")
                    };
                    matches.push((value.path, value.line));
                }
                let Some(cursor) = page.next_cursor else {
                    assert!(!page.truncated);
                    finished = true;
                    break;
                };
                assert!(cursors.insert(cursor.clone()), "search cursor repeated");
                input.cursor = Some(cursor);
            }
            assert!(finished, "search pagination must reach the end");
            assert_eq!(
                matches,
                [
                    ("f02050.txt".to_owned(), 1),
                    ("f02050.txt".to_owned(), 3),
                    ("f02051.txt".to_owned(), 1),
                    ("f02099.txt".to_owned(), 1),
                ]
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn content_search_does_not_reopen_files_before_the_cursor() {
        use std::os::windows::fs::OpenOptionsExt;

        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("nested")).unwrap();
        fs::write(fixture.root.join("a.txt"), "needle\n").unwrap();
        fs::write(fixture.root.join("nested/b.txt"), "needle\nneedle\n").unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let mut input = search_input("needle");
        input.limit = 1;
        input.cursor = safe.search_text(&input).unwrap().next_cursor;
        let second = safe.search_text(&input).unwrap();
        assert!(matches!(
            &second.matches[0],
            crate::model::SearchResult::Content(value)
                if value.path == "nested/b.txt" && value.line == 1
        ));
        input.cursor = second.next_cursor;

        let _locked_prefix = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(fixture.root.join("a.txt"))
            .unwrap();
        let third = safe.search_text(&input).unwrap();
        assert!(matches!(
            &third.matches[0],
            crate::model::SearchResult::Content(value)
                if value.path == "nested/b.txt" && value.line == 2
        ));
        input.cursor = third.next_cursor;
        let last = safe.search_text(&input).unwrap();
        assert!(last.matches.is_empty());
        assert!(last.next_cursor.is_none());
        assert!(!last.truncated);
    }

    #[test]
    fn directory_pages_preserve_public_order_and_nested_cursors() {
        let fixture = Fixture::new();
        let mut expected = Vec::new();
        for directory in ["a", "a0", "B", "文", "a/sub"] {
            fs::create_dir_all(fixture.root.join(directory)).unwrap();
            expected.push(format!("{directory}/"));
            let path = format!("{directory}/inside.txt");
            fs::write(fixture.root.join(&path), "needle\n").unwrap();
            expected.push(path);
        }
        for name in ["a.txt", "a-1.txt", "a space.txt", "a_1.txt", "z.txt"] {
            fs::write(fixture.root.join(name), "needle\n").unwrap();
            expected.push(name.to_owned());
        }
        for index in (0..300).rev() {
            let name = format!("f{index:03}.txt");
            fs::write(fixture.root.join(&name), "needle\n").unwrap();
            expected.push(name);
        }
        expected.sort();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let mut input = ListProjectFilesInput {
            path: ".".to_owned(),
            recursive: true,
            limit: 7,
            cursor: None,
            include_ignored: false,
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
        };
        let mut actual = Vec::new();
        let mut cursors = HashSet::new();
        loop {
            let page = safe.list_project_files(&input).unwrap();
            actual.extend(page.entries.into_iter().map(|entry| entry.path));
            let Some(cursor) = page.next_cursor else {
                break;
            };
            assert!(cursors.insert(cursor.clone()));
            input.cursor = Some(cursor);
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn listing_and_search_prune_unmatched_subtrees_without_hiding_directories() {
        let fixture = Fixture::new();
        for directory in ["excluded/nested", "src/nested", "src2"] {
            fs::create_dir_all(fixture.root.join(directory)).unwrap();
        }
        for index in 0..100 {
            fs::write(
                fixture.root.join(format!("excluded/nested/{index:03}.rs")),
                "needle\n",
            )
            .unwrap();
        }
        for path in ["src/keep.rs", "src/nested/keep.rs", "src2/skip.rs"] {
            fs::write(fixture.root.join(path), "needle\n").unwrap();
        }
        let safe = SafeFs::open(&fixture.root).unwrap();
        let mut listing = ListProjectFilesInput {
            path: ".".to_owned(),
            recursive: true,
            limit: 100,
            cursor: None,
            include_ignored: false,
            include_globs: vec!["src/**/*.rs".to_owned()],
            exclude_globs: Vec::new(),
        };
        let page = safe.list_project_files(&listing).unwrap();
        assert_eq!(
            page.entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            ["src/keep.rs", "src/nested/keep.rs"]
        );
        assert_eq!(
            page.scanned_entries, 6,
            "unmatched descendants must not be scanned"
        );
        let mut search = search_input("needle");
        search.include_globs = listing.include_globs.clone();
        let page = safe.search_text(&search).unwrap();
        assert_eq!(page.matches.len(), 2);
        assert_eq!(page.scanned_entries, 6);

        listing.include_globs.clear();
        listing.exclude_globs = vec!["excluded/**".to_owned(), "src2/**".to_owned()];
        let page = safe.list_project_files(&listing).unwrap();
        assert_eq!(page.scanned_entries, 6);
        assert_eq!(
            page.entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            [
                "excluded/",
                "src/",
                "src/keep.rs",
                "src/nested/",
                "src/nested/keep.rs",
                "src2/"
            ]
        );
        search.include_globs.clear();
        search.exclude_globs = listing.exclude_globs;
        let page = safe.search_text(&search).unwrap();
        assert_eq!(page.matches.len(), 2);
        assert_eq!(page.scanned_entries, 6);
    }

    #[test]
    #[cfg(windows)]
    fn reads_lists_and_searches_hard_links_within_the_project() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.root.join("target/debug/deps")).unwrap();
        let original = "target/debug/deps/value.txt";
        let alias = "target/debug/value.txt";
        fs::write(fixture.root.join(original), b"first\r\nLINK_MATCH\n").unwrap();
        fs::hard_link(fixture.root.join(original), fixture.root.join(alias)).unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let first = safe
            .read_text_file(&ReadTextInput {
                path: original.to_owned(),
                start_line: None,
                end_line: None,
            })
            .unwrap();
        let second = safe
            .read_text_file(&ReadTextInput {
                path: alias.to_owned(),
                start_line: None,
                end_line: None,
            })
            .unwrap();
        assert_eq!(first.content, "first\r\nLINK_MATCH\n");
        assert_eq!(first.revision, second.revision);
        let page = safe
            .list_project_files(&ListProjectFilesInput {
                path: ".".to_owned(),
                recursive: true,
                limit: 100,
                cursor: None,
                include_ignored: false,
                include_globs: Vec::new(),
                exclude_globs: Vec::new(),
            })
            .unwrap();
        assert_eq!(
            page.entries
                .iter()
                .filter(|entry| matches!(entry.entry_type, EntryType::File))
                .count(),
            2
        );
        let search = safe.search_text(&search_input("LINK_MATCH")).unwrap();
        assert_eq!(search.matches.len(), 2);
        assert_eq!(safe.inspect_path("target").unwrap().bytes, first.bytes * 2);
    }

    #[test]
    #[cfg(windows)]
    fn hard_link_reads_keep_batch_alias_rules_and_original_image_bytes() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.root.join("aliases")).unwrap();
        let mut paths = Vec::new();
        for index in 0..3 {
            let original = format!("{index}.txt");
            let alias = format!("aliases/{index}.txt");
            fs::write(fixture.root.join(&original), format!("value {index}\n")).unwrap();
            fs::hard_link(fixture.root.join(original), fixture.root.join(&alias)).unwrap();
            paths.push(alias);
        }
        let png = include_bytes!("../tests/fixtures/images/rgb.png");
        fs::write(fixture.root.join("pixel.png"), png).unwrap();
        fs::hard_link(
            fixture.root.join("pixel.png"),
            fixture.root.join("aliases/pixel.png"),
        )
        .unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        // Three jobs exercise the shared worker pool rather than inline batch reads.
        let batch = safe
            .read_files(&ReadFilesInput {
                paths: paths.clone(),
                max_total_bytes: 1024,
            })
            .unwrap();
        for (index, read) in batch.files.iter().enumerate() {
            assert_eq!(read.path, paths[index]);
            assert_eq!(read.content, format!("value {index}\n"));
        }
        assert!(
            safe.read_files(&ReadFilesInput {
                paths: vec!["0.txt".to_owned(), "aliases/0.txt".to_owned()],
                max_total_bytes: 1024,
            })
            .unwrap_err()
            .message()
            .contains("duplicate or aliased")
        );
        let read = safe.read_image("aliases/pixel.png").unwrap();
        assert_eq!(read.data, png);
        assert_eq!(
            read.metadata.revision,
            safe.inspect_image("pixel.png").unwrap().revision
        );
    }

    #[test]
    #[cfg(windows)]
    fn hard_link_authorization_rechecks_external_aliases_and_reserved_namespaces() {
        let fixture = Fixture::new();
        let project = fixture.root.join("project");
        let sibling = fixture.root.join("project-sibling");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&sibling).unwrap();
        fs::write(project.join("value.txt"), b"LINK_MATCH\n").unwrap();
        fs::hard_link(project.join("value.txt"), project.join("alias.txt")).unwrap();
        let safe = SafeFs::open(&project).unwrap();
        assert!(safe.inspect_path("value.txt").is_ok());
        let outside = sibling.join("outside.txt");
        fs::hard_link(project.join("value.txt"), &outside).unwrap();
        assert!(safe.inspect_path("value.txt").is_err());
        assert!(
            safe.read_files(&ReadFilesInput {
                paths: vec!["alias.txt".to_owned()],
                max_total_bytes: 1024
            })
            .is_err()
        );
        let input = ListProjectFilesInput {
            path: ".".to_owned(),
            recursive: true,
            limit: 100,
            cursor: None,
            include_ignored: false,
            include_globs: vec!["*.txt".to_owned()],
            exclude_globs: Vec::new(),
        };
        let page = safe.list_project_files(&input).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert!(
            page.entries
                .iter()
                .all(|entry| matches!(entry.entry_type, EntryType::BlockedLink))
        );
        assert!(
            safe.search_text(&search_input("LINK_MATCH"))
                .unwrap()
                .matches
                .is_empty()
        );
        assert_eq!(fs::read(&outside).unwrap(), b"LINK_MATCH\n");
        fs::remove_file(outside).unwrap();
        assert!(safe.inspect_path("value.txt").is_ok());
        for namespace in [".git", ".godot", ".forgemcp"] {
            fs::create_dir(project.join(namespace)).unwrap();
            let protected = project.join(namespace).join("secret.txt");
            fs::hard_link(project.join("value.txt"), &protected).unwrap();
            assert!(safe.inspect_path("value.txt").is_err(), "{namespace}");
            assert!(
                safe.search_text(&search_input("LINK_MATCH"))
                    .unwrap()
                    .matches
                    .is_empty()
            );
            fs::remove_file(protected).unwrap();
        }
        assert!(safe.inspect_path("value.txt").is_ok());
        fs::create_dir(project.join(".hg")).unwrap();
        fs::hard_link(
            project.join("value.txt"),
            project.join(".hg/ignored-alias.txt"),
        )
        .unwrap();
        let mut search = search_input("LINK_MATCH");
        search.include_globs = vec!["alias.txt".to_owned()];
        assert_eq!(safe.search_text(&search).unwrap().matches.len(), 1);
    }

    #[test]
    #[cfg(windows)]
    fn search_workers_revalidate_hard_links_after_queueing() {
        let fixture = Fixture::new();
        let project = fixture.root.join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("original.txt"), b"LINK_MATCH\n").unwrap();
        fs::hard_link(project.join("original.txt"), project.join("alias.txt")).unwrap();
        let safe = SafeFs::open(&project).unwrap();
        let mut walker = safe
            .start_text_file_search(
                &ListProjectFilesInput {
                    path: ".".to_owned(),
                    recursive: true,
                    limit: 100,
                    cursor: None,
                    include_ignored: false,
                    include_globs: Vec::new(),
                    exclude_globs: Vec::new(),
                },
                Bound::Unbounded,
                &ReadCancellation::default(),
            )
            .unwrap();
        let job = walker.next_job().unwrap().unwrap();
        let outside = fixture.root.join("outside.txt");
        fs::hard_link(project.join("original.txt"), &outside).unwrap();
        let scope = ReadScope::new(&ReadCancellation::default());
        assert!(
            submit_search_read(job, &scope)
                .unwrap()
                .receive()
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read(&outside).unwrap(), b"LINK_MATCH\n");
    }

    #[test]
    fn blocks_hard_links_without_touching_the_outside_sentinel() {
        let fixture = Fixture::new();
        let outside = fixture.root.with_extension("outside-sentinel");
        fs::write(&outside, "outside").unwrap();
        fs::hard_link(&outside, fixture.root.join("hard.txt")).unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        let result = safe.read_text_file(&ReadTextInput {
            path: "hard.txt".to_owned(),
            start_line: None,
            end_line: None,
        });
        assert!(result.is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
        drop(safe);
        fs::remove_file(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn blocks_links_and_hard_links() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let outside = fixture.root.with_extension("sentinel");
        fs::write(&outside, "outside").unwrap();
        symlink(&outside, fixture.root.join("link.txt")).unwrap();
        fs::hard_link(&outside, fixture.root.join("hard.txt")).unwrap();
        let safe = SafeFs::open(&fixture.root).unwrap();
        for path in ["link.txt", "hard.txt"] {
            assert!(
                safe.read_text_file(&ReadTextInput {
                    path: path.to_owned(),
                    start_line: None,
                    end_line: None,
                })
                .is_err()
            );
        }
        drop(safe);
        fs::remove_file(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_root_reached_through_a_linked_ancestor() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let real_parent = fixture.root.join("real-parent");
        let real_root = real_parent.join("project");
        fs::create_dir_all(&real_root).unwrap();
        let alias = fixture.root.join("alias-parent");
        symlink(&real_parent, &alias).unwrap();
        assert!(SafeFs::open(alias.join("project")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn refuses_a_root_reached_through_a_linked_ancestor_when_links_are_available() {
        use std::os::windows::fs::symlink_dir;
        let fixture = Fixture::new();
        let real_parent = fixture.root.join("real-parent");
        let real_root = real_parent.join("project");
        fs::create_dir_all(&real_root).unwrap();
        let alias = fixture.root.join("alias-parent");
        if symlink_dir(&real_parent, &alias).is_ok() {
            assert!(SafeFs::open(alias.join("project")).is_err());
        }
    }
}
