use super::*;

/// A prepared restore keeps replaced objects until its caller commits history.
/// Call `abort` after an apply or metadata error, and `finish` only after commit.
#[must_use]
pub struct HistoryRestore<'a> {
    workspace: &'a SafeFs,
    entries: Vec<RestoreEntry<'a>>,
    started: bool,
    applied: bool,
    closed: bool,
}

struct RestoreEntry<'a> {
    desired: &'a HistorySnapshot,
    current: HistorySnapshot,
    parent_path: ProjectPath,
    parent: Dir,
    leaf: String,
    staging: Option<String>,
    previous: Option<String>,
    installed: bool,
    guards: Vec<File>,
}

impl SafeFs {
    pub fn prepare_history_restore<'a>(
        &'a self,
        before: &'a [HistorySnapshot],
        expected_after: &[HistorySnapshot],
    ) -> WorkspaceResult<HistoryRestore<'a>> {
        if before.len() != expected_after.len()
            || before.iter().zip(expected_after).any(|(before, after)| {
                before.path != after.path || fingerprint_tree(&before.tree) != before.fingerprint
            })
        {
            return Err(WorkspaceError::denied(
                "Rollback snapshots or current-state expectations are inconsistent.",
            ));
        }
        let paths = before
            .iter()
            .map(|item| item.path.clone())
            .collect::<Vec<_>>();
        let current = self.capture_history_snapshots(&paths)?;
        if current.len() != before.len()
            || current
                .iter()
                .zip(expected_after)
                .any(|(current, expected)| current.path != expected.path)
        {
            return Err(WorkspaceError::denied(
                "Rollback refused because affected path boundaries changed after their expected state was recorded.",
            ));
        }
        for (current, expected) in current.iter().zip(expected_after) {
            if current.fingerprint != expected.fingerprint {
                return Err(WorkspaceError::denied(format!(
                    "Rollback refused because {} changed after its expected state was recorded.",
                    expected.path
                )));
            }
        }
        let mut transaction = HistoryRestore {
            workspace: self,
            entries: Vec::with_capacity(before.len()),
            started: false,
            applied: false,
            closed: false,
        };
        let mut total_entries = 0usize;
        let mut total_bytes = 0usize;
        // Open every parent and check every tree before constructing any staging.
        for (desired, current) in before.iter().zip(current) {
            validate_restore_tree(&desired.tree, &mut total_entries, &mut total_bytes)?;
            let path = ProjectPath::parse(&desired.path)?;
            let (parent_path, leaf) = path.parent_and_leaf()?;
            let parent = self.open_directory_unverified(&parent_path)?;
            let mut guards = Vec::new();
            guard_restore_files(self, &parent, leaf, &current.tree, &mut guards)?;
            check_restore_tree(self, &parent, leaf, &current.fingerprint)?;
            transaction.entries.push(RestoreEntry {
                desired,
                current,
                parent_path,
                parent,
                leaf: leaf.to_owned(),
                staging: None,
                previous: None,
                installed: false,
                guards,
            });
        }
        for entry in &mut transaction.entries {
            if entry.desired.fingerprint == entry.current.fingerprint
                || matches!(entry.desired.tree, SnapshotTree::Missing)
            {
                continue;
            }
            let staging = temporary_name(".forgemcp-restore-staging");
            let mut owned = false;
            let result = install_copy_staging(
                self,
                &entry.parent,
                &staging,
                &entry.desired.tree,
                &mut owned,
            );
            if owned {
                entry.staging = Some(staging);
            }
            result?;
        }
        self.verify_root_identity()?;
        Ok(transaction)
    }
}

