#![forbid(unsafe_code)]

use forgemcp_platform::{
    FileIdentity, file_identity, fill_secure_random, open_directory_no_follow,
    open_exclusive_lock_file, open_read_no_follow,
};
use forgemcp_workspace::{
    HistoryRestore, HistorySnapshot, MutationPreparation, MutationWithSnapshots, SafeFs,
    SnapshotTree, WorkspaceError,
};
use hmac::{Hmac, Mac};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use subtle::ConstantTimeEq;

const MAX_HISTORY_ENTRIES: usize = 5_000;
const MAX_HISTORY_BYTES: usize = 50 * 1024 * 1024;
const MAX_HISTORY_CHANGES: usize = 100;
const MAX_AUDIT_CHANGES: usize = 1_000;
const MAX_ROLLBACK_BYTES: usize = 512 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 256 * 1024;
const STALE_STAGING_AGE: Duration = Duration::from_secs(60 * 60);
const HISTORY_FORMAT_VERSION: u8 = 2;
const HISTORY_KEY_FILE: &str = ".history-key";
const HISTORY_LOCK_FILE: &str = ".instance.lock";
const RETENTION_CHECKPOINT_FILE: &str = ".retention-checkpoint.json";
const RETENTION_ANCHOR_FILE: &str = ".retention-anchor.json";
const RETENTION_INITIALIZED_FILE: &str = ".retention-initialized.json";
const RETENTION_CHECKPOINT_VERSION: u8 = 1;
const RETENTION_CHAIN_DOMAIN: &[u8] = b"forgemcp-history-retention-v1\0";

type HmacSha256 = Hmac<Sha256>;

#[cfg(test)]
thread_local! {
    static FAIL_RETENTION_DELETE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_RETENTION_CHECKPOINT_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_RETENTION_ANCHOR_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_ROLLBACK_METADATA_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ROLLBACK_TEST_HOOK: std::cell::RefCell<Option<RollbackTestHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RollbackCheckpoint {
    Prepared,
    Applied,
}

#[cfg(test)]
type RollbackTestHook = Box<dyn Fn(RollbackCheckpoint)>;

#[cfg(test)]
fn rollback_checkpoint(checkpoint: RollbackCheckpoint) {
    ROLLBACK_TEST_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook(checkpoint);
        }
    });
}

#[cfg(test)]
mod batch_edit_tests;
#[cfg(all(test, windows))]
mod hard_link_tests;
#[cfg(test)]
mod integrity_policy_tests;
#[cfg(test)]
mod preparation_tests;
#[cfg(test)]
mod record_tests;
#[cfg(test)]
mod rollback_tests;

#[derive(Debug)]
pub struct HistoryError(String);

