use super::*;
use crate::record_tests::Fixture;
use forgemcp_workspace::TextChangeOperation;

fn write_prepared(
    workspace: &SafeFs,
    history: &ProjectHistory,
    content: &str,
    expected: &str,
) -> HistoryResult<RecordedChange<forgemcp_workspace::WriteResult>> {
    history.record_prepared_change(
        workspace,
        "write_project_text_file",
        &["a.txt".to_owned()],
        None,
        |before| workspace.prepare_text_write("a.txt", content, Some(expected), before),
        |(), _| workspace.write_text_file_recorded("a.txt", content, Some(expected)),
    )
}

fn seed_history(fixture: &Fixture, workspace: &SafeFs, history: &ProjectHistory) -> String {
    fs::write(fixture.project.join("a.txt"), b"before").unwrap();
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    write_prepared(workspace, history, "after", &revision)
        .unwrap()
        .change
        .unwrap()
        .id
}

#[cfg(windows)]
#[test]
fn text_writes_do_not_open_unrelated_backup_contents() {
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = Fixture::new();
    let (workspace, history) = fixture.open();
    let id = seed_history(&fixture, &workspace, &history);
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    let metadata = fs::read(history.project_state_root.join(&id).join("metadata.json")).unwrap();
    let locked = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(history.project_state_root.join(&id).join("before/0"))
        .unwrap();
    let noop = write_prepared(&workspace, &history, "after", &revision).unwrap();
    assert!(noop.change.is_none());
    assert_eq!(noop.result.revision, revision);
    assert!(
        write_prepared(&workspace, &history, "new", &"0".repeat(64))
            .unwrap_err()
            .message()
            .contains("revision changed")
    );
    let updated = write_prepared(&workspace, &history, "new", &revision)
        .unwrap()
        .change
        .unwrap();
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"new");
    assert_eq!(
        fs::read(history.project_state_root.join(&id).join("metadata.json")).unwrap(),
        metadata
    );
    assert_eq!(history.stored_changes().unwrap().len(), 2);
    history.rollback(&workspace, &updated.id).unwrap();
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"after");
    assert!(history.rollback(&workspace, &id).is_err());
    drop(locked);
    history.rollback(&workspace, &id).unwrap();
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"before");
}

#[test]
fn prepared_patches_and_batches_preserve_noop_receipts_and_newline_semantics() {
    let fixture = Fixture::new();
    fs::write(fixture.project.join("a.txt"), b"alpha\r\nbeta\r\n").unwrap();
    let (workspace, history) = fixture.open();
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    for lines in [false, true] {
        let result = history
            .record_prepared_change(
                &workspace,
                "patch_project_text_file",
                &["a.txt".to_owned()],
                None,
                |before| {
                    workspace.prepare_text_patch(
                        "a.txt",
                        &revision,
                        (!lines).then_some(("alpha", "alpha", 1)),
                        lines.then_some((1, 1, "alpha")),
                        before,
                    )
                },
                |plan, _| workspace.apply_text_patch_plan(plan),
            )
            .unwrap();
        assert!(result.change.is_none());
        assert_eq!(result.result.revision, revision);
        assert_eq!(result.result.bytes, 13);
        assert_eq!(result.result.replacements, 1);
    }
    fs::write(fixture.project.join("b.txt"), b"B").unwrap();
    let revision_b = workspace.inspect_path("b.txt").unwrap().revision;
    let operations = [
        TextChangeOperation::Patch {
            path: "a.txt".to_owned(),
            old: "beta".to_owned(),
            replacement: "beta".to_owned(),
            expected_occurrences: Some(1),
            expected_revision: revision.clone(),
        },
        TextChangeOperation::Write {
            path: "b.txt".to_owned(),
            content: "B".to_owned(),
            expected_revision: Some(revision_b.clone()),
        },
    ];
    let batch = history
        .record_prepared_change(
            &workspace,
            "apply_project_text_changes",
            &["a.txt".to_owned(), "b.txt".to_owned()],
            None,
            |before| workspace.prepare_text_changes(&operations, before),
            |plan, before| workspace.apply_text_changes_plan(plan, Some(before)),
        )
        .unwrap();
    assert!(batch.change.is_none());
    assert_eq!(
        batch
            .result
            .iter()
            .map(|result| result.path.as_str())
            .collect::<Vec<_>>(),
        ["a.txt", "b.txt"]
    );
    assert_eq!(batch.result[0].revision.as_deref(), Some(revision.as_str()));
    assert_eq!(
        batch.result[1].revision.as_deref(),
        Some(revision_b.as_str())
    );
    assert!(history.stored_changes().unwrap().is_empty());
}