impl HistoryRestore<'_> {
    pub fn apply(&mut self) -> WorkspaceResult<()> {
        if self.started || self.closed {
            return Err(WorkspaceError::denied(
                "Rollback transaction is no longer prepared.",
            ));
        }
        self.started = true;
        // Recheck the entire set after staging, before the first visible change.
        self.workspace.verify_root_identity()?;
        for entry in &self.entries {
            check_restore_tree(
                self.workspace,
                &entry.parent,
                &entry.leaf,
                &entry.current.fingerprint,
            )?;
        }
        for entry in &mut self.entries {
            if entry.desired.fingerprint == entry.current.fingerprint {
                continue;
            }
            if !matches!(entry.current.tree, SnapshotTree::Missing) {
                let previous = temporary_name(".forgemcp-restore-previous");
                // Windows refuses directory renames while any descendant file is
                // open, even with FILE_SHARE_DELETE. Reacquire guards and verify
                // the isolated tree immediately after the namespace transition.
                if matches!(entry.current.tree, SnapshotTree::Directory(_)) {
                    entry.guards.clear();
                }
                rename_copy_entry(&entry.parent, &entry.leaf, &previous).map_err(|error| {
                    WorkspaceError::io("Rollback target could not be isolated.", error)
                })?;
                // Record ownership immediately; even the following validation can fail.
                entry.previous = Some(previous.clone());
                guard_restore_files(
                    self.workspace,
                    &entry.parent,
                    &previous,
                    &entry.current.tree,
                    &mut entry.guards,
                )?;
                check_restore_tree(
                    self.workspace,
                    &entry.parent,
                    &previous,
                    &entry.current.fingerprint,
                )?;
            }
            if let Some(staging) = &entry.staging {
                rename_copy_entry(&entry.parent, staging, &entry.leaf).map_err(|error| {
                    WorkspaceError::io(
                        "Rollback destination appeared or could not be installed.",
                        error,
                    )
                })?;
                entry.installed = true;
                entry.staging = None;
            }
            check_restore_tree(
                self.workspace,
                &entry.parent,
                &entry.leaf,
                &entry.desired.fingerprint,
            )?;
        }
        self.workspace.verify_root_identity()?;
        self.applied = true;
        Ok(())
    }

    pub fn abort(&mut self) -> WorkspaceResult<()> {
        if self.closed {
            return Err(WorkspaceError::denied(
                "Rollback transaction is already closed.",
            ));
        }
        let mut failures = Vec::new();
        for entry in self.entries.iter_mut().rev() {
            if let Err(error) = abort_entry(self.workspace, entry) {
                failures.push(format!("{}: {error}", entry.desired.path));
            }
        }
        self.closed = true;
        if failures.is_empty() {
            Ok(())
        } else {
            Err(WorkspaceError::denied(format!(
                "Rollback compensation preserved concurrent edits and recovery objects: {}",
                failures.join("; ")
            )))
        }
    }

    pub fn finish(mut self) -> WorkspaceResult<()> {
        if !self.applied || self.closed {
            return Err(WorkspaceError::denied(
                "Only an applied rollback can be finalized.",
            ));
        }
        // History has committed. A cleanup error must never trigger compensation.
        self.closed = true;
        let mut failures = Vec::new();
        for entry in &mut self.entries {
            // Windows keeps deleted files pending while a guard is open. Each leaf
            // is guarded and verified again below, then closed before its parent is removed.
            entry.guards.clear();
            if let Some(previous) = &entry.previous {
                if let Err(error) = remove_verified_tree(
                    self.workspace,
                    &entry.parent,
                    previous,
                    &entry.current.tree,
                ) {
                    failures.push(format!(
                        "{}: {error}",
                        copy_relative_path(&entry.parent_path, previous)
                    ));
                } else {
                    entry.previous = None;
                }
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(WorkspaceError::denied(format!(
                "Rollback recovery objects could not be cleaned up and were preserved at {}",
                failures.join("; ")
            )))
        }
    }
}

impl Drop for HistoryRestore<'_> {
    fn drop(&mut self) {
        // Only private, unpublished staging is disposable without a caller decision.
        // Replaced or published objects are deliberately retained after an unhandled error.
        for entry in &self.entries {
            if let Some(staging) = &entry.staging {
                let _ = remove_tree_best_effort(&entry.parent, staging, &entry.desired.tree);
            }
        }
    }
}

