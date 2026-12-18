use crate::{RunnerError, RunnerResult};
use forgemcp_platform::{file_identity, open_directory_no_follow, open_read_no_follow};
use forgemcp_workspace::{
    ExecutionSnapshotMetadata, ExecutionSnapshotSink, MAX_EXECUTION_FILE_BYTES,
    MAX_EXECUTION_SNAPSHOT_BYTES, MAX_EXECUTION_SNAPSHOT_ENTRIES, SafeFs, WorkspaceError,
    WorkspaceResult,
};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path};
use std::time::SystemTime;
use tokio_util::sync::CancellationToken;

const MAGIC: &[u8] = b"FORGEMCP-BUNDLE-1\n";
const END_RECORD: u8 = 0x45;
const DIRECTORY_RECORD: u8 = 0x44;
const FILE_RECORD: u8 = 0x46;
const EXECUTABLE_RECORD: u8 = 0x58;
const MAX_PATH_BYTES: usize = 4096;
const MAX_WORKSPACE_BUNDLE_BYTES: u64 = MAX_EXECUTION_SNAPSHOT_BYTES as u64 + 128 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct WorkspaceBundleIdentity {
    device: u64,
    file: u64,
    length: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone, Debug)]
pub struct CreatedWorkspaceBundle {
    pub identity: WorkspaceBundleIdentity,
    pub entries: usize,
    pub bytes: usize,
    pub revision: String,
}

pub fn create_workspace_bundle(
    workspace: &SafeFs,
    bundle_path: &Path,
    include_git: bool,
    cancellation: &CancellationToken,
) -> RunnerResult<CreatedWorkspaceBundle> {
    validate_bundle_destination(workspace, bundle_path)?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(bundle_path)
        .map_err(|_| RunnerError::denied("Workspace bundle could not be created."))?;
    let result = (|| -> RunnerResult<ExecutionSnapshotMetadata> {
        output
            .write_all(MAGIC)
            .map_err(|_| RunnerError::denied("Workspace bundle could not be written."))?;
        let (snapshot, sink_cancelled) = {
            let mut sink = BundleSnapshotSink {
                output: &mut output,
                cancellation,
                cancelled: false,
            };
            let snapshot = workspace.stream_execution_snapshot(include_git, &mut sink);
            (snapshot, sink.cancelled)
        };
        if sink_cancelled || cancellation.is_cancelled() {
            return Err(RunnerError::cancelled());
        }
        let snapshot = snapshot.map_err(|error| RunnerError::denied(error.message()))?;
        output
            .write_all(&[END_RECORD])
            .and_then(|()| output.sync_all())
            .map_err(|_| RunnerError::denied("Workspace bundle could not be synchronized."))?;
        Ok(snapshot)
    })();
    drop(output);
    let metadata = match result {
        Ok(metadata) => metadata,
        Err(error) => {
            let _ = fs::remove_file(bundle_path);
            return Err(error);
        }
    };
    set_bundle_mode(bundle_path)?;
    Ok(CreatedWorkspaceBundle {
        identity: inspect_workspace_bundle(bundle_path)?,
        entries: metadata.entries,
        bytes: metadata.bytes,
        revision: metadata.revision,
    })
}

fn validate_bundle_destination(workspace: &SafeFs, bundle_path: &Path) -> RunnerResult<()> {
    let project_root = workspace.authorization_root();
    if !bundle_path.is_absolute()
        || bundle_path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
        || bundle_path.starts_with(project_root)
        || project_root.starts_with(bundle_path)
        || bundle_path.exists()
    {
        return Err(RunnerError::denied(
            "Workspace bundles require a new absolute file outside the project root.",
        ));
    }
    let parent = bundle_path.parent().ok_or_else(|| {
        RunnerError::denied("Workspace bundle destination has no parent directory.")
    })?;
    let parent = open_directory_no_follow(parent)
        .map_err(|_| RunnerError::denied("Workspace bundle parent is not trusted."))?;
    let identity = file_identity(&parent)
        .map_err(|_| RunnerError::denied("Workspace bundle parent identity is unavailable."))?;
    if identity.reparse_point {
        return Err(RunnerError::denied(
            "Workspace bundle parent must not be a link or junction.",
        ));
    }
    Ok(())
}

struct BundleSnapshotSink<'a> {
    output: &'a mut File,
    cancellation: &'a CancellationToken,
    cancelled: bool,
}