#[test]
fn corruption_found_during_rollback_blocks_ready_prepared_mutations_before_apply() {
    let fixture = Fixture::new();
    let (workspace, history) = fixture.open();
    let id = seed_history(&fixture, &workspace, &history);
    fs::write(
        history.project_state_root.join(&id).join("before/0"),
        b"tamper",
    )
    .unwrap();
    assert!(history.rollback(&workspace, &id).is_err());
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    let mut applied = false;
    let error = history
        .record_prepared_change(
            &workspace,
            "write_project_text_file",
            &["a.txt".to_owned()],
            None,
            |before| workspace.prepare_text_write("a.txt", "new", Some(&revision), before),
            |(), _| {
                applied = true;
                workspace.write_text_file_recorded("a.txt", "new", Some(&revision))
            },
        )
        .unwrap_err();
    assert!(
        error.message().contains("integrity check failed"),
        "{error}"
    );
    assert!(!applied);
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"after");
}

#[test]
fn prepared_patch_rechecks_target_revision_before_installing_its_plan() {
    let fixture = Fixture::new();
    fs::write(fixture.project.join("a.txt"), b"before").unwrap();
    let (workspace, history) = fixture.open();
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    let error = history
        .record_prepared_change(
            &workspace,
            "patch_project_text_file",
            &["a.txt".to_owned()],
            None,
            |before| {
                workspace.prepare_text_patch(
                    "a.txt",
                    &revision,
                    Some(("before", "after", 1)),
                    None,
                    before,
                )
            },
            |plan, _| {
                fs::write(fixture.project.join("a.txt"), b"IDE edit").unwrap();
                workspace.apply_text_patch_plan(plan)
            },
        )
        .unwrap_err();
    assert!(error.message().contains("revision changed"), "{error}");
    assert_eq!(
        fs::read(fixture.project.join("a.txt")).unwrap(),
        b"IDE edit"
    );
    assert!(history.stored_changes().unwrap().is_empty());
}

#[test]
fn prepared_batch_applies_its_owned_plan_and_rolls_back_without_replanning() {
    let fixture = Fixture::new();
    fs::write(fixture.project.join("a.txt"), b"before").unwrap();
    let (workspace, history) = fixture.open();
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    let operations = [
        TextChangeOperation::Patch {
            path: "a.txt".to_owned(),
            old: "before".to_owned(),
            replacement: "after".to_owned(),
            expected_occurrences: Some(1),
            expected_revision: revision,
        },
        TextChangeOperation::Write {
            path: "b.txt".to_owned(),
            content: "created".to_owned(),
            expected_revision: None,
        },
    ];
    let change = history
        .record_prepared_change(
            &workspace,
            "apply_project_text_changes",
            &["a.txt".to_owned(), "b.txt".to_owned()],
            None,
            |before| workspace.prepare_text_changes(&operations, before),
            |plan, before| workspace.apply_text_changes_plan(plan, Some(before)),
        )
        .unwrap()
        .change
        .unwrap();
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"after");
    assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"created");
    history.rollback(&workspace, &change.id).unwrap();
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"before");
    assert!(!fixture.project.join("b.txt").exists());
}
