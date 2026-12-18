use super::*;
use crate::record_tests::Fixture;
use forgemcp_workspace::TextChangeOperation;

fn identity(path: &Path) -> (u64, u64) {
    let identity = file_identity(&File::open(path).unwrap()).unwrap();
    (identity.device, identity.file)
}

fn seed_pair(fixture: &Fixture, a: &str, b: &str, data: &[u8]) {
    fs::write(fixture.project.join(a), data).unwrap();
    fs::hard_link(fixture.project.join(a), fixture.project.join(b)).unwrap();
    assert_eq!(
        identity(&fixture.project.join(a)),
        identity(&fixture.project.join(b))
    );
}

#[test]
fn hard_link_write_and_patch_replace_only_the_requested_alias_and_rollback_contents() {
    for patch in [false, true] {
        let fixture = Fixture::new();
        seed_pair(&fixture, "a.txt", "b.txt", b"before");
        let (workspace, history) = fixture.open();
        let original_identity = identity(&fixture.project.join("a.txt"));
        let revision = workspace.inspect_path("a.txt").unwrap().revision;
        let noop = history
            .record_change_with_snapshots(
                &workspace,
                "write_project_text_file",
                &["a.txt".to_owned()],
                None,
                |_| workspace.write_text_file_recorded("a.txt", "before", Some(&revision)),
            )
            .unwrap();
        assert!(noop.change.is_none());
        assert_eq!(identity(&fixture.project.join("a.txt")), original_identity);
        let change = if patch {
            history
                .record_change_with_snapshots(
                    &workspace,
                    "patch_project_text_file",
                    &["a.txt".to_owned()],
                    None,
                    |before| {
                        workspace.patch_text_file_recorded(
                            "a.txt",
                            &revision,
                            Some(("before", "after", 1)),
                            None,
                            before,
                        )
                    },
                )
                .unwrap()
                .change
                .unwrap()
        } else {
            history
                .record_change_with_snapshots(
                    &workspace,
                    "write_project_text_file",
                    &["a.txt".to_owned()],
                    None,
                    |_| workspace.write_text_file_recorded("a.txt", "after", Some(&revision)),
                )
                .unwrap()
                .change
                .unwrap()
        };
        assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"after");
        assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"before");
        assert_eq!(identity(&fixture.project.join("b.txt")), original_identity);
        assert_ne!(identity(&fixture.project.join("a.txt")), original_identity);
        history.rollback(&workspace, &change.id).unwrap();
        assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"before");
        assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"before");
        assert_ne!(
            identity(&fixture.project.join("a.txt")),
            identity(&fixture.project.join("b.txt"))
        );
    }
}

#[test]
fn hard_link_batch_edits_two_aliases_independently_and_rolls_back_both() {
    let fixture = Fixture::new();
    seed_pair(&fixture, "a.txt", "b.txt", b"before");
    let (workspace, history) = fixture.open();
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    let operations = [
        TextChangeOperation::Write {
            path: "a.txt".to_owned(),
            content: "after-a".to_owned(),
            expected_revision: Some(revision.clone()),
        },
        TextChangeOperation::Patch {
            path: "b.txt".to_owned(),
            old: "before".to_owned(),
            replacement: "after-b".to_owned(),
            expected_occurrences: Some(1),
            expected_revision: revision,
        },
    ];
    let change = history
        .record_change_with_snapshots(
            &workspace,
            "apply_project_text_changes",
            &["a.txt".to_owned(), "b.txt".to_owned()],
            None,
            |before| workspace.apply_text_changes_recorded(&operations, before),
        )
        .unwrap()
        .change
        .unwrap();
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"after-a");
    assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"after-b");
    history.rollback(&workspace, &change.id).unwrap();
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"before");
    assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"before");
}

#[test]
fn hard_link_copy_move_delete_and_rollback_preserve_unrequested_aliases() {
    for operation in ["copy", "move", "delete"] {
        let fixture = Fixture::new();
        seed_pair(&fixture, "a.txt", "b.txt", b"before");
        seed_pair(&fixture, "target.txt", "target-alias.txt", b"old target");
        let (workspace, history) = fixture.open();
        let source = workspace.inspect_path("a.txt").unwrap().revision;
        let target = workspace.inspect_path("target.txt").unwrap().revision;
        let change = match operation {
            "copy" => history
                .record_change(
                    &workspace,
                    "copy_project_path",
                    &["target.txt".to_owned()],
                    None,
                    || workspace.copy_path("a.txt", "target.txt", false, &source, Some(&target)),
                )
                .unwrap()
                .change
                .unwrap(),
            "move" => history
                .record_change(
                    &workspace,
                    "move_project_path",
                    &["a.txt".to_owned(), "target.txt".to_owned()],
                    None,
                    || workspace.move_path("a.txt", "target.txt", &source, Some(&target)),
                )
                .unwrap()
                .change
                .unwrap(),
            _ => history
                .record_change(
                    &workspace,
                    "delete_project_path",
                    &["a.txt".to_owned()],
                    None,
                    || workspace.delete_path("a.txt", false, &source),
                )
                .unwrap()
                .change
                .unwrap(),
        };
        assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"before");
        assert_eq!(
            fs::read(fixture.project.join("target-alias.txt")).unwrap(),
            b"old target"
        );
        if operation == "move" {
            assert_eq!(
                identity(&fixture.project.join("target.txt")),
                identity(&fixture.project.join("b.txt"))
            );
        }
        history.rollback(&workspace, &change.id).unwrap();
        assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"before");
        assert_eq!(
            fs::read(fixture.project.join("target.txt")).unwrap(),
            b"old target"
        );
        assert_eq!(fs::read(fixture.project.join("b.txt")).unwrap(), b"before");
        assert_eq!(
            fs::read(fixture.project.join("target-alias.txt")).unwrap(),
            b"old target"
        );
    }
}