impl BundleSnapshotSink<'_> {
    fn check_cancellation(&mut self) -> WorkspaceResult<()> {
        if self.cancellation.is_cancelled() {
            self.cancelled = true;
            return Err(WorkspaceError::denied(
                "Workspace bundle creation was cancelled.",
            ));
        }
        Ok(())
    }

    fn write_header(&mut self, record: u8, relative: &str) -> WorkspaceResult<()> {
        validate_relative_path(relative)
            .map_err(|error| WorkspaceError::denied(error.message()))?;
        write_path_header(self.output, record, relative)
            .map_err(|error| WorkspaceError::denied(error.message()))
    }
}

impl ExecutionSnapshotSink for BundleSnapshotSink<'_> {
    fn add_directory(&mut self, relative: &str) -> WorkspaceResult<()> {
        self.check_cancellation()?;
        self.write_header(DIRECTORY_RECORD, relative)
    }

    fn add_file(
        &mut self,
        relative: &str,
        executable: bool,
        length: usize,
        contents: &mut dyn Read,
    ) -> WorkspaceResult<()> {
        self.check_cancellation()?;
        self.write_header(
            if executable {
                EXECUTABLE_RECORD
            } else {
                FILE_RECORD
            },
            relative,
        )?;
        self.output
            .write_all(&(length as u64).to_be_bytes())
            .map_err(|_| WorkspaceError::denied("Workspace bundle could not be written."))?;
        let mut remaining = length;
        let mut buffer = [0u8; 64 * 1024];
        while remaining > 0 {
            self.check_cancellation()?;
            let amount = buffer.len().min(remaining);
            let read = contents.read(&mut buffer[..amount]).map_err(|_| {
                WorkspaceError::denied("Workspace bundle source could not be read.")
            })?;
            if read == 0 {
                return Err(WorkspaceError::denied(
                    "Workspace bundle source ended unexpectedly.",
                ));
            }
            self.output
                .write_all(&buffer[..read])
                .map_err(|_| WorkspaceError::denied("Workspace bundle could not be written."))?;
            remaining -= read;
        }
        Ok(())
    }
}

