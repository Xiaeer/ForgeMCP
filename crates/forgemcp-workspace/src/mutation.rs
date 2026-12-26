use crate::error::{WorkspaceError, WorkspaceResult};
use crate::image::validate_project_image;
use crate::model::{
    CopyResult, DeleteResult, DirectoryCreateResult, HistorySnapshot, InspectionType,
    MAX_BATCH_FILE_OPERATIONS, MAX_BATCH_MUTATION_BYTES, MAX_BATCH_REPLACEMENT_STEPS,
    MAX_FILE_BYTES, MAX_FILE_EDITS, MAX_HISTORY_BYTES, MAX_HISTORY_ENTRIES, MAX_IMAGE_BYTES,
    MoveResult, PatchMode, PatchResult, SnapshotTree, TextChangeOperation, TextChangeResult,
    WriteResult,
};
use crate::path::ProjectPath;
use crate::safe_fs::{OpenNode, SafeFs, read_open_file};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, OpenOptions};
use forgemcp_platform::{FileIdentity, file_identity, rename_noreplace};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{ErrorKind, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "restore.rs"]
mod restore;
pub use restore::HistoryRestore;

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub struct MutationWithSnapshots<T> {
    result: T,
    after: Vec<HistorySnapshot>,
}

impl<T> MutationWithSnapshots<T> {
    pub fn into_parts(self) -> (T, Vec<HistorySnapshot>) {
        (self.result, self.after)
    }
}

/// A read-only preparation may reject or prove a no-op before history I/O.
pub enum MutationPreparation<T, P> {
    Unchanged(T),
    Ready(P),
}

pub struct TextPatchPlan {
    path: String,
    revision: String,
    updated: String,
    mode: PatchMode,
    replacements: usize,
}

pub struct TextChangesPlan {
    planned: Vec<PlannedChange>,
}

#[derive(Clone)]
struct PlannedChange {
    operation: TextChangeOperation,
    original: HistorySnapshot,
    updated: Option<Vec<u8>>,
}