impl HistoryError {
    fn denied(message: impl Into<String>) -> Self {
        Self(message.into())
    }
    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HistoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for HistoryError {}

impl From<WorkspaceError> for HistoryError {
    fn from(value: WorkspaceError) -> Self {
        Self(value.to_string())
    }
}

type HistoryResult<T> = Result<T, HistoryError>;

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChangeStatus {
    Applied,
    RolledBack,
    RollbackExpired,
    LegacyUnverified,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BeforeSnapshot {
    path: String,
    kind: SnapshotKind,
    fingerprint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum SnapshotKind {
    Missing,
    File,
    Directory,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AfterSnapshot {
    path: String,
    fingerprint: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredChange {
    id: String,
    operation: String,
    paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    created_at: String,
    status: ChangeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    rolled_back_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rollback_expired_at: Option<String>,
    backup_bytes: usize,
    before: Vec<BeforeSnapshot>,
    after: Vec<AfterSnapshot>,
}

#[derive(Debug, Serialize)]
struct StoredEnvelope<'a> {
    version: u8,
    change: &'a StoredChange,
    integrity: Integrity,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Integrity {
    algorithm: String,
    digest: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadEnvelope {
    version: u8,
    change: Value,
    integrity: Integrity,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetentionCheckpoint {
    deleted_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    oldest_retained_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_deleted_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_deleted_digest: Option<String>,
    chain_digest: String,
}

#[derive(Debug, Serialize)]
struct RetentionEnvelope<'a> {
    version: u8,
    checkpoint: &'a RetentionCheckpoint,
    integrity: Integrity,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRetentionEnvelope {
    version: u8,
    checkpoint: RetentionCheckpoint,
    integrity: Integrity,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetentionAnchor {
    deleted_count: u64,
    chain_digest: String,
}

#[derive(Debug, Serialize)]
struct RetentionAnchorEnvelope<'a> {
    version: u8,
    anchor: &'a RetentionAnchor,
    integrity: Integrity,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRetentionAnchorEnvelope {
    version: u8,
    anchor: RetentionAnchor,
    integrity: Integrity,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RetentionInitialized {
    genesis_chain_digest: String,
}

#[derive(Debug, Serialize)]
struct RetentionInitializedEnvelope<'a> {
    version: u8,
    initialized: &'a RetentionInitialized,
    integrity: Integrity,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRetentionInitializedEnvelope {
    version: u8,
    initialized: RetentionInitialized,
    integrity: Integrity,
}

#[derive(Clone, Debug, JsonSchema, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSummary {
    #[serde(rename = "changeId")]
    pub id: String,
    pub operation: String,
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub created_at: String,
    pub status: ChangeStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rolled_back_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_expired_at: Option<String>,
}

#[derive(Debug)]
pub struct RecordedChange<T> {
    pub result: T,
    pub change: Option<ChangeSummary>,
}

struct HistoryAction<T> {
    result: T,
    after: Option<Vec<HistorySnapshot>>,
}

struct RetentionState {
    stored: Vec<(PathBuf, StoredChange)>,
    checkpoint: RetentionCheckpoint,
}

pub struct ProjectHistory {
    state_root: PathBuf,
    state_root_identity: FileIdentity,
    project_state_root: PathBuf,
    project_state_identity: FileIdentity,
    state_key: [u8; 32],
    lock: Option<File>,
    lock_identity: FileIdentity,
    // The transaction lock also remembers backups that failed verification.
    // New mutations must revalidate these records before retention can run.
    operation_lock: Mutex<BTreeSet<String>>,
}

impl ProjectHistory {
    pub fn open(workspace: &SafeFs, configured_state_root: &Path) -> HistoryResult<Self> {
        let state_root = fs::canonicalize(configured_state_root)
            .map_err(|_| HistoryError::denied("State root could not be authorized."))?;
        let state_handle = checked_directory(&state_root, "State root")?;
        set_private_directory(&state_root)?;
        let state_root_identity = file_identity(&state_handle)
            .map_err(|_| HistoryError::denied("State root identity is unavailable."))?;
        let project_state_root = state_root.join(workspace.history_state_key());
        match fs::create_dir(&project_state_root) {
            Ok(()) => set_private_directory(&project_state_root)?,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => {
                return Err(HistoryError::denied(
                    "Private project history directory could not be created.",
                ));
            }
        }
        let project_handle =
            checked_directory(&project_state_root, "Project history state directory")?;
        let project_state_identity = file_identity(&project_handle)
            .map_err(|_| HistoryError::denied("Project history state identity is unavailable."))?;
        let (lock, lock_identity) = acquire_lock(&project_state_root)?;
        let state_key = load_or_create_key(&project_state_root)?;
        workspace.verify_root_identity()?;
        let history = Self {
            state_root,
            state_root_identity,
            project_state_root,
            project_state_identity,
            state_key,
            lock: Some(lock),
            lock_identity,
            operation_lock: Mutex::new(BTreeSet::new()),
        };
        history.read_retention_state()?;
        history.recover_retention_staging()?;
        remove_stale_staging(&history.project_state_root)?;
        history.verify_retained_backups()?;
        history.assert_identities(workspace)?;
        Ok(history)
    }

    pub fn record_change<T, F>(
        &self,
        workspace: &SafeFs,
        operation: &str,
        paths: &[String],
        reason: Option<&str>,
        action: F,
    ) -> HistoryResult<RecordedChange<T>>
    where
        F: FnOnce() -> Result<T, WorkspaceError>,
    {
        self.record_change_internal(
            workspace,
            operation,
            paths,
            reason,
            |_| Ok(MutationPreparation::Ready(())),
            |(), _| {
                action().map(|result| HistoryAction {
                    result,
                    after: None,
                })
            },
        )
    }

    pub fn record_change_with_snapshots<T, F>(
        &self,
        workspace: &SafeFs,
        operation: &str,
        paths: &[String],
        reason: Option<&str>,
        action: F,
    ) -> HistoryResult<RecordedChange<T>>
    where
        F: FnOnce(&[HistorySnapshot]) -> Result<MutationWithSnapshots<T>, WorkspaceError>,
    {
        self.record_prepared_change(
            workspace,
            operation,
            paths,
            reason,
            |_| Ok(MutationPreparation::Ready(())),
            |(), before| action(before),
        )
    }

    /// Preparation must be read-only. Rejected or unchanged operations do not
    /// create staging or scan rollback backups. Ready actions authenticate
    /// retained metadata; old backup contents are verified on open and rollback.
    pub fn record_prepared_change<T, P, R, F>(
        &self,
        workspace: &SafeFs,
        operation: &str,
        paths: &[String],
        reason: Option<&str>,
        prepare: R,
        action: F,
    ) -> HistoryResult<RecordedChange<T>>
    where
        R: FnOnce(&[HistorySnapshot]) -> Result<MutationPreparation<T, P>, WorkspaceError>,
        F: FnOnce(P, &[HistorySnapshot]) -> Result<MutationWithSnapshots<T>, WorkspaceError>,
    {
        self.record_change_internal(
            workspace,
            operation,
            paths,
            reason,
            prepare,
            |plan, before| {
                action(plan, before).map(|mutation| {
                    let (result, after) = mutation.into_parts();
                    HistoryAction {
                        result,
                        after: Some(after),
                    }
                })
            },
        )
    }

    fn record_change_internal<T, P, R, F>(
        &self,
        workspace: &SafeFs,
        operation: &str,
        paths: &[String],
        reason: Option<&str>,
        prepare: R,
        action: F,
    ) -> HistoryResult<RecordedChange<T>>
    where
        R: FnOnce(&[HistorySnapshot]) -> Result<MutationPreparation<T, P>, WorkspaceError>,
        F: FnOnce(P, &[HistorySnapshot]) -> Result<HistoryAction<T>, WorkspaceError>,
    {
        let mut unverified_backups = self.lock_operation()?;
        self.assert_identities(workspace)?;
        validate_operation(operation, paths, reason)?;
        let before = workspace.capture_history_snapshots(paths)?;
        let plan = match prepare(&before)? {
            MutationPreparation::Unchanged(result) => {
                self.assert_identities(workspace)?;
                return Ok(RecordedChange {
                    result,
                    change: None,
                });
            }
            MutationPreparation::Ready(plan) => plan,
        };
        self.recheck_failed_backups(&mut unverified_backups)?;
        let boundaries = before
            .iter()
            .map(|item| item.path.clone())
            .collect::<Vec<_>>();
        let id = new_uuid()?;
        let staging = self.project_state_root.join(format!("{id}.tmp"));
        let final_root = self.project_state_root.join(&id);
        fs::create_dir(&staging).map_err(|_| {
            HistoryError::denied("Project history staging directory could not be created.")
        })?;
        set_private_directory(&staging)?;
        let mut preserve = false;
        let outcome = (|| {
            let backup_bytes = write_backups(&staging, &before)?;
            let mut retention = self.prepare_retention(backup_bytes)?;
            let action = match action(plan, &before) {
                Ok(result) => result,
                Err(action_error) => {
                    let after = workspace.capture_history_snapshots_at(&boundaries).map_err(|error| {
                        preserve = true;
                        HistoryError::denied(format!(
                            "Project action failed and its affected paths could not be verified; automatic restore was refused: {action_error}; {error}"
                        ))
                    })?;
                    if fingerprints_changed(&before, &after) {
                        preserve = true;
                        return Err(HistoryError::denied(format!(
                            "Project action failed after affected paths changed; automatic restore was refused to preserve concurrent edits: {action_error}"
                        )));
                    }
                    return Err(action_error.into());
                }
            };
            let after = match action.after {
                Some(after) if snapshot_sets_align(&before, &after) => after,
                Some(_) => {
                    preserve = true;
                    return Err(HistoryError::denied(
                        "Project action returned inconsistent snapshot boundaries; automatic restore was refused.",
                    ));
                }
                None => workspace.capture_history_snapshots_at(&boundaries).map_err(|error| {
                    preserve = true;
                    HistoryError::denied(format!(
                        "Project action completed but its affected paths could not be verified; automatic restore was refused: {error}"
                    ))
                })?,
            };
            // Every fallible audit step after a verified action shares the same
            // compensation path, including identity and metadata construction.
            let finalized: HistoryResult<Option<StoredChange>> = (|| {
                self.assert_identities(workspace)?;
                if !fingerprints_changed(&before, &after) {
                    return Ok(None);
                }
                let change = stored_change(&id, operation, reason, &before, &after, backup_bytes)?;
                self.write_change(&staging, &change)?;
                fs::rename(&staging, &final_root)
                    .map_err(|_| HistoryError::denied("Stored change could not be finalized."))?;
                sync_directory_best_effort(&self.project_state_root);
                Ok(Some(change))
            })();
            let change = match finalized {
                Ok(change) => change,
                Err(error) => {
                    if let Err(restore_error) = restore_all(workspace, &before, &after) {
                        preserve = true;
                        return Err(HistoryError::denied(format!(
                            "The project change could not be audited or fully restored: {error}; {restore_error}"
                        )));
                    }
                    return Err(HistoryError::denied(format!(
                        "The project change was reverted because its audit record could not be finalized: {error}"
                    )));
                }
            };
            if let Some(change) = &change {
                // The new audit record is now committed. Only a real recorded
                // change can consume older rollback capacity. A cleanup failure
                // must not compensate an already recorded filesystem mutation.
                self.enforce_retention(&mut retention, Some(change)).map_err(|error| {
                    HistoryError::denied(format!(
                        "Change {} was applied and recorded, but history retention cleanup is incomplete; the next mutation must finish that cleanup first: {error}",
                        change.id
                    ))
                })?;
            }
            Ok(RecordedChange {
                result: action.result,
                change: change.as_ref().map(summary),
            })
        })();
        if preserve {
            // Recovery copies must not be aged out as abandoned staging after
            // reopening history. They are retained for explicit inspection.
            let recovery = self.project_state_root.join(format!("{id}.recovery"));
            let saved = self.assert_identities(workspace).and_then(|()| {
                fs::rename(&staging, &recovery)
                    .map_err(|_| HistoryError::denied("Recovery copies could not be finalized."))
            });
            return outcome.map_err(|error| match saved {
                Ok(()) => HistoryError::denied(format!(
                    "{error}; before-change snapshots were preserved in private history {id}.recovery for boundaries {boundaries:?}."
                )),
                Err(save_error) => HistoryError::denied(format!(
                    "{error}; before-change snapshots remain in private history {id}.tmp; recovery retention could not be secured: {save_error}"
                )),
            });
        }
        if staging.exists() && self.assert_identities(workspace).is_ok() {
            let _ = fs::remove_dir_all(&staging);
        }
        outcome
    }

    pub fn list_changes(
        &self,
        workspace: &SafeFs,
        limit: usize,
    ) -> HistoryResult<Vec<ChangeSummary>> {
        if !(1..=MAX_HISTORY_CHANGES).contains(&limit) {
            return Err(HistoryError::denied(
                "History limit must be an integer from 1 through 100.",
            ));
        }
        let _operation = self.lock_operation()?;
        self.assert_identities(workspace)?;
        let mut changes = self
            .stored_changes()?
            .into_iter()
            .map(|(_, change)| change)
            .collect::<Vec<_>>();
        changes.sort_by(|left, right| compare_changes(right, left));
        changes.truncate(limit);
        Ok(changes.iter().map(summary).collect())
    }

    pub fn rollback(&self, workspace: &SafeFs, id: &str) -> HistoryResult<ChangeSummary> {
        if !is_uuid(id) {
            return Err(HistoryError::denied("Invalid change ID."));
        }
        let mut unverified_backups = self.lock_operation()?;
        self.assert_identities(workspace)?;
        let root = self.project_state_root.join(id);
        let mut change = self.read_change(&root).map_err(|error| {
            if !root.exists() {
                HistoryError::denied("Change ID was not found.")
            } else {
                error
            }
        })?;
        match change.status {
            ChangeStatus::Applied => {}
            ChangeStatus::RolledBack => {
                return Err(HistoryError::denied("Change has already been rolled back."));
            }
            ChangeStatus::RollbackExpired => {
                return Err(HistoryError::denied(
                    "Change rollback snapshot has expired.",
                ));
            }
            ChangeStatus::LegacyUnverified => {
                return Err(HistoryError::denied(
                    "Legacy unverified history cannot be rolled back automatically.",
                ));
            }
        }
        let before = load_backups(&root, &change).map_err(|error| {
            unverified_backups.insert(id.to_owned());
            HistoryError::denied(format!(
                "Rollback backup for change {id} could not be verified; new edits are blocked until it verifies again: {error}"
            ))
        })?;
        unverified_backups.remove(id);
        let after = change
            .after
            .iter()
            .map(|item| HistorySnapshot {
                path: item.path.clone(),
                fingerprint: item.fingerprint.clone(),
                tree: SnapshotTree::Missing,
                entries: 0,
                bytes: 0,
            })
            .collect::<Vec<_>>();
        let mut restore = workspace.prepare_history_restore(&before, &after)?;
        #[cfg(test)]
        rollback_checkpoint(RollbackCheckpoint::Prepared);
        if let Err(error) = restore.apply() {
            return Err(abort_restore(&mut restore, error.into()));
        }
        #[cfg(test)]
        rollback_checkpoint(RollbackCheckpoint::Applied);
        change.status = ChangeStatus::RolledBack;
        change.rolled_back_at = Some(now_iso());
        change.backup_bytes = 0;
        for snapshot in &mut change.before {
            snapshot.backup = None;
        }
        // Keep the original project objects until the terminal metadata is
        // installed. A failed write leaves the authenticated Applied record
        // and its backups intact, and the workspace can be compensated.
        if let Err(error) = self
            .assert_identities(workspace)
            .and_then(|()| self.write_rollback_change(&root, &change))
        {
            return Err(abort_restore(&mut restore, error));
        }
        if let Err(error) = restore.finish() {
            return Err(HistoryError::denied(format!(
                "Change {id} was rolled back and recorded, but cleanup is incomplete: {error}"
            )));
        }
        let _ = remove_terminal_backup(&root);
        Ok(summary(&change))
    }

    fn write_rollback_change(&self, root: &Path, change: &StoredChange) -> HistoryResult<()> {
        #[cfg(test)]
        if FAIL_ROLLBACK_METADATA_WRITE.with(std::cell::Cell::get) {
            return Err(HistoryError::denied(
                "Injected rollback metadata write failure.",
            ));
        }
        self.write_change(root, change)
    }

    fn assert_identities(&self, workspace: &SafeFs) -> HistoryResult<()> {
        workspace.verify_root_identity()?;
        for (path, expected, label) in [
            (
                &self.state_root,
                &self.state_root_identity,
                "History state root",
            ),
            (
                &self.project_state_root,
                &self.project_state_identity,
                "Project history state directory",
            ),
        ] {
            let handle = checked_directory(path, label)?;
            let actual = file_identity(&handle)
                .map_err(|_| HistoryError::denied(format!("{label} identity is unavailable.")))?;
            if !same_identity(expected, &actual) {
                return Err(HistoryError::denied(format!(
                    "{label} changed while project history was active."
                )));
            }
        }
        let lock = self
            .lock
            .as_ref()
            .ok_or_else(|| HistoryError::denied("History instance lock is unavailable."))?;
        let lock_identity = file_identity(lock)
            .map_err(|_| HistoryError::denied("History instance lock changed."))?;
        if !same_identity(&self.lock_identity, &lock_identity) {
            return Err(HistoryError::denied("History instance lock changed."));
        }
        Ok(())
    }

    fn lock_operation(&self) -> HistoryResult<MutexGuard<'_, BTreeSet<String>>> {
        self.operation_lock
            .lock()
            .map_err(|_| HistoryError::denied("Project history operation lock is unavailable."))
    }

    fn sign_change(&self, change: &StoredChange) -> HistoryResult<String> {
        let encoded = serde_json::to_vec(change)
            .map_err(|_| HistoryError::denied("Stored change could not be encoded."))?;
        self.sign_bytes(&encoded)
    }

    fn sign_bytes(&self, encoded: &[u8]) -> HistoryResult<String> {
        let mut mac = HmacSha256::new_from_slice(&self.state_key)
            .map_err(|_| HistoryError::denied("History integrity key is invalid."))?;
        mac.update(encoded);
        Ok(hex::encode(mac.finalize().into_bytes()))
    }

    fn read_retention_checkpoint_file(&self) -> HistoryResult<RetentionCheckpoint> {
        let path = self.project_state_root.join(RETENTION_CHECKPOINT_FILE);
        let data = read_stable_file(&path, MAX_METADATA_BYTES)?;
        let envelope: ReadRetentionEnvelope = serde_json::from_slice(&data)
            .map_err(|_| HistoryError::denied("History retention checkpoint is invalid."))?;
        if envelope.version != RETENTION_CHECKPOINT_VERSION
            || envelope.integrity.algorithm != "hmac-sha256"
            || envelope.integrity.digest.len() != 64
            || !valid_retention_checkpoint(&envelope.checkpoint)
        {
            return Err(HistoryError::denied(
                "History retention checkpoint is invalid.",
            ));
        }
        let encoded = serde_json::to_vec(&envelope.checkpoint)
            .map_err(|_| HistoryError::denied("History retention checkpoint is invalid."))?;
        let expected = hex::decode(self.sign_bytes(&encoded)?)
            .map_err(|_| HistoryError::denied("History retention checkpoint is invalid."))?;
        let actual = hex::decode(&envelope.integrity.digest)
            .map_err(|_| HistoryError::denied("History retention checkpoint is invalid."))?;
        if actual.len() != expected.len() || !bool::from(actual.ct_eq(&expected)) {
            return Err(HistoryError::denied(
                "History retention checkpoint integrity check failed.",
            ));
        }
        Ok(envelope.checkpoint)
    }

    fn read_retention_anchor_file(&self) -> HistoryResult<RetentionAnchor> {
        let path = self.project_state_root.join(RETENTION_ANCHOR_FILE);
        let data = read_stable_file(&path, MAX_METADATA_BYTES)?;
        let envelope: ReadRetentionAnchorEnvelope = serde_json::from_slice(&data)
            .map_err(|_| HistoryError::denied("History retention anchor is invalid."))?;
        if envelope.version != RETENTION_CHECKPOINT_VERSION
            || envelope.integrity.algorithm != "hmac-sha256"
            || envelope.integrity.digest.len() != 64
            || !valid_retention_anchor(&envelope.anchor)
        {
            return Err(HistoryError::denied("History retention anchor is invalid."));
        }
        let encoded = serde_json::to_vec(&envelope.anchor)
            .map_err(|_| HistoryError::denied("History retention anchor is invalid."))?;
        let expected = hex::decode(self.sign_bytes(&encoded)?)
            .map_err(|_| HistoryError::denied("History retention anchor is invalid."))?;
        let actual = hex::decode(&envelope.integrity.digest)
            .map_err(|_| HistoryError::denied("History retention anchor is invalid."))?;
        if actual.len() != expected.len() || !bool::from(actual.ct_eq(&expected)) {
            return Err(HistoryError::denied(
                "History retention anchor integrity check failed.",
            ));
        }
        Ok(envelope.anchor)
    }

    fn read_retention_initialized_file(&self) -> HistoryResult<RetentionInitialized> {
        let path = self.project_state_root.join(RETENTION_INITIALIZED_FILE);
        let data = read_stable_file(&path, MAX_METADATA_BYTES)?;
        let envelope: ReadRetentionInitializedEnvelope = serde_json::from_slice(&data)
            .map_err(|_| HistoryError::denied("History retention initialization is invalid."))?;
        let genesis = initial_retention_checkpoint();
        if envelope.version != RETENTION_CHECKPOINT_VERSION
            || envelope.integrity.algorithm != "hmac-sha256"
            || envelope.integrity.digest.len() != 64
            || envelope.initialized.genesis_chain_digest != genesis.chain_digest
        {
            return Err(HistoryError::denied(
                "History retention initialization is invalid.",
            ));
        }
        let encoded = serde_json::to_vec(&envelope.initialized)
            .map_err(|_| HistoryError::denied("History retention initialization is invalid."))?;
        let expected = hex::decode(self.sign_bytes(&encoded)?)
            .map_err(|_| HistoryError::denied("History retention initialization is invalid."))?;
        let actual = hex::decode(&envelope.integrity.digest)
            .map_err(|_| HistoryError::denied("History retention initialization is invalid."))?;
        if actual.len() != expected.len() || !bool::from(actual.ct_eq(&expected)) {
            return Err(HistoryError::denied(
                "History retention initialization integrity check failed.",
            ));
        }
        Ok(envelope.initialized)
    }

    fn read_retention_state(&self) -> HistoryResult<RetentionCheckpoint> {
        let checkpoint_path = self.project_state_root.join(RETENTION_CHECKPOINT_FILE);
        let anchor_path = self.project_state_root.join(RETENTION_ANCHOR_FILE);
        let initialized_path = self.project_state_root.join(RETENTION_INITIALIZED_FILE);
        let checkpoint_exists = checkpoint_path
            .try_exists()
            .map_err(|_| HistoryError::denied("History retention state could not be inspected."))?;
        let anchor_exists = anchor_path
            .try_exists()
            .map_err(|_| HistoryError::denied("History retention state could not be inspected."))?;
        let initialized_exists = initialized_path
            .try_exists()
            .map_err(|_| HistoryError::denied("History retention state could not be inspected."))?;

        if initialized_exists {
            self.read_retention_initialized_file()?;
            if !checkpoint_exists || !anchor_exists {
                return Err(HistoryError::denied(
                    "Initialized history retention state is incomplete.",
                ));
            }
            return self.read_retention_pair();
        }

        // A marker-less state is accepted only for first initialization or a
        // legacy authenticated genesis. Once the marker exists, deleting both
        // mutable state files is therefore distinguishable from first use.
        let checkpoint = match (checkpoint_exists, anchor_exists) {
            (false, false) => {
                let checkpoint = initial_retention_checkpoint();
                self.write_retention_checkpoint(&checkpoint)?;
                self.write_retention_anchor(&checkpoint)?;
                checkpoint
            }
            (true, false) => {
                let checkpoint = self.read_retention_checkpoint_file()?;
                if !checkpoint_is_genesis(&checkpoint) {
                    return Err(HistoryError::denied(
                        "Marker-less history retention checkpoint is not genesis.",
                    ));
                }
                self.write_retention_anchor(&checkpoint)?;
                checkpoint
            }
            (true, true) => {
                let checkpoint = self.read_retention_checkpoint_file()?;
                let anchor = self.read_retention_anchor_file()?;
                if !checkpoint_is_genesis(&checkpoint)
                    || !anchor_matches_checkpoint(&anchor, &checkpoint)
                {
                    return Err(HistoryError::denied(
                        "Marker-less history retention state is not authenticated genesis.",
                    ));
                }
                checkpoint
            }
            (false, true) => {
                return Err(HistoryError::denied(
                    "History retention checkpoint is missing before initialization.",
                ));
            }
        };
        self.write_retention_initialized()?;
        Ok(checkpoint)
    }

    fn read_retention_pair(&self) -> HistoryResult<RetentionCheckpoint> {
        let checkpoint = self.read_retention_checkpoint_file()?;
        let anchor = self.read_retention_anchor_file()?;
        if anchor_matches_checkpoint(&anchor, &checkpoint) {
            return Ok(checkpoint);
        }
        if checkpoint_succeeds_anchor(&checkpoint, &anchor) {
            self.write_retention_anchor(&checkpoint)?;
            return Ok(checkpoint);
        }
        Err(HistoryError::denied(
            "History retention checkpoint and anchor are inconsistent.",
        ))
    }

    fn write_retention_checkpoint(&self, checkpoint: &RetentionCheckpoint) -> HistoryResult<()> {
        if !valid_retention_checkpoint(checkpoint) {
            return Err(HistoryError::denied(
                "History retention checkpoint is invalid.",
            ));
        }
        let checkpoint_bytes = serde_json::to_vec(checkpoint).map_err(|_| {
            HistoryError::denied("History retention checkpoint could not be encoded.")
        })?;
        let envelope = RetentionEnvelope {
            version: RETENTION_CHECKPOINT_VERSION,
            checkpoint,
            integrity: Integrity {
                algorithm: "hmac-sha256".to_owned(),
                digest: self.sign_bytes(&checkpoint_bytes)?,
            },
        };
        let encoded = serde_json::to_vec_pretty(&envelope).map_err(|_| {
            HistoryError::denied("History retention checkpoint could not be encoded.")
        })?;
        if encoded.len() > MAX_METADATA_BYTES {
            return Err(HistoryError::denied(
                "History retention checkpoint exceeds its size limit.",
            ));
        }
        #[cfg(test)]
        if FAIL_RETENTION_CHECKPOINT_WRITE.with(std::cell::Cell::get) {
            return Err(HistoryError::denied(
                "History retention checkpoint could not be persisted.",
            ));
        }
        atomic_private_write(
            &self.project_state_root,
            RETENTION_CHECKPOINT_FILE,
            &encoded,
        )
    }

    fn write_retention_anchor(&self, checkpoint: &RetentionCheckpoint) -> HistoryResult<()> {
        let anchor = retention_anchor(checkpoint);
        let anchor_bytes = serde_json::to_vec(&anchor)
            .map_err(|_| HistoryError::denied("History retention anchor could not be encoded."))?;
        let envelope = RetentionAnchorEnvelope {
            version: RETENTION_CHECKPOINT_VERSION,
            anchor: &anchor,
            integrity: Integrity {
                algorithm: "hmac-sha256".to_owned(),
                digest: self.sign_bytes(&anchor_bytes)?,
            },
        };
        let encoded = serde_json::to_vec_pretty(&envelope)
            .map_err(|_| HistoryError::denied("History retention anchor could not be encoded."))?;
        if encoded.len() > MAX_METADATA_BYTES {
            return Err(HistoryError::denied(
                "History retention anchor exceeds its size limit.",
            ));
        }
        #[cfg(test)]
        if FAIL_RETENTION_ANCHOR_WRITE.with(std::cell::Cell::get) {
            return Err(HistoryError::denied(
                "History retention anchor could not be persisted.",
            ));
        }
        atomic_private_write(&self.project_state_root, RETENTION_ANCHOR_FILE, &encoded)
    }

    fn write_retention_initialized(&self) -> HistoryResult<()> {
        let initialized = RetentionInitialized {
            genesis_chain_digest: initial_retention_checkpoint().chain_digest,
        };
        let initialized_bytes = serde_json::to_vec(&initialized).map_err(|_| {
            HistoryError::denied("History retention initialization could not be encoded.")
        })?;
        let envelope = RetentionInitializedEnvelope {
            version: RETENTION_CHECKPOINT_VERSION,
            initialized: &initialized,
            integrity: Integrity {
                algorithm: "hmac-sha256".to_owned(),
                digest: self.sign_bytes(&initialized_bytes)?,
            },
        };
        let encoded = serde_json::to_vec_pretty(&envelope).map_err(|_| {
            HistoryError::denied("History retention initialization could not be encoded.")
        })?;
        atomic_private_write(
            &self.project_state_root,
            RETENTION_INITIALIZED_FILE,
            &encoded,
        )
    }

    fn write_change(&self, root: &Path, change: &StoredChange) -> HistoryResult<()> {
        checked_directory(root, "Stored change directory")?;
        let envelope = StoredEnvelope {
            version: HISTORY_FORMAT_VERSION,
            change,
            integrity: Integrity {
                algorithm: "hmac-sha256".to_owned(),
                digest: self.sign_change(change)?,
            },
        };
        let encoded = serde_json::to_vec_pretty(&envelope)
            .map_err(|_| HistoryError::denied("Stored change could not be encoded."))?;
        if encoded.len() > MAX_METADATA_BYTES {
            return Err(HistoryError::denied(
                "Stored change metadata exceeds its size limit.",
            ));
        }
        atomic_private_write(root, "metadata.json", &encoded)
    }

    fn read_change(&self, root: &Path) -> HistoryResult<StoredChange> {
        let id = root
            .file_name()
            .and_then(|value| value.to_str())
            .ok_or_else(|| HistoryError::denied("Stored change directory name is invalid."))?;
        if !is_uuid(id) {
            return Err(HistoryError::denied(
                "Stored change directory name is invalid.",
            ));
        }
        self.read_change_for_id(root, id)
    }

    fn read_change_for_id(&self, root: &Path, id: &str) -> HistoryResult<StoredChange> {
        checked_directory(root, "Stored change directory")?;
        if !is_uuid(id) {
            return Err(HistoryError::denied(
                "Stored change directory name is invalid.",
            ));
        }
        let data = read_stable_file(&root.join("metadata.json"), MAX_METADATA_BYTES)?;
        let raw: Value = serde_json::from_slice(&data)
            .map_err(|_| HistoryError::denied("Stored change metadata is invalid."))?;
        if raw.get("version").is_none() {
            return parse_legacy(raw, id);
        }
        let envelope: ReadEnvelope = serde_json::from_value(raw)
            .map_err(|_| HistoryError::denied("Stored change metadata envelope is invalid."))?;
        if envelope.version != HISTORY_FORMAT_VERSION
            || envelope.integrity.algorithm != "hmac-sha256"
            || envelope.integrity.digest.len() != 64
        {
            return Err(HistoryError::denied(
                "Stored change integrity metadata is invalid.",
            ));
        }
        let parsed: StoredChange = serde_json::from_value(envelope.change)
            .map_err(|_| HistoryError::denied("Stored change metadata is invalid."))?;
        let change = validate_stored_change(parsed, id, false)?;
        let expected = self.sign_change(&change)?;
        let actual = hex::decode(&envelope.integrity.digest)
            .map_err(|_| HistoryError::denied("Stored change integrity metadata is invalid."))?;
        let expected = hex::decode(expected)
            .map_err(|_| HistoryError::denied("Stored change integrity metadata is invalid."))?;
        if actual.len() != expected.len() || !bool::from(actual.ct_eq(&expected)) {
            return Err(HistoryError::denied(
                "Stored change metadata integrity check failed.",
            ));
        }
        Ok(change)
    }

    fn stored_changes(&self) -> HistoryResult<Vec<(PathBuf, StoredChange)>> {
        let mut stored = Vec::new();
        for entry in fs::read_dir(&self.project_state_root)
            .map_err(|_| HistoryError::denied("Project history state could not be listed."))?
        {
            let entry = entry.map_err(|_| {
                HistoryError::denied("Project history state could not be inspected.")
            })?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| {
                HistoryError::denied("Project history state contains an invalid entry name.")
            })?;
            let file_type = entry.file_type().map_err(|_| {
                HistoryError::denied("Project history state could not be inspected.")
            })?;
            if matches!(
                name,
                HISTORY_KEY_FILE
                    | HISTORY_LOCK_FILE
                    | RETENTION_CHECKPOINT_FILE
                    | RETENTION_ANCHOR_FILE
                    | RETENTION_INITIALIZED_FILE
            ) && file_type.is_file()
            {
                continue;
            }
            if is_history_staging_directory(name) && file_type.is_dir() && !file_type.is_symlink() {
                continue;
            }
            if is_history_atomic_temporary_file(name)
                && file_type.is_file()
                && !file_type.is_symlink()
            {
                continue;
            }
            if !is_uuid(name) || !file_type.is_dir() || file_type.is_symlink() {
                return Err(HistoryError::denied(
                    "Project history state contains an unrecognized entry.",
                ));
            }
            let root = entry.path();
            let change = self.read_change(&root)?;
            stored.push((root, change));
        }
        Ok(stored)
    }

    fn prepare_retention(&self, prospective_backup_bytes: usize) -> HistoryResult<RetentionState> {
        if prospective_backup_bytes > MAX_HISTORY_BYTES {
            return Err(HistoryError::denied(
                "Rollback snapshot exceeds its per-change size limit.",
            ));
        }
        self.recover_retention_staging()?;
        let checkpoint = self.read_retention_state()?;
        let stored = self.stored_changes()?;

        // Keep metadata authentication and retention recovery on every write.
        // Unrelated backup bytes are verified once on open and again if used
        // for rollback, not reread for each small edit. Terminal records have
        // no live rollback data; finish previously committed cleanup.
        for (root, change) in &stored {
            if !matches!(change.status, ChangeStatus::Applied) {
                remove_terminal_backup(root)?;
            }
        }

        let mut retention = RetentionState { stored, checkpoint };
        // Finish any previously committed operation's interrupted cleanup.
        // Do not reserve capacity for the action that has not run yet.
        self.enforce_retention(&mut retention, None)?;
        Ok(retention)
    }

    fn verify_retained_backups(&self) -> HistoryResult<()> {
        for (root, change) in self.stored_changes()? {
            if matches!(change.status, ChangeStatus::Applied) {
                // Load and release one record at a time, as rollback does.
                drop(load_backups(&root, &change).map_err(|error| {
                    HistoryError::denied(format!(
                        "Project history backup for change {} could not be verified: {error}",
                        change.id
                    ))
                })?);
            }
        }
        Ok(())
    }

    fn recheck_failed_backups(&self, unverified: &mut BTreeSet<String>) -> HistoryResult<()> {
        for id in unverified.iter() {
            let root = self.project_state_root.join(id);
            let verified = (|| {
                let change = self.read_change(&root)?;
                match change.status {
                    ChangeStatus::Applied => drop(load_backups(&root, &change)?),
                    ChangeStatus::RolledBack | ChangeStatus::RollbackExpired => {}
                    ChangeStatus::LegacyUnverified => {
                        return Err(HistoryError::denied(
                            "A known failed backup cannot be cleared by unverified legacy metadata.",
                        ));
                    }
                }
                Ok::<_, HistoryError>(())
            })();
            verified.map_err(|error| HistoryError::denied(format!(
                "History backup for change {id} still cannot be verified; no new edit was applied: {error}"
            )))?;
        }
        // Clear only after every known failure is resolved. A second failed
        // rollback must never make the first damaged backup disappear here.
        unverified.clear();
        Ok(())
    }

    fn enforce_retention(
        &self,
        retention: &mut RetentionState,
        committed: Option<&StoredChange>,
    ) -> HistoryResult<()> {
        let RetentionState { stored, checkpoint } = retention;
        let mut applied = stored
            .iter()
            .enumerate()
            .filter(|(_, (_, change))| matches!(change.status, ChangeStatus::Applied))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        applied.sort_by(|left, right| compare_changes(&stored[*left].1, &stored[*right].1));
        let mut rollback_bytes = applied.iter().try_fold(0usize, |total, index| {
            total
                .checked_add(stored[*index].1.backup_bytes)
                .ok_or_else(|| HistoryError::denied("Rollback snapshot accounting overflowed."))
        })?;
        while committed.map_or_else(
            || applied.len() > MAX_HISTORY_CHANGES || rollback_bytes > MAX_ROLLBACK_BYTES,
            |change| rollback_capacity_exceeded(applied.len(), rollback_bytes, change.backup_bytes),
        ) {
            let Some(index) = applied.first().copied() else {
                return Err(HistoryError::denied(
                    "Rollback snapshot allowance cannot accommodate this change.",
                ));
            };
            applied.remove(0);
            rollback_bytes = rollback_bytes.saturating_sub(stored[index].1.backup_bytes);
            let (root, change) = &mut stored[index];
            self.expire_rollback(root, change)?;
        }

        while committed.map_or_else(
            || stored.len() > MAX_AUDIT_CHANGES,
            |_| audit_capacity_exceeded(stored.len()),
        ) {
            let delete_index = stored
                .iter()
                .enumerate()
                .filter(|(_, (_, change))| !matches!(change.status, ChangeStatus::Applied))
                .min_by(|(_, left), (_, right)| compare_changes(&left.1, &right.1))
                .map(|(index, _)| index)
                .ok_or_else(|| {
                    HistoryError::denied(
                        "History retention cannot remove an active rollback record.",
                    )
                })?;
            let oldest_retained_at = stored
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != delete_index)
                .map(|(_, (_, change))| change.created_at.as_str())
                .chain(committed.map(|change| change.created_at.as_str()))
                .min()
                .map(str::to_owned);
            let (root, change) = &stored[delete_index];
            self.delete_terminal_change(root, change, oldest_retained_at, checkpoint)?;
            stored.remove(delete_index);
        }
        Ok(())
    }

    fn expire_rollback(&self, root: &Path, change: &mut StoredChange) -> HistoryResult<()> {
        if !matches!(change.status, ChangeStatus::Applied) {
            return Err(HistoryError::denied(
                "Only an applied change can have its rollback snapshot expired.",
            ));
        }
        change.status = ChangeStatus::RollbackExpired;
        change.rollback_expired_at = Some(now_iso());
        change.backup_bytes = 0;
        for snapshot in &mut change.before {
            snapshot.backup = None;
        }
        self.write_change(root, change)?;
        remove_terminal_backup(root)
    }

    fn delete_terminal_change(
        &self,
        root: &Path,
        change: &StoredChange,
        oldest_retained_at: Option<String>,
        checkpoint: &mut RetentionCheckpoint,
    ) -> HistoryResult<()> {
        if matches!(change.status, ChangeStatus::Applied) {
            return Err(HistoryError::denied(
                "Applied history cannot be deleted by retention.",
            ));
        }
        let handle = checked_directory(root, "Stored change directory")?;
        let before = file_identity(&handle).map_err(|_| {
            HistoryError::denied("Stored change directory identity is unavailable.")
        })?;
        let current = self.read_change(root)?;
        let after = file_identity(&handle).map_err(|_| {
            HistoryError::denied("Stored change directory identity is unavailable.")
        })?;
        if !same_identity(&before, &after)
            || current.id != change.id
            || current.created_at != change.created_at
            || matches!(current.status, ChangeStatus::Applied)
        {
            return Err(HistoryError::denied(
                "Stored change changed during retention.",
            ));
        }
        drop(handle);
        let tombstone =
            self.project_state_root
                .join(format!("{}.retention-{}.tmp", change.id, new_uuid()?));
        if tombstone.exists() {
            return Err(HistoryError::denied(
                "History retention staging already exists.",
            ));
        }
        fs::rename(root, &tombstone).map_err(|_| {
            HistoryError::denied("Terminal history could not be staged for retention.")
        })?;
        sync_directory_best_effort(&self.project_state_root);
        let staged_handle = checked_directory(&tombstone, "History retention staging")?;
        let staged_identity = file_identity(&staged_handle).map_err(|_| {
            HistoryError::denied("History retention staging identity is unavailable.")
        })?;
        let staged_change = self.read_change_for_id(&tombstone, &change.id)?;
        if !same_identity(&before, &staged_identity)
            || staged_change.id != change.id
            || staged_change.created_at != change.created_at
            || matches!(staged_change.status, ChangeStatus::Applied)
        {
            return Err(HistoryError::denied(
                "History retention staging identity does not match the authenticated record.",
            ));
        }
        drop(staged_handle);
        let next = advance_retention_checkpoint(checkpoint, change, oldest_retained_at)?;
        if let Err(error) = self.write_retention_checkpoint(&next) {
            if fs::rename(&tombstone, root).is_err() {
                return Err(HistoryError::denied(format!(
                    "History retention checkpoint failed and its staged record could not be restored: {error}"
                )));
            }
            sync_directory_best_effort(&self.project_state_root);
            return Err(error);
        }
        *checkpoint = next;
        if let Err(error) = self.write_retention_anchor(checkpoint) {
            return Err(HistoryError::denied(format!(
                "History retention checkpoint was committed but its anchor update is pending: {error}"
            )));
        }
        remove_verified_directory_matching(
            &tombstone,
            "History retention staging",
            Some(&staged_identity),
        )
    }

    fn recover_retention_staging(&self) -> HistoryResult<()> {
        let checkpoint = self.read_retention_state()?;
        for entry in fs::read_dir(&self.project_state_root).map_err(|_| {
            HistoryError::denied("History retention staging could not be inspected.")
        })? {
            let entry = entry.map_err(|_| {
                HistoryError::denied("History retention staging could not be inspected.")
            })?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| {
                HistoryError::denied("History retention staging has an invalid name.")
            })?;
            let Some(id) = retention_staging_id(name) else {
                continue;
            };
            let path = entry.path();
            let handle = checked_directory(&path, "History retention staging")?;
            let before = file_identity(&handle).map_err(|_| {
                HistoryError::denied("History retention staging identity is unavailable.")
            })?;
            let change = self.read_change_for_id(&path, id)?;
            let after = file_identity(&handle).map_err(|_| {
                HistoryError::denied("History retention staging identity is unavailable.")
            })?;
            if !same_identity(&before, &after) || matches!(change.status, ChangeStatus::Applied) {
                return Err(HistoryError::denied(
                    "History retention staging is not an authenticated terminal record.",
                ));
            }
            if checkpoint.last_deleted_id.as_deref() == Some(id) {
                let encoded = serde_json::to_vec(&change).map_err(|_| {
                    HistoryError::denied("History retention staging could not be summarized.")
                })?;
                let digest = hex::encode(Sha256::digest(encoded));
                if checkpoint.last_deleted_digest.as_deref() != Some(digest.as_str()) {
                    return Err(HistoryError::denied(
                        "History retention staging does not match its checkpoint.",
                    ));
                }
                drop(handle);
                remove_verified_directory_matching(
                    &path,
                    "History retention staging",
                    Some(&before),
                )?;
            } else {
                let restored = self.project_state_root.join(id);
                if restored.exists() {
                    return Err(HistoryError::denied(
                        "History retention recovery found conflicting records.",
                    ));
                }
                drop(handle);
                fs::rename(&path, restored).map_err(|_| {
                    HistoryError::denied("History retention staging could not be recovered.")
                })?;
                sync_directory_best_effort(&self.project_state_root);
                let restored_handle = checked_directory(
                    &self.project_state_root.join(id),
                    "Recovered history record",
                )?;
                let restored_identity = file_identity(&restored_handle).map_err(|_| {
                    HistoryError::denied("Recovered history record identity is unavailable.")
                })?;
                if !same_identity(&before, &restored_identity) {
                    return Err(HistoryError::denied(
                        "Recovered history record identity changed.",
                    ));
                }
            }
        }
        Ok(())
    }
}

impl Drop for ProjectHistory {
    fn drop(&mut self) {
        // The persistent lock file is intentional. Only the OS lock carried by
        // the handle represents ownership, so crashes release ownership without
        // requiring an unsafe check-then-delete recovery path.
        drop(self.lock.take());
    }
}

fn stored_change(
    id: &str,
    operation: &str,
    reason: Option<&str>,
    before: &[HistorySnapshot],
    after: &[HistorySnapshot],
    backup_bytes: usize,
) -> HistoryResult<StoredChange> {
    if before.len() != after.len()
        || before
            .iter()
            .zip(after)
            .any(|(left, right)| left.path != right.path)
    {
        return Err(HistoryError::denied(
            "Change snapshot sets are inconsistent.",
        ));
    }
    Ok(StoredChange {
        id: id.to_owned(),
        operation: operation.to_owned(),
        paths: before.iter().map(|item| item.path.clone()).collect(),
        reason: reason.map(str::to_owned),
        created_at: now_iso(),
        status: ChangeStatus::Applied,
        rolled_back_at: None,
        rollback_expired_at: None,
        backup_bytes,
        before: before
            .iter()
            .enumerate()
            .map(|(index, item)| BeforeSnapshot {
                path: item.path.clone(),
                kind: snapshot_kind(&item.tree),
                fingerprint: item.fingerprint.clone(),
                backup: (!matches!(item.tree, SnapshotTree::Missing))
                    .then(|| format!("before/{index}")),
            })
            .collect(),
        after: after
            .iter()
            .map(|item| AfterSnapshot {
                path: item.path.clone(),
                fingerprint: item.fingerprint.clone(),
            })
            .collect(),
    })
}

fn validate_operation(
    operation: &str,
    paths: &[String],
    reason: Option<&str>,
) -> HistoryResult<()> {
    if operation.trim().is_empty() || operation.len() > 200 || paths.is_empty() {
        return Err(HistoryError::denied(
            "A recorded change requires a valid operation and paths.",
        ));
    }
    if reason.is_some_and(|value| value.is_empty() || value.chars().take(501).count() > 500) {
        return Err(HistoryError::denied(
            "Change reason must contain 1 through 500 characters.",
        ));
    }
    Ok(())
}

fn write_backups(root: &Path, snapshots: &[HistorySnapshot]) -> HistoryResult<usize> {
    let before = root.join("before");
    fs::create_dir(&before)
        .map_err(|_| HistoryError::denied("History backup directory could not be created."))?;
    set_private_directory(&before)?;
    let mut bytes = 0usize;
    for (index, snapshot) in snapshots.iter().enumerate() {
        bytes = bytes
            .checked_add(snapshot.bytes)
            .ok_or_else(|| HistoryError::denied("History byte count overflowed."))?;
        if !matches!(snapshot.tree, SnapshotTree::Missing) {
            write_backup_tree(&before.join(index.to_string()), &snapshot.tree)?;
        }
    }
    if bytes > MAX_HISTORY_BYTES {
        return Err(HistoryError::denied(
            "Change backup exceeds its byte limit.",
        ));
    }
    Ok(bytes)
}

fn write_backup_tree(path: &Path, tree: &SnapshotTree) -> HistoryResult<()> {
    match tree {
        SnapshotTree::Missing => Ok(()),
        SnapshotTree::File(data) => create_private_file(path, data),
        SnapshotTree::Directory(children) => {
            fs::create_dir(path).map_err(|_| {
                HistoryError::denied("History backup directory could not be created.")
            })?;
            set_private_directory(path)?;
            for (name, child) in children {
                write_backup_tree(&path.join(name), child)?;
            }
            Ok(())
        }
    }
}

fn load_backups(root: &Path, change: &StoredChange) -> HistoryResult<Vec<HistorySnapshot>> {
    let before_root = root.join("before");
    checked_directory(&before_root, "Rollback backup directory")?;
    let expected_entries = change
        .before
        .iter()
        .enumerate()
        .filter_map(|(index, item)| item.backup.as_ref().map(|_| index.to_string()))
        .collect::<std::collections::BTreeSet<_>>();
    let mut actual_entries = std::collections::BTreeSet::new();
    for entry in fs::read_dir(&before_root)
        .map_err(|_| HistoryError::denied("Rollback backup could not be listed."))?
    {
        let entry =
            entry.map_err(|_| HistoryError::denied("Rollback backup could not be inspected."))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| HistoryError::denied("Rollback backup path is invalid."))?;
        let metadata = fs::symlink_metadata(entry.path())
            .map_err(|_| HistoryError::denied("Rollback backup entry could not be inspected."))?;
        if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
            return Err(HistoryError::denied(
                "Rollback backup contains a forbidden link or unsupported entry.",
            ));
        }
        if !actual_entries.insert(name) {
            return Err(HistoryError::denied(
                "Rollback backup contains duplicate entries.",
            ));
        }
    }
    if actual_entries != expected_entries {
        return Err(HistoryError::denied(
            "Rollback backup layout does not match its authenticated metadata.",
        ));
    }

    let mut result = Vec::with_capacity(change.before.len());
    let mut entries = 0usize;
    let mut bytes = 0usize;
    for item in &change.before {
        let tree = match item.kind {
            SnapshotKind::Missing => SnapshotTree::Missing,
            SnapshotKind::File => load_backup_tree(
                &root.join(
                    item.backup
                        .as_deref()
                        .ok_or_else(|| HistoryError::denied("Stored backup path is invalid."))?,
                ),
                SnapshotKind::File,
                &mut entries,
                &mut bytes,
            )?,
            SnapshotKind::Directory => load_backup_tree(
                &root.join(
                    item.backup
                        .as_deref()
                        .ok_or_else(|| HistoryError::denied("Stored backup path is invalid."))?,
                ),
                SnapshotKind::Directory,
                &mut entries,
                &mut bytes,
            )?,
        };
        let fingerprint = fingerprint_tree(&tree);
        if fingerprint != item.fingerprint {
            return Err(HistoryError::denied(
                "Rollback backup integrity check failed.",
            ));
        }
        result.push(HistorySnapshot {
            path: item.path.clone(),
            fingerprint,
            tree,
            entries: 0,
            bytes: 0,
        });
    }
    if bytes != change.backup_bytes {
        return Err(HistoryError::denied(
            "Rollback backup byte count does not match its authenticated metadata.",
        ));
    }
    Ok(result)
}

fn load_backup_tree(
    path: &Path,
    expected: SnapshotKind,
    entries: &mut usize,
    bytes: &mut usize,
) -> HistoryResult<SnapshotTree> {
    *entries += 1;
    if *entries > MAX_HISTORY_ENTRIES {
        return Err(HistoryError::denied(
            "Rollback backup exceeds its entry limit.",
        ));
    }
    match expected {
        SnapshotKind::Missing => Ok(SnapshotTree::Missing),
        SnapshotKind::File => {
            let data = read_stable_file(path, MAX_HISTORY_BYTES)?;
            *bytes = bytes
                .checked_add(data.len())
                .ok_or_else(|| HistoryError::denied("Rollback backup byte count overflowed."))?;
            if *bytes > MAX_HISTORY_BYTES {
                return Err(HistoryError::denied(
                    "Rollback backup exceeds its byte limit.",
                ));
            }
            Ok(SnapshotTree::File(data))
        }
        SnapshotKind::Directory => {
            checked_directory(path, "Rollback backup directory")?;
            let mut entries_on_disk = fs::read_dir(path)
                .map_err(|_| HistoryError::denied("Rollback backup could not be listed."))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| HistoryError::denied("Rollback backup could not be listed."))?;
            entries_on_disk.sort_by_key(|entry| entry.file_name());
            let mut children = Vec::new();
            for entry in entries_on_disk {
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| HistoryError::denied("Rollback backup path is invalid."))?;
                validate_stored_path(&name)?;
                let metadata = fs::symlink_metadata(entry.path()).map_err(|_| {
                    HistoryError::denied("Rollback backup entry could not be inspected.")
                })?;
                if metadata.file_type().is_symlink() {
                    return Err(HistoryError::denied(
                        "Rollback backup contains a forbidden link or junction.",
                    ));
                }
                let kind = if metadata.is_dir() {
                    SnapshotKind::Directory
                } else if metadata.is_file() {
                    SnapshotKind::File
                } else {
                    return Err(HistoryError::denied(
                        "Rollback backup contains an unsupported entry.",
                    ));
                };
                children.push((name, load_backup_tree(&entry.path(), kind, entries, bytes)?));
            }
            Ok(SnapshotTree::Directory(children))
        }
    }
}