pub fn extract_workspace_bundle(
    bundle_path: &Path,
    destination: &Path,
    allow_git: bool,
) -> RunnerResult<()> {
    let before = inspect_workspace_bundle(bundle_path)?;
    let mut source = open_read_no_follow(bundle_path)
        .map_err(|_| RunnerError::denied("Workspace bundle could not be opened."))?;
    let opened = inspect_open_bundle(&source)?;
    if !same_bundle_identity(&before, &opened) {
        return Err(RunnerError::denied(
            "Workspace bundle changed while it was opened.",
        ));
    }
    let result = (|| {
        let mut header = vec![0u8; MAGIC.len()];
        source
            .read_exact(&mut header)
            .map_err(|_| RunnerError::denied("Workspace bundle is truncated."))?;
        if header != MAGIC {
            return Err(RunnerError::denied(
                "Workspace bundle protocol header is invalid.",
            ));
        }
        fs::create_dir(destination)
            .map_err(|_| RunnerError::denied("Private runner workspace could not be created."))?;
        set_private_directory_mode(destination)?;
        let mut seen = BTreeSet::new();
        let mut entries = 0usize;
        let mut bytes = 0usize;
        loop {
            let mut record = [0u8; 1];
            source
                .read_exact(&mut record)
                .map_err(|_| RunnerError::denied("Workspace bundle ended unexpectedly."))?;
            if record[0] == END_RECORD {
                let mut trailing = [0u8; 1];
                if source
                    .read(&mut trailing)
                    .map_err(|_| RunnerError::denied("Workspace bundle could not be read."))?
                    != 0
                {
                    return Err(RunnerError::denied("Workspace bundle has trailing data."));
                }
                break;
            }
            if !matches!(
                record[0],
                DIRECTORY_RECORD | FILE_RECORD | EXECUTABLE_RECORD
            ) {
                return Err(RunnerError::denied(
                    "Workspace bundle record type is invalid.",
                ));
            }
            let mut path_length = [0u8; 4];
            source
                .read_exact(&mut path_length)
                .map_err(|_| RunnerError::denied("Workspace bundle is truncated."))?;
            let path_length = u32::from_be_bytes(path_length) as usize;
            if path_length == 0 || path_length > MAX_PATH_BYTES {
                return Err(RunnerError::denied(
                    "Workspace bundle path length is invalid.",
                ));
            }
            let mut encoded = vec![0u8; path_length];
            source
                .read_exact(&mut encoded)
                .map_err(|_| RunnerError::denied("Workspace bundle is truncated."))?;
            let relative = String::from_utf8(encoded)
                .map_err(|_| RunnerError::denied("Workspace bundle path is not UTF-8."))?;
            validate_relative_path(&relative)?;
            if !seen.insert(relative.clone()) {
                return Err(RunnerError::denied(
                    "Workspace bundle contains a duplicate path.",
                ));
            }
            let segments = relative.split('/').collect::<Vec<_>>();
            if segments.iter().any(|segment| {
                segment.eq_ignore_ascii_case(".forgemcp")
                    || segment.eq_ignore_ascii_case(".godot")
                    || segment
                        .get(..".forgemcp-txn-".len())
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(".forgemcp-txn-"))
                    || (!allow_git && segment.eq_ignore_ascii_case(".git"))
            }) {
                return Err(RunnerError::denied(
                    "Workspace bundle contains a protected namespace.",
                ));
            }
            entries += 1;
            if entries > MAX_EXECUTION_SNAPSHOT_ENTRIES {
                return Err(RunnerError::denied(
                    "Workspace bundle contains too many entries.",
                ));
            }
            let parent = relative.rsplit_once('/').map(|value| value.0);
            if parent.is_some_and(|parent| !seen.contains(parent)) {
                return Err(RunnerError::denied(
                    "Workspace bundle entries are not parent-first.",
                ));
            }
            let absolute = segments
                .iter()
                .fold(destination.to_path_buf(), |path, segment| {
                    path.join(segment)
                });
            if record[0] == DIRECTORY_RECORD {
                fs::create_dir(&absolute).map_err(|_| {
                    RunnerError::denied("Workspace bundle directory could not be created.")
                })?;
                set_private_directory_mode(&absolute)?;
                continue;
            }
            let mut size = [0u8; 8];
            source
                .read_exact(&mut size)
                .map_err(|_| RunnerError::denied("Workspace bundle is truncated."))?;
            let size = usize::try_from(u64::from_be_bytes(size))
                .map_err(|_| RunnerError::denied("Workspace bundle file is too large."))?;
            if size > MAX_EXECUTION_FILE_BYTES {
                return Err(RunnerError::denied(
                    "Workspace bundle file exceeds its limit.",
                ));
            }
            bytes = bytes
                .checked_add(size)
                .ok_or_else(|| RunnerError::denied("Workspace bundle size overflowed."))?;
            if bytes > MAX_EXECUTION_SNAPSHOT_BYTES {
                return Err(RunnerError::denied(
                    "Workspace bundle content exceeds its limit.",
                ));
            }
            let mut target = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&absolute)
                .map_err(|_| RunnerError::denied("Workspace bundle file could not be created."))?;
            copy_exact(&mut source, &mut target, size)?;
            target.sync_all().map_err(|_| {
                RunnerError::denied("Workspace bundle file could not be synchronized.")
            })?;
            set_extracted_file_mode(&absolute, record[0] == EXECUTABLE_RECORD)?;
        }
        let after = inspect_open_bundle(&source)?;
        if !same_bundle_identity(&opened, &after) {
            return Err(RunnerError::denied(
                "Workspace bundle changed while it was extracted.",
            ));
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = remove_link_free_tree(destination);
    }
    result
}

pub fn remove_workspace_bundle(
    bundle_path: &Path,
    expected: &WorkspaceBundleIdentity,
) -> RunnerResult<()> {
    let current = inspect_workspace_bundle(bundle_path)?;
    if !same_bundle_identity(expected, &current) {
        return Err(RunnerError::denied(
            "Workspace bundle identity changed; cleanup was refused.",
        ));
    }
    fs::remove_file(bundle_path)
        .map_err(|_| RunnerError::denied("Workspace bundle could not be removed."))
}

fn inspect_workspace_bundle(path: &Path) -> RunnerResult<WorkspaceBundleIdentity> {
    let file = open_read_no_follow(path)
        .map_err(|_| RunnerError::denied("Workspace bundle is not a trusted regular file."))?;
    let identity = inspect_open_bundle(&file)?;
    if identity.length < MAGIC.len() as u64 + 1 || identity.length > MAX_WORKSPACE_BUNDLE_BYTES {
        return Err(RunnerError::denied(
            "Workspace bundle exceeds the protocol limit.",
        ));
    }
    assert_bundle_mode(path)?;
    Ok(identity)
}