impl SafeFs {
    pub fn history_state_key(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.root_path.to_string_lossy().as_bytes());
        hex::encode(hasher.finalize())[..24].to_owned()
    }

    pub fn create_directory(&self, input: &str) -> WorkspaceResult<DirectoryCreateResult> {
        if input.is_empty() {
            return Err(WorkspaceError::denied("Directory path must not be empty."));
        }
        self.verify_root_identity()?;
        let path = ProjectPath::parse(input)?;
        if path.segments().is_empty() {
            return Ok(DirectoryCreateResult {
                path: ".".to_owned(),
                created: false,
                revision: self.inspect_path(".")?.revision,
            });
        }
        let mut current = self.root.try_clone().map_err(|error| {
            WorkspaceError::io(
                "Project root could not be opened for directory creation.",
                error,
            )
        })?;
        let mut created = false;
        for segment in path.segments() {
            match current.symlink_metadata(segment) {
                Ok(metadata) => {
                    if metadata.is_symlink() || !metadata.is_dir() {
                        return Err(WorkspaceError::denied(
                            "A directory path component is not a real directory.",
                        ));
                    }
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    current.create_dir(segment).map_err(|error| {
                        WorkspaceError::io("Project directory could not be created.", error)
                    })?;
                    created = true;
                }
                Err(error) => {
                    return Err(WorkspaceError::io(
                        "Project directory component could not be inspected.",
                        error,
                    ));
                }
            }
            current = open_child_directory(&current, segment)?;
        }
        self.verify_root_identity()?;
        Ok(DirectoryCreateResult {
            path: path.portable(),
            created,
            revision: self.inspect_path(input)?.revision,
        })
    }

    pub fn write_text_file(
        &self,
        input: &str,
        content: &str,
        expected_revision: Option<&str>,
    ) -> WorkspaceResult<WriteResult> {
        self.write_text_file_recorded(input, content, expected_revision)
            .map(|mutation| mutation.result)
    }

    pub fn write_text_file_recorded(
        &self,
        input: &str,
        content: &str,
        expected_revision: Option<&str>,
    ) -> WorkspaceResult<MutationWithSnapshots<WriteResult>> {
        let data = content.as_bytes();
        if data.len() > MAX_FILE_BYTES {
            return Err(WorkspaceError::denied(format!(
                "Content exceeds the {MAX_FILE_BYTES}-byte write limit."
            )));
        }
        self.write_file_recorded(input, data, expected_revision, MAX_FILE_BYTES)
    }

    pub fn prepare_text_write(
        &self,
        input: &str,
        content: &str,
        expected_revision: Option<&str>,
        before: &[HistorySnapshot],
    ) -> WorkspaceResult<MutationPreparation<WriteResult, ()>> {
        if content.len() > MAX_FILE_BYTES {
            return Err(WorkspaceError::denied(format!(
                "Content exceeds the {MAX_FILE_BYTES}-byte write limit."
            )));
        }
        let snapshot = history_snapshot_for_path(before, input)?;
        let existing = match &snapshot.tree {
            SnapshotTree::Missing => None,
            SnapshotTree::File(data) if data.len() <= MAX_FILE_BYTES => Some(data.as_slice()),
            _ => {
                return Err(WorkspaceError::denied(
                    "Write target is not a regular file within the write limit.",
                ));
            }
        };
        match (existing, expected_revision) {
            (Some(_), None) => {
                return Err(WorkspaceError::denied(
                    "File already exists; expectedRevision is required to replace it.",
                ));
            }
            (Some(data), Some(expected)) if sha256(data) != expected => {
                return Err(WorkspaceError::denied(
                    "File revision changed; refresh the file before writing.",
                ));
            }
            (None, Some(_)) => {
                return Err(WorkspaceError::denied(
                    "Expected file revision was supplied, but the file no longer exists.",
                ));
            }
            _ => {}
        }
        if existing == Some(content.as_bytes()) {
            Ok(MutationPreparation::Unchanged(WriteResult {
                path: snapshot.path.clone(),
                bytes: content.len(),
                created: false,
                revision: sha256(content.as_bytes()),
            }))
        } else {
            Ok(MutationPreparation::Ready(()))
        }
    }

    /// Check the destination before a potentially slow network download.
    /// The eventual write repeats these checks while holding the mutation gate.
    pub fn preflight_image_write(
        &self,
        input: &str,
        expected_revision: Option<&str>,
    ) -> WorkspaceResult<()> {
        self.verify_root_identity()?;
        let path = ProjectPath::parse(input)?;
        let (parent_path, leaf) = path.parent_and_leaf()?;
        let extension = leaf
            .rsplit_once('.')
            .map(|(_, extension)| extension.to_ascii_lowercase());
        if !matches!(
            extension.as_deref(),
            Some("png" | "jpg" | "jpeg" | "webp" | "gif")
        ) {
            return Err(WorkspaceError::denied(
                "Image extension must be .png, .jpg, .jpeg, .webp, or .gif.",
            ));
        }
        let parent = self.open_directory_unverified(&parent_path)?;
        let existing = read_optional_file(self, &parent, leaf, MAX_IMAGE_BYTES)?;
        match (&existing, expected_revision) {
            (Some(_), None) => {
                return Err(WorkspaceError::denied(
                    "File already exists; expectedRevision is required to replace it.",
                ));
            }
            (Some(current), Some(expected)) if sha256(current) != expected => {
                return Err(WorkspaceError::denied(
                    "File revision changed; refresh the file before writing.",
                ));
            }
            (None, Some(_)) => {
                return Err(WorkspaceError::denied(
                    "Expected file revision was supplied, but the file no longer exists.",
                ));
            }
            _ => {}
        }
        self.verify_root_identity()
    }

    pub fn write_image_file(
        &self,
        input: &str,
        data: &[u8],
        expected_revision: Option<&str>,
    ) -> WorkspaceResult<WriteResult> {
        self.write_image_file_recorded(input, data, expected_revision)
            .map(|mutation| mutation.result)
    }

    pub fn write_image_file_recorded(
        &self,
        input: &str,
        data: &[u8],
        expected_revision: Option<&str>,
    ) -> WorkspaceResult<MutationWithSnapshots<WriteResult>> {
        let path = ProjectPath::parse(input)?;
        validate_project_image(&path.portable(), data)?;
        self.write_file_recorded(input, data, expected_revision, MAX_IMAGE_BYTES)
    }

    fn write_file_recorded(
        &self,
        input: &str,
        data: &[u8],
        expected_revision: Option<&str>,
        max_bytes: usize,
    ) -> WorkspaceResult<MutationWithSnapshots<WriteResult>> {
        self.verify_root_identity()?;
        if data.is_empty() && max_bytes == MAX_IMAGE_BYTES {
            return Err(WorkspaceError::denied("Binary content must not be empty."));
        }
        if data.len() > max_bytes {
            return Err(WorkspaceError::denied(
                "Content exceeds the configured write limit.",
            ));
        }
        let path = ProjectPath::parse(input)?;
        let (parent_path, leaf) = path.parent_and_leaf()?;
        let parent = self.open_directory_unverified(&parent_path)?;
        let existing = read_optional_file(self, &parent, leaf, max_bytes)?;
        match (&existing, expected_revision) {
            (Some(_), None) => {
                return Err(WorkspaceError::denied(
                    "File already exists; expectedRevision is required to replace it.",
                ));
            }
            (Some(current), Some(expected)) if sha256(current) != expected => {
                return Err(WorkspaceError::denied(
                    "File revision changed; refresh the file before writing.",
                ));
            }
            (None, Some(_)) => {
                return Err(WorkspaceError::denied(
                    "Expected file revision was supplied, but the file no longer exists.",
                ));
            }
            _ => {}
        }

        let created = existing.is_none();
        // A no-op must also preserve the inode and its other project aliases.
        if existing.as_deref() != Some(data) {
            atomic_install(
                self,
                &parent,
                leaf,
                data,
                expected_revision.map(|revision| (&parent_path, revision)),
            )?;
        }
        let installed = read_required_file(self, &parent, leaf, max_bytes)?;
        let revision = sha256(&installed);
        if revision != sha256(data) {
            return Err(WorkspaceError::denied(
                "Replacement file changed before write verification completed.",
            ));
        }
        self.verify_root_identity()?;
        let path = path.portable();
        Ok(MutationWithSnapshots {
            result: WriteResult {
                path: path.clone(),
                bytes: data.len(),
                created,
                revision,
            },
            after: vec![history_snapshot(path, SnapshotTree::File(installed))],
        })
    }

    pub fn patch_text_file(
        &self,
        input: &str,
        expected_revision: &str,
        old: Option<(&str, &str, usize)>,
        lines: Option<(usize, usize, &str)>,
    ) -> WorkspaceResult<PatchResult> {
        let current = self.read_text_file(&crate::model::ReadTextInput {
            path: input.to_owned(),
            start_line: None,
            end_line: None,
        })?;
        self.patch_text_file_from_current(
            input,
            &current.content,
            &current.revision,
            expected_revision,
            old,
            lines,
        )
        .map(|mutation| mutation.result)
    }

    pub fn patch_text_file_recorded(
        &self,
        input: &str,
        expected_revision: &str,
        old: Option<(&str, &str, usize)>,
        lines: Option<(usize, usize, &str)>,
        before: &[HistorySnapshot],
    ) -> WorkspaceResult<MutationWithSnapshots<PatchResult>> {
        let snapshot = history_snapshot_for_path(before, input)?;
        let SnapshotTree::File(data) = &snapshot.tree else {
            return Err(WorkspaceError::denied(
                "Patch target is not a regular text file.",
            ));
        };
        let current = std::str::from_utf8(data)
            .map_err(|_| WorkspaceError::denied("Patch target is not valid UTF-8 text."))?;
        let current_revision = sha256(data);
        self.patch_text_file_from_current(
            input,
            current,
            &current_revision,
            expected_revision,
            old,
            lines,
        )
    }

    fn patch_text_file_from_current(
        &self,
        input: &str,
        current: &str,
        current_revision: &str,
        expected_revision: &str,
        old: Option<(&str, &str, usize)>,
        lines: Option<(usize, usize, &str)>,
    ) -> WorkspaceResult<MutationWithSnapshots<PatchResult>> {
        let (updated, mode, replacements) =
            self.prepare_patch_text(current, current_revision, expected_revision, old, lines)?;
        self.apply_text_patch_plan(TextPatchPlan {
            path: input.to_owned(),
            revision: current_revision.to_owned(),
            updated,
            mode,
            replacements,
        })
    }

    pub fn prepare_text_patch(
        &self,
        input: &str,
        expected_revision: &str,
        old: Option<(&str, &str, usize)>,
        lines: Option<(usize, usize, &str)>,
        before: &[HistorySnapshot],
    ) -> WorkspaceResult<MutationPreparation<PatchResult, TextPatchPlan>> {
        let snapshot = history_snapshot_for_path(before, input)?;
        let SnapshotTree::File(data) = &snapshot.tree else {
            return Err(WorkspaceError::denied(
                "Patch target is not a regular text file.",
            ));
        };
        let current = std::str::from_utf8(data)
            .map_err(|_| WorkspaceError::denied("Patch target is not valid UTF-8 text."))?;
        let revision = sha256(data);
        let (updated, mode, replacements) =
            self.prepare_patch_text(current, &revision, expected_revision, old, lines)?;
        if updated == current {
            Ok(MutationPreparation::Unchanged(PatchResult {
                path: snapshot.path.clone(),
                mode,
                replacements,
                bytes: data.len(),
                revision,
            }))
        } else {
            Ok(MutationPreparation::Ready(TextPatchPlan {
                path: snapshot.path.clone(),
                revision,
                updated,
                mode,
                replacements,
            }))
        }
    }

    fn prepare_patch_text(
        &self,
        current: &str,
        current_revision: &str,
        expected_revision: &str,
        old: Option<(&str, &str, usize)>,
        lines: Option<(usize, usize, &str)>,
    ) -> WorkspaceResult<(String, PatchMode, usize)> {
        if old.is_some() == lines.is_some() {
            return Err(WorkspaceError::denied(
                "Provide exactly one patch mode: old/new or startLine/endLine/content.",
            ));
        }
        if current_revision != expected_revision {
            return Err(WorkspaceError::denied(
                "File revision changed; refresh the file before patching.",
            ));
        }
        let (updated, mode, replacements) = if let Some((old, replacement, expected)) = old {
            if old.is_empty() || expected == 0 || expected > 100 {
                return Err(WorkspaceError::denied(
                    "Exact-text patches require non-empty old text and 1 through 100 occurrences.",
                ));
            }
            let occurrences = current.matches(old).count();
            if occurrences != expected {
                return Err(WorkspaceError::denied(format!(
                    "Expected {expected} occurrence(s) of old text, found {occurrences}; file was not changed."
                )));
            }
            (
                replace_text_checked(current, old, replacement, occurrences, MAX_FILE_BYTES)?,
                PatchMode::Replace,
                occurrences,
            )
        } else if let Some((start, end, inserted)) = lines {
            if start == 0 || end < start {
                return Err(WorkspaceError::denied(
                    "Line ranges are 1-based and endLine must be at least startLine.",
                ));
            }
            let mut starts = vec![0usize];
            for (index, byte) in current.bytes().enumerate() {
                if byte == b'\n' {
                    starts.push(index + 1);
                }
            }
            let trailing = current.ends_with('\n');
            let count = starts.len() - usize::from(trailing);
            if end > count {
                return Err(WorkspaceError::denied(format!(
                    "Line range exceeds the file's {count} line(s)."
                )));
            }
            let start_offset = starts[start - 1];
            let end_offset = if end < count {
                starts[end]
            } else {
                current.len()
            };
            let newline = if current.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            let append_newline = !inserted.is_empty()
                && (end_offset < current.len() || (end == count && trailing))
                && !inserted.ends_with('\n');
            let insertion_bytes = inserted
                .len()
                .checked_add(if append_newline { newline.len() } else { 0 })
                .ok_or_else(|| WorkspaceError::denied("Patch byte count overflowed."))?;
            let result_bytes = checked_patch_bytes(
                current.len(),
                end_offset - start_offset,
                insertion_bytes,
                1,
                MAX_FILE_BYTES,
            )?;
            let mut value = String::with_capacity(result_bytes);
            value.push_str(&current[..start_offset]);
            value.push_str(inserted);
            if append_newline {
                value.push_str(newline);
            }
            value.push_str(&current[end_offset..]);
            (value, PatchMode::Lines, end - start + 1)
        } else {
            return Err(WorkspaceError::denied(
                "Provide exactly one patch mode: old/new or startLine/endLine/content.",
            ));
        };
        if updated.len() > MAX_FILE_BYTES {
            return Err(WorkspaceError::denied(format!(
                "Content exceeds the {MAX_FILE_BYTES}-byte write limit."
            )));
        }
        Ok((updated, mode, replacements))
    }

    pub fn apply_text_patch_plan(
        &self,
        plan: TextPatchPlan,
    ) -> WorkspaceResult<MutationWithSnapshots<PatchResult>> {
        let MutationWithSnapshots {
            result: written,
            after,
        } = self.write_text_file_recorded(&plan.path, &plan.updated, Some(&plan.revision))?;
        Ok(MutationWithSnapshots {
            result: PatchResult {
                path: written.path,
                mode: plan.mode,
                replacements: plan.replacements,
                bytes: written.bytes,
                revision: written.revision,
            },
            after,
        })
    }

    pub fn delete_path(
        &self,
        input: &str,
        recursive: bool,
        expected_revision: &str,
    ) -> WorkspaceResult<DeleteResult> {
        self.verify_root_identity()?;
        let path = ProjectPath::parse(input)?;
        let (parent_path, leaf) = path.parent_and_leaf()?;
        let inspection = self.inspect_path(input)?;
        if inspection.revision != expected_revision {
            return Err(WorkspaceError::denied(
                "Path revision changed; refresh it before deleting.",
            ));
        }
        if matches!(inspection.path_type, InspectionType::Directory) && !recursive {
            let directory = match self.open_node(&path)? {
                OpenNode::Directory(directory) => directory,
                OpenNode::File(_) => unreachable!(),
            };
            if directory
                .entries()
                .map_err(|error| {
                    WorkspaceError::io("Project directory could not be inspected.", error)
                })?
                .next()
                .is_some()
            {
                return Err(WorkspaceError::denied(
                    "Directory is not empty; recursive=true is required.",
                ));
            }
        }
        // Re-capture immediately before quarantine so a concurrent IDE edit is
        // never silently removed.
        if self.inspect_path(input)?.revision != expected_revision {
            return Err(WorkspaceError::denied(
                "Path revision changed immediately before deleting.",
            ));
        }
        let parent = self.open_directory_unverified(&parent_path)?;
        let quarantine = temporary_name(".forgemcp-delete");
        parent.rename(leaf, &parent, &quarantine).map_err(|error| {
            WorkspaceError::io("Project path could not be quarantined for deletion.", error)
        })?;
        let removal = remove_entry(&parent, &quarantine, inspection.path_type);
        if let Err(error) = removal {
            let _ = parent.rename(&quarantine, &parent, leaf);
            return Err(error);
        }
        self.verify_root_identity()?;
        Ok(DeleteResult {
            path: path.portable(),
            path_type: inspection.path_type,
            recursive: matches!(inspection.path_type, InspectionType::Directory) && recursive,
        })
    }

    pub fn move_path(
        &self,
        from: &str,
        to: &str,
        expected_source_revision: &str,
        expected_target_revision: Option<&str>,
    ) -> WorkspaceResult<MoveResult> {
        let source = ProjectPath::parse(from)?;
        let target = ProjectPath::parse(to)?;
        reject_same_or_descendant(&source, &target)?;
        let source_inspection = self.inspect_path(from)?;
        if source_inspection.revision != expected_source_revision {
            return Err(WorkspaceError::denied(
                "Source revision changed; refresh it before moving.",
            ));
        }
        let target_inspection = optional_inspection(self, to)?;
        validate_target(
            &target_inspection,
            expected_target_revision,
            source_inspection.path_type,
        )?;
        validate_empty_directory_target(self, &target, target_inspection.as_ref())?;
        if self.inspect_path(from)?.revision != expected_source_revision {
            return Err(WorkspaceError::denied(
                "Source revision changed immediately before moving.",
            ));
        }
        let (source_parent_path, source_leaf) = source.parent_and_leaf()?;
        let (target_parent_path, target_leaf) = target.parent_and_leaf()?;
        let source_parent = self.open_directory_unverified(&source_parent_path)?;
        let target_parent = self.open_directory_unverified(&target_parent_path)?;
        let quarantine = target_inspection
            .as_ref()
            .map(|_| temporary_name(".forgemcp-previous"));
        if let Some(name) = &quarantine {
            target_parent
                .rename(target_leaf, &target_parent, name)
                .map_err(|error| {
                    WorkspaceError::io("Move destination could not be quarantined.", error)
                })?;
        }
        if let Err(error) = source_parent.rename(source_leaf, &target_parent, target_leaf) {
            if let Some(name) = &quarantine {
                let _ = target_parent.rename(name, &target_parent, target_leaf);
            }
            return Err(WorkspaceError::io(
                "Project path could not be moved atomically; cross-device moves are blocked.",
                error,
            ));
        }
        if let (Some(name), Some(previous)) = (&quarantine, &target_inspection)
            && let Err(cleanup_error) = remove_entry(&target_parent, name, previous.path_type)
        {
            let _ = target_parent.rename(target_leaf, &source_parent, source_leaf);
            let _ = target_parent.rename(name, &target_parent, target_leaf);
            return Err(cleanup_error);
        }
        self.verify_root_identity()?;
        Ok(MoveResult {
            from: source.portable(),
            to: target.portable(),
            path_type: source_inspection.path_type,
            overwritten: target_inspection.is_some(),
            revision: self.inspect_path(to)?.revision,
        })
    }

    pub fn copy_path(
        &self,
        from: &str,
        to: &str,
        recursive: bool,
        expected_source_revision: &str,
        expected_target_revision: Option<&str>,
    ) -> WorkspaceResult<CopyResult> {
        let source = ProjectPath::parse(from)?;
        let target = ProjectPath::parse(to)?;
        reject_same_or_descendant(&source, &target)?;
        let source_inspection = self.inspect_path(from)?;
        if source_inspection.revision != expected_source_revision {
            return Err(WorkspaceError::denied(
                "Source revision changed; refresh it before copying.",
            ));
        }
        if matches!(source_inspection.path_type, InspectionType::Directory) && !recursive {
            return Err(WorkspaceError::denied(
                "Copying a directory requires recursive=true.",
            ));
        }
        let target_inspection = optional_inspection(self, to)?;
        validate_target(
            &target_inspection,
            expected_target_revision,
            source_inspection.path_type,
        )?;
        validate_empty_directory_target(self, &target, target_inspection.as_ref())?;
        let snapshot = self
            .capture_history_snapshots(&[from.to_owned()])?
            .remove(0);
        if snapshot.fingerprint != history_fingerprint_for_inspection(self, from)? {
            return Err(WorkspaceError::denied(
                "Copy source changed while it was captured.",
            ));
        }
        let (target_parent_path, target_leaf) = target.parent_and_leaf()?;
        let target_parent = self.open_directory_unverified(&target_parent_path)?;
        let staging = temporary_name(".forge-copy");
        let mut staging_owned = false;
        let result = (|| {
            install_copy_staging(
                self,
                &target_parent,
                &staging,
                &snapshot.tree,
                &mut staging_owned,
            )?;
            #[cfg(test)]
            copy_checkpoint(CopyCheckpoint::Staged);

            // Finish source validation before changing the destination. A later
            // source edit must not authorize deleting whatever is now at `to`.
            if self.inspect_path(from)?.revision != expected_source_revision {
                return Err(WorkspaceError::denied(
                    "Copy source revision changed while it was copied.",
                ));
            }
            self.verify_root_identity()?;

            let quarantine = target_inspection
                .as_ref()
                .map(|_| temporary_name(".forgemcp-previous"));
            let mut previous_file = None;
            if let (Some(name), Some(previous)) = (&quarantine, &target_inspection) {
                rename_copy_entry(&target_parent, target_leaf, name).map_err(|error| {
                    WorkspaceError::io("Copy destination could not be quarantined.", error)
                })?;
                #[cfg(test)]
                copy_checkpoint(CopyCheckpoint::Quarantined);
                previous_file = match verify_copy_destination(
                    self,
                    &target_parent,
                    name,
                    previous.path_type,
                    &previous.revision,
                ) {
                    Ok(guard) => guard,
                    Err(error) => {
                        return Err(restore_copy_destination(
                            &target_parent,
                            &target_parent_path,
                            target_leaf,
                            name,
                            error,
                        ));
                    }
                };
            }
            #[cfg(test)]
            copy_checkpoint(CopyCheckpoint::Validated);
            if let Err(error) = rename_copy_entry(&target_parent, &staging, target_leaf) {
                let error = WorkspaceError::io(
                    "Copy destination appeared or the copied path could not be installed.",
                    error,
                );
                return Err(match &quarantine {
                    Some(name) => restore_copy_destination(
                        &target_parent,
                        &target_parent_path,
                        target_leaf,
                        name,
                        error,
                    ),
                    None => error,
                });
            }
            staging_owned = false;
            #[cfg(test)]
            copy_checkpoint(CopyCheckpoint::Published);

            if let (Some(name), Some(previous)) = (&quarantine, &target_inspection) {
                // Only an empty directory was authorized for replacement.
                // remove_dir is atomic with respect to a late child creation;
                // recursive cleanup would destroy that independent edit.
                let cleanup = match previous.path_type {
                    InspectionType::Directory => target_parent.remove_dir(name),
                    InspectionType::File => target_parent.remove_file(name),
                };
                if let Err(error) = cleanup {
                    return Err(WorkspaceError::denied(format!(
                        "Copy was installed, but the previous destination was preserved at {} because it could not be safely removed: {error}",
                        copy_relative_path(&target_parent_path, name),
                    )));
                }
            }
            // On Windows this guard excludes writers to the old file until
            // its last namespace entry has been removed.
            drop(previous_file);
            Ok(CopyResult {
                from: source.portable(),
                to: target.portable(),
                path_type: source_inspection.path_type,
                overwritten: target_inspection.is_some(),
                recursive: matches!(source_inspection.path_type, InspectionType::Directory),
                revision: self.inspect_path(to)?.revision,
            })
        })();
        if staging_owned
            && let Err(error) = remove_tree_best_effort(&target_parent, &staging, &snapshot.tree)
            && error.kind() != ErrorKind::NotFound
        {
            return Err(WorkspaceError::denied(format!(
                "{} Copy staging was preserved at {} because cleanup failed: {error}",
                result
                    .as_ref()
                    .err()
                    .map_or("Copy failed.", WorkspaceError::message),
                copy_relative_path(&target_parent_path, &staging),
            )));
        }
        result
    }

    pub fn apply_text_changes(
        &self,
        operations: &[TextChangeOperation],
    ) -> WorkspaceResult<Vec<TextChangeResult>> {
        self.apply_text_changes_internal(operations, None)
            .map(|mutation| mutation.result)
    }

    pub fn apply_text_changes_recorded(
        &self,
        operations: &[TextChangeOperation],
        before: &[HistorySnapshot],
    ) -> WorkspaceResult<MutationWithSnapshots<Vec<TextChangeResult>>> {
        self.apply_text_changes_internal(operations, Some(before))
    }

    fn apply_text_changes_internal(
        &self,
        operations: &[TextChangeOperation],
        before: Option<&[HistorySnapshot]>,
    ) -> WorkspaceResult<MutationWithSnapshots<Vec<TextChangeResult>>> {
        let plan = self.plan_text_changes(operations, before)?;
        self.apply_text_changes_plan(plan, before)
    }

    pub fn prepare_text_changes(
        &self,
        operations: &[TextChangeOperation],
        before: &[HistorySnapshot],
    ) -> WorkspaceResult<MutationPreparation<Vec<TextChangeResult>, TextChangesPlan>> {
        let plan = self.plan_text_changes(operations, Some(before))?;
        if plan.planned.iter().all(|item| matches!((&item.original.tree, &item.updated), (SnapshotTree::File(original), Some(updated)) if original == updated)) {
            Ok(MutationPreparation::Unchanged(plan.planned.iter().map(|item| {
                let data = item.updated.as_ref().expect("verified unchanged text");
                TextChangeResult {
                    operation_type: item.operation.operation_type().to_owned(),
                    path: ProjectPath::parse(item.operation.path()).expect("validated operation path").portable(),
                    revision: Some(sha256(data)), bytes: Some(data.len()),
                }
            }).collect()))
        } else {
            Ok(MutationPreparation::Ready(plan))
        }
    }

    fn plan_text_changes(
        &self,
        operations: &[TextChangeOperation],
        before: Option<&[HistorySnapshot]>,
    ) -> WorkspaceResult<TextChangesPlan> {
        if operations.is_empty() || operations.len() > MAX_BATCH_FILE_OPERATIONS {
            return Err(WorkspaceError::denied(
                "Batch changes require 1 through 50 file operations.",
            ));
        }
        let mut replacement_steps = 0usize;
        for operation in operations {
            let steps = match operation {
                TextChangeOperation::Patch { .. } => 1,
                TextChangeOperation::Edit { edits, .. } => {
                    if edits.is_empty() || edits.len() > MAX_FILE_EDITS {
                        return Err(WorkspaceError::denied(
                            "Batch edit requires 1 through 100 edits per file.",
                        ));
                    }
                    edits.len()
                }
                _ => 0,
            };
            replacement_steps = replacement_steps.checked_add(steps).ok_or_else(|| {
                WorkspaceError::denied("Batch replacement step count overflowed.")
            })?;
            if replacement_steps > MAX_BATCH_REPLACEMENT_STEPS {
                return Err(WorkspaceError::denied(
                    "Batch changes permit at most 100 replacement steps.",
                ));
            }
        }
        let mut seen = HashSet::new();
        let mut mutation_bytes = 0usize;
        let mut planned = Vec::with_capacity(operations.len());
        for (operation_index, operation) in operations.iter().enumerate() {
            let remaining_bytes = MAX_BATCH_MUTATION_BYTES
                .checked_sub(mutation_bytes)
                .ok_or_else(|| WorkspaceError::denied("Batch byte count overflowed."))?;
            let canonical = ProjectPath::parse(operation.path())?.portable();
            let identity = if cfg!(windows) {
                canonical.to_ascii_lowercase()
            } else {
                canonical.clone()
            };
            if !seen.insert(identity) {
                return Err(WorkspaceError::denied(
                    "Batch changes may reference each path only once.",
                ));
            }
            let original = if let Some(before) = before {
                history_snapshot_for_path(before, operation.path())?.clone()
            } else {
                self.capture_history_snapshots(&[operation.path().to_owned()])?
                    .remove(0)
            };
            let current_text = match &original.tree {
                SnapshotTree::Missing => None,
                SnapshotTree::File(data) => Some(std::str::from_utf8(data).map_err(|_| {
                    WorkspaceError::denied("Batch operations require UTF-8 text files.")
                })?),
                SnapshotTree::Directory(_) => {
                    return Err(WorkspaceError::denied(
                        "Batch operations accept only text files.",
                    ));
                }
            };
            let updated = match operation {
                TextChangeOperation::Write {
                    content,
                    expected_revision,
                    ..
                } => {
                    validate_optional_text_revision(current_text, expected_revision.as_deref())?;
                    checked_patch_bytes(
                        0,
                        0,
                        content.len(),
                        1,
                        MAX_FILE_BYTES.min(remaining_bytes),
                    )?;
                    Some(content.as_bytes().to_vec())
                }
                TextChangeOperation::Patch {
                    old,
                    replacement,
                    expected_occurrences,
                    expected_revision,
                    ..
                } => {
                    let current = current_text.ok_or_else(|| {
                        WorkspaceError::denied("Batch patch target does not exist.")
                    })?;
                    if sha256(current.as_bytes()) != *expected_revision {
                        return Err(WorkspaceError::denied("Batch patch revision mismatch."));
                    }
                    let expected = expected_occurrences.unwrap_or(1);
                    let occurrences = current.matches(old).count();
                    if old.is_empty() || expected == 0 || expected > 100 || occurrences != expected
                    {
                        return Err(WorkspaceError::denied(
                            "Batch patch occurrence count mismatch.",
                        ));
                    }
                    Some(
                        replace_text_checked(
                            current,
                            old,
                            replacement,
                            occurrences,
                            MAX_FILE_BYTES.min(remaining_bytes),
                        )?
                        .into_bytes(),
                    )
                }
                TextChangeOperation::Edit {
                    expected_revision,
                    edits,
                    ..
                } => {
                    let original_text = current_text.ok_or_else(|| {
                        WorkspaceError::denied("Batch edit target does not exist.")
                    })?;
                    if sha256(original_text.as_bytes()) != *expected_revision {
                        return Err(WorkspaceError::denied("Batch edit revision mismatch."));
                    }
                    let mut updated = None::<String>;
                    for (edit_index, edit) in edits.iter().enumerate() {
                        let current = updated.as_deref().unwrap_or(original_text);
                        let location = format!(
                            "Batch operation {}, path '{}', edit {}",
                            operation_index + 1,
                            canonical,
                            edit_index + 1,
                        );
                        let expected = edit.expected_occurrences.unwrap_or(1);
                        if edit.old.is_empty() || !(1..=100).contains(&expected) {
                            return Err(WorkspaceError::denied(format!(
                                "{location}: old text must be non-empty and expectedOccurrences must be 1 through 100."
                            )));
                        }
                        let occurrences = current.matches(edit.old.as_str()).count();
                        if occurrences != expected {
                            return Err(WorkspaceError::denied(format!(
                                "{location}: expected {expected} occurrence(s), found {occurrences}."
                            )));
                        }
                        let limit = if edit_index + 1 == edits.len() {
                            MAX_FILE_BYTES.min(remaining_bytes)
                        } else {
                            MAX_FILE_BYTES
                        };
                        updated = Some(
                            replace_text_checked(
                                current,
                                &edit.old,
                                &edit.replacement,
                                occurrences,
                                limit,
                            )
                            .map_err(|error| {
                                WorkspaceError::denied(format!("{location}: {}", error.message()))
                            })?,
                        );
                    }
                    Some(updated.expect("validated non-empty edits").into_bytes())
                }
                TextChangeOperation::Delete {
                    expected_revision, ..
                } => {
                    let current = current_text.ok_or_else(|| {
                        WorkspaceError::denied("Batch delete target does not exist.")
                    })?;
                    if sha256(current.as_bytes()) != *expected_revision {
                        return Err(WorkspaceError::denied("Batch delete revision mismatch."));
                    }
                    None
                }
            };
            if let Some(data) = &updated {
                if data.len() > MAX_FILE_BYTES {
                    return Err(WorkspaceError::denied(
                        "Batch content exceeds the file limit.",
                    ));
                }
                mutation_bytes = mutation_bytes
                    .checked_add(data.len())
                    .ok_or_else(|| WorkspaceError::denied("Batch byte count overflowed."))?;
                if mutation_bytes > MAX_BATCH_MUTATION_BYTES {
                    return Err(WorkspaceError::denied(
                        "Batch change content exceeds the total mutation limit.",
                    ));
                }
            }
            planned.push(PlannedChange {
                operation: operation.clone(),
                original,
                updated,
            });
        }

        Ok(TextChangesPlan { planned })
    }

    pub fn apply_text_changes_plan(
        &self,
        plan: TextChangesPlan,
        before: Option<&[HistorySnapshot]>,
    ) -> WorkspaceResult<MutationWithSnapshots<Vec<TextChangeResult>>> {
        let planned = plan.planned;
        let mut applied: Vec<(usize, String)> = Vec::new();
        let mut results = Vec::with_capacity(planned.len());
        let mut after = Vec::with_capacity(planned.len());
        for (index, item) in planned.iter().enumerate() {
            let attempted: WorkspaceResult<TextChangeResult> = (|| -> WorkspaceResult<_> {
                Ok(match (&item.operation, &item.updated) {
                    (TextChangeOperation::Write { path, .. }, Some(data))
                    | (TextChangeOperation::Patch { path, .. }, Some(data))
                    | (TextChangeOperation::Edit { path, .. }, Some(data)) => {
                        let existing = matches!(item.original.tree, SnapshotTree::File(_));
                        let expected = if existing {
                            Some(sha256_snapshot_file(&item.original)?)
                        } else {
                            None
                        };
                        let text = std::str::from_utf8(data)
                            .map_err(|_| WorkspaceError::denied("Batch content is not UTF-8."))?;
                        let written = self.write_text_file(path, text, expected.as_deref())?;
                        TextChangeResult {
                            operation_type: item.operation.operation_type().to_owned(),
                            path: written.path,
                            revision: Some(written.revision),
                            bytes: Some(written.bytes),
                        }
                    }
                    (
                        TextChangeOperation::Delete {
                            path,
                            expected_revision,
                        },
                        None,
                    ) => {
                        let deleted = self.delete_path(path, false, expected_revision)?;
                        TextChangeResult {
                            operation_type: "delete".to_owned(),
                            path: deleted.path,
                            revision: None,
                            bytes: None,
                        }
                    }
                    _ => unreachable!(),
                })
            })();
            let result = match attempted {
                Ok(result) => result,
                Err(error) => {
                    let mut restore_errors = Vec::new();
                    for (applied_index, expected_current) in applied.iter().rev() {
                        if let Err(restore_error) = self.restore_history_snapshot(
                            &planned[*applied_index].original,
                            expected_current,
                        ) {
                            restore_errors.push(restore_error.to_string());
                        }
                    }
                    if restore_errors.is_empty() {
                        return Err(error);
                    }
                    return Err(WorkspaceError::denied(format!(
                        "Batch change failed and compensating restore was incomplete: {}",
                        restore_errors.join("; ")
                    )));
                }
            };
            let current = self
                .capture_history_snapshots(&[item.operation.path().to_owned()])?
                .remove(0);
            applied.push((index, current.fingerprint.clone()));
            after.push(current);
            results.push(result);
        }
        if let Some(before) = before {
            after = before
                .iter()
                .map(|expected| {
                    after
                        .iter()
                        .find(|candidate| candidate.path == expected.path)
                        .cloned()
                        .ok_or_else(|| {
                            WorkspaceError::denied(
                                "Batch mutation snapshots do not match the history boundaries.",
                            )
                        })
                })
                .collect::<WorkspaceResult<Vec<_>>>()?;
        }
        Ok(MutationWithSnapshots {
            result: results,
            after,
        })
    }

    pub fn normalized_history_boundaries(&self, inputs: &[String]) -> WorkspaceResult<Vec<String>> {
        self.verify_root_identity()?;
        let mut boundaries = Vec::new();
        for input in inputs {
            let path = ProjectPath::parse(input)?;
            if path.segments().is_empty() {
                return Err(WorkspaceError::denied(
                    "The project root cannot be captured as one change boundary.",
                ));
            }
            let mut current = self
                .root
                .try_clone()
                .map_err(|error| WorkspaceError::io("Project root could not be opened.", error))?;
            let mut selected = Vec::new();
            for segment in path.segments() {
                selected.push(segment.clone());
                match current.symlink_metadata(segment) {
                    Ok(metadata) if metadata.is_symlink() => {
                        return Err(WorkspaceError::denied(
                            "History capture refuses links and junctions.",
                        ));
                    }
                    Ok(metadata) if metadata.is_dir() => {
                        current = open_child_directory(&current, segment)?
                    }
                    Ok(_) => break,
                    Err(error) if error.kind() == ErrorKind::NotFound => break,
                    Err(error) => {
                        return Err(WorkspaceError::io(
                            "History path could not be inspected.",
                            error,
                        ));
                    }
                }
            }
            boundaries.push(selected.join("/"));
        }
        boundaries.sort_by(|left, right| {
            left.split('/')
                .count()
                .cmp(&right.split('/').count())
                .then(left.cmp(right))
        });
        let mut selected: Vec<String> = Vec::new();
        for candidate in boundaries {
            let comparable_candidate = if cfg!(windows) {
                candidate.to_ascii_lowercase()
            } else {
                candidate.clone()
            };
            if !selected.iter().any(|parent| {
                let comparable_parent = if cfg!(windows) {
                    parent.to_ascii_lowercase()
                } else {
                    parent.clone()
                };
                comparable_candidate == comparable_parent
                    || comparable_candidate.starts_with(&format!("{comparable_parent}/"))
            }) {
                selected.push(candidate);
            }
        }
        self.verify_root_identity()?;
        Ok(selected)
    }

    pub fn capture_history_snapshots(
        &self,
        inputs: &[String],
    ) -> WorkspaceResult<Vec<HistorySnapshot>> {
        let boundaries = self.normalized_history_boundaries(inputs)?;
        self.capture_history_snapshots_at(&boundaries)
    }

    /// Capture the same boundaries throughout a transaction, even if ancestors
    /// have since appeared or disappeared. Do not select new affected paths.
    pub fn capture_history_snapshots_at(
        &self,
        boundaries: &[String],
    ) -> WorkspaceResult<Vec<HistorySnapshot>> {
        self.verify_root_identity()?;
        let mut total_entries = 0usize;
        let mut total_bytes = 0usize;
        let mut snapshots = Vec::with_capacity(boundaries.len());
        for boundary in boundaries {
            let entries_before = total_entries;
            let bytes_before = total_bytes;
            let path = ProjectPath::parse(boundary)?;
            if path.segments().is_empty() || path.portable() != *boundary {
                return Err(WorkspaceError::denied(
                    "History boundaries must be normalized non-root project paths.",
                ));
            }
            let tree = match self.open_node(&path) {
                Ok(node) => capture_node(self, node, &mut total_entries, &mut total_bytes)?,
                Err(error) if error.is_not_found() => SnapshotTree::Missing,
                Err(error) => return Err(error),
            };
            let fingerprint = fingerprint_tree(&tree);
            snapshots.push(HistorySnapshot {
                path: boundary.clone(),
                fingerprint,
                tree,
                entries: total_entries - entries_before,
                bytes: total_bytes - bytes_before,
            });
        }
        self.verify_root_identity()?;
        Ok(snapshots)
    }

    pub fn restore_history_snapshot(
        &self,
        snapshot: &HistorySnapshot,
        expected_current_fingerprint: &str,
    ) -> WorkspaceResult<()> {
        let current = self
            .capture_history_snapshots(std::slice::from_ref(&snapshot.path))?
            .remove(0);
        if current.fingerprint != expected_current_fingerprint {
            return Err(WorkspaceError::denied(format!(
                "Rollback refused because {} changed after its expected state was recorded.",
                snapshot.path
            )));
        }
        let path = ProjectPath::parse(&snapshot.path)?;
        let (parent_path, leaf) = path.parent_and_leaf()?;
        let parent = self.open_directory_unverified(&parent_path)?;
        match &current.tree {
            SnapshotTree::Missing => {}
            SnapshotTree::File(_) => parent.remove_file(leaf).map_err(|error| {
                WorkspaceError::io("Rollback target could not be removed.", error)
            })?,
            SnapshotTree::Directory(_) => parent.remove_dir_all(leaf).map_err(|error| {
                WorkspaceError::io("Rollback target directory could not be removed.", error)
            })?,
        }
        if !matches!(snapshot.tree, SnapshotTree::Missing) {
            install_tree(self, &parent, leaf, &snapshot.tree)?;
        }
        let restored = self
            .capture_history_snapshots(std::slice::from_ref(&snapshot.path))?
            .remove(0);
        if restored.fingerprint != snapshot.fingerprint {
            return Err(WorkspaceError::denied(format!(
                "Rollback verification failed for {}.",
                snapshot.path
            )));
        }
        Ok(())
    }
}

