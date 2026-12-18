use super::*;

pub(super) struct Fixture {
    pub(super) base: PathBuf,
    pub(super) project: PathBuf,
    pub(super) state: PathBuf,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let base =
            std::env::temp_dir().join(format!("forgemcp-history-record-{}", new_uuid().unwrap()));
        fs::create_dir(&base).unwrap();
        let base = fs::canonicalize(base).unwrap();
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&state).unwrap();
        Self {
            base,
            project,
            state,
        }
    }

    pub(super) fn open(&self) -> (SafeFs, ProjectHistory) {
        let workspace = SafeFs::open(&self.project).unwrap();
        let history = ProjectHistory::open(&workspace, &self.state).unwrap();
        (workspace, history)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let canonical = fs::canonicalize(&self.base).unwrap();
        assert_eq!(canonical, self.base);
        assert!(canonical.starts_with(fs::canonicalize(std::env::temp_dir()).unwrap()));
        assert!(
            canonical
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("forgemcp-history-record-")
        );
        fs::remove_dir_all(canonical).unwrap();
    }
}

fn directories_with_suffix(history: &ProjectHistory, suffix: &str) -> Vec<PathBuf> {
    fs::read_dir(&history.project_state_root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with(suffix)
        })
        .collect()
}

fn block_metadata_install(history: &ProjectHistory) {
    let staging = directories_with_suffix(history, ".tmp");
    assert_eq!(staging.len(), 1);
    fs::create_dir(staging[0].join("metadata.json")).unwrap();
}

#[test]
fn nested_directory_creation_records_fixed_boundaries_and_rolls_back_only_created_parents() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.project.join("existing")).unwrap();
    fs::write(fixture.project.join("existing/keep.txt"), b"keep").unwrap();
    let (workspace, history) = fixture.open();
    for (path, boundary) in [
        ("new/child/grandchild", "new"),
        ("existing/new/child", "existing/new"),
    ] {
        let recorded = history
            .record_change(
                &workspace,
                "create_project_directory",
                &[path.to_owned()],
                None,
                || workspace.create_directory(path),
            )
            .unwrap();
        assert!(recorded.result.created);
        let change = recorded.change.unwrap();
        assert_eq!(change.paths, [boundary]);
        assert!(fixture.project.join(path).is_dir());
        let noop = history
            .record_change(
                &workspace,
                "create_project_directory",
                &[path.to_owned()],
                None,
                || workspace.create_directory(path),
            )
            .unwrap();
        assert!(!noop.result.created);
        assert!(noop.change.is_none());
        history.rollback(&workspace, &change.id).unwrap();
        assert!(!fixture.project.join(boundary).exists());
        assert_eq!(
            fs::read(fixture.project.join("existing/keep.txt")).unwrap(),
            b"keep"
        );
    }
}

#[test]
fn fixed_snapshot_capture_does_not_broaden_a_boundary_when_its_parent_disappears() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.project.join("parent/child")).unwrap();
    let (workspace, _history) = fixture.open();
    let paths = ["parent/child".to_owned()];
    assert_eq!(
        workspace.capture_history_snapshots(&paths).unwrap()[0].path,
        paths[0]
    );
    fs::remove_dir(fixture.project.join("parent/child")).unwrap();
    fs::remove_dir(fixture.project.join("parent")).unwrap();
    let after = workspace.capture_history_snapshots_at(&paths).unwrap();
    assert_eq!(after[0].path, paths[0]);
    assert!(matches!(after[0].tree, SnapshotTree::Missing));
    for invalid in [".", "../outside", "parent/./child"] {
        assert!(
            workspace
                .capture_history_snapshots_at(&[invalid.to_owned()])
                .is_err()
        );
    }
}

#[test]
fn nested_directory_audit_failure_restores_the_entire_original_boundary() {
    let fixture = Fixture::new();
    let (workspace, history) = fixture.open();
    let error = history
        .record_change(
            &workspace,
            "create_project_directory",
            &["new/child".to_owned()],
            None,
            || {
                let result = workspace.create_directory("new/child")?;
                block_metadata_install(&history);
                Ok(result)
            },
        )
        .unwrap_err();
    assert!(error.message().contains("was reverted"), "{error}");
    assert!(!fixture.project.join("new").exists());
    assert!(history.list_changes(&workspace, 100).unwrap().is_empty());
    assert!(directories_with_suffix(&history, ".tmp").is_empty());
    assert!(directories_with_suffix(&history, ".recovery").is_empty());
}