fn inspect_open_bundle(file: &File) -> RunnerResult<WorkspaceBundleIdentity> {
    let metadata = file
        .metadata()
        .map_err(|_| RunnerError::denied("Workspace bundle could not be inspected."))?;
    let identity = file_identity(file)
        .map_err(|_| RunnerError::denied("Workspace bundle identity is unavailable."))?;
    if !metadata.is_file() || identity.reparse_point || identity.links != 1 {
        return Err(RunnerError::denied(
            "Workspace bundle must be a single-link regular file.",
        ));
    }
    Ok(WorkspaceBundleIdentity {
        device: identity.device,
        file: identity.file,
        length: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn same_bundle_identity(left: &WorkspaceBundleIdentity, right: &WorkspaceBundleIdentity) -> bool {
    left.device == right.device
        && left.file == right.file
        && left.length == right.length
        && left.modified == right.modified
}

fn write_path_header(output: &mut File, record: u8, path: &str) -> RunnerResult<()> {
    let encoded = path.as_bytes();
    if encoded.is_empty() || encoded.len() > MAX_PATH_BYTES {
        return Err(RunnerError::denied(
            "Workspace bundle path exceeds the protocol limit.",
        ));
    }
    output
        .write_all(&[record])
        .and_then(|()| output.write_all(&(encoded.len() as u32).to_be_bytes()))
        .and_then(|()| output.write_all(encoded))
        .map_err(|_| RunnerError::denied("Workspace bundle could not be written."))
}

fn copy_exact(input: &mut File, output: &mut File, length: usize) -> RunnerResult<()> {
    let mut remaining = length;
    let mut buffer = [0u8; 64 * 1024];
    while remaining > 0 {
        let amount = buffer.len().min(remaining);
        let read = input
            .read(&mut buffer[..amount])
            .map_err(|_| RunnerError::denied("Workspace bundle source could not be read."))?;
        if read == 0 {
            return Err(RunnerError::denied("Workspace bundle ended unexpectedly."));
        }
        output
            .write_all(&buffer[..read])
            .map_err(|_| RunnerError::denied("Workspace bundle target could not be written."))?;
        remaining -= read;
    }
    Ok(())
}

fn sorted_entries(directory: &Path) -> RunnerResult<Vec<std::path::PathBuf>> {
    let mut entries = fs::read_dir(directory)
        .map_err(|_| RunnerError::denied("Workspace bundle directory could not be listed."))?
        .map(|entry| {
            entry
                .map(|entry| entry.path())
                .map_err(|_| RunnerError::denied("Workspace bundle entry is unavailable."))
        })
        .collect::<RunnerResult<Vec<_>>>()?;
    entries.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    Ok(entries)
}

fn validate_relative_path(value: &str) -> RunnerResult<()> {
    if value.is_empty()
        || value.starts_with('/')
        || value.contains('\\')
        || value.contains('\0')
        || value.len() > MAX_PATH_BYTES
        || Path::new(value).is_absolute()
        || Path::new(value)
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(RunnerError::denied("Workspace bundle path is unsafe."));
    }
    for segment in value.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.ends_with('.')
            || segment.ends_with(' ')
            || segment.contains(':')
            || segment.chars().any(|character| {
                character <= '\u{1f}' || matches!(character, '<' | '>' | '"' | '|' | '?' | '*')
            })
            || windows_device_name(segment)
        {
            return Err(RunnerError::denied("Workspace bundle path is unsafe."));
        }
    }
    Ok(())
}

fn windows_device_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .to_ascii_lowercase();
    matches!(
        stem.as_str(),
        "con" | "prn" | "aux" | "nul" | "clock$" | "conin$" | "conout$"
    ) || stem
        .strip_prefix("com")
        .is_some_and(|suffix| matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
        || stem.strip_prefix("lpt").is_some_and(|suffix| {
            matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        })
}

pub(crate) fn remove_link_free_tree(root: &Path) -> RunnerResult<()> {
    if !root.exists() {
        return Ok(());
    }
    let metadata = fs::symlink_metadata(root)
        .map_err(|_| RunnerError::denied("Runner cleanup target is unavailable."))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(RunnerError::denied(
            "Runner cleanup target changed; cleanup was refused.",
        ));
    }
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in sorted_entries(&directory)? {
            let metadata = fs::symlink_metadata(&entry)
                .map_err(|_| RunnerError::denied("Runner cleanup entry is unavailable."))?;
            let linked_file = if metadata.is_file() {
                let file = open_read_no_follow(&entry)
                    .map_err(|_| RunnerError::denied("Runner cleanup entry is unavailable."))?;
                file_identity(&file)
                    .map_err(|_| RunnerError::denied("Runner cleanup identity is unavailable."))?
                    .links
                    != 1
            } else {
                false
            };
            if metadata.file_type().is_symlink() || linked_file {
                return Err(RunnerError::denied(
                    "Runner cleanup refuses linked entries.",
                ));
            }
            if metadata.is_dir() {
                pending.push(entry);
            } else if !metadata.is_file() {
                return Err(RunnerError::denied(
                    "Runner cleanup refuses unsupported entries.",
                ));
            }
        }
    }
    make_tree_private_and_writable(root)?;
    fs::remove_dir_all(root)
        .map_err(|_| RunnerError::denied("Runner workspace could not be cleaned safely."))
}

