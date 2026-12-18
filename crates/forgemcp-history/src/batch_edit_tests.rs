use super::*;
use crate::record_tests::Fixture;
use forgemcp_workspace::{TextChangeOperation, TextChangeResult, TextEdit};

fn edit_operation(
    workspace: &SafeFs,
    path: &str,
    replacements: &[(&str, &str)],
) -> TextChangeOperation {
    TextChangeOperation::Edit {
        path: path.to_owned(),
        expected_revision: workspace.inspect_path(path).unwrap().revision,
        edits: replacements
            .iter()
            .map(|(old, new)| TextEdit {
                old: (*old).to_owned(),
                replacement: (*new).to_owned(),
                expected_occurrences: None,
            })
            .collect(),
    }
}

fn record_batch(
    workspace: &SafeFs,
    history: &ProjectHistory,
    operations: &[TextChangeOperation],
) -> HistoryResult<RecordedChange<Vec<TextChangeResult>>> {
    let paths = operations
        .iter()
        .map(|operation| operation.path().to_owned())
        .collect::<Vec<_>>();
    history.record_prepared_change(
        workspace,
        "apply_project_text_changes",
        &paths,
        None,
        |before| workspace.prepare_text_changes(operations, before),
        |plan, before| workspace.apply_text_changes_plan(plan, Some(before)),
    )
}

#[test]
fn mixed_edits_and_legacy_operations_record_once_and_rollback_all_files() {
    let fixture = Fixture::new();
    for (path, text) in [
        ("a.txt", "A one two"),
        ("b.txt", "B"),
        ("c.txt", "C"),
        ("d.txt", "D"),
    ] {
        fs::write(fixture.project.join(path), text).unwrap();
    }
    let (workspace, history) = fixture.open();
    let operations = [
        edit_operation(
            &workspace,
            "a.txt",
            &[("A", "X"), ("one", "1"), ("two", "2")],
        ),
        edit_operation(&workspace, "b.txt", &[("B", "next"), ("next", "final")]),
        TextChangeOperation::Patch {
            path: "c.txt".to_owned(),
            old: "C".to_owned(),
            replacement: "patched".to_owned(),
            expected_occurrences: None,
            expected_revision: workspace.inspect_path("c.txt").unwrap().revision,
        },
        TextChangeOperation::Delete {
            path: "d.txt".to_owned(),
            expected_revision: workspace.inspect_path("d.txt").unwrap().revision,
        },
        TextChangeOperation::Write {
            path: "e.txt".to_owned(),
            content: "created".to_owned(),
            expected_revision: None,
        },
    ];
    let recorded = record_batch(&workspace, &history, &operations).unwrap();
    assert_eq!(
        recorded
            .result
            .iter()
            .map(|item| item.operation_type.as_str())
            .collect::<Vec<_>>(),
        ["edit", "edit", "patch", "delete", "write"]
    );
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"X 1 2");
    assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"final");
    assert_eq!(fs::read(fixture.project.join("c.txt")).unwrap(), b"patched");
    assert!(!fixture.project.join("d.txt").exists());
    assert_eq!(history.stored_changes().unwrap().len(), 1);
    let change = recorded.change.unwrap();
    history.rollback(&workspace, &change.id).unwrap();
    for (path, text) in [
        ("a.txt", "A one two"),
        ("b.txt", "B"),
        ("c.txt", "C"),
        ("d.txt", "D"),
    ] {
        assert_eq!(
            fs::read(fixture.project.join(path)).unwrap(),
            text.as_bytes()
        );
    }
    assert!(!fixture.project.join("e.txt").exists());
}

#[test]
fn rejected_and_round_trip_edits_do_not_create_history_or_staging() {
    let fixture = Fixture::new();
    fs::write(fixture.project.join("a.txt"), b"A").unwrap();
    let (workspace, history) = fixture.open();
    let original_revision = workspace.inspect_path("a.txt").unwrap().revision;
    let operations = [edit_operation(
        &workspace,
        "a.txt",
        &[("A", "B"), ("B", "A")],
    )];
    let result = record_batch(&workspace, &history, &operations).unwrap();
    assert!(result.change.is_none());
    assert_eq!(result.result[0].operation_type, "edit");
    assert_eq!(
        result.result[0].revision.as_deref(),
        Some(original_revision.as_str())
    );
    for operations in [
        vec![edit_operation(
            &workspace,
            "a.txt",
            &[("A", "B"), ("missing", "C")],
        )],
        vec![TextChangeOperation::Edit {
            path: "a.txt".to_owned(),
            expected_revision: "0".repeat(64),
            edits: vec![TextEdit {
                old: "A".to_owned(),
                replacement: "B".to_owned(),
                expected_occurrences: None,
            }],
        }],
    ] {
        assert!(record_batch(&workspace, &history, &operations).is_err());
    }
    assert!(history.stored_changes().unwrap().is_empty());
    assert!(
        fs::read_dir(&history.project_state_root)
            .unwrap()
            .all(|entry| {
                let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                !name.ends_with(".tmp") && !name.ends_with(".recovery")
            })
    );
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"A");
}

#[test]
fn prepared_edit_commit_conflict_compensates_prior_file_and_preserves_concurrent_content() {
    let fixture = Fixture::new();
    fs::write(fixture.project.join("a.txt"), b"A").unwrap();
    fs::write(fixture.project.join("b.txt"), b"B").unwrap();
    let (workspace, history) = fixture.open();
    let operations = [
        edit_operation(&workspace, "a.txt", &[("A", "changed")]),
        edit_operation(&workspace, "b.txt", &[("B", "changed")]),
    ];
    let error = history
        .record_prepared_change(
            &workspace,
            "apply_project_text_changes",
            &["a.txt".to_owned(), "b.txt".to_owned()],
            None,
            |before| workspace.prepare_text_changes(&operations, before),
            |plan, before| {
                fs::write(fixture.project.join("b.txt"), b"IDE edit").unwrap();
                workspace.apply_text_changes_plan(plan, Some(before))
            },
        )
        .unwrap_err();
    assert!(
        error.message().contains("preserve concurrent edits"),
        "{error}"
    );
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"A");
    assert_eq!(
        fs::read(fixture.project.join("b.txt")).unwrap(),
        b"IDE edit"
    );
    assert!(history.stored_changes().unwrap().is_empty());
    assert_eq!(
        fs::read_dir(&history.project_state_root)
            .unwrap()
            .filter(|entry| entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".recovery"))
            .count(),
        1
    );
}