fn restore_all(
    workspace: &SafeFs,
    before: &[HistorySnapshot],
    after: &[HistorySnapshot],
) -> HistoryResult<()> {
    let mut restore = workspace.prepare_history_restore(before, after)?;
    if let Err(error) = restore.apply() {
        return Err(abort_restore(&mut restore, error.into()));
    }
    restore.finish().map_err(Into::into)
}

fn abort_restore(restore: &mut HistoryRestore<'_>, error: HistoryError) -> HistoryError {
    match restore.abort() {
        Ok(()) => HistoryError::denied(format!(
            "Restore failed; changes made by this attempt were reverted: {error}"
        )),
        Err(restore_error) => HistoryError::denied(format!(
            "Restore failed and compensation is incomplete; concurrent changes and recovery objects were preserved: {error}; {restore_error}"
        )),
    }
}

fn fingerprints_changed(before: &[HistorySnapshot], after: &[HistorySnapshot]) -> bool {
    before.len() != after.len()
        || before
            .iter()
            .zip(after)
            .any(|(left, right)| left.path != right.path || left.fingerprint != right.fingerprint)
}

fn snapshot_sets_align(before: &[HistorySnapshot], after: &[HistorySnapshot]) -> bool {
    before.len() == after.len()
        && before
            .iter()
            .zip(after)
            .all(|(left, right)| left.path == right.path)
}