#[cfg(unix)]
fn set_bundle_mode(path: &Path) -> RunnerResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o640))
        .map_err(|_| RunnerError::denied("Workspace bundle permissions could not be set."))
}

#[cfg(not(unix))]
fn set_bundle_mode(_path: &Path) -> RunnerResult<()> {
    Ok(())
}

#[cfg(unix)]
fn assert_bundle_mode(path: &Path) -> RunnerResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::symlink_metadata(path)
        .map_err(|_| RunnerError::denied("Workspace bundle permissions are unavailable."))?
        .permissions()
        .mode();
    if mode & 0o027 != 0 {
        return Err(RunnerError::denied(
            "Workspace bundle permissions are not private.",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn assert_bundle_mode(_path: &Path) -> RunnerResult<()> {
    Ok(())
}

#[cfg(unix)]
fn set_private_directory_mode(path: &Path) -> RunnerResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| RunnerError::denied("Private runner directory permissions could not be set."))
}

#[cfg(not(unix))]
fn set_private_directory_mode(_path: &Path) -> RunnerResult<()> {
    Ok(())
}

#[cfg(unix)]
fn set_extracted_file_mode(path: &Path, executable: bool) -> RunnerResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(
        path,
        fs::Permissions::from_mode(if executable { 0o700 } else { 0o600 }),
    )
    .map_err(|_| RunnerError::denied("Private runner file permissions could not be set."))
}

#[cfg(not(unix))]
fn set_extracted_file_mode(_path: &Path, _executable: bool) -> RunnerResult<()> {
    Ok(())
}

