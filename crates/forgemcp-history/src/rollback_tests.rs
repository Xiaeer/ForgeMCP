use super::*;
use forgemcp_workspace::TextChangeOperation;
use std::cell::Cell;
#[cfg(windows)]
use std::cell::RefCell;
use std::rc::Rc;

struct Fixture {
    base: PathBuf,
    project: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let base =
            std::env::temp_dir().join(format!("forgemcp-history-rollback-{}", new_uuid().unwrap()));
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

    fn open(&self) -> (SafeFs, ProjectHistory) {
        let workspace = SafeFs::open(&self.project).unwrap();
        let history = ProjectHistory::open(&workspace, &self.state).unwrap();
        (workspace, history)
    }

    fn seed_pair(&self) {
        fs::write(self.project.join("a.txt"), b"a-before").unwrap();
        fs::write(self.project.join("b.txt"), b"b-before").unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Only the unique fixture created above may be recursively removed.
        let canonical = fs::canonicalize(&self.base).unwrap();
        assert_eq!(canonical, self.base);
        assert!(canonical.starts_with(fs::canonicalize(std::env::temp_dir()).unwrap()));
        assert!(
            canonical
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("forgemcp-history-rollback-")
        );
        let handle = checked_directory(&canonical, "Rollback test fixture").unwrap();
        drop(handle);
        fs::remove_dir_all(canonical).unwrap();
    }
}

struct Hooks;

impl Hooks {
    fn new(fail_metadata: bool, hook: impl Fn(RollbackCheckpoint) + 'static) -> Self {
        ROLLBACK_TEST_HOOK.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(Box::new(hook));
        });
        FAIL_ROLLBACK_METADATA_WRITE.with(|flag| {
            assert!(!flag.get());
            flag.set(fail_metadata);
        });
        Self
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        ROLLBACK_TEST_HOOK.with(|slot| *slot.borrow_mut() = None);
        FAIL_ROLLBACK_METADATA_WRITE.with(|flag| flag.set(false));
    }
}

fn write_pair(workspace: &SafeFs, history: &ProjectHistory) -> String {
    let paths = ["a.txt".to_owned(), "b.txt".to_owned()];
    let operations = paths
        .iter()
        .zip(["a-after", "b-after"])
        .map(|(path, content)| TextChangeOperation::Write {
            path: path.clone(),
            content: content.to_owned(),
            expected_revision: Some(workspace.inspect_path(path).unwrap().revision),
        })
        .collect::<Vec<_>>();
    history
        .record_change_with_snapshots(
            workspace,
            "apply_project_text_changes",
            &paths,
            None,
            |before| workspace.apply_text_changes_recorded(&operations, before),
        )
        .unwrap()
        .change
        .unwrap()
        .id
}

fn metadata_bytes(history: &ProjectHistory, id: &str) -> Vec<u8> {
    fs::read(history.project_state_root.join(id).join("metadata.json")).unwrap()
}

fn assert_applied_intact(history: &ProjectHistory, id: &str, metadata: &[u8]) {
    let root = history.project_state_root.join(id);
    let change = history.read_change(&root).unwrap();
    assert!(matches!(change.status, ChangeStatus::Applied));
    assert!(change.rolled_back_at.is_none());
    assert_eq!(metadata_bytes(history, id), metadata);
    let backups = load_backups(&root, &change).unwrap();
    assert_eq!(backups.len(), change.before.len());
    for (backup, expected) in backups.iter().zip(&change.before) {
        assert_eq!(backup.fingerprint, expected.fingerprint);
    }
}

fn assert_pair(project: &Path, a: &[u8], b: &[u8]) {
    assert_eq!(fs::read(project.join("a.txt")).unwrap(), a);
    assert_eq!(fs::read(project.join("b.txt")).unwrap(), b);
}