fn snapshot_kind(tree: &SnapshotTree) -> SnapshotKind {
    match tree {
        SnapshotTree::Missing => SnapshotKind::Missing,
        SnapshotTree::File(_) => SnapshotKind::File,
        SnapshotTree::Directory(_) => SnapshotKind::Directory,
    }
}

fn summary(change: &StoredChange) -> ChangeSummary {
    ChangeSummary {
        id: change.id.clone(),
        operation: change.operation.clone(),
        paths: change.paths.clone(),
        reason: change.reason.clone(),
        created_at: change.created_at.clone(),
        status: change.status.clone(),
        rolled_back_at: change.rolled_back_at.clone(),
        rollback_expired_at: change.rollback_expired_at.clone(),
    }
}

fn compare_changes(left: &StoredChange, right: &StoredChange) -> std::cmp::Ordering {
    left.created_at
        .cmp(&right.created_at)
        .then(left.id.cmp(&right.id))
}

fn rollback_capacity_exceeded(
    applied_changes: usize,
    rollback_bytes: usize,
    prospective_backup_bytes: usize,
) -> bool {
    applied_changes
        .checked_add(1)
        .is_none_or(|changes| changes > MAX_HISTORY_CHANGES)
        || rollback_bytes
            .checked_add(prospective_backup_bytes)
            .is_none_or(|bytes| bytes > MAX_ROLLBACK_BYTES)
}