fn install_copy_staging(
    workspace: &SafeFs,
    parent: &Dir,
    leaf: &str,
    tree: &SnapshotTree,
    owned: &mut bool,
) -> WorkspaceResult<()> {
    match tree {
        SnapshotTree::Missing => Err(WorkspaceError::denied("Copy source no longer exists.")),
        SnapshotTree::File(data) => {
            let mut options = OpenOptions::new();
            options
                .write(true)
                .create_new(true)
                .follow(FollowSymlinks::No);
            let mut file = parent.open_with(leaf, &options).map_err(|error| {
                WorkspaceError::io("Copy staging file could not be created.", error)
            })?;
            *owned = true;
            file.write_all(data)
                .and_then(|()| file.sync_all())
                .map_err(|error| {
                    WorkspaceError::io("Copy staging file could not be persisted.", error)
                })
        }
        SnapshotTree::Directory(children) => {
            parent.create_dir(leaf).map_err(|error| {
                WorkspaceError::io("Copy staging directory could not be created.", error)
            })?;
            *owned = true;
            let directory = open_child_directory(parent, leaf)?;
            for (name, child) in children {
                install_tree(workspace, &directory, name, child)?;
            }
            Ok(())
        }
    }
}

fn rename_copy_entry(parent: &Dir, from: &str, to: &str) -> std::io::Result<()> {
    let parent = parent.try_clone()?.into_std_file();
    rename_noreplace(&parent, from.as_ref(), &parent, to.as_ref())
}

