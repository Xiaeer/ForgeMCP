use super::*;
use crate::record_tests::Fixture;

fn seed_change(
    fixture: &Fixture,
    workspace: &SafeFs,
    history: &ProjectHistory,
    path: &str,
) -> String {
    fs::write(fixture.project.join(path), b"before").unwrap();
    let revision = workspace.inspect_path(path).unwrap().revision;
    history
        .record_change(
            workspace,
            "write_project_text_file",
            &[path.to_owned()],
            None,
            || workspace.write_text_file(path, "after", Some(&revision)),
        )
        .unwrap()
        .change
        .unwrap()
        .id
}

fn create_file(
    workspace: &SafeFs,
    history: &ProjectHistory,
    path: &str,
) -> HistoryResult<RecordedChange<forgemcp_workspace::WriteResult>> {
    history.record_change(
        workspace,
        "write_project_text_file",
        &[path.to_owned()],
        None,
        || workspace.write_text_file(path, "new", None),
    )
}

#[test]
fn opening_verifies_all_retained_backups_and_failed_open_releases_the_instance_lock() {
    let fixture = Fixture::new();
    let (workspace, history) = fixture.open();
    let a = seed_change(&fixture, &workspace, &history, "a.txt");
    let b = seed_change(&fixture, &workspace, &history, "b.txt");
    let root = history.project_state_root.clone();
    drop(history);

    // Same-length corruption cannot be detected by a size-only cache.
    fs::write(root.join(&b).join("before/0"), b"BROKEN").unwrap();
    for _ in 0..2 {
        let error = ProjectHistory::open(&workspace, &fixture.state)
            .err()
            .unwrap();
        assert!(error.message().contains(&b));
        assert!(error.message().contains("integrity check failed"));
    }
    fs::write(root.join(&b).join("before/0"), b"before").unwrap();
    drop(ProjectHistory::open(&workspace, &fixture.state).unwrap());

    fs::remove_file(root.join(&a).join("before/0")).unwrap();
    assert!(
        ProjectHistory::open(&workspace, &fixture.state)
            .err()
            .unwrap()
            .message()
            .contains(&a)
    );
    fs::write(root.join(&a).join("before/0"), b"before").unwrap();
    let history = ProjectHistory::open(&workspace, &fixture.state).unwrap();
    history.rollback(&workspace, &a).unwrap();
    history.rollback(&workspace, &b).unwrap();
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"before");
    assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"before");
}

#[test]
fn corruption_detected_on_use_blocks_new_edits_until_all_known_failures_verify() {
    let fixture = Fixture::new();
    let (workspace, history) = fixture.open();
    let a = seed_change(&fixture, &workspace, &history, "a.txt");
    let b = seed_change(&fixture, &workspace, &history, "b.txt");
    let backup_a = history.project_state_root.join(&a).join("before/0");
    let backup_b = history.project_state_root.join(&b).join("before/0");
    fs::write(&backup_a, b"BROKEN").unwrap();
    fs::write(&backup_b, b"BROKEN").unwrap();

    // Unused backup content is deliberately not rescanned on every edit.
    let unrelated = create_file(&workspace, &history, "unrelated.txt")
        .unwrap()
        .change
        .unwrap();
    history.rollback(&workspace, &unrelated.id).unwrap();
    for id in [&a, &b] {
        let error = history.rollback(&workspace, id).unwrap_err();
        assert!(error.message().contains("integrity check failed"));
        assert!(error.message().contains(id));
    }
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"after");
    assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"after");
    assert!(create_file(&workspace, &history, "blocked.txt").is_err());
    assert!(!fixture.project.join("blocked.txt").exists());
    assert_eq!(history.list_changes(&workspace, 100).unwrap().len(), 3);

    // Fixing the second failed record must not forget the first failure.
    fs::write(&backup_b, b"before").unwrap();
    history.rollback(&workspace, &b).unwrap();
    assert!(
        create_file(&workspace, &history, "blocked.txt")
            .unwrap_err()
            .message()
            .contains(&a)
    );
    assert!(!fixture.project.join("blocked.txt").exists());
    assert!(
        history
            .stored_changes()
            .unwrap()
            .into_iter()
            .any(|(_, change)| change.id == a && matches!(change.status, ChangeStatus::Applied))
    );
    fs::write(&backup_a, b"before").unwrap();
    let metadata_a = history.project_state_root.join(&a).join("metadata.json");
    let authenticated = fs::read(&metadata_a).unwrap();
    let envelope: Value = serde_json::from_slice(&authenticated).unwrap();
    let mut legacy = envelope["change"].clone();
    legacy.as_object_mut().unwrap().remove("backupBytes");
    fs::write(&metadata_a, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert!(matches!(
        history
            .read_change(metadata_a.parent().unwrap())
            .unwrap()
            .status,
        ChangeStatus::LegacyUnverified
    ));
    assert!(create_file(&workspace, &history, "blocked.txt").is_err());
    assert!(!fixture.project.join("blocked.txt").exists());
    fs::write(&metadata_a, authenticated).unwrap();
    let created = create_file(&workspace, &history, "recovered.txt")
        .unwrap()
        .change
        .unwrap();
    history.rollback(&workspace, &created.id).unwrap();
    history.rollback(&workspace, &a).unwrap();
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"before");
}