fn audit_capacity_exceeded(stored_changes: usize) -> bool {
    stored_changes
        .checked_add(1)
        .is_none_or(|changes| changes > MAX_AUDIT_CHANGES)
}

fn initial_retention_checkpoint() -> RetentionCheckpoint {
    RetentionCheckpoint {
        deleted_count: 0,
        oldest_retained_at: None,
        last_deleted_id: None,
        last_deleted_digest: None,
        chain_digest: hex::encode(Sha256::digest(RETENTION_CHAIN_DOMAIN)),
    }
}

fn retention_anchor(checkpoint: &RetentionCheckpoint) -> RetentionAnchor {
    RetentionAnchor {
        deleted_count: checkpoint.deleted_count,
        chain_digest: checkpoint.chain_digest.clone(),
    }
}

fn checkpoint_is_genesis(checkpoint: &RetentionCheckpoint) -> bool {
    let genesis = initial_retention_checkpoint();
    checkpoint.deleted_count == genesis.deleted_count
        && checkpoint.oldest_retained_at == genesis.oldest_retained_at
        && checkpoint.last_deleted_id == genesis.last_deleted_id
        && checkpoint.last_deleted_digest == genesis.last_deleted_digest
        && checkpoint.chain_digest == genesis.chain_digest
}

fn valid_retention_anchor(anchor: &RetentionAnchor) -> bool {
    is_fingerprint(&anchor.chain_digest)
}

fn anchor_matches_checkpoint(anchor: &RetentionAnchor, checkpoint: &RetentionCheckpoint) -> bool {
    anchor.deleted_count == checkpoint.deleted_count
        && anchor.chain_digest == checkpoint.chain_digest
}

fn checkpoint_succeeds_anchor(checkpoint: &RetentionCheckpoint, anchor: &RetentionAnchor) -> bool {
    if anchor.deleted_count.checked_add(1) != Some(checkpoint.deleted_count) {
        return false;
    }
    let (Some(id), Some(record_digest)) = (
        checkpoint.last_deleted_id.as_deref(),
        checkpoint.last_deleted_digest.as_deref(),
    ) else {
        return false;
    };
    let Ok(previous_chain) = hex::decode(&anchor.chain_digest) else {
        return false;
    };
    let mut hasher = Sha256::new();
    hasher.update(RETENTION_CHAIN_DOMAIN);
    hasher.update(previous_chain);
    hasher.update(checkpoint.deleted_count.to_be_bytes());
    hasher.update(id.as_bytes());
    hasher.update(record_digest.as_bytes());
    hex::encode(hasher.finalize()) == checkpoint.chain_digest
}

fn valid_retention_checkpoint(checkpoint: &RetentionCheckpoint) -> bool {
    if !is_fingerprint(&checkpoint.chain_digest)
        || checkpoint
            .oldest_retained_at
            .as_deref()
            .is_some_and(|value| !is_iso_date(value))
    {
        return false;
    }
    match checkpoint.deleted_count {
        0 => checkpoint.last_deleted_id.is_none() && checkpoint.last_deleted_digest.is_none(),
        _ => {
            checkpoint.last_deleted_id.as_deref().is_some_and(is_uuid)
                && checkpoint
                    .last_deleted_digest
                    .as_deref()
                    .is_some_and(is_fingerprint)
        }
    }
}

fn advance_retention_checkpoint(
    checkpoint: &RetentionCheckpoint,
    change: &StoredChange,
    oldest_retained_at: Option<String>,
) -> HistoryResult<RetentionCheckpoint> {
    if !valid_retention_checkpoint(checkpoint) || matches!(change.status, ChangeStatus::Applied) {
        return Err(HistoryError::denied(
            "History retention checkpoint cannot be advanced.",
        ));
    }
    let encoded = serde_json::to_vec(change)
        .map_err(|_| HistoryError::denied("Terminal history could not be summarized."))?;
    let record_digest = hex::encode(Sha256::digest(&encoded));
    let previous_chain = hex::decode(&checkpoint.chain_digest)
        .map_err(|_| HistoryError::denied("History retention checkpoint is invalid."))?;
    let deleted_count = checkpoint
        .deleted_count
        .checked_add(1)
        .ok_or_else(|| HistoryError::denied("History retention counter overflowed."))?;
    let mut hasher = Sha256::new();
    hasher.update(RETENTION_CHAIN_DOMAIN);
    hasher.update(previous_chain);
    hasher.update(deleted_count.to_be_bytes());
    hasher.update(change.id.as_bytes());
    hasher.update(record_digest.as_bytes());
    Ok(RetentionCheckpoint {
        deleted_count,
        oldest_retained_at,
        last_deleted_id: Some(change.id.clone()),
        last_deleted_digest: Some(record_digest),
        chain_digest: hex::encode(hasher.finalize()),
    })
}

fn remove_terminal_backup(root: &Path) -> HistoryResult<()> {
    for entry in fs::read_dir(root)
        .map_err(|_| HistoryError::denied("Expired rollback backup could not be inspected."))?
    {
        let entry = entry
            .map_err(|_| HistoryError::denied("Expired rollback backup could not be inspected."))?;
        let name = entry.file_name().into_string().map_err(|_| {
            HistoryError::denied("Expired rollback backup has an invalid entry name.")
        })?;
        if let Some((device, file)) = backup_retention_identity(&name) {
            let expected = FileIdentity {
                device,
                file,
                links: 0,
                reparse_point: false,
            };
            remove_verified_directory_matching(
                &entry.path(),
                "Expired rollback backup staging",
                Some(&expected),
            )?;
        } else if name.starts_with(".before-retention-") && name.ends_with(".tmp") {
            return Err(HistoryError::denied(
                "Expired rollback backup staging has an invalid name.",
            ));
        }
    }
    let backup = root.join("before");
    if !backup.exists() {
        return Ok(());
    }
    let handle = checked_directory(&backup, "Expired rollback backup")?;
    let identity = file_identity(&handle)
        .map_err(|_| HistoryError::denied("Expired rollback backup identity is unavailable."))?;
    drop(handle);
    let tombstone = root.join(format!(
        ".before-retention-{:016x}-{:016x}-{}.tmp",
        identity.device,
        identity.file,
        new_uuid()?
    ));
    fs::rename(&backup, &tombstone)
        .map_err(|_| HistoryError::denied("Expired rollback backup could not be staged."))?;
    sync_directory_best_effort(root);
    remove_verified_directory_matching(
        &tombstone,
        "Expired rollback backup staging",
        Some(&identity),
    )
}