#[test]
fn hard_links_inside_a_directory_support_copy_delete_and_directory_rollback() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.project.join("tree")).unwrap();
    seed_pair(&fixture, "tree/a.txt", "tree/b.txt", b"tree bytes");
    fs::hard_link(
        fixture.project.join("tree/a.txt"),
        fixture.project.join("alias.txt"),
    )
    .unwrap();
    let (workspace, history) = fixture.open();
    let revision = workspace.inspect_path("tree").unwrap().revision;
    let copied = history
        .record_change(
            &workspace,
            "copy_project_path",
            &["copy".to_owned()],
            None,
            || workspace.copy_path("tree", "copy", true, &revision, None),
        )
        .unwrap()
        .change
        .unwrap();
    assert_eq!(
        fs::read(fixture.project.join("copy/a.txt")).unwrap(),
        b"tree bytes"
    );
    history.rollback(&workspace, &copied.id).unwrap();
    assert!(!fixture.project.join("copy").exists());
    let deleted = history
        .record_change(
            &workspace,
            "delete_project_path",
            &["tree".to_owned()],
            None,
            || workspace.delete_path("tree", true, &revision),
        )
        .unwrap()
        .change
        .unwrap();
    assert!(!fixture.project.join("tree").exists());
    assert_eq!(
        fs::read(fixture.project.join("alias.txt")).unwrap(),
        b"tree bytes"
    );
    history.rollback(&workspace, &deleted.id).unwrap();
    assert_eq!(
        fs::read(fixture.project.join("tree/a.txt")).unwrap(),
        b"tree bytes"
    );
    assert_eq!(
        fs::read(fixture.project.join("tree/b.txt")).unwrap(),
        b"tree bytes"
    );
}

#[test]
fn hard_link_image_replacement_preserves_alias_and_original_bytes_for_rollback() {
    let fixture = Fixture::new();
    let original = include_bytes!("../../forgemcp-workspace/tests/fixtures/images/rgb.png");
    let replacement = include_bytes!("../../forgemcp-workspace/tests/fixtures/images/animated.png");
    seed_pair(&fixture, "a.png", "b.png", original);
    let (workspace, history) = fixture.open();
    let revision = workspace.inspect_path("a.png").unwrap().revision;
    workspace
        .preflight_image_write("a.png", Some(&revision))
        .unwrap();
    let change = history
        .record_change_with_snapshots(
            &workspace,
            "write_project_image",
            &["a.png".to_owned()],
            None,
            |_| workspace.write_image_file_recorded("a.png", replacement, Some(&revision)),
        )
        .unwrap()
        .change
        .unwrap();
    assert_eq!(
        fs::read(fixture.project.join("a.png")).unwrap(),
        replacement
    );
    assert_eq!(fs::read(fixture.project.join("b.png")).unwrap(), original);
    history.rollback(&workspace, &change.id).unwrap();
    assert_eq!(fs::read(fixture.project.join("a.png")).unwrap(), original);
}

#[test]
fn external_and_reserved_hard_links_still_block_history_and_direct_mutations() {
    for reserved in [false, true] {
        let fixture = Fixture::new();
        fs::write(fixture.project.join("a.txt"), b"before").unwrap();
        let alias = if reserved {
            fs::create_dir(fixture.project.join(".git")).unwrap();
            fixture.project.join(".git/alias")
        } else {
            fixture.base.join("outside.txt")
        };
        fs::hard_link(fixture.project.join("a.txt"), &alias).unwrap();
        let (workspace, history) = fixture.open();
        let revision = hex::encode(Sha256::digest(b"before"));
        let mut ran = false;
        assert!(
            history
                .record_change(
                    &workspace,
                    "write_project_text_file",
                    &["a.txt".to_owned()],
                    None,
                    || {
                        ran = true;
                        workspace.write_text_file("a.txt", "blocked", Some(&revision))
                    }
                )
                .is_err()
        );
        assert!(!ran);
        assert!(
            workspace
                .write_text_file("a.txt", "blocked", Some(&revision))
                .is_err()
        );
        assert!(workspace.delete_path("a.txt", false, &revision).is_err());
        assert!(
            workspace
                .copy_path("a.txt", "copy.txt", false, &revision, None)
                .is_err()
        );
        assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"before");
        assert_eq!(fs::read(alias).unwrap(), b"before");
        assert!(history.list_changes(&workspace, 100).unwrap().is_empty());
    }
}

#[test]
fn external_hard_link_added_after_edit_blocks_rollback_until_removed() {
    let fixture = Fixture::new();
    seed_pair(&fixture, "a.txt", "b.txt", b"before");
    let (workspace, history) = fixture.open();
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    let change = history
        .record_change_with_snapshots(
            &workspace,
            "write_project_text_file",
            &["a.txt".to_owned()],
            None,
            |_| workspace.write_text_file_recorded("a.txt", "after", Some(&revision)),
        )
        .unwrap()
        .change
        .unwrap();
    let outside = fixture.base.join("outside.txt");
    fs::hard_link(fixture.project.join("a.txt"), &outside).unwrap();
    assert!(history.rollback(&workspace, &change.id).is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"after");
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"after");
    assert!(matches!(
        history.list_changes(&workspace, 1).unwrap()[0].status,
        ChangeStatus::Applied
    ));
    fs::remove_file(outside).unwrap();
    history.rollback(&workspace, &change.id).unwrap();
    assert_eq!(fs::read(fixture.project.join("a.txt")).unwrap(), b"before");
}