#[test]
fn preexisting_later_conflict_leaves_every_path_unchanged_and_can_be_retried() {
    let fixture = Fixture::new();
    fixture.seed_pair();
    let (workspace, history) = fixture.open();
    let id = write_pair(&workspace, &history);
    let metadata = metadata_bytes(&history, &id);
    fs::write(fixture.project.join("b.txt"), b"IDE b").unwrap();

    for _ in 0..2 {
        let error = history.rollback(&workspace, &id).unwrap_err();
        assert!(error.message().contains("b.txt"), "{error}");
        assert_pair(&fixture.project, b"a-after", b"IDE b");
        assert_applied_intact(&history, &id, &metadata);
    }

    fs::write(fixture.project.join("b.txt"), b"b-after").unwrap();
    let rolled_back = history.rollback(&workspace, &id).unwrap();
    assert!(matches!(rolled_back.status, ChangeStatus::RolledBack));
    assert_pair(&fixture.project, b"a-before", b"b-before");
}

#[test]
fn edit_after_preparation_is_rejected_without_losing_the_edit() {
    let fixture = Fixture::new();
    fixture.seed_pair();
    let (workspace, history) = fixture.open();
    let id = write_pair(&workspace, &history);
    let metadata = metadata_bytes(&history, &id);
    let project = fixture.project.clone();
    let prepared = Rc::new(Cell::new(false));
    let observed = Rc::clone(&prepared);
    let hooks = Hooks::new(false, move |phase| {
        if matches!(phase, RollbackCheckpoint::Prepared) {
            observed.set(true);
            // An editor can atomically save a new inode even while the old
            // version is held open by a reader that denies shared writes.
            let temporary = project.join("ide-save.tmp");
            fs::write(&temporary, b"IDE after preflight").unwrap();
            fs::rename(&temporary, project.join("b.txt")).unwrap();
        }
    });

    history.rollback(&workspace, &id).unwrap_err();
    assert!(prepared.get());
    assert_pair(&fixture.project, b"a-after", b"IDE after preflight");
    assert_applied_intact(&history, &id, &metadata);
    drop(hooks);

    fs::write(fixture.project.join("b.txt"), b"b-after").unwrap();
    history.rollback(&workspace, &id).unwrap();
    assert_pair(&fixture.project, b"a-before", b"b-before");
}

#[test]
fn metadata_commit_failure_restores_applied_state_and_retries_after_reopen() {
    let fixture = Fixture::new();
    fixture.seed_pair();
    let (workspace, history) = fixture.open();
    let id = write_pair(&workspace, &history);
    let metadata = metadata_bytes(&history, &id);
    let applied = Rc::new(Cell::new(false));
    let observed = Rc::clone(&applied);
    let project = fixture.project.clone();
    let hooks = Hooks::new(true, move |phase| {
        if matches!(phase, RollbackCheckpoint::Applied) {
            observed.set(true);
            assert_pair(&project, b"a-before", b"b-before");
        }
    });

    let error = history.rollback(&workspace, &id).unwrap_err();
    assert!(applied.get());
    assert!(error.message().contains("metadata"), "{error}");
    assert_pair(&fixture.project, b"a-after", b"b-after");
    assert_applied_intact(&history, &id, &metadata);
    drop(hooks);
    drop(history);

    let reopened = ProjectHistory::open(&workspace, &fixture.state).unwrap();
    assert_applied_intact(&reopened, &id, &metadata);
    let rolled_back = reopened.rollback(&workspace, &id).unwrap();
    assert!(matches!(rolled_back.status, ChangeStatus::RolledBack));
    assert_pair(&fixture.project, b"a-before", b"b-before");
    let root = reopened.project_state_root.join(&id);
    let stored = reopened.read_change(&root).unwrap();
    assert_eq!(stored.backup_bytes, 0);
    assert!(stored.before.iter().all(|item| item.backup.is_none()));
    assert!(!root.join("before").exists());
}

