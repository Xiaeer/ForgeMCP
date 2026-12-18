use super::*;
use std::{fs, path::PathBuf};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(temporary_name("forgemcp-patch-size"));
        fs::create_dir(&path).unwrap();
        Self(fs::canonicalize(path).unwrap())
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        assert_eq!(fs::canonicalize(&self.0).unwrap(), self.0);
        assert!(
            self.0
                .starts_with(fs::canonicalize(std::env::temp_dir()).unwrap())
        );
        assert!(
            self.0
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("forgemcp-patch-size-")
        );
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn checked_patch_sizes_handle_exact_byte_limits_shrinking_unicode_and_overflow() {
    assert_eq!(checked_patch_bytes(100, 1, 20, 100, 2000).unwrap(), 2000);
    assert!(checked_patch_bytes(100, 1, 20, 100, 1999).is_err());
    assert_eq!(checked_patch_bytes(100, 1, 0, 100, 0).unwrap(), 0);
    assert!(checked_patch_bytes(1, 2, 1, 1, usize::MAX).is_err());
    assert!(checked_patch_bytes(usize::MAX, usize::MAX, 0, 2, usize::MAX).is_err());
    assert!(checked_patch_bytes(2, 1, usize::MAX, 2, usize::MAX).is_err());
    assert!(checked_patch_bytes(usize::MAX, 1, 2, 1, usize::MAX).is_err());
    assert_eq!(
        replace_text_checked("é_x_é", "é", "界", 2, 9).unwrap(),
        "界_x_界"
    );
    assert!(replace_text_checked("é_x_é", "é", "界", 2, 8).is_err());
}

#[test]
fn amplified_exact_patches_fail_without_changing_single_or_batch_targets() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("a.txt"), "x".repeat(100)).unwrap();
    let workspace = SafeFs::open(&fixture.0).unwrap();
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    let replacement = "a".repeat(512 * 1024);
    assert!(
        workspace
            .patch_text_file("a.txt", &revision, Some(("x", &replacement, 100)), None)
            .is_err()
    );
    let before = workspace
        .capture_history_snapshots(&["a.txt".to_owned()])
        .unwrap();
    assert!(
        workspace
            .prepare_text_patch(
                "a.txt",
                &revision,
                Some(("x", &replacement, 100)),
                None,
                &before
            )
            .is_err()
    );
    let operations = [TextChangeOperation::Patch {
        path: "a.txt".to_owned(),
        old: "x".to_owned(),
        replacement,
        expected_occurrences: Some(100),
        expected_revision: revision,
    }];
    assert!(workspace.apply_text_changes(&operations).is_err());
    assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), vec![b'x'; 100]);
}

#[test]
fn line_patch_size_includes_the_automatically_appended_crlf() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("a.txt"), b"\r\n").unwrap();
    let workspace = SafeFs::open(&fixture.0).unwrap();
    let revision = workspace.inspect_path("a.txt").unwrap().revision;
    let fitting = "界".repeat((MAX_FILE_BYTES - 2) / 3);
    assert_eq!(fitting.len() + 2, MAX_FILE_BYTES);
    let oversized = format!("{fitting}x");
    assert!(
        workspace
            .patch_text_file("a.txt", &revision, None, Some((1, 1, &oversized)))
            .is_err()
    );
    assert_eq!(fs::read(fixture.0.join("a.txt")).unwrap(), b"\r\n");
    let accepted = workspace
        .patch_text_file("a.txt", &revision, None, Some((1, 1, &fitting)))
        .unwrap();
    assert_eq!(accepted.bytes, MAX_FILE_BYTES);
    let actual = fs::read(fixture.0.join("a.txt")).unwrap();
    assert!(actual.ends_with(b"\r\n"));
    assert_eq!(&actual[..actual.len() - 2], fitting.as_bytes());
}

#[test]
fn batch_patch_respects_the_remaining_budget_before_applying_any_operation() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("b.txt"), b"x").unwrap();
    let workspace = SafeFs::open(&fixture.0).unwrap();
    let revision = workspace.inspect_path("b.txt").unwrap().revision;
    let mut operations = [
        TextChangeOperation::Write {
            path: "a.txt".to_owned(),
            content: "a".repeat(MAX_BATCH_MUTATION_BYTES - 1),
            expected_revision: None,
        },
        TextChangeOperation::Patch {
            path: "b.txt".to_owned(),
            old: "x".to_owned(),
            replacement: "yz".to_owned(),
            expected_occurrences: Some(1),
            expected_revision: revision,
        },
    ];
    assert!(workspace.apply_text_changes(&operations).is_err());
    assert!(!fixture.0.join("a.txt").exists());
    assert_eq!(fs::read(fixture.0.join("b.txt")).unwrap(), b"x");
    if let TextChangeOperation::Patch { replacement, .. } = &mut operations[1] {
        *replacement = "y".to_owned();
    }
    let result = workspace.apply_text_changes(&operations).unwrap();
    assert_eq!(
        result
            .iter()
            .map(|item| item.bytes.unwrap_or(0))
            .sum::<usize>(),
        MAX_BATCH_MUTATION_BYTES
    );
    assert_eq!(fs::read(fixture.0.join("b.txt")).unwrap(), b"y");
}