fn backup_retention_identity(name: &str) -> Option<(u64, u64)> {
    let value = name
        .strip_prefix(".before-retention-")?
        .strip_suffix(".tmp")?;
    let (device, rest) = value.split_once('-')?;
    let (file, nonce) = rest.split_once('-')?;
    if device.len() != 16 || file.len() != 16 || !is_uuid(nonce) {
        return None;
    }
    Some((
        u64::from_str_radix(device, 16).ok()?,
        u64::from_str_radix(file, 16).ok()?,
    ))
}

fn remove_verified_directory_matching(
    path: &Path,
    label: &str,
    expected: Option<&FileIdentity>,
) -> HistoryResult<()> {
    let handle = checked_directory(path, label)?;
    let before = file_identity(&handle)
        .map_err(|_| HistoryError::denied(format!("{label} identity is unavailable.")))?;
    if before.reparse_point || expected.is_some_and(|expected| !same_identity(expected, &before)) {
        return Err(HistoryError::denied(format!("{label} is unsafe.")));
    }
    drop(handle);
    #[cfg(test)]
    if label == "History retention staging" && FAIL_RETENTION_DELETE.with(std::cell::Cell::get) {
        return Err(HistoryError::denied(
            "History retention staging could not be removed.",
        ));
    }
    fs::remove_dir_all(path)
        .map_err(|_| HistoryError::denied(format!("{label} could not be removed.")))?;
    if let Some(parent) = path.parent() {
        sync_directory_best_effort(parent);
    }
    Ok(())
}

fn is_history_staging_directory(name: &str) -> bool {
    name.strip_suffix(".tmp").is_some_and(is_uuid)
        || name.strip_suffix(".recovery").is_some_and(is_uuid)
        || retention_staging_id(name).is_some()
}

fn retention_staging_id(name: &str) -> Option<&str> {
    let value = name.strip_suffix(".tmp")?;
    let (id, nonce) = value.split_once(".retention-")?;
    (is_uuid(id) && is_uuid(nonce)).then_some(id)
}

fn is_history_atomic_temporary_file(name: &str) -> bool {
    name.strip_prefix(".metadata-")
        .and_then(|value| value.strip_suffix(".tmp"))
        .is_some_and(is_uuid)
}

fn validate_stored_change(
    change: StoredChange,
    expected_id: &str,
    legacy: bool,
) -> HistoryResult<StoredChange> {
    if change.id != expected_id
        || !is_uuid(&change.id)
        || change.operation.trim().is_empty()
        || change.operation.len() > 200
        || change
            .reason
            .as_ref()
            .is_some_and(|reason| reason.is_empty() || reason.chars().take(501).count() > 500)
        || !is_iso_date(&change.created_at)
        || change.backup_bytes > MAX_HISTORY_BYTES
    {
        return Err(HistoryError::denied("Stored change metadata is invalid."));
    }
    match change.status {
        ChangeStatus::Applied
            if change.rolled_back_at.is_none() && change.rollback_expired_at.is_none() => {}
        ChangeStatus::RolledBack
            if change.rolled_back_at.as_deref().is_some_and(is_iso_date)
                && change.rollback_expired_at.is_none()
                && change.backup_bytes == 0 => {}
        ChangeStatus::RollbackExpired
            if !legacy
                && change
                    .rollback_expired_at
                    .as_deref()
                    .is_some_and(is_iso_date)
                && change.rolled_back_at.is_none()
                && change.backup_bytes == 0 => {}
        _ => {
            return Err(HistoryError::denied(
                "Stored change status and dates are inconsistent.",
            ));
        }
    }
    if change.paths.is_empty()
        || change.paths.len() > MAX_HISTORY_ENTRIES
        || change.before.len() != change.paths.len()
        || change.after.len() != change.paths.len()
    {
        return Err(HistoryError::denied(
            "Stored change path and snapshot sets do not match.",
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for (index, path) in change.paths.iter().enumerate() {
        validate_stored_path(path)?;
        if !seen.insert(path) {
            return Err(HistoryError::denied(
                "Stored change paths contain duplicates.",
            ));
        }
        if change.before[index].path != *path || change.after[index].path != *path {
            return Err(HistoryError::denied(
                "Stored snapshot paths are inconsistent.",
            ));
        }
        if !is_fingerprint(&change.before[index].fingerprint)
            || !is_fingerprint(&change.after[index].fingerprint)
        {
            return Err(HistoryError::denied(
                "Stored snapshot fingerprint is invalid.",
            ));
        }
        let needs_backup = !matches!(change.before[index].kind, SnapshotKind::Missing)
            && (legacy || matches!(change.status, ChangeStatus::Applied));
        if needs_backup {
            if change.before[index].backup.as_deref() != Some(&format!("before/{index}")) {
                return Err(HistoryError::denied("Stored backup path is invalid."));
            }
        } else if change.before[index].backup.is_some() {
            return Err(HistoryError::denied(
                "Stored snapshot unexpectedly references backup data.",
            ));
        }
    }
    Ok(change)
}

fn is_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn is_iso_date(value: &str) -> bool {
    if value.len() != 24
        || !value.is_ascii()
        || &value[4..5] != "-"
        || &value[7..8] != "-"
        || &value[10..11] != "T"
        || &value[13..14] != ":"
        || &value[16..17] != ":"
        || &value[19..20] != "."
        || &value[23..24] != "Z"
    {
        return false;
    }
    let parse = |range: std::ops::Range<usize>| value[range].parse::<u32>().ok();
    matches!(
        (
            parse(0..4),
            parse(5..7),
            parse(8..10),
            parse(11..13),
            parse(14..16),
            parse(17..19),
            parse(20..23)
        ),
        (
            Some(_),
            Some(1..=12),
            Some(1..=31),
            Some(0..=23),
            Some(0..=59),
            Some(0..=59),
            Some(0..=999)
        )
    )
}

fn validate_stored_path(path: &str) -> HistoryResult<()> {
    if path.is_empty()
        || path == "."
        || path.contains('\\')
        || path.starts_with('/')
        || path.ends_with('/')
        || (path.len() >= 2
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':')
        || path.split('/').any(|part| !is_safe_stored_segment(part))
    {
        return Err(HistoryError::denied(
            "Stored change path is not a canonical project-relative path.",
        ));
    }
    Ok(())
}

fn is_safe_stored_segment(part: &str) -> bool {
    if part.is_empty()
        || part == "."
        || part == ".."
        || part.ends_with(['.', ' '])
        || part.contains(':')
        || part.chars().any(|character| {
            character <= '\u{1f}' || matches!(character, '<' | '>' | '"' | '|' | '?' | '*')
        })
        || matches!(
            part.to_ascii_lowercase().as_str(),
            ".git" | ".godot" | ".forgemcp"
        )
        || part
            .get(..".forgemcp-txn-".len())
            .is_some_and(|value| value.eq_ignore_ascii_case(".forgemcp-txn-"))
    {
        return false;
    }
    let stem = part.split('.').next().unwrap_or(part).to_ascii_lowercase();
    !matches!(
        stem.as_str(),
        "con" | "prn" | "aux" | "nul" | "clock$" | "conin$" | "conout$"
    ) && !stem
        .strip_prefix("com")
        .is_some_and(|suffix| matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9"))
        && !stem.strip_prefix("lpt").is_some_and(|suffix| {
            matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
        })
}

fn parse_legacy(raw: Value, expected_id: &str) -> HistoryResult<StoredChange> {
    let object = raw
        .as_object()
        .ok_or_else(|| HistoryError::denied("Stored change metadata is invalid."))?;
    let allowed = [
        "id",
        "operation",
        "paths",
        "reason",
        "createdAt",
        "status",
        "rolledBackAt",
        "before",
        "after",
    ];
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(HistoryError::denied(
            "Stored change metadata has unknown fields.",
        ));
    }
    let mut value = raw;
    let object = value
        .as_object_mut()
        .ok_or_else(|| HistoryError::denied("Stored change metadata is invalid."))?;
    object.insert("backupBytes".to_owned(), Value::from(0));
    object.remove("rollbackExpiredAt");
    let change: StoredChange = serde_json::from_value(value)
        .map_err(|_| HistoryError::denied("Stored change metadata is invalid."))?;
    let mut change = validate_stored_change(change, expected_id, true)?;
    change.status = ChangeStatus::LegacyUnverified;
    Ok(change)
}

fn acquire_lock(root: &Path) -> HistoryResult<(File, FileIdentity)> {
    let path = root.join(HISTORY_LOCK_FILE);
    let mut file = open_exclusive_lock_file(&path).map_err(|error| {
        if error.kind() == ErrorKind::WouldBlock {
            HistoryError::denied("Another ForgeMCP instance already owns this project history.")
        } else {
            HistoryError::denied("Project history instance lock could not be opened safely.")
        }
    })?;
    let identity = file_identity(&file)
        .map_err(|_| HistoryError::denied("Project history instance lock is unsafe."))?;
    if identity.links > 1 || identity.reparse_point {
        return Err(HistoryError::denied(
            "Project history instance lock is unsafe.",
        ));
    }
    let encoded = format!(
        "{{\"pid\":{},\"createdAt\":\"{}\"}}",
        std::process::id(),
        now_iso()
    );
    file.set_len(0)
        .and_then(|()| file.seek(SeekFrom::Start(0)).map(|_| ()))
        .and_then(|()| file.write_all(encoded.as_bytes()))
        .and_then(|()| file.sync_all())
        .map_err(|_| {
            HistoryError::denied("Project history instance lock could not be persisted.")
        })?;
    set_private_file(&path)?;
    let persisted_identity = file_identity(&file)
        .map_err(|_| HistoryError::denied("Project history instance lock is unsafe."))?;
    if !same_identity(&identity, &persisted_identity) {
        return Err(HistoryError::denied(
            "Project history instance lock changed while it was initialized.",
        ));
    }
    Ok((file, persisted_identity))
}

fn load_or_create_key(root: &Path) -> HistoryResult<[u8; 32]> {
    let path = root.join(HISTORY_KEY_FILE);
    if !path.exists() {
        let mut key = [0u8; 32];
        fill_secure_random(&mut key)
            .map_err(|_| HistoryError::denied("History integrity key could not be generated."))?;
        match create_private_file(&path, &key) {
            Ok(()) => {}
            Err(_error) if path.exists() => {}
            Err(error) => return Err(error),
        }
    }
    let data = read_stable_file(&path, 32)?;
    if data.len() != 32 {
        return Err(HistoryError::denied(
            "Project history integrity key has an invalid size.",
        ));
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&data);
    Ok(key)
}

fn remove_stale_staging(root: &Path) -> HistoryResult<()> {
    let now = SystemTime::now();
    for entry in fs::read_dir(root).map_err(|_| {
        HistoryError::denied("Project history staging state could not be inspected.")
    })? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.ends_with(".tmp") || !is_uuid(name.trim_end_matches(".tmp")) {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path()).map_err(|_| {
            HistoryError::denied("Project history staging state could not be inspected.")
        })?;
        if metadata.is_dir()
            && !metadata.file_type().is_symlink()
            && metadata
                .modified()
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age >= STALE_STAGING_AGE)
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
    Ok(())
}

fn checked_directory(path: &Path, label: &str) -> HistoryResult<File> {
    let file = open_directory_no_follow(path)
        .map_err(|_| HistoryError::denied(format!("{label} is not a safe directory.")))?;
    let identity = file_identity(&file)
        .map_err(|_| HistoryError::denied(format!("{label} identity is unavailable.")))?;
    if identity.reparse_point || !file.metadata().is_ok_and(|metadata| metadata.is_dir()) {
        return Err(HistoryError::denied(format!(
            "{label} is not a safe directory."
        )));
    }
    Ok(file)
}

fn read_stable_file(path: &Path, maximum: usize) -> HistoryResult<Vec<u8>> {
    let mut file = open_read_no_follow(path)
        .map_err(|_| HistoryError::denied("A private history file is unsafe."))?;
    let before = file_identity(&file)
        .map_err(|_| HistoryError::denied("A private history file is unsafe."))?;
    let metadata = file
        .metadata()
        .map_err(|_| HistoryError::denied("A private history file is unsafe."))?;
    if before.links > 1
        || before.reparse_point
        || !metadata.is_file()
        || metadata.len() > maximum as u64
    {
        return Err(HistoryError::denied("A private history file is unsafe."));
    }
    let mut data = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut data)
        .map_err(|_| HistoryError::denied("A private history file could not be read."))?;
    let after = file_identity(&file)
        .map_err(|_| HistoryError::denied("A private history file changed while it was read."))?;
    if !same_identity(&before, &after) || data.len() != metadata.len() as usize {
        return Err(HistoryError::denied(
            "A private history file changed while it was read.",
        ));
    }
    Ok(data)
}

fn atomic_private_write(root: &Path, name: &str, data: &[u8]) -> HistoryResult<()> {
    let parent = checked_directory(root, "Private history parent directory")?;
    let temporary = root.join(format!(".metadata-{}.tmp", new_uuid()?));
    create_private_file(&temporary, data)?;
    if fs::rename(&temporary, root.join(name)).is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(HistoryError::denied(
            "Stored change metadata could not be installed.",
        ));
    }
    // The temporary file already has its final permissions and durable data.
    // A directory flush improves rename durability where the platform supports
    // it, but failure after the atomic rename cannot safely be reported as an
    // uncommitted write.
    let _ = parent.sync_all();
    Ok(())
}