#[cfg(windows)]
#[test]
fn all_mutation_paths_leave_unrelated_backup_contents_unopened() {
    use forgemcp_workspace::TextChangeOperation;
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = Fixture::new();
    let (workspace, history) = fixture.open();
    let protected = seed_change(&fixture, &workspace, &history, "protected.txt");
    let locked = OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(history.project_state_root.join(&protected).join("before/0"))
        .unwrap();

    for _ in 0..2 {
        history
            .record_change(
                &workspace,
                "create_project_directory",
                &["new/nested".to_owned()],
                None,
                || workspace.create_directory("new/nested"),
            )
            .unwrap();
    }
    let revision = workspace.inspect_path("protected.txt").unwrap().revision;
    history
        .record_change_with_snapshots(
            &workspace,
            "patch_project_text_file",
            &["protected.txt".to_owned()],
            None,
            |before| {
                workspace.patch_text_file_recorded(
                    "protected.txt",
                    &revision,
                    Some(("after", "patched", 1)),
                    None,
                    before,
                )
            },
        )
        .unwrap();
    let operations = [TextChangeOperation::Write {
        path: "batch.txt".into(),
        content: "batch".into(),
        expected_revision: None,
    }];
    history
        .record_prepared_change(
            &workspace,
            "apply_project_text_changes",
            &["batch.txt".to_owned()],
            None,
            |before| workspace.prepare_text_changes(&operations, before),
            |plan, before| workspace.apply_text_changes_plan(plan, Some(before)),
        )
        .unwrap();
    let revision = workspace.inspect_path("protected.txt").unwrap().revision;
    history
        .record_change(
            &workspace,
            "copy_project_path",
            &["copy.txt".to_owned()],
            None,
            || workspace.copy_path("protected.txt", "copy.txt", false, &revision, None),
        )
        .unwrap();
    let revision = workspace.inspect_path("copy.txt").unwrap().revision;
    history
        .record_change(
            &workspace,
            "move_project_path",
            &["copy.txt".to_owned(), "moved.txt".to_owned()],
            None,
            || workspace.move_path("copy.txt", "moved.txt", &revision, None),
        )
        .unwrap();
    let revision = workspace.inspect_path("moved.txt").unwrap().revision;
    let deleted = history
        .record_change(
            &workspace,
            "delete_project_path",
            &["moved.txt".to_owned()],
            None,
            || workspace.delete_path("moved.txt", false, &revision),
        )
        .unwrap()
        .change
        .unwrap();
    history.rollback(&workspace, &deleted.id).unwrap();
    assert_eq!(
        fs::read(fixture.project.join("moved.txt")).unwrap(),
        b"patched"
    );
    let image = include_bytes!("../../forgemcp-workspace/tests/fixtures/images/rgb.png");
    let image_change = history
        .record_change_with_snapshots(
            &workspace,
            "write_project_image",
            &["image.png".to_owned()],
            None,
            |_| workspace.write_image_file_recorded("image.png", image, None),
        )
        .unwrap()
        .change
        .unwrap();
    assert_eq!(fs::read(fixture.project.join("image.png")).unwrap(), image);
    history.rollback(&workspace, &image_change.id).unwrap();
    assert!(!fixture.project.join("image.png").exists());

    drop(history);
    assert!(ProjectHistory::open(&workspace, &fixture.state).is_err());
    drop(locked);
    let history = ProjectHistory::open(&workspace, &fixture.state).unwrap();
    assert!(history.list_changes(&workspace, 100).unwrap().len() >= 8);
}