#[test]
fn unverifiable_after_state_preserves_before_backups_across_reopening() {
    let fixture = Fixture::new();
    fs::write(fixture.project.join("a.txt"), b"before").unwrap();
    let (workspace, history) = fixture.open();
    let error = history
        .record_change(
            &workspace,
            "write_project_text_file",
            &["a.txt".to_owned()],
            None,
            || {
                // A concurrent writer grows the result beyond the capture budget.
                File::create(fixture.project.join("a.txt"))
                    .unwrap()
                    .set_len(MAX_HISTORY_BYTES as u64 + 1)
                    .unwrap();
                Ok(())
            },
        )
        .unwrap_err();
    assert!(error.message().contains("could not be verified"), "{error}");
    let recovery = directories_with_suffix(&history, ".recovery");
    assert_eq!(recovery.len(), 1);
    assert!(
        error
            .message()
            .contains(recovery[0].file_name().unwrap().to_str().unwrap())
    );
    assert_eq!(fs::read(recovery[0].join("before/0")).unwrap(), b"before");
    assert_eq!(
        fs::metadata(fixture.project.join("a.txt")).unwrap().len(),
        MAX_HISTORY_BYTES as u64 + 1
    );
    drop(history);
    let reopened = ProjectHistory::open(&workspace, &fixture.state).unwrap();
    assert!(reopened.list_changes(&workspace, 100).unwrap().is_empty());
    assert_eq!(fs::read(recovery[0].join("before/0")).unwrap(), b"before");
}

#[test]
fn failed_action_keeps_concurrent_changes_and_retains_recovery_only_when_needed() {
    let fixture = Fixture::new();
    fs::write(fixture.project.join("a.txt"), b"before").unwrap();
    let (workspace, history) = fixture.open();
    for changed in [false, true] {
        let error = history
            .record_change::<(), _>(
                &workspace,
                "write_project_text_file",
                &["a.txt".to_owned()],
                None,
                || {
                    if changed {
                        fs::write(fixture.project.join("a.txt"), b"IDE content").unwrap();
                    }
                    Err(WorkspaceError::denied("revision conflict"))
                },
            )
            .unwrap_err();
        assert!(error.message().contains("revision conflict"));
        assert_eq!(
            directories_with_suffix(&history, ".recovery").len(),
            usize::from(changed)
        );
        assert!(directories_with_suffix(&history, ".tmp").is_empty());
    }
    assert_eq!(
        fs::read(fixture.project.join("a.txt")).unwrap(),
        b"IDE content"
    );
    assert!(history.list_changes(&workspace, 100).unwrap().is_empty());
}

#[test]
fn audit_failure_uses_verified_after_state_and_never_restores_over_a_later_edit() {
    let fixture = Fixture::new();
    fs::write(fixture.project.join("a.txt"), b"before").unwrap();
    let (workspace, history) = fixture.open();
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    let error = history
        .record_change_with_snapshots(
            &workspace,
            "write_project_text_file",
            &["a.txt".to_owned()],
            None,
            |_| {
                let result =
                    workspace.write_text_file_recorded("a.txt", "after", Some(&revision))?;
                fs::write(fixture.project.join("a.txt"), b"IDE later").unwrap();
                block_metadata_install(&history);
                Ok(result)
            },
        )
        .unwrap_err();
    assert!(
        error
            .message()
            .contains("could not be audited or fully restored"),
        "{error}"
    );
    assert_eq!(
        fs::read(fixture.project.join("a.txt")).unwrap(),
        b"IDE later"
    );
    let recovery = directories_with_suffix(&history, ".recovery");
    assert_eq!(recovery.len(), 1);
    assert_eq!(fs::read(recovery[0].join("before/0")).unwrap(), b"before");
    assert!(history.list_changes(&workspace, 100).unwrap().is_empty());
}

fn fill_rollback_capacity(fixture: &Fixture, workspace: &SafeFs, history: &ProjectHistory) {
    for index in 0..MAX_HISTORY_CHANGES {
        let path = format!("{index}.txt");
        fs::write(fixture.project.join(&path), b"before").unwrap();
        let revision = workspace.inspect_path(&path).unwrap().revision;
        history
            .record_change_with_snapshots(
                workspace,
                "write_project_text_file",
                std::slice::from_ref(&path),
                None,
                |_| workspace.write_text_file_recorded(&path, "after", Some(&revision)),
            )
            .unwrap();
    }
}