#[cfg(unix)]
fn make_tree_private_and_writable(root: &Path) -> RunnerResult<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
            .map_err(|_| RunnerError::denied("Runner cleanup permissions could not be set."))?;
        for entry in sorted_entries(&directory)? {
            let metadata = fs::symlink_metadata(&entry)
                .map_err(|_| RunnerError::denied("Runner cleanup entry is unavailable."))?;
            if metadata.is_dir() {
                pending.push(entry);
            } else {
                fs::set_permissions(&entry, fs::Permissions::from_mode(0o600)).map_err(|_| {
                    RunnerError::denied("Runner cleanup permissions could not be set.")
                })?;
            }
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn make_tree_private_and_writable(_root: &Path) -> RunnerResult<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use uuid::Uuid;

    struct Fixture {
        root: PathBuf,
        project: PathBuf,
        exchange: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("forgemcp-streaming-bundle-{}", Uuid::new_v4()));
            let project = root.join("project");
            let exchange = root.join("exchange");
            fs::create_dir_all(&project).unwrap();
            fs::create_dir(&exchange).unwrap();
            Self {
                root,
                project,
                exchange,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn direct_bundle_matches_materialized_snapshot_and_is_deterministic() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.project.join("src")).unwrap();
        fs::write(fixture.project.join("README.md"), b"ForgeMCP\n").unwrap();
        fs::write(fixture.project.join("src/main.rs"), b"fn main() {}\n").unwrap();
        fs::create_dir(fixture.project.join(".forgemcp")).unwrap();
        fs::write(fixture.project.join(".forgemcp/private"), b"private").unwrap();
        fs::write(
            fixture.project.join(".forgemcp-txn-test-000-new"),
            b"private transaction artifact",
        )
        .unwrap();
        fs::create_dir(fixture.project.join(".git")).unwrap();
        fs::write(fixture.project.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
        let workspace = SafeFs::open(&fixture.project).unwrap();

        let snapshot = workspace
            .create_execution_snapshot(&fixture.root.join("snapshot"), false)
            .unwrap();
        let first_path = fixture.exchange.join("first.bundle");
        let first =
            create_workspace_bundle(&workspace, &first_path, false, &CancellationToken::new())
                .unwrap();
        assert_eq!(first.entries, snapshot.entries);
        assert_eq!(first.bytes, snapshot.bytes);
        assert_eq!(first.revision, snapshot.revision);

        let extracted = fixture.root.join("extracted");
        extract_workspace_bundle(&first_path, &extracted, false).unwrap();
        assert_eq!(
            fs::read(extracted.join("README.md")).unwrap(),
            b"ForgeMCP\n"
        );
        assert_eq!(
            fs::read(extracted.join("src/main.rs")).unwrap(),
            b"fn main() {}\n"
        );
        assert!(!extracted.join(".forgemcp").exists());
        assert!(!extracted.join(".forgemcp-txn-test-000-new").exists());
        assert!(!extracted.join(".git").exists());

        let second_path = fixture.exchange.join("second.bundle");
        let second =
            create_workspace_bundle(&workspace, &second_path, false, &CancellationToken::new())
                .unwrap();
        assert_eq!(second.revision, first.revision);
        assert_eq!(
            fs::read(second_path).unwrap(),
            fs::read(first_path).unwrap()
        );
    }

    #[test]
    fn direct_bundle_includes_git_only_when_requested() {
        let fixture = Fixture::new();
        fs::write(fixture.project.join("source.txt"), b"source").unwrap();
        fs::create_dir(fixture.project.join(".git")).unwrap();
        fs::write(fixture.project.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
        let workspace = SafeFs::open(&fixture.project).unwrap();
        let bundle = fixture.exchange.join("git.bundle");
        create_workspace_bundle(&workspace, &bundle, true, &CancellationToken::new()).unwrap();

        let extracted = fixture.root.join("git-extracted");
        extract_workspace_bundle(&bundle, &extracted, true).unwrap();
        assert_eq!(
            fs::read(extracted.join(".git/HEAD")).unwrap(),
            b"ref: refs/heads/main\n"
        );
    }

    #[test]
    fn direct_bundle_refuses_hard_links_and_removes_partial_output() {
        let fixture = Fixture::new();
        let original = fixture.project.join("original.txt");
        fs::write(&original, b"linked").unwrap();
        fs::hard_link(&original, fixture.project.join("alias.txt")).unwrap();
        let workspace = SafeFs::open(&fixture.project).unwrap();
        let bundle = fixture.exchange.join("linked.bundle");

        let error = create_workspace_bundle(&workspace, &bundle, false, &CancellationToken::new())
            .unwrap_err();
        assert!(error.message().contains("linked files"));
        assert!(!bundle.exists());
        assert_eq!(fs::read(original).unwrap(), b"linked");
    }

    #[test]
    fn direct_bundle_cancellation_is_confirmed_and_removes_partial_output() {
        let fixture = Fixture::new();
        fs::write(fixture.project.join("source.txt"), vec![b'x'; 128 * 1024]).unwrap();
        let workspace = SafeFs::open(&fixture.project).unwrap();
        let bundle = fixture.exchange.join("cancelled.bundle");
        let cancellation = CancellationToken::new();
        cancellation.cancel();

        let error = create_workspace_bundle(&workspace, &bundle, false, &cancellation).unwrap_err();
        assert!(error.is_cancelled());
        assert!(!bundle.exists());
    }

    #[test]
    fn direct_bundle_destination_must_stay_outside_the_project() {
        let fixture = Fixture::new();
        fs::write(fixture.project.join("source.txt"), b"source").unwrap();
        let workspace = SafeFs::open(&fixture.project).unwrap();
        let bundle = fixture.project.join("nested.bundle");

        let error = create_workspace_bundle(&workspace, &bundle, false, &CancellationToken::new())
            .unwrap_err();
        assert!(error.message().contains("outside the project root"));
        assert!(!bundle.exists());
    }
}
