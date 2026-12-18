use super::*;
use crate::TextEdit;
use std::{fs, path::PathBuf};

struct Fixture(PathBuf);
impl Fixture {
    fn new(text: &str) -> Self {
        let root = std::env::temp_dir().join(temporary_name("forgemcp-batch-edit"));
        fs::create_dir(&root).unwrap();
        fs::write(root.join("a.txt"), text).unwrap();
        Self(fs::canonicalize(root).unwrap())
    }
    fn workspace(&self) -> SafeFs {
        SafeFs::open(&self.0).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let root = fs::canonicalize(&self.0).unwrap();
        assert_eq!(root, self.0);
        assert!(root.starts_with(fs::canonicalize(std::env::temp_dir()).unwrap()));
        assert!(
            root.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("forgemcp-batch-edit-")
        );
        fs::remove_dir_all(root).unwrap();
    }
}

fn edit(old: &str, replacement: &str) -> TextEdit {
    TextEdit {
        old: old.to_owned(),
        replacement: replacement.to_owned(),
        expected_occurrences: None,
    }
}
fn operation(workspace: &SafeFs, path: &str, edits: Vec<TextEdit>) -> TextChangeOperation {
    TextChangeOperation::Edit {
        path: path.to_owned(),
        expected_revision: workspace.inspect_path(path).unwrap().revision,
        edits,
    }
}

#[test]
fn sequential_edits_preserve_unicode_crlf_and_use_the_preceding_result() {
    let fixture = Fixture::new("A\r\n界\r\nend\r\n");
    let workspace = fixture.workspace();
    let operations = [operation(
        &workspace,
        "a.txt",
        vec![edit("A", "B"), edit("B", "C"), edit("界", "🙂")],
    )];
    let results = workspace.apply_text_changes(&operations).unwrap();
    let expected = "C\r\n🙂\r\nend\r\n";
    assert_eq!(
        fs::read(fixture.0.join("a.txt")).unwrap(),
        expected.as_bytes()
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].operation_type, "edit");
    assert_eq!(results[0].bytes, Some(expected.len()));
    assert_eq!(
        results[0].revision.as_deref(),
        Some(sha256(expected.as_bytes()).as_str())
    );
}

#[test]
fn later_edit_failure_prevents_the_entire_batch_and_identifies_its_location() {
    let fixture = Fixture::new("A");
    let workspace = fixture.workspace();
    let operations = [
        TextChangeOperation::Write {
            path: "created.txt".to_owned(),
            content: "new".to_owned(),
            expected_revision: None,
        },
        operation(
            &workspace,
            "a.txt",
            vec![
                edit("A", "B"),
                edit("private-unmatched-text", "private-replacement"),
            ],
        ),
    ];
    let error = workspace.apply_text_changes(&operations).unwrap_err();
    for fragment in [
        "operation 2",
        "path 'a.txt'",
        "edit 2",
        "expected 1",
        "found 0",
    ] {
        assert!(error.message().contains(fragment), "{error}");
    }
    assert!(!error.message().contains("private-"));
    assert!(
        !error
            .message()
            .contains(&fixture.0.to_string_lossy().to_string())
    );
    assert!(!fixture.0.join("created.txt").exists());
    assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"A");
}

#[test]
fn edits_require_existing_utf8_files_and_reject_protected_paths() {
    let fixture = Fixture::new("A");
    let workspace = fixture.workspace();
    fs::write(fixture.0.join("binary"), [0xff]).unwrap();
    fs::create_dir(fixture.0.join("directory")).unwrap();
    fs::create_dir(fixture.0.join(".git")).unwrap();
    fs::write(fixture.0.join(".git/HEAD"), b"A").unwrap();
    for path in ["missing", "binary", "directory", ".git/HEAD", "../escape"] {
        let operations = [TextChangeOperation::Edit {
            path: path.to_owned(),
            expected_revision: "0".repeat(64),
            edits: vec![edit("A", "B")],
        }];
        assert!(workspace.apply_text_changes(&operations).is_err(), "{path}");
    }
    assert_eq!(fs::read(fixture.0.join(".git/HEAD")).unwrap(), b"A");
    assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"A");
    assert!(!fixture.0.join("missing").exists());
}

#[test]
fn duplicate_paths_still_fail_across_edit_and_legacy_operations() {
    let fixture = Fixture::new("A");
    let workspace = fixture.workspace();
    let operation = operation(&workspace, "a.txt", vec![edit("A", "B")]);
    for path in if cfg!(windows) {
        vec!["a.txt", "A.TXT"]
    } else {
        vec!["a.txt"]
    } {
        for duplicate in [
            TextChangeOperation::Write {
                path: path.to_owned(),
                content: "C".to_owned(),
                expected_revision: Some(sha256(b"A")),
            },
            TextChangeOperation::Edit {
                path: path.to_owned(),
                expected_revision: sha256(b"A"),
                edits: vec![edit("A", "C")],
            },
        ] {
            let error = workspace
                .apply_text_changes(&[operation.clone(), duplicate])
                .unwrap_err();
            assert!(error.message().contains("each path only once"), "{error}");
        }
    }
    assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"A");
}