fn sync_directory_best_effort(path: &Path) {
    if let Ok(directory) = open_directory_no_follow(path) {
        let _ = directory.sync_all();
    }
}

fn create_private_file(path: &Path, data: &[u8]) -> HistoryResult<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = options
        .open(path)
        .map_err(|_| HistoryError::denied("Private history file could not be created."))?;
    file.write_all(data)
        .and_then(|()| file.sync_all())
        .map_err(|_| HistoryError::denied("Private history file could not be persisted."))?;
    set_private_file(path)
}

#[cfg(unix)]
fn set_private_directory(path: &Path) -> HistoryResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|_| {
        HistoryError::denied("Private history state permissions could not be enforced.")
    })
}
#[cfg(not(unix))]
fn set_private_directory(_path: &Path) -> HistoryResult<()> {
    Ok(())
}
#[cfg(unix)]
fn set_private_file(path: &Path) -> HistoryResult<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| {
        HistoryError::denied("Private history file permissions could not be enforced.")
    })
}
#[cfg(not(unix))]
fn set_private_file(_path: &Path) -> HistoryResult<()> {
    Ok(())
}

fn same_identity(left: &FileIdentity, right: &FileIdentity) -> bool {
    left.device == right.device
        && left.file == right.file
        && !left.reparse_point
        && !right.reparse_point
}

fn new_uuid() -> HistoryResult<String> {
    let mut bytes = [0u8; 16];
    fill_secure_random(&mut bytes)
        .map_err(|_| HistoryError::denied("A secure change ID could not be generated."))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let encoded = hex::encode(bytes);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &encoded[0..8],
        &encoded[8..12],
        &encoded[12..16],
        &encoded[16..20],
        &encoded[20..32]
    ))
}

fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(index, character)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                character == '-'
            } else {
                character.is_ascii_hexdigit()
            }
        })
        && matches!(value.as_bytes()[14], b'1'..=b'8')
        && matches!(
            value.as_bytes()[19].to_ascii_lowercase(),
            b'8' | b'9' | b'a' | b'b'
        )
}

fn now_iso() -> String {
    // Convert without a time dependency while preserving JavaScript's exact
    // three-millisecond ISO-8601 representation.
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    iso_from_unix_millis(duration.as_millis() as i64)
}

fn iso_from_unix_millis(milliseconds: i64) -> String {
    let seconds = milliseconds.div_euclid(1000);
    let millis = milliseconds.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        day_seconds / 3600,
        (day_seconds % 3600) / 60,
        day_seconds % 60
    )
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year, month, day)
}