fn copy_relative_path(parent: &ProjectPath, leaf: &str) -> String {
    if parent.segments().is_empty() {
        leaf.to_owned()
    } else {
        format!("{}/{leaf}", parent.portable())
    }
}

fn restore_copy_destination(
    parent: &Dir,
    parent_path: &ProjectPath,
    target: &str,
    previous: &str,
    error: WorkspaceError,
) -> WorkspaceError {
    match rename_copy_entry(parent, previous, target) {
        Ok(()) => error,
        Err(restore_error) => WorkspaceError::denied(format!(
            "{error} Previous destination was preserved at {}; restoration did not replace the current destination: {restore_error}",
            copy_relative_path(parent_path, previous),
        )),
    }
}

fn verify_copy_destination(
    workspace: &SafeFs,
    parent: &Dir,
    previous: &str,
    path_type: InspectionType,
    revision: &str,
) -> WorkspaceResult<Option<File>> {
    match path_type {
        InspectionType::Directory => {
            let directory = open_child_directory(parent, previous)?;
            if directory
                .entries()
                .map_err(|error| {
                    WorkspaceError::io("Previous copy destination could not be inspected.", error)
                })?
                .next()
                .is_some()
            {
                return Err(WorkspaceError::denied(
                    "Copy destination changed; the previous directory is no longer empty.",
                ));
            }
            Ok(None)
        }
        InspectionType::File => {
            let mut options = OpenOptions::new();
            options.read(true).follow(FollowSymlinks::No);
            #[cfg(windows)]
            {
                use cap_std::fs::OpenOptionsExt;
                // FILE_SHARE_READ | FILE_SHARE_DELETE: permit quarantine and
                // cleanup but refuse an existing or newly opened writer.
                options.share_mode(0x0000_0001 | 0x0000_0004);
            }
            let file = parent.open_with(previous, &options).map_err(|error| {
                WorkspaceError::io("Previous copy destination could not be read safely.", error)
            })?;
            let data = read_open_file(
                workspace,
                file.try_clone().map_err(|error| {
                    WorkspaceError::io("Previous copy destination could not be verified.", error)
                })?,
                MAX_HISTORY_BYTES,
            )?;
            if sha256(&data.data) != revision {
                return Err(WorkspaceError::denied(
                    "Copy destination revision changed; the previous file was preserved.",
                ));
            }
            Ok(Some(file))
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyCheckpoint {
    Staged,
    Quarantined,
    Validated,
    Published,
    WriteValidated,
}

#[cfg(test)]
type CopyTestHook = Box<dyn Fn(CopyCheckpoint)>;

#[cfg(test)]
thread_local! {
    static COPY_TEST_HOOK: std::cell::RefCell<Option<CopyTestHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn copy_checkpoint(phase: CopyCheckpoint) {
    COPY_TEST_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(phase);
        }
    });
}

fn validate_optional_text_revision(
    current: Option<&str>,
    expected: Option<&str>,
) -> WorkspaceResult<()> {
    match (current, expected) {
        (Some(value), Some(expected)) if sha256(value.as_bytes()) == expected => Ok(()),
        (Some(_), Some(_)) => Err(WorkspaceError::denied("Batch write revision mismatch.")),
        (Some(_), None) => Err(WorkspaceError::denied(
            "Batch create target already exists.",
        )),
        (None, Some(_)) => Err(WorkspaceError::denied(
            "Batch write target no longer exists.",
        )),
        (None, None) => Ok(()),
    }
}

fn sha256_snapshot_file(snapshot: &HistorySnapshot) -> WorkspaceResult<String> {
    match &snapshot.tree {
        SnapshotTree::File(data) => Ok(sha256(data)),
        _ => Err(WorkspaceError::denied(
            "Expected a regular text file snapshot.",
        )),
    }
}

fn optional_inspection(
    fs: &SafeFs,
    path: &str,
) -> WorkspaceResult<Option<crate::model::PathInspection>> {
    match fs.inspect_path(path) {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

fn validate_target(
    target: &Option<crate::model::PathInspection>,
    expected: Option<&str>,
    source_type: InspectionType,
) -> WorkspaceResult<()> {
    match (target, expected) {
        (Some(_), None) => Err(WorkspaceError::denied(
            "Destination already exists; expectedTargetRevision is required to replace it.",
        )),
        (Some(value), Some(expected)) if value.revision != expected => Err(WorkspaceError::denied(
            "Destination revision changed; refresh it before changing.",
        )),
        (Some(value), Some(_))
            if std::mem::discriminant(&value.path_type) != std::mem::discriminant(&source_type) =>
        {
            Err(WorkspaceError::denied(
                "Source and destination types do not match.",
            ))
        }
        (None, Some(_)) => Err(WorkspaceError::denied(
            "Expected destination revision was supplied, but the destination no longer exists.",
        )),
        _ => Ok(()),
    }
}

fn validate_empty_directory_target(
    fs: &SafeFs,
    path: &ProjectPath,
    target: Option<&crate::model::PathInspection>,
) -> WorkspaceResult<()> {
    if target.is_some_and(|value| matches!(value.path_type, InspectionType::Directory)) {
        let directory = match fs.open_node(path)? {
            OpenNode::Directory(directory) => directory,
            OpenNode::File(_) => {
                return Err(WorkspaceError::denied(
                    "Destination type changed during the operation.",
                ));
            }
        };
        if directory
            .entries()
            .map_err(|error| {
                WorkspaceError::io("Destination directory could not be inspected.", error)
            })?
            .next()
            .is_some()
        {
            return Err(WorkspaceError::denied(
                "Only an empty destination directory can be overwritten.",
            ));
        }
    }
    Ok(())
}

fn reject_same_or_descendant(source: &ProjectPath, target: &ProjectPath) -> WorkspaceResult<()> {
    let source = source.portable();
    let target = target.portable();
    if source == target || target.starts_with(&format!("{source}/")) {
        return Err(WorkspaceError::denied(
            "Source and destination paths must be distinct and non-nested.",
        ));
    }
    Ok(())
}

fn read_optional_file(
    workspace: &SafeFs,
    parent: &Dir,
    leaf: &str,
    max_bytes: usize,
) -> WorkspaceResult<Option<Vec<u8>>> {
    match parent.symlink_metadata(leaf) {
        Ok(metadata) => {
            if metadata.is_symlink() || !metadata.is_file() {
                return Err(WorkspaceError::denied(
                    "Write target is not a regular unlinked file.",
                ));
            }
            Ok(Some(read_required_file(
                workspace, parent, leaf, max_bytes,
            )?))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(WorkspaceError::io(
            "Write target could not be inspected.",
            error,
        )),
    }
}

fn read_required_file(
    workspace: &SafeFs,
    parent: &Dir,
    leaf: &str,
    max_bytes: usize,
) -> WorkspaceResult<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    let file = parent
        .open_with(leaf, &options)
        .map_err(|error| WorkspaceError::io("Project file could not be opened.", error))?;
    Ok(read_open_file(workspace, file, max_bytes)?.data)
}

fn atomic_install(
    workspace: &SafeFs,
    parent: &Dir,
    leaf: &str,
    data: &[u8],
    replacement: Option<(&ProjectPath, &str)>,
) -> WorkspaceResult<()> {
    let temporary = temporary_name(".forgemcp-write");
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    let mut file = parent.open_with(&temporary, &options).map_err(|error| {
        WorkspaceError::io("Temporary project file could not be created.", error)
    })?;
    let result = (|| {
        file.write_all(data)
            .and_then(|()| file.sync_all())
            .map_err(|error| {
                WorkspaceError::io("Temporary project file could not be persisted.", error)
            })?;
        drop(file);

        // Publish by a single no-replace rename. MXC allows same-directory
        // renames but can deny hard links even between two writable paths.
        let Some((parent_path, revision)) = replacement else {
            rename_copy_entry(parent, &temporary, leaf).map_err(|error| {
                WorkspaceError::io("Project file appeared while it was being created.", error)
            })?;
            return Ok(None);
        };
        let previous = temporary_name(".forgemcp-previous");
        rename_copy_entry(parent, leaf, &previous).map_err(|error| {
            WorkspaceError::io("Previous project file could not be quarantined.", error)
        })?;
        let restore = |error| restore_copy_destination(parent, parent_path, leaf, &previous, error);
        let moved = read_required_file(
            workspace,
            parent,
            &previous,
            MAX_IMAGE_BYTES.max(MAX_FILE_BYTES),
        )
        .map_err(restore)?;
        if sha256(&moved) != revision {
            return Err(restore(WorkspaceError::denied(
                "File revision changed; refresh the file before writing.",
            )));
        }
        #[cfg(test)]
        copy_checkpoint(CopyCheckpoint::WriteValidated);
        rename_copy_entry(parent, &temporary, leaf).map_err(|error| {
            restore(WorkspaceError::io(
                "Replacement project file could not be installed.",
                error,
            ))
        })?;
        Ok(Some((parent_path, previous)))
    })();

    // A successful rename consumes the staging name. Never unlink that name
    // afterwards: a concurrent writer may already have reused it.
    let (parent_path, previous) = match result {
        Err(error) => {
            let _ = parent.remove_file(&temporary);
            return Err(error);
        }
        Ok(None) => return Ok(()),
        Ok(Some(old)) => old,
    };
    if let Err(error) = parent.remove_file(&previous) {
        // Isolate and verify the published bytes before undoing the write.
        // If another writer won the name, preserve both versions.
        let failure = WorkspaceError::io("Previous project file could not be removed.", error);
        if rename_copy_entry(parent, leaf, &temporary).is_err() {
            return Err(WorkspaceError::denied(format!(
                "{failure} Previous file preserved at {}.",
                copy_relative_path(parent_path, &previous)
            )));
        }
        if !read_required_file(
            workspace,
            parent,
            &temporary,
            MAX_IMAGE_BYTES.max(MAX_FILE_BYTES),
        )
        .is_ok_and(|installed| installed == data)
        {
            return Err(restore_copy_destination(
                parent,
                parent_path,
                leaf,
                &temporary,
                WorkspaceError::denied(format!(
                    "{failure} Previous file preserved at {}.",
                    copy_relative_path(parent_path, &previous)
                )),
            ));
        }
        let failure = restore_copy_destination(parent, parent_path, leaf, &previous, failure);
        let _ = parent.remove_file(&temporary);
        return Err(failure);
    }
    Ok(())
}

fn open_child_directory(parent: &Dir, leaf: &str) -> WorkspaceResult<Dir> {
    let metadata = parent
        .symlink_metadata(leaf)
        .map_err(|error| WorkspaceError::io("Project directory could not be inspected.", error))?;
    if metadata.is_symlink() || !metadata.is_dir() {
        return Err(WorkspaceError::denied(
            "Project directory is a link or junction.",
        ));
    }
    let directory = parent
        .open_dir(leaf)
        .map_err(|error| WorkspaceError::io("Project directory could not be opened.", error))?;
    let file = directory
        .try_clone()
        .map(Dir::into_std_file)
        .map_err(|error| WorkspaceError::io("Project directory could not be verified.", error))?;
    let identity = file_identity(&file)
        .map_err(|error| WorkspaceError::io("Project directory identity is unavailable.", error))?;
    if identity.reparse_point {
        return Err(WorkspaceError::denied(
            "Project directory is a link or junction.",
        ));
    }
    Ok(directory)
}

fn remove_entry(parent: &Dir, leaf: &str, path_type: InspectionType) -> WorkspaceResult<()> {
    match path_type {
        InspectionType::File => parent.remove_file(leaf),
        InspectionType::Directory => parent.remove_dir_all(leaf),
    }
    .map_err(|error| WorkspaceError::io("Quarantined project path could not be removed.", error))
}

fn temporary_name(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |value| value.as_nanos());
    let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{}-{nanos:x}-{sequence:x}.tmp", std::process::id())
}

fn history_snapshot_for_path<'a>(
    snapshots: &'a [HistorySnapshot],
    input: &str,
) -> WorkspaceResult<&'a HistorySnapshot> {
    let path = ProjectPath::parse(input)?.portable();
    snapshots
        .iter()
        .find(|snapshot| {
            if cfg!(windows) {
                snapshot.path.eq_ignore_ascii_case(&path)
            } else {
                snapshot.path == path
            }
        })
        .ok_or_else(|| {
            WorkspaceError::denied("Mutation snapshots do not match the requested project path.")
        })
}