#[test]
fn file_and_batch_step_limits_include_legacy_patches() {
    let fixture = Fixture::new("A");
    let workspace = fixture.workspace();
    fs::write(fixture.0.join("b.txt"), b"B").unwrap();
    for count in [0, 101] {
        let operations = [operation(&workspace, "a.txt", vec![edit("A", "A"); count])];
        assert!(workspace.apply_text_changes(&operations).is_err());
    }
    assert!(
        workspace
            .apply_text_changes(&[operation(&workspace, "a.txt", vec![edit("A", "A"); 100])])
            .is_ok()
    );
    let patch = TextChangeOperation::Patch {
        path: "b.txt".to_owned(),
        old: "B".to_owned(),
        replacement: "B".to_owned(),
        expected_occurrences: Some(1),
        expected_revision: sha256(b"B"),
    };
    assert!(
        workspace
            .apply_text_changes(&[
                operation(&workspace, "a.txt", vec![edit("A", "A"); 99]),
                patch.clone()
            ])
            .is_ok()
    );
    let error = workspace
        .apply_text_changes(&[
            operation(&workspace, "a.txt", vec![edit("A", "A"); 100]),
            patch,
        ])
        .unwrap_err();
    assert!(error.message().contains("100 replacement steps"));
    let mut invalid = edit("A", "B");
    for expected in [0, 101] {
        invalid.expected_occurrences = Some(expected);
        assert!(
            workspace
                .apply_text_changes(&[operation(&workspace, "a.txt", vec![invalid.clone()])])
                .is_err()
        );
    }
    assert!(
        workspace
            .apply_text_changes(&[operation(&workspace, "a.txt", vec![edit("", "B")])])
            .is_err()
    );
    assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"A");
}

#[test]
fn matches_are_counted_after_each_edit_and_empty_replacements_are_valid() {
    let fixture = Fixture::new("AA");
    let workspace = fixture.workspace();
    let mut first = edit("A", "B");
    first.expected_occurrences = Some(2);
    let mut second = edit("B", "");
    second.expected_occurrences = Some(2);
    let results = workspace
        .apply_text_changes(&[operation(&workspace, "a.txt", vec![first, second])])
        .unwrap();
    assert_eq!(results[0].bytes, Some(0));
    assert!(fs::read(fixture.0.join("a.txt")).unwrap().is_empty());
}

#[test]
fn intermediate_limits_are_checked_even_when_the_final_edit_shrinks() {
    let fixture = Fixture::new("A");
    let workspace = fixture.workspace();
    let exact = format!("{}界", "x".repeat(MAX_FILE_BYTES - 3));
    let operations = [operation(
        &workspace,
        "a.txt",
        vec![edit("A", &exact), edit(&exact, "A")],
    )];
    let before = workspace
        .capture_history_snapshots(&["a.txt".to_owned()])
        .unwrap();
    match workspace
        .prepare_text_changes(&operations, &before)
        .unwrap()
    {
        MutationPreparation::Unchanged(result) => {
            assert_eq!(result[0].operation_type, "edit");
            assert_eq!(result[0].revision.as_deref(), Some(sha256(b"A").as_str()));
        }
        MutationPreparation::Ready(_) => panic!("round-trip edit was not recognized as unchanged"),
    }
    let oversized = format!("{exact}x");
    let error = workspace
        .apply_text_changes(&[operation(
            &workspace,
            "a.txt",
            vec![edit("A", &oversized), edit(&oversized, "A")],
        )])
        .unwrap_err();
    assert!(
        error.message().contains("operation 1") && error.message().contains("edit 1"),
        "{error}"
    );
    assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"A");
    let error = workspace
        .apply_text_changes(&[operation(
            &workspace,
            "a.txt",
            vec![TextEdit {
                old: "A".to_owned(),
                replacement: oversized,
                expected_occurrences: Some(1),
            }],
        )])
        .unwrap_err();
    assert!(error.message().contains("edit 1"));
}

#[test]
fn final_edit_obeys_remaining_batch_budget_without_restricting_intermediate_results() {
    let fixture = Fixture::new("A");
    let workspace = fixture.workspace();
    let write = TextChangeOperation::Write {
        path: "b.txt".to_owned(),
        content: "x".repeat(MAX_BATCH_MUTATION_BYTES - 2),
        expected_revision: None,
    };
    let error = workspace
        .apply_text_changes(&[
            write.clone(),
            operation(
                &workspace,
                "a.txt",
                vec![edit("A", "intermediate"), edit("intermediate", "界")],
            ),
        ])
        .unwrap_err();
    assert!(
        error.message().contains("operation 2") && error.message().contains("edit 2"),
        "{error}"
    );
    assert!(!fixture.0.join("b.txt").exists());
    let results = workspace
        .apply_text_changes(&[
            write,
            operation(
                &workspace,
                "a.txt",
                vec![edit("A", "intermediate"), edit("intermediate", "ok")],
            ),
        ])
        .unwrap();
    assert_eq!(
        results
            .iter()
            .map(|item| item.bytes.unwrap())
            .sum::<usize>(),
        MAX_BATCH_MUTATION_BYTES
    );
    assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"ok");
}

#[test]
fn replacement_amplification_is_rejected_before_writing() {
    let fixture = Fixture::new(&"A".repeat(100));
    let workspace = fixture.workspace();
    let amplified = TextEdit {
        old: "A".to_owned(),
        replacement: "x".repeat(512 * 1024),
        expected_occurrences: Some(100),
    };
    let error = workspace
        .apply_text_changes(&[operation(&workspace, "a.txt", vec![amplified])])
        .unwrap_err();
    assert!(error.message().contains("edit 1"));
    assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), vec![b'A'; 100]);
}