fn authenticated_metadata(history: &ProjectHistory) -> Vec<(PathBuf, Vec<u8>)> {
    let mut entries = history
        .stored_changes()
        .unwrap()
        .into_iter()
        .map(|(root, change)| {
            assert!(matches!(change.status, ChangeStatus::Applied));
            assert_eq!(fs::read(root.join("before/0")).unwrap(), b"before");
            let metadata = fs::read(root.join("metadata.json")).unwrap();
            (root, metadata)
        })
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

#[test]
fn failed_noop_and_unaudited_changes_do_not_expire_existing_rollback_records() {
    let fixture = Fixture::new();
    let (workspace, history) = fixture.open();
    fill_rollback_capacity(&fixture, &workspace, &history);
    let original = authenticated_metadata(&history);
    assert_eq!(original.len(), MAX_HISTORY_CHANGES);
    let revision = workspace.inspect_path("0.txt").unwrap().revision;
    let stale = "0".repeat(64);
    let paths = ["0.txt".to_owned()];
    let error = history
        .record_change_with_snapshots(&workspace, "write_project_text_file", &paths, None, |_| {
            workspace.write_text_file_recorded("0.txt", "rejected", Some(&stale))
        })
        .unwrap_err();
    assert!(error.message().contains("revision changed"), "{error}");
    assert_eq!(authenticated_metadata(&history), original);
    let noop = history
        .record_change_with_snapshots(&workspace, "write_project_text_file", &paths, None, |_| {
            workspace.write_text_file_recorded("0.txt", "after", Some(&revision))
        })
        .unwrap();
    assert!(noop.change.is_none());
    assert_eq!(authenticated_metadata(&history), original);
    let failed = history
        .record_change_with_snapshots(&workspace, "write_project_text_file", &paths, None, |_| {
            let result =
                workspace.write_text_file_recorded("0.txt", "temporary", Some(&revision))?;
            block_metadata_install(&history);
            Ok(result)
        })
        .unwrap_err();
    assert!(failed.message().contains("was reverted"), "{failed}");
    assert_eq!(fs::read(fixture.project.join("0.txt")).unwrap(), b"after");
    assert_eq!(authenticated_metadata(&history), original);
    // The oldest record remains usable, rather than merely retaining its label.
    let oldest = history
        .stored_changes()
        .unwrap()
        .into_iter()
        .min_by(|left, right| compare_changes(&left.1, &right.1))
        .unwrap()
        .1;
    history.rollback(&workspace, &oldest.id).unwrap();
    assert_eq!(
        fs::read(fixture.project.join(&oldest.paths[0])).unwrap(),
        b"before"
    );
}

#[cfg(windows)]
#[test]
fn committed_expiration_failure_is_reported_and_blocks_new_work_until_repaired() {
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = Fixture::new();
    let (workspace, history) = fixture.open();
    fill_rollback_capacity(&fixture, &workspace, &history);
    let oldest = history
        .stored_changes()
        .unwrap()
        .into_iter()
        .min_by(|left, right| compare_changes(&left.1, &right.1))
        .unwrap()
        .0;
    // Actual Windows sharing rules prevent atomic metadata replacement.
    let locked = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(oldest.join("metadata.json"))
        .unwrap();
    let error = history
        .record_change(
            &workspace,
            "write_project_text_file",
            &["committed.txt".to_owned()],
            None,
            || workspace.write_text_file("committed.txt", "committed", None),
        )
        .unwrap_err();
    assert!(
        error.message().contains("was applied and recorded"),
        "{error}"
    );
    assert_eq!(
        fs::read(fixture.project.join("committed.txt")).unwrap(),
        b"committed"
    );
    let committed = history
        .stored_changes()
        .unwrap()
        .into_iter()
        .find(|(_, change)| change.paths == ["committed.txt"])
        .unwrap()
        .1;
    assert!(error.message().contains(&committed.id));
    assert!(matches!(committed.status, ChangeStatus::Applied));
    drop(history);
    let reopened = ProjectHistory::open(&workspace, &fixture.state).unwrap();
    let mut ran = false;
    assert!(
        reopened
            .record_change(
                &workspace,
                "write_project_text_file",
                &["blocked.txt".to_owned()],
                None,
                || {
                    ran = true;
                    workspace.write_text_file("blocked.txt", "must not run", None)
                }
            )
            .is_err()
    );
    assert!(!ran);
    assert!(!fixture.project.join("blocked.txt").exists());
    drop(locked);
    reopened
        .record_change(
            &workspace,
            "write_project_text_file",
            &["next.txt".to_owned()],
            None,
            || workspace.write_text_file("next.txt", "next", None),
        )
        .unwrap();
    let stored = reopened.stored_changes().unwrap();
    assert_eq!(
        stored
            .iter()
            .filter(|(_, change)| matches!(change.status, ChangeStatus::Applied))
            .count(),
        MAX_HISTORY_CHANGES
    );
    reopened.rollback(&workspace, &committed.id).unwrap();
    assert!(!fixture.project.join("committed.txt").exists());
}