fn history_snapshot(path: String, tree: SnapshotTree) -> HistorySnapshot {
    let (entries, bytes) = snapshot_metrics(&tree);
    HistorySnapshot {
        path,
        fingerprint: fingerprint_tree(&tree),
        tree,
        entries,
        bytes,
    }
}

fn snapshot_metrics(tree: &SnapshotTree) -> (usize, usize) {
    match tree {
        SnapshotTree::Missing => (0, 0),
        SnapshotTree::File(data) => (1, data.len()),
        SnapshotTree::Directory(children) => {
            children
                .iter()
                .fold((1usize, 0usize), |(entries, bytes), (_, child)| {
                    let (child_entries, child_bytes) = snapshot_metrics(child);
                    (
                        entries.saturating_add(child_entries),
                        bytes.saturating_add(child_bytes),
                    )
                })
        }
    }
}

fn sha256(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn checked_patch_bytes(
    current_bytes: usize,
    old_bytes: usize,
    replacement_bytes: usize,
    occurrences: usize,
    limit: usize,
) -> WorkspaceResult<usize> {
    let length = old_bytes
        .checked_mul(occurrences)
        .and_then(|removed| current_bytes.checked_sub(removed))
        .and_then(|retained| {
            replacement_bytes
                .checked_mul(occurrences)
                .and_then(|inserted| retained.checked_add(inserted))
        })
        .ok_or_else(|| WorkspaceError::denied("Patch byte count overflowed."))?;
    if length > limit {
        return Err(WorkspaceError::denied(format!(
            "Patch or batch content exceeds the {limit}-byte remaining limit."
        )));
    }
    Ok(length)
}

fn replace_text_checked(
    current: &str,
    old: &str,
    replacement: &str,
    occurrences: usize,
    limit: usize,
) -> WorkspaceResult<String> {
    let length = checked_patch_bytes(
        current.len(),
        old.len(),
        replacement.len(),
        occurrences,
        limit,
    )?;
    let mut result = String::with_capacity(length);
    let mut offset = 0;
    for (index, found) in current.match_indices(old) {
        result.push_str(&current[offset..index]);
        result.push_str(replacement);
        offset = index + found.len();
    }
    result.push_str(&current[offset..]);
    Ok(result)
}

fn capture_node(
    workspace: &SafeFs,
    node: OpenNode,
    entries: &mut usize,
    bytes: &mut usize,
) -> WorkspaceResult<SnapshotTree> {
    match node {
        OpenNode::File(file) => {
            let data = read_open_file(workspace, file, MAX_HISTORY_BYTES)?.data;
            consume_history_budget(entries, bytes, data.len())?;
            Ok(SnapshotTree::File(data))
        }
        OpenNode::Directory(directory) => capture_directory(workspace, directory, entries, bytes),
    }
}

fn capture_directory(
    workspace: &SafeFs,
    directory: Dir,
    entries: &mut usize,
    bytes: &mut usize,
) -> WorkspaceResult<SnapshotTree> {
    consume_history_budget(entries, bytes, 0)?;
    let before = directory_identity(&directory)?;
    let mut children = directory
        .entries()
        .map_err(|error| WorkspaceError::io("History directory could not be listed.", error))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| WorkspaceError::io("History directory could not be listed.", error))?;
    children.sort_by_key(|entry| entry.file_name());
    let mut tree = Vec::with_capacity(children.len());
    for entry in children {
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| WorkspaceError::denied("History paths must be valid Unicode text."))?;
        ProjectPath::parse(&name)?;
        let kind = entry
            .file_type()
            .map_err(|error| WorkspaceError::io("History entry could not be inspected.", error))?;
        if kind.is_symlink() {
            return Err(WorkspaceError::denied(
                "Change backup refuses links and junctions.",
            ));
        }
        let child = if kind.is_dir() {
            capture_directory(
                workspace,
                open_child_directory(&directory, &name)?,
                entries,
                bytes,
            )?
        } else if kind.is_file() {
            let data = read_required_file(workspace, &directory, &name, MAX_HISTORY_BYTES)?;
            consume_history_budget(entries, bytes, data.len())?;
            SnapshotTree::File(data)
        } else {
            return Err(WorkspaceError::denied(
                "Only regular files and directories can be backed up.",
            ));
        };
        tree.push((name, child));
    }
    let after = directory_identity(&directory)?;
    if !same_identity(&before, &after) {
        return Err(WorkspaceError::denied(
            "A directory changed identity while history captured it.",
        ));
    }
    Ok(SnapshotTree::Directory(tree))
}