fn abort_entry(workspace: &SafeFs, entry: &mut RestoreEntry<'_>) -> WorkspaceResult<()> {
    if !entry.installed && entry.previous.is_none() {
        return Ok(());
    }
    let mut discarded = None;
    let mut guards = Vec::new();
    if entry.installed {
        let authorization = &entry.desired.fingerprint;
        let isolate = (|| {
            check_restore_tree(workspace, &entry.parent, &entry.leaf, authorization)?;
            let name = temporary_name(".forgemcp-restore-aborted");
            rename_copy_entry(&entry.parent, &entry.leaf, &name).map_err(|error| {
                WorkspaceError::io("Rollback compensation target could not be isolated.", error)
            })?;
            entry.installed = false;
            discarded = Some(name.clone());
            guard_restore_files(
                workspace,
                &entry.parent,
                &name,
                &entry.desired.tree,
                &mut guards,
            )?;
            check_restore_tree(workspace, &entry.parent, &name, authorization)
        })();
        if let Err(error) = isolate {
            if let Some(name) = &discarded {
                if matches!(entry.desired.tree, SnapshotTree::Directory(_)) {
                    guards.clear();
                }
                if rename_copy_entry(&entry.parent, name, &entry.leaf).is_ok() {
                    entry.installed = true;
                    discarded = None;
                }
            }
            return Err(recovery_error(entry, discarded.as_deref(), error));
        }
    }
    if let Some(previous) = &entry.previous {
        if matches!(entry.current.tree, SnapshotTree::Directory(_)) {
            entry.guards.clear();
        }
        if let Err(error) = rename_copy_entry(&entry.parent, previous, &entry.leaf) {
            // The destination may have appeared while compensation was in progress.
            // Neither the new destination nor either isolated object can be discarded.
            return Err(recovery_error(
                entry,
                discarded.as_deref(),
                WorkspaceError::io(
                    "Rollback compensation refused to replace the current path.",
                    error,
                ),
            ));
        }
        entry.previous = None;
    }
    check_restore_tree(
        workspace,
        &entry.parent,
        &entry.leaf,
        &entry.current.fingerprint,
    )
    .map_err(|error| recovery_error(entry, discarded.as_deref(), error))?;
    drop(guards);
    if let Some(discarded) = discarded {
        remove_verified_tree(workspace, &entry.parent, &discarded, &entry.desired.tree)
            .map_err(|error| recovery_error(entry, Some(&discarded), error))?;
    }
    Ok(())
}

fn recovery_error(
    entry: &RestoreEntry<'_>,
    other: Option<&str>,
    error: WorkspaceError,
) -> WorkspaceError {
    let paths = entry
        .previous
        .as_deref()
        .into_iter()
        .chain(other)
        .map(|leaf| copy_relative_path(&entry.parent_path, leaf))
        .collect::<Vec<_>>();
    if paths.is_empty() {
        return WorkspaceError::denied(format!(
            "{error} The current project path was preserved at {}.",
            entry.desired.path
        ));
    }
    WorkspaceError::denied(format!(
        "{error} Recovery objects were preserved at {}.",
        paths.join(", ")
    ))
}