#[test]
fn failed_metadata_commit_preserves_a_concurrent_edit_and_reports_saved_content() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.project.join("a")).unwrap();
    fs::write(fixture.project.join("a/content.txt"), b"a-before").unwrap();
    fs::write(fixture.project.join("b.txt"), b"b-before").unwrap();
    let (workspace, history) = fixture.open();
    let a_revision = workspace.inspect_path("a/content.txt").unwrap().revision;
    let b_revision = workspace.inspect_path("b.txt").unwrap().revision;
    let id = history
        .record_change(
            &workspace,
            "apply_project_text_changes",
            &["a".to_owned(), "b.txt".to_owned()],
            None,
            || {
                workspace.write_text_file("a/content.txt", "a-after", Some(&a_revision))?;
                workspace.write_text_file("b.txt", "b-after", Some(&b_revision))
            },
        )
        .unwrap()
        .change
        .unwrap()
        .id;
    let metadata = metadata_bytes(&history, &id);
    let project = fixture.project.clone();
    let hooks = Hooks::new(true, move |phase| {
        if matches!(phase, RollbackCheckpoint::Applied) {
            fs::write(project.join("a/ide-new.txt"), b"keep IDE contents").unwrap();
        }
    });

    let error = history.rollback(&workspace, &id).unwrap_err();
    assert_eq!(
        fs::read(fixture.project.join("a/ide-new.txt")).unwrap(),
        b"keep IDE contents"
    );
    assert_eq!(
        fs::read(fixture.project.join("a/content.txt")).unwrap(),
        b"a-before"
    );
    assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"b-after");
    assert_applied_intact(&history, &id, &metadata);

    // Find the actual preserved tree by its bytes, rather than assuming a
    // particular private staging prefix. The error must name that exact tree.
    let retained = fs::read_dir(&fixture.project)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name() != "a")
        .find(|entry| {
            fs::read(entry.path().join("content.txt")).is_ok_and(|contents| contents == b"a-after")
        })
        .expect("the previous applied directory must remain recoverable");
    let retained_name = retained.file_name().into_string().unwrap();
    assert!(error.message().contains(&retained_name), "{error}");
    drop(hooks);
}

#[test]
fn cleanup_failure_keeps_committed_rollback_and_reports_preserved_ide_content() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.project.join("a")).unwrap();
    fs::write(fixture.project.join("a/content.txt"), b"a-before").unwrap();
    let (workspace, history) = fixture.open();
    let revision = workspace.inspect_path("a/content.txt").unwrap().revision;
    let id = history
        .record_change(&workspace, "write", &["a".to_owned()], None, || {
            workspace.write_text_file("a/content.txt", "a-after", Some(&revision))
        })
        .unwrap()
        .change
        .unwrap()
        .id;
    let retained = Rc::new(std::cell::RefCell::new(None::<PathBuf>));
    let hook_retained = Rc::clone(&retained);
    let project = fixture.project.clone();
    let _hooks = Hooks::new(false, move |phase| {
        if phase == RollbackCheckpoint::Applied {
            let previous = fs::read_dir(&project)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    fs::read(path.join("content.txt")).is_ok_and(|data| data == b"a-after")
                })
                .unwrap();
            fs::write(previous.join("ide-new.txt"), b"late IDE content").unwrap();
            *hook_retained.borrow_mut() = Some(previous);
        }
    });
    let error = history.rollback(&workspace, &id).unwrap_err();
    assert!(
        error.message().contains("rolled back and recorded"),
        "{error}"
    );
    let retained = retained.borrow().clone().unwrap();
    assert!(
        error
            .message()
            .contains(retained.file_name().unwrap().to_str().unwrap()),
        "{error}"
    );
    assert_eq!(
        fs::read(retained.join("ide-new.txt")).unwrap(),
        b"late IDE content"
    );
    assert_eq!(
        fs::read(fixture.project.join("a/content.txt")).unwrap(),
        b"a-before"
    );
    let change = history
        .read_change(&history.project_state_root.join(&id))
        .unwrap();
    assert!(matches!(change.status, ChangeStatus::RolledBack));
    assert_eq!(change.backup_bytes, 0);
    assert!(
        history
            .rollback(&workspace, &id)
            .unwrap_err()
            .message()
            .contains("already")
    );
}