fn consume_history_budget(
    entries: &mut usize,
    bytes: &mut usize,
    added: usize,
) -> WorkspaceResult<()> {
    *entries = entries
        .checked_add(1)
        .ok_or_else(|| WorkspaceError::denied("History entry count overflowed."))?;
    *bytes = bytes
        .checked_add(added)
        .ok_or_else(|| WorkspaceError::denied("History byte count overflowed."))?;
    if *entries > MAX_HISTORY_ENTRIES || *bytes > MAX_HISTORY_BYTES {
        return Err(WorkspaceError::denied(format!(
            "Change backup exceeds the {MAX_HISTORY_ENTRIES}-entry or {MAX_HISTORY_BYTES}-byte limit."
        )));
    }
    Ok(())
}

fn fingerprint_tree(tree: &SnapshotTree) -> String {
    let mut hasher = Sha256::new();
    update_tree_fingerprint(tree, "", &mut hasher);
    hex::encode(hasher.finalize())
}

fn update_tree_fingerprint(tree: &SnapshotTree, relative: &str, hasher: &mut Sha256) {
    match tree {
        SnapshotTree::Missing => hasher.update(b"missing\0"),
        SnapshotTree::File(data) => {
            hasher.update(format!("file:{relative}:{}\0", data.len()));
            hasher.update(data);
        }
        SnapshotTree::Directory(children) => {
            hasher.update(format!("directory:{relative}\0"));
            for (name, child) in children {
                let child_relative = if relative.is_empty() {
                    name.clone()
                } else {
                    format!("{relative}/{name}")
                };
                update_tree_fingerprint(child, &child_relative, hasher);
            }
        }
    }
}

fn install_tree(
    workspace: &SafeFs,
    parent: &Dir,
    leaf: &str,
    tree: &SnapshotTree,
) -> WorkspaceResult<()> {
    match tree {
        SnapshotTree::Missing => Ok(()),
        SnapshotTree::File(data) => atomic_install(workspace, parent, leaf, data, None),
        SnapshotTree::Directory(children) => {
            parent.create_dir(leaf).map_err(|error| {
                WorkspaceError::io("Project directory could not be restored.", error)
            })?;
            let directory = open_child_directory(parent, leaf)?;
            for (name, child) in children {
                install_tree(workspace, &directory, name, child)?;
            }
            Ok(())
        }
    }
}

fn remove_tree_best_effort(parent: &Dir, leaf: &str, tree: &SnapshotTree) -> std::io::Result<()> {
    match tree {
        SnapshotTree::Missing => Ok(()),
        SnapshotTree::File(_) => parent.remove_file(leaf),
        SnapshotTree::Directory(_) => parent.remove_dir_all(leaf),
    }
}

fn directory_identity(directory: &Dir) -> WorkspaceResult<FileIdentity> {
    let file = directory
        .try_clone()
        .map(Dir::into_std_file)
        .map_err(|error| WorkspaceError::io("Directory handle could not be cloned.", error))?;
    file_identity(&file)
        .map_err(|error| WorkspaceError::io("Directory identity is unavailable.", error))
}

fn same_identity(left: &FileIdentity, right: &FileIdentity) -> bool {
    left.device == right.device
        && left.file == right.file
        && !left.reparse_point
        && !right.reparse_point
}

fn history_fingerprint_for_inspection(fs: &SafeFs, path: &str) -> WorkspaceResult<String> {
    Ok(fs
        .capture_history_snapshots(&[path.to_owned()])?
        .remove(0)
        .fingerprint)
}

#[cfg(test)]
#[path = "patch_size_tests.rs"]
mod patch_size_tests;