fn fingerprint_tree(tree: &SnapshotTree) -> String {
    fn update(tree: &SnapshotTree, relative: &str, hasher: &mut Sha256) {
        match tree {
            SnapshotTree::Missing => hasher.update(b"missing\0"),
            SnapshotTree::File(data) => {
                hasher.update(format!("file:{relative}:{}\0", data.len()));
                hasher.update(data);
            }
            SnapshotTree::Directory(children) => {
                hasher.update(format!("directory:{relative}\0"));
                for (name, child) in children {
                    let child_relative = if relative.is_empty() {
                        name.clone()
                    } else {
                        format!("{relative}/{name}")
                    };
                    update(child, &child_relative, hasher);
                }
            }
        }
    }
    let mut hasher = Sha256::new();
    update(tree, "", &mut hasher);
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn fixed_history_id(index: usize) -> String {
        format!("00000000-0000-4000-8000-{index:012x}")
    }

    fn terminal_change(id: String, created_at: &str) -> StoredChange {
        let missing = hex::encode(Sha256::digest(b"missing\0"));
        StoredChange {
            id,
            operation: "retention_fixture".to_owned(),
            paths: vec!["fixture.txt".to_owned()],
            reason: None,
            created_at: created_at.to_owned(),
            status: ChangeStatus::RollbackExpired,
            rolled_back_at: None,
            rollback_expired_at: Some(created_at.to_owned()),
            backup_bytes: 0,
            before: vec![BeforeSnapshot {
                path: "fixture.txt".to_owned(),
                kind: SnapshotKind::Missing,
                fingerprint: missing.clone(),
                backup: None,
            }],
            after: vec![AfterSnapshot {
                path: "fixture.txt".to_owned(),
                fingerprint: missing,
            }],
        }
    }

    fn seed_change(history: &ProjectHistory, change: &StoredChange) {
        let root = history.project_state_root.join(&change.id);
        fs::create_dir(&root).unwrap();
        set_private_directory(&root).unwrap();
        history.write_change(&root, change).unwrap();
    }

    #[test]
    fn node_json_order_and_iso_format_are_stable() {
        assert_eq!(iso_from_unix_millis(0), "1970-01-01T00:00:00.000Z");
        let change = StoredChange {
            id: "00000000-0000-4000-8000-000000000000".into(),
            operation: "write".into(),
            paths: vec!["a.txt".into()],
            reason: Some("reason".into()),
            created_at: "2026-01-02T03:04:05.006Z".into(),
            status: ChangeStatus::Applied,
            rolled_back_at: None,
            rollback_expired_at: None,
            backup_bytes: 0,
            before: vec![BeforeSnapshot {
                path: "a.txt".into(),
                kind: SnapshotKind::Missing,
                fingerprint: "0".repeat(64),
                backup: None,
            }],
            after: vec![AfterSnapshot {
                path: "a.txt".into(),
                fingerprint: "1".repeat(64),
            }],
        };
        let encoded = serde_json::to_string(&change).unwrap();
        assert!(encoded.starts_with("{\"id\":\"00000000-0000-4000-8000-000000000000\",\"operation\":\"write\",\"paths\":[\"a.txt\"],\"reason\":\"reason\",\"createdAt\":"));
    }

    #[test]
    fn records_lists_rolls_back_and_expires_snapshot_101() {
        let base =
            std::env::temp_dir().join(format!("forgemcp-history-test-{}", new_uuid().unwrap()));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        for index in 0..101 {
            let path = format!("{index}.txt");
            history
                .record_change(
                    &workspace,
                    "write_project_text_file",
                    std::slice::from_ref(&path),
                    None,
                    || workspace.write_text_file(&path, "x", None),
                )
                .unwrap();
        }
        let changes = history.list_changes(&workspace, 100).unwrap();
        assert_eq!(changes.len(), 100);
        let expired = history
            .stored_changes()
            .unwrap()
            .into_iter()
            .filter(|(_, change)| matches!(change.status, ChangeStatus::RollbackExpired))
            .count();
        assert_eq!(expired, 1);
        let latest = &changes[0];
        history.rollback(&workspace, &latest.id).unwrap();
        assert!(!project.join(&latest.paths[0]).exists());
        drop(history);
        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn retention_caps_authenticated_records_and_persists_a_chained_checkpoint() {
        let base = std::env::temp_dir().join(format!(
            "forgemcp-history-retention-cap-{}",
            new_uuid().unwrap()
        ));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        let created_at = "2026-01-02T03:04:05.006Z";
        for index in 0..MAX_AUDIT_CHANGES {
            seed_change(
                &history,
                &terminal_change(fixed_history_id(index), created_at),
            );
        }

        let mut committed_action_ran = false;
        FAIL_RETENTION_DELETE.with(|flag| flag.set(true));
        let failed = history.record_change(
            &workspace,
            "write_project_text_file",
            &["retention-committed.txt".to_owned()],
            None,
            || {
                committed_action_ran = true;
                workspace.write_text_file("retention-committed.txt", "recorded", None)
            },
        );
        let mut blocked_action_ran = false;
        let blocked = history.record_change(
            &workspace,
            "write_project_text_file",
            &["retention-must-not-run.txt".to_owned()],
            None,
            || {
                blocked_action_ran = true;
                workspace.write_text_file("retention-must-not-run.txt", "unsafe", None)
            },
        );
        FAIL_RETENTION_DELETE.with(|flag| flag.set(false));
        let error = failed.unwrap_err();
        assert!(
            error.message().contains("was applied and recorded"),
            "{error}"
        );
        assert!(committed_action_ran);
        assert_eq!(
            fs::read(project.join("retention-committed.txt")).unwrap(),
            b"recorded"
        );
        let recorded = history
            .stored_changes()
            .unwrap()
            .into_iter()
            .find(|(_, change)| change.paths == ["retention-committed.txt"])
            .unwrap()
            .1;
        assert!(matches!(recorded.status, ChangeStatus::Applied));
        assert!(error.message().contains(&recorded.id));
        assert!(blocked.is_err());
        assert!(!blocked_action_ran);
        assert!(!project.join("retention-must-not-run.txt").exists());

        for path in ["new-a.txt", "new-b.txt"] {
            history
                .record_change(
                    &workspace,
                    "write_project_text_file",
                    &[path.to_owned()],
                    None,
                    || workspace.write_text_file(path, "value", None),
                )
                .unwrap();
        }

        let stored = history.stored_changes().unwrap();
        assert_eq!(stored.len(), MAX_AUDIT_CHANGES);
        assert!(!stored.iter().any(|(_, change)| {
            change.id == fixed_history_id(0)
                || change.id == fixed_history_id(1)
                || change.id == fixed_history_id(2)
        }));
        let checkpoint = history.read_retention_state().unwrap();
        assert_eq!(checkpoint.deleted_count, 3);
        assert_eq!(checkpoint.last_deleted_id, Some(fixed_history_id(2)));
        assert!(is_fingerprint(&checkpoint.chain_digest));
        let checkpoint_before_restart = checkpoint.chain_digest;

        drop(history);
        let reopened = ProjectHistory::open(&workspace, &state).unwrap();
        let checkpoint = reopened.read_retention_state().unwrap();
        assert_eq!(checkpoint.deleted_count, 3);
        assert_eq!(checkpoint.chain_digest, checkpoint_before_restart);
        assert_eq!(reopened.stored_changes().unwrap().len(), MAX_AUDIT_CHANGES);
        drop(reopened);
        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn corrupt_authenticated_history_blocks_mutation_before_the_action_runs() {
        let base = std::env::temp_dir().join(format!(
            "forgemcp-history-corrupt-preflight-{}",
            new_uuid().unwrap()
        ));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        let corrupt = history.project_state_root.join(fixed_history_id(42));
        fs::create_dir(&corrupt).unwrap();
        set_private_directory(&corrupt).unwrap();
        create_private_file(&corrupt.join("metadata.json"), b"{}").unwrap();
        let mut action_ran = false;
        let error = history
            .record_change(
                &workspace,
                "write_project_text_file",
                &["must-not-change.txt".to_owned()],
                None,
                || {
                    action_ran = true;
                    workspace.write_text_file("must-not-change.txt", "unsafe", None)
                },
            )
            .unwrap_err();
        assert!(!action_ran);
        assert!(!project.join("must-not-change.txt").exists());
        assert!(error.to_string().contains("metadata"));
        drop(history);
        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn corrupt_applied_backup_blocks_history_reopening() {
        let base = std::env::temp_dir().join(format!(
            "forgemcp-history-corrupt-backup-{}",
            new_uuid().unwrap()
        ));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        history
            .record_change(
                &workspace,
                "write_project_text_file",
                &["protected.txt".to_owned()],
                None,
                || workspace.write_text_file("protected.txt", "before", None),
            )
            .unwrap();
        let revision = workspace.inspect_path("protected.txt").unwrap().revision;
        let changed = history
            .record_change(
                &workspace,
                "write_project_text_file",
                &["protected.txt".to_owned()],
                None,
                || workspace.write_text_file("protected.txt", "after", Some(&revision)),
            )
            .unwrap()
            .change
            .unwrap();
        fs::write(
            history
                .project_state_root
                .join(&changed.id)
                .join("before/0"),
            b"tampered",
        )
        .unwrap();

        drop(history);
        let error = ProjectHistory::open(&workspace, &state).err().unwrap();
        assert!(error.to_string().contains("integrity check failed"));
        assert_eq!(fs::read(project.join("protected.txt")).unwrap(), b"after");
        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn retention_recovers_checkpoint_and_anchor_crash_windows() {
        let base = std::env::temp_dir().join(format!(
            "forgemcp-history-retention-recovery-{}",
            new_uuid().unwrap()
        ));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        let change = terminal_change(fixed_history_id(7), "2026-01-02T03:04:05.006Z");
        seed_change(&history, &change);

        let mut checkpoint = history.read_retention_state().unwrap();
        FAIL_RETENTION_CHECKPOINT_WRITE.with(|flag| flag.set(true));
        assert!(
            history
                .delete_terminal_change(
                    &history.project_state_root.join(&change.id),
                    &change,
                    None,
                    &mut checkpoint,
                )
                .is_err()
        );
        FAIL_RETENTION_CHECKPOINT_WRITE.with(|flag| flag.set(false));
        assert!(history.project_state_root.join(&change.id).is_dir());
        assert!(
            !fs::read_dir(&history.project_state_root)
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .any(|name| retention_staging_id(&name).is_some())
        );

        checkpoint = history.read_retention_state().unwrap();
        FAIL_RETENTION_ANCHOR_WRITE.with(|flag| flag.set(true));
        assert!(
            history
                .delete_terminal_change(
                    &history.project_state_root.join(&change.id),
                    &change,
                    None,
                    &mut checkpoint,
                )
                .is_err()
        );
        FAIL_RETENTION_ANCHOR_WRITE.with(|flag| flag.set(false));
        assert!(!history.project_state_root.join(&change.id).exists());
        assert!(
            fs::read_dir(&history.project_state_root)
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .any(|name| retention_staging_id(&name).is_some())
        );

        drop(history);
        let recovered = ProjectHistory::open(&workspace, &state).unwrap();
        assert!(recovered.stored_changes().unwrap().is_empty());
        let checkpoint = recovered.read_retention_state().unwrap();
        assert_eq!(checkpoint.deleted_count, 1);
        assert!(
            !fs::read_dir(&recovered.project_state_root)
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .any(|name| retention_staging_id(&name).is_some())
        );
        drop(recovered);
        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn retention_state_rejects_a_missing_or_replayed_checkpoint() {
        let base = std::env::temp_dir().join(format!(
            "forgemcp-history-retention-anchor-{}",
            new_uuid().unwrap()
        ));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        let checkpoint_path = history.project_state_root.join(RETENTION_CHECKPOINT_FILE);
        let genesis = fs::read(&checkpoint_path).unwrap();
        let change = terminal_change(fixed_history_id(8), "2026-01-02T03:04:05.006Z");
        seed_change(&history, &change);
        let mut checkpoint = history.read_retention_state().unwrap();
        history
            .delete_terminal_change(
                &history.project_state_root.join(&change.id),
                &change,
                None,
                &mut checkpoint,
            )
            .unwrap();
        let current = fs::read(&checkpoint_path).unwrap();
        drop(history);

        fs::remove_file(&checkpoint_path).unwrap();
        assert!(ProjectHistory::open(&workspace, &state).is_err());
        create_private_file(&checkpoint_path, &current).unwrap();
        fs::write(&checkpoint_path, genesis).unwrap();
        assert!(ProjectHistory::open(&workspace, &state).is_err());

        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn retention_genesis_recovers_partial_initialization_but_marker_prevents_reset() {
        let base = std::env::temp_dir().join(format!(
            "forgemcp-history-retention-initialized-{}",
            new_uuid().unwrap()
        ));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        let project_state = history.project_state_root.clone();
        drop(history);

        fs::remove_file(project_state.join(RETENTION_ANCHOR_FILE)).unwrap();
        fs::remove_file(project_state.join(RETENTION_INITIALIZED_FILE)).unwrap();
        let recovered_checkpoint_only = ProjectHistory::open(&workspace, &state).unwrap();
        assert!(project_state.join(RETENTION_ANCHOR_FILE).is_file());
        assert!(project_state.join(RETENTION_INITIALIZED_FILE).is_file());
        drop(recovered_checkpoint_only);

        fs::remove_file(project_state.join(RETENTION_INITIALIZED_FILE)).unwrap();
        let migrated_genesis_pair = ProjectHistory::open(&workspace, &state).unwrap();
        assert!(project_state.join(RETENTION_INITIALIZED_FILE).is_file());
        drop(migrated_genesis_pair);

        fs::remove_file(project_state.join(RETENTION_CHECKPOINT_FILE)).unwrap();
        fs::remove_file(project_state.join(RETENTION_ANCHOR_FILE)).unwrap();
        assert!(ProjectHistory::open(&workspace, &state).is_err());

        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn same_timestamp_history_is_listed_by_descending_id() {
        let base = std::env::temp_dir().join(format!(
            "forgemcp-history-deterministic-list-{}",
            new_uuid().unwrap()
        ));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        let created_at = "2026-01-02T03:04:05.006Z";
        for index in [0, 2, 1] {
            seed_change(
                &history,
                &terminal_change(fixed_history_id(index), created_at),
            );
        }
        let listed = history.list_changes(&workspace, 100).unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|change| change.id.clone())
                .collect::<Vec<_>>(),
            [
                fixed_history_id(2),
                fixed_history_id(1),
                fixed_history_id(0)
            ]
        );
        drop(history);
        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn concurrent_recording_preserves_the_internal_rollback_cap() {
        let base = std::env::temp_dir().join(format!(
            "forgemcp-history-concurrent-retention-{}",
            new_uuid().unwrap()
        ));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        for index in 0..99 {
            let path = format!("sequential-{index}.txt");
            history
                .record_change(
                    &workspace,
                    "write_project_text_file",
                    std::slice::from_ref(&path),
                    None,
                    || workspace.write_text_file(&path, "x", None),
                )
                .unwrap();
        }
        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                history.record_change(
                    &workspace,
                    "write_project_text_file",
                    &["concurrent-a.txt".to_owned()],
                    None,
                    || workspace.write_text_file("concurrent-a.txt", "a", None),
                )
            });
            let second = scope.spawn(|| {
                history.record_change(
                    &workspace,
                    "write_project_text_file",
                    &["concurrent-b.txt".to_owned()],
                    None,
                    || workspace.write_text_file("concurrent-b.txt", "b", None),
                )
            });
            let reader = scope.spawn(|| history.list_changes(&workspace, 100));
            first.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
            let listed = reader.join().unwrap().unwrap();
            assert!(listed.windows(2).all(|pair| {
                pair[0].created_at > pair[1].created_at
                    || pair[0].created_at == pair[1].created_at && pair[0].id > pair[1].id
            }));
        });
        let stored = history.stored_changes().unwrap();
        assert_eq!(
            stored
                .iter()
                .filter(|(_, change)| matches!(change.status, ChangeStatus::Applied))
                .count(),
            MAX_HISTORY_CHANGES
        );
        assert_eq!(
            stored
                .iter()
                .filter(|(_, change)| matches!(change.status, ChangeStatus::RollbackExpired))
                .count(),
            1
        );
        drop(history);
        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn retention_capacity_arithmetic_accepts_exact_limits_and_rejects_overflow() {
        assert!(!rollback_capacity_exceeded(
            MAX_HISTORY_CHANGES - 1,
            MAX_ROLLBACK_BYTES - 1,
            1,
        ));
        assert!(rollback_capacity_exceeded(MAX_HISTORY_CHANGES, 0, 0,));
        assert!(!rollback_capacity_exceeded(
            MAX_HISTORY_CHANGES - 1,
            MAX_ROLLBACK_BYTES,
            0,
        ));
        assert!(rollback_capacity_exceeded(
            MAX_HISTORY_CHANGES - 1,
            MAX_ROLLBACK_BYTES,
            1,
        ));
        assert!(rollback_capacity_exceeded(usize::MAX, 0, 0));
        assert!(!audit_capacity_exceeded(MAX_AUDIT_CHANGES - 1));
        assert!(audit_capacity_exceeded(MAX_AUDIT_CHANGES));
        assert!(audit_capacity_exceeded(usize::MAX));
    }

    #[test]
    fn change_reason_limits_count_unicode_scalars() {
        let accepted = "界".repeat(500);
        let rejected = "界".repeat(501);
        validate_operation("write", &["a.txt".to_owned()], Some(&accepted)).unwrap();
        assert!(validate_operation("write", &["a.txt".to_owned()], Some(&rejected)).is_err());
    }

    #[test]
    fn records_workspace_verified_after_snapshots_without_recapturing_the_result() {
        let base = std::env::temp_dir().join(format!(
            "forgemcp-history-recorded-snapshots-{}",
            new_uuid().unwrap()
        ));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        let recorded = history
            .record_change_with_snapshots(
                &workspace,
                "write_project_text_file",
                &["recorded.txt".to_owned()],
                None,
                |before| {
                    assert!(matches!(before[0].tree, SnapshotTree::Missing));
                    workspace.write_text_file_recorded("recorded.txt", "value", None)
                },
            )
            .unwrap();
        let change = recorded.change.unwrap();
        assert_eq!(change.paths, ["recorded.txt"]);
        history.rollback(&workspace, &change.id).unwrap();
        assert!(!project.join("recorded.txt").exists());
        drop(history);
        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn node_and_rust_read_each_others_authenticated_v2_history() {
        if Command::new("node").arg("--version").output().is_err() {
            return;
        }
        let base =
            std::env::temp_dir().join(format!("forgemcp-history-interop-{}", new_uuid().unwrap()));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        let recorded = history
            .record_change(
                &workspace,
                "write_project_text_file",
                &["rust.txt".to_owned()],
                Some("interop"),
                || workspace.write_text_file("rust.txt", "rust", None),
            )
            .unwrap();
        let rust_id = recorded.change.unwrap().id;
        let project_state = history.project_state_root.clone();
        drop(history);

        let node_id = "12345678-1234-4234-8234-123456789abc";
        let script = r#"
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const [stateRoot, rustId, nodeId] = process.argv.slice(-3);
const key = fs.readFileSync(path.join(stateRoot, '.history-key'));
const rustEnvelope = JSON.parse(fs.readFileSync(path.join(stateRoot, rustId, 'metadata.json'), 'utf8'));
const rustDigest = crypto.createHmac('sha256', key).update(JSON.stringify(rustEnvelope.change)).digest('hex');
if (rustDigest !== rustEnvelope.integrity.digest) process.exit(41);
const missing = crypto.createHash('sha256').update('missing\0').digest('hex');
const change = {
  id: nodeId,
  operation: 'node_interop',
  paths: ['node.txt'],
  reason: 'node-to-rust',
  createdAt: '2026-01-02T03:04:05.006Z',
  status: 'applied',
  backupBytes: 0,
  before: [{ path: 'node.txt', kind: 'missing', fingerprint: missing }],
  after: [{ path: 'node.txt', fingerprint: missing }]
};
const envelope = { version: 2, change, integrity: { algorithm: 'hmac-sha256', digest: crypto.createHmac('sha256', key).update(JSON.stringify(change)).digest('hex') } };
const root = path.join(stateRoot, nodeId);
fs.mkdirSync(root);
fs.mkdirSync(path.join(root, 'before'));
fs.writeFileSync(path.join(root, 'metadata.json'), JSON.stringify(envelope, null, 2));
"#;
        let output = Command::new("node")
            .args([
                "-e",
                script,
                project_state.to_str().unwrap(),
                &rust_id,
                node_id,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Node rejected Rust history: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let reopened = ProjectHistory::open(&workspace, &state).unwrap();
        let changes = reopened.list_changes(&workspace, 100).unwrap();
        assert!(
            changes
                .iter()
                .any(|change| change.id == node_id && change.operation == "node_interop")
        );
        drop(reopened);
        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn instance_lock_and_hmac_tampering_fail_closed() {
        let base =
            std::env::temp_dir().join(format!("forgemcp-history-lock-{}", new_uuid().unwrap()));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();
        let history = ProjectHistory::open(&workspace, &state).unwrap();
        let lock_error = ProjectHistory::open(&workspace, &state)
            .err()
            .expect("second instance must fail");
        assert!(lock_error.to_string().contains("already owns"));

        let recorded = history
            .record_change(
                &workspace,
                "write_project_text_file",
                &["file.txt".to_owned()],
                None,
                || workspace.write_text_file("file.txt", "safe", None),
            )
            .unwrap();
        let id = recorded.change.unwrap().id;
        let metadata = history.project_state_root.join(&id).join("metadata.json");
        let mut envelope: Value = serde_json::from_slice(&fs::read(&metadata).unwrap()).unwrap();
        envelope["change"]["operation"] = Value::String("tampered".to_owned());
        fs::write(&metadata, serde_json::to_vec_pretty(&envelope).unwrap()).unwrap();
        let error = history.rollback(&workspace, &id).unwrap_err();
        assert!(error.to_string().contains("integrity check failed"));
        assert_eq!(
            fs::read_to_string(project.join("file.txt")).unwrap(),
            "safe"
        );

        drop(history);
        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn stale_instance_lock_is_reclaimed_after_restart() {
        let base =
            std::env::temp_dir().join(format!("forgemcp-history-restart-{}", new_uuid().unwrap()));
        let project = base.join("project");
        let state = base.join("state");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&state).unwrap();
        let workspace = SafeFs::open(&project).unwrap();

        let history = ProjectHistory::open(&workspace, &state).unwrap();
        let lock_path = history.project_state_root.join(HISTORY_LOCK_FILE);
        drop(history);

        fs::write(
            &lock_path,
            br#"{"pid":999999,"createdAt":"2000-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        let restarted = ProjectHistory::open(&workspace, &state).unwrap();
        drop(restarted);
        let lock_metadata = fs::read_to_string(&lock_path).unwrap();
        assert!(lock_metadata.contains(&format!("\"pid\":{}", std::process::id())));

        drop(workspace);
        fs::remove_dir_all(base).unwrap();
    }
}