fn check_restore_tree(
    workspace: &SafeFs,
    parent: &Dir,
    leaf: &str,
    expected: &str,
) -> WorkspaceResult<()> {
    let tree = match parent.symlink_metadata(leaf) {
        Ok(metadata) if metadata.is_symlink() => {
            return Err(WorkspaceError::denied(
                "Rollback refuses links and junctions.",
            ));
        }
        Ok(metadata) if metadata.is_dir() => capture_directory(
            workspace,
            open_child_directory(parent, leaf)?,
            &mut 0,
            &mut 0,
        )?,
        Ok(metadata) if metadata.is_file() => SnapshotTree::File(read_required_file(
            workspace,
            parent,
            leaf,
            MAX_HISTORY_BYTES,
        )?),
        Ok(_) => {
            return Err(WorkspaceError::denied(
                "Rollback target is not a regular file or directory.",
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => SnapshotTree::Missing,
        Err(error) => {
            return Err(WorkspaceError::io(
                "Rollback target could not be inspected.",
                error,
            ));
        }
    };
    if fingerprint_tree(&tree) != expected {
        return Err(WorkspaceError::denied(format!(
            "Rollback refused because {leaf} changed after its expected state was recorded."
        )));
    }
    Ok(())
}

fn guard_restore_files(
    workspace: &SafeFs,
    parent: &Dir,
    leaf: &str,
    tree: &SnapshotTree,
    guards: &mut Vec<File>,
) -> WorkspaceResult<()> {
    match tree {
        SnapshotTree::Missing => Ok(()),
        SnapshotTree::File(data) => {
            let guard = verify_copy_destination(
                workspace,
                parent,
                leaf,
                InspectionType::File,
                &sha256(data),
            )?
            .ok_or_else(|| WorkspaceError::denied("Rollback file guard is unavailable."))?;
            guards.push(guard);
            Ok(())
        }
        SnapshotTree::Directory(children) => {
            let directory = open_child_directory(parent, leaf)?;
            for (name, child) in children {
                guard_restore_files(workspace, &directory, name, child, guards)?;
            }
            Ok(())
        }
    }
}

fn remove_verified_tree(
    workspace: &SafeFs,
    parent: &Dir,
    leaf: &str,
    tree: &SnapshotTree,
) -> WorkspaceResult<()> {
    match tree {
        SnapshotTree::Missing => Ok(()),
        SnapshotTree::File(data) => {
            let _guard = verify_copy_destination(
                workspace,
                parent,
                leaf,
                InspectionType::File,
                &sha256(data),
            )?;
            parent.remove_file(leaf).map_err(|error| {
                WorkspaceError::io("Rollback recovery file could not be removed.", error)
            })
        }
        SnapshotTree::Directory(children) => {
            let directory = open_child_directory(parent, leaf)?;
            for (name, child) in children {
                remove_verified_tree(workspace, &directory, name, child)?;
            }
            drop(directory);
            // New IDE entries make this fail instead of being recursively deleted.
            parent.remove_dir(leaf).map_err(|error| {
                WorkspaceError::io(
                    "Rollback recovery directory is no longer empty or could not be removed.",
                    error,
                )
            })
        }
    }
}

fn validate_restore_tree(
    tree: &SnapshotTree,
    entries: &mut usize,
    bytes: &mut usize,
) -> WorkspaceResult<()> {
    match tree {
        SnapshotTree::Missing => Ok(()),
        SnapshotTree::File(data) => consume_history_budget(entries, bytes, data.len()),
        SnapshotTree::Directory(children) => {
            consume_history_budget(entries, bytes, 0)?;
            let mut names = HashSet::new();
            for (name, child) in children {
                let path = ProjectPath::parse(name)?;
                let comparable = if cfg!(windows) {
                    name.to_lowercase()
                } else {
                    name.clone()
                };
                if path.segments().len() != 1
                    || path.portable() != *name
                    || !names.insert(comparable)
                    || matches!(child, SnapshotTree::Missing)
                {
                    return Err(WorkspaceError::denied(
                        "Rollback tree contains invalid or duplicate child names.",
                    ));
                }
                validate_restore_tree(child, entries, bytes)?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(temporary_name("forgemcp-restore-test"));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn assert_no_staging(&self) {
            assert!(fs::read_dir(&self.0).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".forgemcp-restore-")
            }));
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn two_file_states(
        workspace: &SafeFs,
        fixture: &Fixture,
    ) -> (Vec<HistorySnapshot>, Vec<HistorySnapshot>) {
        let paths = ["a.txt".to_owned(), "b.txt".to_owned()];
        fs::write(fixture.0.join("a.txt"), "before-a").unwrap();
        fs::write(fixture.0.join("b.txt"), "before-b").unwrap();
        let before = workspace.capture_history_snapshots(&paths).unwrap();
        fs::write(fixture.0.join("a.txt"), "after-a").unwrap();
        fs::write(fixture.0.join("b.txt"), "after-b").unwrap();
        let after = workspace.capture_history_snapshots(&paths).unwrap();
        (before, after)
    }

    #[test]
    fn later_stale_path_refuses_before_any_restore_or_staging() {
        let fixture = Fixture::new();
        let workspace = SafeFs::open(&fixture.0).unwrap();
        let (before, after) = two_file_states(&workspace, &fixture);
        fs::write(fixture.0.join("b.txt"), "ide-b").unwrap();
        assert!(workspace.prepare_history_restore(&before, &after).is_err());
        assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"after-a");
        assert_eq!(fs::read(fixture.0.join("b.txt")).unwrap(), b"ide-b");
        fixture.assert_no_staging();
    }

    #[test]
    fn later_install_failure_restores_every_isolated_original_and_allows_retry() {
        let fixture = Fixture::new();
        let workspace = SafeFs::open(&fixture.0).unwrap();
        let (before, after) = two_file_states(&workspace, &fixture);
        let mut transaction = workspace.prepare_history_restore(&before, &after).unwrap();
        // Emulate a publish I/O failure on the second path after all staging succeeded.
        let second_stage = transaction.entries[1].staging.as_ref().unwrap();
        fs::remove_file(fixture.0.join(second_stage)).unwrap();
        assert!(transaction.apply().is_err());
        assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"before-a");
        assert!(transaction.apply().is_err());
        transaction.abort().unwrap();
        drop(transaction);
        assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"after-a");
        assert_eq!(fs::read(fixture.0.join("b.txt")).unwrap(), b"after-b");
        fixture.assert_no_staging();
        let mut retry = workspace.prepare_history_restore(&before, &after).unwrap();
        retry.apply().unwrap();
        retry.finish().unwrap();
        assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"before-a");
        assert_eq!(fs::read(fixture.0.join("b.txt")).unwrap(), b"before-b");
        fixture.assert_no_staging();
    }

    #[test]
    fn abort_reverses_created_deleted_and_replaced_trees() {
        let fixture = Fixture::new();
        let workspace = SafeFs::open(&fixture.0).unwrap();
        fs::create_dir(fixture.0.join("directory")).unwrap();
        fs::write(fixture.0.join("directory/old.txt"), "old").unwrap();
        fs::write(fixture.0.join("deleted.txt"), "deleted").unwrap();
        let paths = [
            "created.txt".into(),
            "deleted.txt".into(),
            "directory".into(),
        ];
        let before = workspace.capture_history_snapshots(&paths).unwrap();
        fs::write(fixture.0.join("created.txt"), "created").unwrap();
        fs::remove_file(fixture.0.join("deleted.txt")).unwrap();
        fs::remove_file(fixture.0.join("directory/old.txt")).unwrap();
        fs::write(fixture.0.join("directory/new.txt"), "new").unwrap();
        let after = workspace.capture_history_snapshots(&paths).unwrap();
        let mut transaction = workspace.prepare_history_restore(&before, &after).unwrap();
        transaction.apply().unwrap();
        assert!(!fixture.0.join("created.txt").exists());
        assert_eq!(fs::read(fixture.0.join("deleted.txt")).unwrap(), b"deleted");
        assert_eq!(
            fs::read(fixture.0.join("directory/old.txt")).unwrap(),
            b"old"
        );
        transaction.abort().unwrap();
        drop(transaction);
        assert_eq!(fs::read(fixture.0.join("created.txt")).unwrap(), b"created");
        assert!(!fixture.0.join("deleted.txt").exists());
        assert_eq!(
            fs::read(fixture.0.join("directory/new.txt")).unwrap(),
            b"new"
        );
        fixture.assert_no_staging();
        let mut retry = workspace.prepare_history_restore(&before, &after).unwrap();
        retry.apply().unwrap();
        retry.finish().unwrap();
        assert!(!fixture.0.join("created.txt").exists());
        assert_eq!(fs::read(fixture.0.join("deleted.txt")).unwrap(), b"deleted");
        assert_eq!(
            fs::read(fixture.0.join("directory/old.txt")).unwrap(),
            b"old"
        );
        fixture.assert_no_staging();
    }

    #[test]
    fn abort_preserves_ide_write_and_reports_the_original_recovery_path() {
        let fixture = Fixture::new();
        let workspace = SafeFs::open(&fixture.0).unwrap();
        let (before, after) = two_file_states(&workspace, &fixture);
        let mut transaction = workspace.prepare_history_restore(&before, &after).unwrap();
        transaction.apply().unwrap();
        let previous = transaction.entries[0].previous.clone().unwrap();
        fs::write(fixture.0.join("a.txt"), "ide-a").unwrap();
        let error = transaction.abort().unwrap_err();
        assert!(error.message().contains(&previous));
        drop(transaction);
        assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"ide-a");
        assert_eq!(fs::read(fixture.0.join(previous)).unwrap(), b"after-a");
        assert_eq!(fs::read(fixture.0.join("b.txt")).unwrap(), b"after-b");
    }

    #[test]
    fn abort_never_replaces_a_new_destination_when_restoring_an_original() {
        let fixture = Fixture::new();
        let workspace = SafeFs::open(&fixture.0).unwrap();
        let paths = ["created.txt".to_owned()];
        let before = workspace.capture_history_snapshots(&paths).unwrap();
        fs::write(fixture.0.join("created.txt"), "created").unwrap();
        let after = workspace.capture_history_snapshots(&paths).unwrap();
        let mut transaction = workspace.prepare_history_restore(&before, &after).unwrap();
        transaction.apply().unwrap();
        let previous = transaction.entries[0].previous.clone().unwrap();
        fs::write(fixture.0.join("created.txt"), "ide-created").unwrap();
        assert!(
            transaction
                .abort()
                .unwrap_err()
                .message()
                .contains(&previous)
        );
        drop(transaction);
        assert_eq!(
            fs::read(fixture.0.join("created.txt")).unwrap(),
            b"ide-created"
        );
        assert_eq!(fs::read(fixture.0.join(previous)).unwrap(), b"created");
    }

    #[test]
    fn finish_preserves_late_directory_children_and_never_compensates() {
        let fixture = Fixture::new();
        let workspace = SafeFs::open(&fixture.0).unwrap();
        fs::create_dir(fixture.0.join("directory")).unwrap();
        fs::write(fixture.0.join("directory/old.txt"), "before").unwrap();
        let paths = ["directory".to_owned()];
        let before = workspace.capture_history_snapshots(&paths).unwrap();
        fs::remove_file(fixture.0.join("directory/old.txt")).unwrap();
        fs::write(fixture.0.join("directory/new.txt"), "after").unwrap();
        let after = workspace.capture_history_snapshots(&paths).unwrap();
        let mut transaction = workspace.prepare_history_restore(&before, &after).unwrap();
        transaction.apply().unwrap();
        let previous = transaction.entries[0].previous.clone().unwrap();
        fs::write(fixture.0.join(&previous).join("ide.txt"), "ide").unwrap();
        assert!(
            transaction
                .finish()
                .unwrap_err()
                .message()
                .contains(&previous)
        );
        assert_eq!(
            fs::read(fixture.0.join("directory/old.txt")).unwrap(),
            b"before"
        );
        assert_eq!(
            fs::read(fixture.0.join(previous).join("ide.txt")).unwrap(),
            b"ide"
        );
    }

    #[test]
    fn a_missing_parent_cannot_change_the_restore_boundary() {
        let fixture = Fixture::new();
        let workspace = SafeFs::open(&fixture.0).unwrap();
        fs::create_dir(fixture.0.join("directory")).unwrap();
        let paths = ["directory/file.txt".to_owned()];
        let before = workspace.capture_history_snapshots(&paths).unwrap();
        let after = before.clone();
        fs::remove_dir(fixture.0.join("directory")).unwrap();
        assert!(workspace.prepare_history_restore(&before, &after).is_err());
        assert!(!fixture.0.join("directory").exists());
        fixture.assert_no_staging();
    }
}