#[cfg(test)]
#[path = "batch_edit_tests.rs"]
mod batch_edit_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    #[cfg(windows)]
    use std::cell::RefCell;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    #[test]
    fn writes_patches_moves_copies_deletes_and_restores() {
        let temporary = std::env::temp_dir().join(temporary_name("forgemcp-mutation-test"));
        fs::create_dir_all(temporary.join("src")).unwrap();
        fs::write(temporary.join("src/a.txt"), "one\ntwo\n").unwrap();
        let workspace = SafeFs::open(&temporary).unwrap();
        let first = workspace
            .read_text_file(&crate::model::ReadTextInput {
                path: "src/a.txt".into(),
                start_line: None,
                end_line: None,
            })
            .unwrap();
        let patched = workspace
            .patch_text_file("src/a.txt", &first.revision, None, Some((2, 2, "three")))
            .unwrap();
        assert_eq!(patched.mode as u8, PatchMode::Lines as u8);
        let inspection = workspace.inspect_path("src/a.txt").unwrap();
        workspace
            .copy_path("src/a.txt", "src/b.txt", false, &inspection.revision, None)
            .unwrap();
        let copied = workspace.inspect_path("src/b.txt").unwrap();
        workspace
            .move_path("src/b.txt", "src/c.txt", &copied.revision, None)
            .unwrap();
        let snapshot = workspace
            .capture_history_snapshots(&["src/c.txt".into()])
            .unwrap()
            .remove(0);
        let current = snapshot.fingerprint.clone();
        let revision = workspace.inspect_path("src/c.txt").unwrap().revision;
        workspace
            .delete_path("src/c.txt", false, &revision)
            .unwrap();
        let missing = workspace
            .capture_history_snapshots(&["src/c.txt".into()])
            .unwrap()
            .remove(0);
        workspace
            .restore_history_snapshot(&snapshot, &missing.fingerprint)
            .unwrap();
        assert_eq!(
            workspace
                .capture_history_snapshots(&["src/c.txt".into()])
                .unwrap()[0]
                .fingerprint,
            current
        );
        drop(workspace);
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn recorded_patch_and_batch_reuse_and_return_aligned_snapshots() {
        let temporary = std::env::temp_dir().join(temporary_name("forgemcp-recorded-mutation"));
        fs::create_dir(&temporary).unwrap();
        fs::write(temporary.join("a.txt"), "alpha\n").unwrap();
        fs::write(temporary.join("b.txt"), "beta\n").unwrap();
        let workspace = SafeFs::open(&temporary).unwrap();

        let patch_before = workspace
            .capture_history_snapshots(&["a.txt".to_owned()])
            .unwrap();
        let a_revision = sha256(b"alpha\n");
        let patch = workspace
            .patch_text_file_recorded(
                "a.txt",
                &a_revision,
                Some(("alpha", "updated", 1)),
                None,
                &patch_before,
            )
            .unwrap();
        let (patch_result, patch_after) = patch.into_parts();
        assert_eq!(patch_result.path, "a.txt");
        assert_eq!(patch_after.len(), 1);
        assert!(matches!(
            &patch_after[0].tree,
            SnapshotTree::File(data) if data == b"updated\n"
        ));

        let batch_before = workspace
            .capture_history_snapshots(&["b.txt".to_owned(), "a.txt".to_owned()])
            .unwrap();
        let operations = vec![
            TextChangeOperation::Write {
                path: "b.txt".to_owned(),
                content: "changed\n".to_owned(),
                expected_revision: Some(sha256(b"beta\n")),
            },
            TextChangeOperation::Patch {
                path: "a.txt".to_owned(),
                old: "updated".to_owned(),
                replacement: "final".to_owned(),
                expected_occurrences: Some(1),
                expected_revision: patch_result.revision,
            },
        ];
        let batch = workspace
            .apply_text_changes_recorded(&operations, &batch_before)
            .unwrap();
        let (results, batch_after) = batch.into_parts();
        assert_eq!(results.len(), 2);
        assert_eq!(
            batch_after
                .iter()
                .map(|snapshot| snapshot.path.as_str())
                .collect::<Vec<_>>(),
            batch_before
                .iter()
                .map(|snapshot| snapshot.path.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            fs::read_to_string(temporary.join("a.txt")).unwrap(),
            "final\n"
        );
        assert_eq!(
            fs::read_to_string(temporary.join("b.txt")).unwrap(),
            "changed\n"
        );

        drop(workspace);
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn root_replacement_is_pinned_or_detected_before_mutation() {
        let root = std::env::temp_dir().join(temporary_name("forgemcp-root-replacement"));
        let moved = root.with_extension("moved");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("sentinel.txt"), "safe").unwrap();
        let workspace = SafeFs::open(&root).unwrap();
        match fs::rename(&root, &moved) {
            Ok(()) => {
                fs::create_dir(&root).unwrap();
                assert!(
                    workspace
                        .write_text_file("attacker.txt", "blocked", None)
                        .is_err()
                );
                assert!(!root.join("attacker.txt").exists());
                assert_eq!(
                    fs::read_to_string(moved.join("sentinel.txt")).unwrap(),
                    "safe"
                );
                fs::remove_dir(&root).unwrap();
                drop(workspace);
                fs::rename(&moved, &root).unwrap();
            }
            Err(_) => {
                // Windows intentionally pins the opened root without
                // FILE_SHARE_DELETE, preventing replacement at the OS layer.
                assert_eq!(
                    fs::read_to_string(root.join("sentinel.txt")).unwrap(),
                    "safe"
                );
                drop(workspace);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    struct CopyHookReset;

    impl Drop for CopyHookReset {
        fn drop(&mut self) {
            COPY_TEST_HOOK.with(|hook| {
                hook.borrow_mut().take();
            });
        }
    }

    fn install_copy_hook(hook: impl Fn(CopyCheckpoint) + 'static) -> CopyHookReset {
        COPY_TEST_HOOK.with(|current| {
            assert!(current.borrow_mut().replace(Box::new(hook)).is_none());
        });
        CopyHookReset
    }

    fn with_copy_fixture(directory: bool, test: impl FnOnce(&SafeFs, &Path, &str, &str)) {
        let temporary = std::env::temp_dir().join(temporary_name("forgemcp-copy-race"));
        fs::create_dir_all(temporary.join("nested")).unwrap();
        if directory {
            fs::create_dir(temporary.join("source")).unwrap();
            fs::write(temporary.join("source/copied.txt"), b"source content").unwrap();
            fs::create_dir(temporary.join("nested/target")).unwrap();
        } else {
            fs::write(temporary.join("source"), b"source content").unwrap();
            fs::write(temporary.join("nested/target"), b"original target").unwrap();
        }
        let workspace = SafeFs::open(&temporary).unwrap();
        let source_revision = workspace.inspect_path("source").unwrap().revision;
        let target_revision = workspace.inspect_path("nested/target").unwrap().revision;
        test(&workspace, &temporary, &source_revision, &target_revision);
        drop(workspace);
        let resolved = fs::canonicalize(&temporary).unwrap();
        assert_eq!(
            resolved.parent(),
            Some(fs::canonicalize(std::env::temp_dir()).unwrap().as_path())
        );
        assert!(
            resolved
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("forgemcp-copy-race-")
        );
        fs::remove_dir_all(resolved).unwrap();
    }

    fn copy_quarantines(root: &Path) -> Vec<PathBuf> {
        fs::read_dir(root.join("nested"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".forgemcp-previous-")
            })
            .collect()
    }

    fn single_copy_quarantine(root: &Path) -> PathBuf {
        let mut paths = copy_quarantines(root);
        assert_eq!(paths.len(), 1, "{paths:?}");
        paths.remove(0)
    }

    fn assert_no_copy_staging(root: &Path) {
        assert!(fs::read_dir(root.join("nested")).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".forge-copy-")
        }));
    }

    fn write_copy_editor_content(path: &Path, directory: bool, content: &[u8]) {
        if directory {
            if !path.exists() {
                fs::create_dir(path).unwrap();
            }
            fs::write(path.join("ide.txt"), content).unwrap();
        } else {
            fs::write(path, content).unwrap();
        }
    }

    fn assert_copy_editor_content(path: &Path, directory: bool, expected: &[u8]) {
        let content_path = if directory {
            assert_eq!(fs::read_dir(path).unwrap().count(), 1);
            path.join("ide.txt")
        } else {
            path.to_owned()
        };
        assert_eq!(fs::read(content_path).unwrap(), expected);
    }

    fn assert_copy_recovery_path(error: &WorkspaceError, root: &Path, previous: &Path) {
        let relative = format!("nested/{}", previous.file_name().unwrap().to_str().unwrap());
        assert!(error.message().contains(&relative), "{error}");
        assert!(
            !error.message().contains(root.to_str().unwrap()),
            "Recovery diagnostics must use project-relative paths: {error}"
        );
    }

    #[test]
    fn write_preserves_concurrent_destination_and_exposes_recovery_path() {
        with_copy_fixture(false, |workspace, root, _, target| {
            let destination = root.join("nested/target");
            let hook_target = destination.clone();
            let _hook = install_copy_hook(move |phase| {
                if phase == CopyCheckpoint::WriteValidated {
                    fs::write(&hook_target, b"editor change").unwrap();
                }
            });
            let error = workspace
                .write_text_file("nested/target", "ours", Some(target))
                .unwrap_err();
            assert_eq!(fs::read(destination).unwrap(), b"editor change");
            let previous = single_copy_quarantine(root);
            assert_eq!(fs::read(&previous).unwrap(), b"original target");
            assert_copy_recovery_path(&error, root, &previous);
            assert_eq!(fs::read_dir(root.join("nested")).unwrap().count(), 2);
        });
    }

    #[test]
    fn install_refuses_existing_file_and_restores_changed_revision() {
        with_copy_fixture(false, |workspace, root, _, target| {
            let path = ProjectPath::parse("nested").unwrap();
            let parent = workspace.open_directory_unverified(&path).unwrap();
            let destination = root.join("nested/target");
            atomic_install(workspace, &parent, "target", b"ours", None).unwrap_err();
            assert_eq!(fs::read(&destination).unwrap(), b"original target");

            fs::write(&destination, b"editor change").unwrap();
            let error =
                atomic_install(workspace, &parent, "target", b"ours", Some((&path, target)))
                    .unwrap_err();
            assert!(error.message().contains("revision changed"), "{error}");
            assert_eq!(fs::read(destination).unwrap(), b"editor change");
            assert_eq!(fs::read_dir(root.join("nested")).unwrap().count(), 1);
        });
    }

    #[test]
    fn copy_preserves_destination_edits_during_staging_and_quarantine() {
        for directory in [false, true] {
            for checkpoint in [CopyCheckpoint::Staged, CopyCheckpoint::Quarantined] {
                with_copy_fixture(directory, |workspace, root, source, target| {
                    let edited = Rc::new(Cell::new(false));
                    let hook_edited = Rc::clone(&edited);
                    let hook_root = root.to_owned();
                    let _hook = install_copy_hook(move |phase| {
                        if phase == checkpoint {
                            let destination = if phase == CopyCheckpoint::Staged {
                                hook_root.join("nested/target")
                            } else {
                                single_copy_quarantine(&hook_root)
                            };
                            write_copy_editor_content(&destination, directory, b"IDE edit");
                            hook_edited.set(true);
                        }
                    });
                    let error = workspace
                        .copy_path("source", "nested/target", directory, source, Some(target))
                        .unwrap_err();
                    assert!(edited.get(), "{checkpoint:?}: {error}");
                    assert_copy_editor_content(&root.join("nested/target"), directory, b"IDE edit");
                    assert_eq!(workspace.inspect_path("source").unwrap().revision, source);
                    assert!(copy_quarantines(root).is_empty());
                    assert_no_copy_staging(root);
                });
            }
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum NewCopyTarget {
        File,
        EmptyDirectory,
        NonemptyDirectory,
    }

    #[test]
    fn copy_never_replaces_a_missing_destination_that_appears_before_publication() {
        for directory in [false, true] {
            for new_target in [
                NewCopyTarget::File,
                NewCopyTarget::EmptyDirectory,
                NewCopyTarget::NonemptyDirectory,
            ] {
                with_copy_fixture(directory, |workspace, root, source, _| {
                    let target_path = root.join("nested/target");
                    if directory {
                        fs::remove_dir(&target_path).unwrap();
                    } else {
                        fs::remove_file(&target_path).unwrap();
                    }
                    let appeared = Rc::new(Cell::new(false));
                    let hook_appeared = Rc::clone(&appeared);
                    let hook_target = target_path.clone();
                    let _hook = install_copy_hook(move |phase| {
                        if phase == CopyCheckpoint::Validated {
                            match new_target {
                                NewCopyTarget::File => {
                                    fs::write(&hook_target, b"new occupant").unwrap()
                                }
                                NewCopyTarget::EmptyDirectory => {
                                    fs::create_dir(&hook_target).unwrap()
                                }
                                NewCopyTarget::NonemptyDirectory => {
                                    write_copy_editor_content(&hook_target, true, b"new occupant");
                                }
                            }
                            hook_appeared.set(true);
                        }
                    });
                    let error = workspace
                        .copy_path("source", "nested/target", directory, source, None)
                        .unwrap_err();
                    assert!(appeared.get(), "{new_target:?}: {error}");
                    match new_target {
                        NewCopyTarget::File => {
                            assert_copy_editor_content(&target_path, false, b"new occupant");
                        }
                        NewCopyTarget::EmptyDirectory => {
                            assert_eq!(fs::read_dir(&target_path).unwrap().count(), 0);
                        }
                        NewCopyTarget::NonemptyDirectory => {
                            assert_copy_editor_content(&target_path, true, b"new occupant");
                        }
                    }
                    assert_eq!(workspace.inspect_path("source").unwrap().revision, source);
                    assert!(copy_quarantines(root).is_empty());
                    assert_no_copy_staging(root);
                });
            }
        }
    }

    #[test]
    fn copy_recovery_collision_preserves_current_destination_and_previous_entry() {
        for directory in [false, true] {
            for checkpoint in [CopyCheckpoint::Quarantined, CopyCheckpoint::Validated] {
                with_copy_fixture(directory, |workspace, root, source, target| {
                    let collided = Rc::new(Cell::new(false));
                    let hook_collided = Rc::clone(&collided);
                    let hook_root = root.to_owned();
                    let _hook = install_copy_hook(move |phase| {
                        if phase == checkpoint {
                            if phase == CopyCheckpoint::Quarantined {
                                write_copy_editor_content(
                                    &single_copy_quarantine(&hook_root),
                                    directory,
                                    b"previous entry edited",
                                );
                            }
                            write_copy_editor_content(
                                &hook_root.join("nested/target"),
                                directory,
                                b"new occupant",
                            );
                            hook_collided.set(true);
                        }
                    });
                    let error = workspace
                        .copy_path("source", "nested/target", directory, source, Some(target))
                        .unwrap_err();
                    assert!(collided.get(), "{checkpoint:?}: {error}");
                    assert_copy_editor_content(
                        &root.join("nested/target"),
                        directory,
                        b"new occupant",
                    );
                    let previous = single_copy_quarantine(root);
                    if checkpoint == CopyCheckpoint::Quarantined {
                        assert_copy_editor_content(&previous, directory, b"previous entry edited");
                    } else if directory {
                        assert_eq!(fs::read_dir(&previous).unwrap().count(), 0);
                    } else {
                        assert_eq!(fs::read(&previous).unwrap(), b"original target");
                    }
                    assert_copy_recovery_path(&error, root, &previous);
                    assert_eq!(workspace.inspect_path("source").unwrap().revision, source);
                    assert_no_copy_staging(root);
                });
            }
        }
    }

    #[test]
    fn copy_preserves_published_destination_and_late_child_in_previous_directory() {
        with_copy_fixture(true, |workspace, root, source, target| {
            let edited = Rc::new(Cell::new(false));
            let hook_edited = Rc::clone(&edited);
            let hook_root = root.to_owned();
            let _hook = install_copy_hook(move |phase| {
                if phase == CopyCheckpoint::Published {
                    write_copy_editor_content(
                        &single_copy_quarantine(&hook_root),
                        true,
                        b"late IDE child",
                    );
                    hook_edited.set(true);
                }
            });
            let error = workspace
                .copy_path("source", "nested/target", true, source, Some(target))
                .unwrap_err();
            assert!(edited.get(), "{error}");
            assert!(error.message().contains("Copy was installed"), "{error}");
            assert_eq!(
                fs::read(root.join("nested/target/copied.txt")).unwrap(),
                b"source content"
            );
            assert_eq!(fs::read_dir(root.join("nested/target")).unwrap().count(), 1);
            let previous = single_copy_quarantine(root);
            assert_copy_editor_content(&previous, true, b"late IDE child");
            assert_copy_recovery_path(&error, root, &previous);
            assert_no_copy_staging(root);
        });
    }

    #[test]
    fn copy_rejects_staged_source_edits_before_changing_destination() {
        for directory in [false, true] {
            with_copy_fixture(directory, |workspace, root, source, target| {
                let edited = Rc::new(Cell::new(false));
                let hook_edited = Rc::clone(&edited);
                let hook_root = root.to_owned();
                let _hook = install_copy_hook(move |phase| {
                    if phase == CopyCheckpoint::Staged {
                        let path = if directory {
                            hook_root.join("source/copied.txt")
                        } else {
                            hook_root.join("source")
                        };
                        fs::write(path, b"source changed after staging").unwrap();
                        hook_edited.set(true);
                    }
                });
                let error = workspace
                    .copy_path("source", "nested/target", directory, source, Some(target))
                    .unwrap_err();
                assert!(edited.get(), "{error}");
                assert!(
                    error.message().contains("Copy source revision changed"),
                    "{error}"
                );
                assert_eq!(
                    workspace.inspect_path("nested/target").unwrap().revision,
                    target
                );
                assert!(copy_quarantines(root).is_empty());
                assert_no_copy_staging(root);
            });
        }
    }

    #[test]
    fn copy_staging_collision_never_claims_or_changes_existing_entries() {
        for source_directory in [false, true] {
            for existing_directory in [false, true] {
                with_copy_fixture(false, |workspace, root, _, _| {
                    let leaf = ".forge-copy-collision";
                    let existing = root.join("nested").join(leaf);
                    write_copy_editor_content(&existing, existing_directory, b"independent entry");
                    let parent = workspace
                        .open_directory_unverified(&ProjectPath::parse("nested").unwrap())
                        .unwrap();
                    let source = if source_directory {
                        SnapshotTree::Directory(vec![(
                            "copied.txt".to_owned(),
                            SnapshotTree::File(b"copy contents".to_vec()),
                        )])
                    } else {
                        SnapshotTree::File(b"copy contents".to_vec())
                    };
                    let mut owned = false;
                    assert!(
                        install_copy_staging(workspace, &parent, leaf, &source, &mut owned)
                            .is_err()
                    );
                    assert!(!owned);
                    assert_copy_editor_content(&existing, existing_directory, b"independent entry");
                });
            }
        }
    }

    #[test]
    fn copy_never_reverts_editor_updates_after_publication_when_source_changes() {
        for directory in [false, true] {
            with_copy_fixture(directory, |workspace, root, source, target| {
                let edited = Rc::new(Cell::new(false));
                let hook_edited = Rc::clone(&edited);
                let hook_root = root.to_owned();
                let _hook = install_copy_hook(move |phase| {
                    if phase == CopyCheckpoint::Published {
                        let source_path = if directory {
                            hook_root.join("source/copied.txt")
                        } else {
                            hook_root.join("source")
                        };
                        let target_path = if directory {
                            hook_root.join("nested/target/copied.txt")
                        } else {
                            hook_root.join("nested/target")
                        };
                        fs::write(source_path, b"source edited after publication").unwrap();
                        fs::write(target_path, b"IDE edited published copy").unwrap();
                        hook_edited.set(true);
                    }
                });
                let result = workspace
                    .copy_path("source", "nested/target", directory, source, Some(target))
                    .unwrap();
                assert!(edited.get());
                let target_path = if directory {
                    root.join("nested/target/copied.txt")
                } else {
                    root.join("nested/target")
                };
                assert_eq!(fs::read(target_path).unwrap(), b"IDE edited published copy");
                assert_eq!(
                    result.revision,
                    workspace.inspect_path("nested/target").unwrap().revision
                );
                assert!(copy_quarantines(root).is_empty());
                assert_no_copy_staging(root);
            });
        }
    }

    #[cfg(windows)]
    #[test]
    fn copy_refuses_an_existing_writer_after_successfully_quarantining_the_file() {
        use std::os::windows::fs::OpenOptionsExt;

        with_copy_fixture(false, |workspace, root, source, target| {
            let writer = Rc::new(RefCell::new(None::<fs::File>));
            let hook_writer = Rc::clone(&writer);
            let quarantined = Rc::new(Cell::new(false));
            let hook_quarantined = Rc::clone(&quarantined);
            let hook_root = root.to_owned();
            let _hook = install_copy_hook(move |phase| match phase {
                CopyCheckpoint::Staged => {
                    // Sharing DELETE permits quarantine; the open write access
                    // must still make the subsequent read-only guard fail.
                    let handle = fs::OpenOptions::new()
                        .write(true)
                        .share_mode(0x0000_0001 | 0x0000_0002 | 0x0000_0004)
                        .open(hook_root.join("nested/target"))
                        .unwrap();
                    *hook_writer.borrow_mut() = Some(handle);
                }
                CopyCheckpoint::Quarantined => hook_quarantined.set(true),
                _ => {}
            });
            let error = workspace
                .copy_path("source", "nested/target", false, source, Some(target))
                .unwrap_err();
            assert!(quarantined.get(), "{error}");
            assert!(
                error.message().contains("could not be read safely"),
                "{error}"
            );
            assert!(writer.borrow().is_some());
            assert_eq!(
                fs::read(root.join("nested/target")).unwrap(),
                b"original target"
            );
            assert!(copy_quarantines(root).is_empty());
            assert_no_copy_staging(root);
            writer.borrow_mut().take();
        });
    }

    #[cfg(windows)]
    #[test]
    fn copy_guard_excludes_new_writers_until_previous_file_cleanup() {
        use std::os::windows::fs::OpenOptionsExt;

        with_copy_fixture(false, |workspace, root, source, target| {
            let rejected = Rc::new(Cell::new(0));
            let hook_rejected = Rc::clone(&rejected);
            let hook_root = root.to_owned();
            let _hook = install_copy_hook(move |phase| {
                if matches!(phase, CopyCheckpoint::Validated | CopyCheckpoint::Published) {
                    let attempted = fs::OpenOptions::new()
                        .write(true)
                        .share_mode(0x0000_0001 | 0x0000_0002 | 0x0000_0004)
                        .open(single_copy_quarantine(&hook_root));
                    assert!(
                        attempted.is_err(),
                        "The previous file accepted a writer at {phase:?}"
                    );
                    hook_rejected.set(hook_rejected.get() + 1);
                }
            });
            let result = workspace
                .copy_path("source", "nested/target", false, source, Some(target))
                .unwrap();
            assert!(result.overwritten);
            assert_eq!(rejected.get(), 2);
            assert_eq!(
                fs::read(root.join("nested/target")).unwrap(),
                b"source content"
            );
            assert!(copy_quarantines(root).is_empty());
            assert_no_copy_staging(root);
        });
    }
}