#[test]
fn rollback_restores_mixed_boundaries_for_creates_writes_deletes_and_moves() {
    let fixture = Fixture::new();
    fs::write(fixture.project.join("a-written.txt"), b"a-before").unwrap();
    fs::create_dir_all(fixture.project.join("c-deleted/nested")).unwrap();
    fs::write(
        fixture.project.join("c-deleted/nested/content.txt"),
        b"deleted directory contents",
    )
    .unwrap();
    fs::create_dir(fixture.project.join("d-source")).unwrap();
    fs::write(
        fixture.project.join("d-source/content.txt"),
        b"moved directory contents",
    )
    .unwrap();
    let (workspace, history) = fixture.open();
    let paths = [
        "a-written.txt",
        "b-created.txt",
        "c-deleted",
        "d-source",
        "e-destination",
    ]
    .map(str::to_owned);
    let before = workspace.capture_history_snapshots(&paths).unwrap();
    let a_revision = workspace.inspect_path("a-written.txt").unwrap().revision;
    let c_revision = workspace.inspect_path("c-deleted").unwrap().revision;
    let d_revision = workspace.inspect_path("d-source").unwrap().revision;
    let id = history
        .record_change(&workspace, "mixed_fixture", &paths, None, || {
            workspace.write_text_file("a-written.txt", "a-after", Some(&a_revision))?;
            workspace.write_text_file("b-created.txt", "new file", None)?;
            workspace.delete_path("c-deleted", true, &c_revision)?;
            workspace.move_path("d-source", "e-destination", &d_revision, None)
        })
        .unwrap()
        .change
        .unwrap()
        .id;

    let result = history.rollback(&workspace, &id).unwrap();
    assert!(matches!(result.status, ChangeStatus::RolledBack));
    let restored = workspace.capture_history_snapshots(&paths).unwrap();
    for (expected, actual) in before.iter().zip(&restored) {
        assert_eq!(actual.path, expected.path);
        assert_eq!(actual.fingerprint, expected.fingerprint, "{}", actual.path);
    }
    assert!(!fixture.project.join("b-created.txt").exists());
    assert!(!fixture.project.join("e-destination").exists());
    let names = fs::read_dir(&fixture.project)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        names,
        ["a-written.txt", "c-deleted", "d-source"]
            .map(str::to_owned)
            .into_iter()
            .collect()
    );
}

#[cfg(windows)]
fn hold_without_delete_sharing(path: &Path) -> File {
    use std::os::windows::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .share_mode(0x1 | 0x2)
        .open(path)
        .unwrap()
}

#[cfg(windows)]
#[test]
fn real_metadata_replace_failure_compensates_and_retries_after_handle_release() {
    let fixture = Fixture::new();
    fixture.seed_pair();
    let (workspace, history) = fixture.open();
    let id = write_pair(&workspace, &history);
    let metadata = metadata_bytes(&history, &id);
    let metadata_path = history.project_state_root.join(&id).join("metadata.json");
    let locked = hold_without_delete_sharing(&metadata_path);

    let error = history.rollback(&workspace, &id).unwrap_err();
    assert!(error.message().contains("metadata"), "{error}");
    assert_pair(&fixture.project, b"a-after", b"b-after");
    assert_applied_intact(&history, &id, &metadata);
    drop(locked);

    history.rollback(&workspace, &id).unwrap();
    assert_pair(&fixture.project, b"a-before", b"b-before");
}

#[cfg(windows)]
#[test]
fn later_target_locked_after_preparation_compensates_and_can_be_retried() {
    let fixture = Fixture::new();
    fixture.seed_pair();
    let (workspace, history) = fixture.open();
    let id = write_pair(&workspace, &history);
    let metadata = metadata_bytes(&history, &id);
    let project = fixture.project.clone();
    let held = Rc::new(RefCell::new(None));
    let observed = Rc::clone(&held);
    let hooks = Hooks::new(false, move |phase| {
        if matches!(phase, RollbackCheckpoint::Prepared) {
            *observed.borrow_mut() = Some(hold_without_delete_sharing(&project.join("b.txt")));
        }
    });

    history.rollback(&workspace, &id).unwrap_err();
    assert!(held.borrow().is_some());
    assert_pair(&fixture.project, b"a-after", b"b-after");
    assert_applied_intact(&history, &id, &metadata);
    drop(hooks);
    held.borrow_mut().take();

    history.rollback(&workspace, &id).unwrap();
    assert_pair(&fixture.project, b"a-before", b"b-before");
}
