use crate::config::{WorkspaceMode, assert_safe_authorization_root, parse_mode, validate_client};
use crate::root_authorization::authorize_real_directory;
use anyhow::{Context, Result, bail};
use forgemcp_platform::{
    FileIdentity, atomic_replace_file, file_identity, file_inspection, open_directory_no_follow,
    open_exclusive_lock_file, open_read_no_follow,
};
use forgemcp_protocol::shell_network::{NetworkSwitches, ShellNetworkRole};
use forgemcp_protocol::tool_setup::{MAX_SETUP_BYTES, ToolSetup};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use uuid::Uuid;

pub(crate) mod environments;
pub mod shell_network;
pub use shell_network::{
    ShellNetworkAuthorizationCheck, ShellNetworkChange, ShellNetworkGrant, ShellNetworkLaunchGrant,
    ShellNetworkPolicy, ShellNetworkSlotState,
};

// A v3 installation must never be interpreted as a set of MXC grants.
const REGISTRY_FORMAT_VERSION: u32 = 2;
const BROKER_OPERATION_FILE: &str = "sandbox-broker.operation.json";
const REGISTRY_FILE: &str = "registry.json";
const REGISTRY_LOCK_FILE: &str = "registry.lock";
const PROJECT_LEASE_FILE: &str = "active.lock";
#[cfg(windows)]
const RELEASE_REQUEST: &str = "release-idle.request";
const MAX_REGISTRY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BINDING_BYTES: usize = 8 * 1024;

/// Selected only by local management. Snapshot custom setup so a later edit
/// to the source (including a project checkout) cannot change what runs.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolEnvironment {
    // Preserve legacy snapshots without rewriting or changing their mode.
    PowerShell(String),
    Custom(CustomEnvironment),
    // Preserve the original bare string ID.
    #[serde(untagged)]
    BuiltIn(String),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum ScriptMode {
    Off,
    Append,
    Exclusive,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CustomEnvironment {
    ids: String,
    mode: ScriptMode,
    script: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EnvironmentDraft {
    // A local editor may stay open while another one saves a new snapshot.
    // Directory-only edits deliberately do not invalidate this draft.
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    ids: String,
    mode: ScriptMode,
    script: Option<String>,
    #[serde(default)]
    bindings: EnvironmentBindings,
}

impl ToolEnvironment {
    pub(crate) fn setup(&self) -> Result<Option<ToolSetup>> {
        let ids = self
            .active_ids()
            .map(|ids| ids.split(',').map(str::to_owned).collect())
            .unwrap_or_default();
        let setup = match self {
            Self::BuiltIn(_) => ToolSetup::BuiltIn { ids },
            Self::PowerShell(script) => ToolSetup::Legacy {
                snapshot: script.clone(),
            },
            Self::Custom(custom) => match custom.mode {
                ScriptMode::Off => {
                    validate_snapshot(&custom.script)?;
                    if custom.ids.is_empty() {
                        return Ok(None);
                    }
                    ToolSetup::BuiltIn { ids }
                }
                ScriptMode::Append => ToolSetup::Append {
                    ids,
                    snapshot: custom.script.clone(),
                },
                ScriptMode::Exclusive => {
                    if !custom.ids.is_empty() {
                        environments::validate_ids(&custom.ids)?;
                    }
                    ToolSetup::Exclusive {
                        snapshot: custom.script.clone(),
                    }
                }
            },
        };
        setup.validate().map_err(anyhow::Error::msg)?;
        Ok(Some(setup))
    }

    pub(crate) fn active_ids(&self) -> Option<&str> {
        match self {
            Self::BuiltIn(ids) => Some(ids),
            Self::Custom(custom)
                if custom.mode != ScriptMode::Exclusive && !custom.ids.is_empty() =>
            {
                Some(&custom.ids)
            }
            _ => None,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::BuiltIn(id) => id,
            Self::PowerShell(_) => "custom",
            Self::Custom(custom) => {
                self.active_ids()
                    .unwrap_or(if custom.mode == ScriptMode::Off {
                        ""
                    } else {
                        "custom"
                    })
            }
        }
    }

    fn draft(&self) -> EnvironmentDraft {
        let (ids, mode, script) = match self {
            Self::BuiltIn(ids) => (ids.clone(), ScriptMode::Off, None),
            Self::PowerShell(script) => {
                (String::new(), ScriptMode::Exclusive, Some(script.clone()))
            }
            Self::Custom(custom) => (custom.ids.clone(), custom.mode, Some(custom.script.clone())),
        };
        EnvironmentDraft {
            revision: None,
            ids,
            mode,
            script,
            bindings: BTreeMap::new(),
        }
    }

    fn import(path: &Path) -> Result<String> {
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ps1"))
        {
            bail!("Use a UTF-8 PowerShell setup file (.ps1).");
        }
        let file = open_read_no_follow(path)?;
        let info = file_inspection(&file)?;
        if !info.is_file || info.identity.reparse_point || info.bytes > MAX_SETUP_BYTES as u64 {
            bail!("Expected a regular setup file up to 16 KiB.");
        }
        let mut script = String::new();
        file.take(MAX_SETUP_BYTES as u64 + 1)
            .read_to_string(&mut script)?;
        let script = script.trim_start_matches('\u{feff}').to_owned();
        validate_snapshot(&script)?;
        Ok(script)
    }
}

fn validate_snapshot(script: &str) -> Result<()> {
    forgemcp_protocol::tool_setup::validate_snapshot(script).map_err(anyhow::Error::msg)
}

impl EnvironmentDraft {
    fn read(reader: impl Read) -> Result<Self> {
        // .NET Framework can write a UTF-8 BOM when opening the redirected
        // stdin stream. Only consume the transport prefix, never script bytes.
        let mut bytes = Vec::new();
        reader.take(128 * 1024 + 4).read_to_end(&mut bytes)?;
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        if bytes.len() > 128 * 1024 {
            bail!("Environment draft exceeds its input size limit.");
        }
        let input: serde_json::Value = serde_json::from_slice(bytes)
            .map_err(|_| anyhow::anyhow!("Invalid environment draft JSON."))?;
        if input.get("script").is_none() {
            bail!("Supply a setup snapshot or explicitly specify null.");
        }
        let mut draft = Self::deserialize(&input)
            .map_err(|_| anyhow::anyhow!("Invalid environment draft fields."))?;
        if !draft.bindings.is_empty() {
            draft.bindings = parse_bindings(&serde_json::to_string(&input["bindings"])?)?;
        }
        Ok(draft)
    }

    fn revision(project: &ProjectRecord) -> Result<String> {
        use sha2::{Digest, Sha256};
        let bytes =
            serde_json::to_vec(&(&project.tool_environment, &project.environment_bindings))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    fn stored(project: &ProjectRecord) -> Self {
        project
            .tool_environment
            .as_ref()
            .map(ToolEnvironment::draft)
            .unwrap_or(Self {
                revision: None,
                ids: String::new(),
                mode: ScriptMode::Off,
                script: None,
                bindings: BTreeMap::new(),
            })
    }

    fn selection(&self) -> Result<Option<ToolEnvironment>> {
        let selected = match &self.script {
            Some(script) => Some(ToolEnvironment::Custom(CustomEnvironment {
                ids: self.ids.clone(),
                mode: self.mode,
                script: script.clone(),
            })),
            None if self.mode != ScriptMode::Off => bail!("Import a setup snapshot first."),
            None if self.ids.is_empty() => None,
            None => Some(ToolEnvironment::BuiltIn(self.ids.clone())),
        };
        if let Some(setup) = &selected {
            setup.setup()?;
        }
        Ok(selected)
    }

    fn apply(
        self,
        project: &mut ProjectRecord,
        environment: &BTreeMap<String, String>,
    ) -> Result<()> {
        // Calculate the whole composition before making any changes, and
        // publish the resulting selection and grants in the same registry write.
        if let Some(revision) = &self.revision
            && *revision != Self::revision(project)?
        {
            bail!("Build environment changed. Review the latest configuration before saving.");
        }
        let selection = self.selection()?;
        if self.ids.is_empty() {
            if !self.bindings.is_empty() {
                bail!("Cannot bind an inactive build environment.");
            }
        } else if !self.bindings.is_empty() {
            PreparedEnvironment {
                ids: self.ids,
                roots: Vec::new(),
                bindings: self.bindings,
            }
            .apply_bindings(project, environment)?;
        }
        project.tool_environment = selection;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProjectShellState {
    Disabled,
    Pending,
    Ready,
    Quarantined,
}

impl ProjectShellState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Quarantined => "quarantined",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectRootIdentity {
    pub device: u64,
    pub file: u64,
}

impl From<FileIdentity> for ProjectRootIdentity {
    fn from(identity: FileIdentity) -> Self {
        Self {
            device: identity.device,
            file: identity.file,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectRecord {
    pub project_id: Uuid,
    pub alias: String,
    pub project_root: PathBuf,
    pub root_identity: ProjectRootIdentity,
    pub state_root: PathBuf,
    pub git_available: bool,
    pub tool_roots: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_environment: Option<ToolEnvironment>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment_bindings: EnvironmentBindings,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_tool_roots: Vec<PathBuf>,
    // Old v2 registrations keep their original access until explicitly opted in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_user_tools: bool,
    #[serde(default = "legacy_client_access")]
    pub client_access: BTreeMap<String, WorkspaceMode>,
    #[serde(default, skip_serializing_if = "ShellNetworkPolicy::is_default")]
    pub shell_network: ShellNetworkPolicy,
    pub shell_state: ProjectShellState,
}

/// Explicitly selected by the local user, not derived from project files.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolBinding {
    pub path: Option<PathBuf>,
    pub version: Option<String>,
}

pub type EnvironmentBindings = BTreeMap<String, BTreeMap<String, ToolBinding>>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RegistryDocument {
    format_version: u32,
    generation: u64,
    projects: Vec<ProjectRecord>,
}

// Only registrations written before client scoping existed inherit the two
// original local launch profiles. Never wildcard future client identities.
fn legacy_client_access() -> BTreeMap<String, WorkspaceMode> {
    BTreeMap::from([
        ("local".to_owned(), WorkspaceMode::SandboxedExec),
        ("gateway".to_owned(), WorkspaceMode::SandboxedExec),
    ])
}

impl Default for RegistryDocument {
    fn default() -> Self {
        Self {
            format_version: REGISTRY_FORMAT_VERSION,
            generation: 0,
            projects: Vec::new(),
        }
    }
}

pub struct ProjectRegistry {
    data_root: PathBuf,
    document: RegistryDocument,
    _lock: File,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProjectRegistryMarker {
    identity: FileIdentity,
    bytes: u64,
    modified: SystemTime,
}

#[derive(Clone, Debug)]
pub(crate) struct ProjectRegistrySnapshot {
    data_root: PathBuf,
    generation: u64,
    projects: Vec<ProjectRecord>,
    marker: Option<ProjectRegistryMarker>,
}

impl ProjectRegistrySnapshot {
    pub(crate) fn load(configured_data_root: &Path) -> Result<Self> {
        let data_root = prepare_data_root(configured_data_root)?;
        let (document, marker) = load_document(&data_root)?;
        validate_document(&document, &data_root)?;
        Ok(Self {
            data_root,
            generation: document.generation,
            projects: document.projects,
            marker,
        })
    }

    pub(crate) fn data_root(&self) -> &Path {
        &self.data_root
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    pub(crate) fn projects(&self) -> &[ProjectRecord] {
        &self.projects
    }

    pub(crate) fn marker(&self) -> Option<&ProjectRegistryMarker> {
        self.marker.as_ref()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddProjectResult {
    pub record: ProjectRecord,
    pub changed: bool,
}

impl ProjectRegistry {
    pub fn open(configured_data_root: &Path) -> Result<Self> {
        let data_root = prepare_data_root(configured_data_root)?;
        let lock =
            open_exclusive_lock_file(&data_root.join(REGISTRY_LOCK_FILE)).map_err(|error| {
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    anyhow::anyhow!("Another ForgeMCP project registry operation is active.")
                } else {
                    anyhow::anyhow!("ForgeMCP project registry lock could not be acquired: {error}")
                }
            })?;
        let (document, _) = load_document(&data_root)?;
        validate_document(&document, &data_root)?;
        Ok(Self {
            data_root,
            document,
            _lock: lock,
        })
    }

    pub fn generation(&self) -> u64 {
        self.document.generation
    }

    pub fn projects(&self) -> &[ProjectRecord] {
        &self.document.projects
    }

    pub(crate) fn data_root(&self) -> &Path {
        &self.data_root
    }

    pub fn find(&self, alias: &str) -> Result<&ProjectRecord> {
        let alias = normalize_project_alias(alias)?;
        self.document
            .projects
            .iter()
            .find(|project| project.alias == alias)
            .ok_or_else(|| anyhow::anyhow!("Project alias '{alias}' is not registered."))
    }

    pub fn find_by_id(&self, project_id: Uuid) -> Result<&ProjectRecord> {
        self.document
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
            .ok_or_else(|| anyhow::anyhow!("Project ID '{project_id}' is not registered."))
    }

    pub fn shell_network_state(
        &self,
        project_id: Uuid,
        client: &str,
        role: ShellNetworkRole,
    ) -> Result<ShellNetworkSlotState> {
        validate_client(client)?;
        let record = self.find_by_id(project_id)?;
        Ok(record.shell_network_state(client, role))
    }

    pub fn set_shell_network(
        &mut self,
        project_id: Uuid,
        client: &str,
        role: ShellNetworkRole,
        switches: NetworkSwitches,
        expected_version: u64,
    ) -> Result<ShellNetworkChange> {
        self.require_no_broker_operation()?;
        validate_client(client)?;
        if !shell_network::is_pc3_selectable(switches) {
            bail!(
                "Only disabled (000) and host-only loopback (001) Shell network combinations are supported."
            );
        }
        let record = self.find_by_id(project_id)?;
        let current = record.shell_network_state(client, role);
        if current.policy_version != expected_version {
            bail!(
                "Shell network authorization changed (expected version {expected_version}, current {}). Refresh and retry.",
                current.policy_version
            );
        }
        if !switches.is_disabled() {
            if record.shell_state != ProjectShellState::Ready {
                bail!(
                    "Enable and verify the project sandbox before authorizing Shell network access."
                );
            }
            if record.client_access.get(client).copied() != Some(WorkspaceMode::SandboxedExec) {
                bail!(
                    "Grant sandboxed-exec access to client '{client}' before authorizing Shell network access."
                );
            }
        }
        if current.switches == switches {
            return Ok(ShellNetworkChange {
                project_id,
                role,
                switches: current.switches,
                grant_version: current.grant_version,
                policy_version: current.policy_version,
                changed: false,
            });
        }
        let _lease = self.lease_for_update(project_id)?;
        let mut next = self.document.clone();
        let project = next
            .projects
            .iter_mut()
            .find(|project| project.project_id == project_id)
            .expect("registered project");
        let change = project.shell_network.set_grant(
            project_id,
            client,
            role,
            switches,
            expected_version,
        )?;
        increment_generation(&mut next)?;
        validate_document(&next, &self.data_root)?;
        save_document(&self.data_root, &next)?;
        self.document = next;
        Ok(change)
    }

    pub fn revoke_shell_network(
        &mut self,
        project_id: Uuid,
        client: &str,
        role: ShellNetworkRole,
        expected_version: u64,
    ) -> Result<ShellNetworkChange> {
        self.set_shell_network(
            project_id,
            client,
            role,
            NetworkSwitches::DISABLED,
            expected_version,
        )
    }

    pub fn add(
        &mut self,
        configured_project_root: &Path,
        alias: Option<&str>,
        enable_shell: bool,
        environment: &BTreeMap<String, String>,
    ) -> Result<AddProjectResult> {
        self.add_configured(
            configured_project_root,
            alias,
            enable_shell,
            environment,
            None,
        )
    }

    fn add_configured(
        &mut self,
        configured_project_root: &Path,
        alias: Option<&str>,
        enable_shell: bool,
        environment: &BTreeMap<String, String>,
        setup: Option<PreparedEnvironment>,
    ) -> Result<AddProjectResult> {
        self.require_no_broker_operation()?;
        // Normalize the user's spelling without resolving junctions before
        // the authorization check has seen the path they actually chose.
        let project_root = std::path::absolute(configured_project_root)
            .context("Project root must be an absolute directory")?;
        let project_root = authorize_real_directory(&project_root, "Project root")?;
        assert_safe_authorization_root(&project_root, "Project root", environment, cfg!(windows))?;
        if paths_overlap(&project_root, &self.data_root) {
            bail!("Project root and ForgeMCP data root must not overlap.");
        }
        if let Some(base) = self.data_root.parent()
            && paths_overlap(&project_root, &base.join("sandbox"))
        {
            bail!("Project root must not overlap the reserved ForgeMCP sandbox directory.");
        }
        if let Some(adapter_root) = tunnel_adapter_root(environment)
            && paths_overlap(&project_root, &adapter_root)
        {
            bail!("Project root must not overlap ForgeMCP Tunnel adapter state.");
        }

        let root_handle = open_directory_no_follow(&project_root)
            .context("Project root could not be opened without following links")?;
        let identity =
            file_identity(&root_handle).context("Project root identity could not be inspected")?;
        if identity.reparse_point {
            bail!("Project root must not be a reparse point.");
        }
        let alias = alias.map_or_else(
            || default_project_alias(&project_root),
            normalize_project_alias,
        )?;

        if let Some(existing) = self
            .document
            .projects
            .iter()
            .find(|project| project.alias == alias)
        {
            if comparable(&existing.project_root) != comparable(&project_root) {
                bail!("Project alias '{alias}' is already registered for another root.");
            }
            bail!("Project root is already registered as alias '{alias}'.");
        }

        for registered in &self.document.projects {
            if comparable(&registered.project_root) == comparable(&project_root)
                || registered.root_identity == ProjectRootIdentity::from(identity)
            {
                bail!(
                    "Project root is already registered as alias '{}'.",
                    registered.alias
                );
            }
            if paths_overlap(&registered.project_root, &project_root) {
                bail!(
                    "Project root overlaps registered project '{}'.",
                    registered.alias
                );
            }
        }

        let git_available = inspect_git_boundary(&project_root)?;
        let project_id = Uuid::new_v4();
        let mut record = ProjectRecord {
            project_id,
            alias,
            project_root,
            root_identity: identity.into(),
            state_root: self.data_root.join(project_id.to_string()).join("state"),
            git_available,
            tool_roots: Vec::new(),
            tool_environment: None,
            environment_bindings: BTreeMap::new(),
            excluded_tool_roots: Vec::new(),
            auto_user_tools: true,
            client_access: BTreeMap::from([("local".to_owned(), WorkspaceMode::SandboxedExec)]),
            shell_network: ShellNetworkPolicy::default(),
            shell_state: if enable_shell {
                ProjectShellState::Pending
            } else {
                ProjectShellState::Disabled
            },
        };
        if let Some(setup) = setup {
            if !setup.bindings.is_empty()
                && setup
                    .ids
                    .split(',')
                    .any(|id| !setup.bindings.contains_key(id))
            {
                bail!(
                    "Select dependencies for every enabled environment when adding a bound project."
                );
            }
            setup.apply(&mut record, environment)?;
        }
        let mut next = self.document.clone();
        next.projects.push(record.clone());
        next.projects
            .sort_by(|left, right| left.alias.cmp(&right.alias));
        increment_generation(&mut next)?;
        validate_document(&next, &self.data_root)?;
        save_document(&self.data_root, &next)?;
        self.document = next;
        Ok(AddProjectResult {
            record,
            changed: true,
        })
    }

    pub fn remove(&mut self, alias: &str) -> Result<ProjectRecord> {
        self.require_no_broker_operation()?;
        let alias = normalize_project_alias(alias)?;
        let index = self
            .document
            .projects
            .iter()
            .position(|project| project.alias == alias)
            .ok_or_else(|| anyhow::anyhow!("Project alias '{alias}' is not registered."))?;
        let record = self.document.projects[index].clone();
        if record.shell_state != ProjectShellState::Disabled {
            bail!(
                "Project sandbox must be disabled before removing project '{}'.",
                record.alias
            );
        }
        let private_root = self.data_root.join(record.project_id.to_string());
        validate_private_removal_target(&private_root, &self.data_root)?;
        let lease = self.lease_for_update(record.project_id)?;

        let mut next = self.document.clone();
        next.projects.remove(index);
        increment_generation(&mut next)?;
        save_document(&self.data_root, &next)?;
        self.document = next;

        drop(lease);
        if private_root.exists() {
            fs::remove_dir_all(&private_root).with_context(|| {
                format!(
                    "Project registration was removed, but private state could not be deleted: {}",
                    private_root.display()
                )
            })?;
        }
        Ok(record)
    }

    /// Keep the original grants exclusively in this verification attempt.
    /// Cancellation or a failed final write leaves a grant-free pending record.
    pub(crate) async fn verify_sandbox(
        &mut self,
        alias: &str,
        check: impl AsyncFnOnce(&Path, &ProjectRecord) -> Result<bool>,
    ) -> Result<ProjectRecord> {
        let project = self.find(alias)?;
        let _lease = self.lease_for_update(project.project_id)?;
        let mut network = project.shell_network.clone();
        let pending =
            self.save_sandbox_state(alias, ProjectShellState::Pending, network.suspended())?;
        if let Err(error) = check(self.data_root(), &pending).await {
            network.revoke_all()?;
            self.save_sandbox_state(alias, ProjectShellState::Quarantined, network)?;
            return Err(
                error.context("Shell verification failed. Project registered for file tools only.")
            );
        }
        self.save_sandbox_state(alias, ProjectShellState::Ready, network)
    }

    pub(crate) fn set_sandbox_state(
        &mut self,
        alias: &str,
        shell_state: ProjectShellState,
    ) -> Result<ProjectRecord> {
        let mut network = self.find(alias)?.shell_network.clone();
        if shell_state != ProjectShellState::Ready {
            network.revoke_all()?;
        }
        self.save_sandbox_state(alias, shell_state, network)
    }

    fn save_sandbox_state(
        &mut self,
        alias: &str,
        shell_state: ProjectShellState,
        network: ShellNetworkPolicy,
    ) -> Result<ProjectRecord> {
        self.require_no_broker_operation()?;
        let alias = normalize_project_alias(alias)?;
        let index = self
            .document
            .projects
            .iter()
            .position(|project| project.alias == alias)
            .ok_or_else(|| anyhow::anyhow!("Project alias '{alias}' is not registered."))?;
        if self.document.projects[index].shell_state == shell_state {
            return Ok(self.document.projects[index].clone());
        }
        let mut next = self.document.clone();
        next.projects[index].shell_state = shell_state;
        next.projects[index].shell_network = network;
        // A user may have initialized or removed a repository since adding
        // the folder. Refresh on successful verification, under the lease.
        if shell_state == ProjectShellState::Ready {
            next.projects[index].git_available =
                inspect_git_boundary(&next.projects[index].project_root)?;
        }
        increment_generation(&mut next)?;
        validate_document(&next, &self.data_root)?;
        save_document(&self.data_root, &next)?;
        self.document = next;
        Ok(self.document.projects[index].clone())
    }

    pub(crate) fn change_client_access(
        &mut self,
        alias: &str,
        client: &str,
        access: Option<WorkspaceMode>,
    ) -> Result<()> {
        self.require_no_broker_operation()?;
        validate_client(client)?;
        let record = self.find(alias)?;
        if record.client_access.get(client).copied() == access {
            return Ok(());
        }
        let _lease = self.lease_for_update(record.project_id)?;
        let mut next = self.document.clone();
        let project = next
            .projects
            .iter_mut()
            .find(|project| project.project_id == record.project_id)
            .expect("registered project");
        if let Some(mode) = access {
            project.client_access.insert(client.to_owned(), mode);
        } else {
            project.client_access.remove(client);
        }
        if access != Some(WorkspaceMode::SandboxedExec) {
            project.shell_network.revoke_client(client)?;
        }
        increment_generation(&mut next)?;
        validate_document(&next, &self.data_root)?;
        save_document(&self.data_root, &next)?;
        self.document = next;
        Ok(())
    }

    fn change_tool_root(
        &mut self,
        alias: &str,
        path: &Path,
        action: ToolChange,
        environment: &BTreeMap<String, String>,
    ) -> Result<ProjectRecord> {
        self.require_no_broker_operation()?;
        let record = self.find(alias)?;
        let grants_or_enables = matches!(
            action,
            ToolChange::Add
                | ToolChange::Restore
                | ToolChange::Automatic(true)
                | ToolChange::Environment(_)
                | ToolChange::Prepare(_)
                | ToolChange::ImportEnvironment
        ) || matches!(&action, ToolChange::Configure(draft) if draft.mode != ScriptMode::Off || !draft.ids.is_empty() || !draft.bindings.is_empty());
        if grants_or_enables
            && matches!(
                record.shell_state,
                ProjectShellState::Quarantined | ProjectShellState::Pending
            )
        {
            bail!("Verify or disable the project sandbox before granting tool access.");
        }
        let id = record.project_id;
        let _lease = self.lease_for_update(id)?;
        let mut next = self.document.clone();
        let project = next
            .projects
            .iter_mut()
            .find(|item| item.project_id == id)
            .expect("registered project");
        let same = |entry: &PathBuf| comparable(entry) == comparable(path);
        match action {
            ToolChange::Add => {
                project.excluded_tool_roots.retain(|item| !same(item));
                grant_directory(project, path, environment)?;
            }
            ToolChange::Prepare(setup) => setup.apply(project, environment)?,
            ToolChange::Remove | ToolChange::Block => {
                let granted = project.tool_roots.iter().any(same);
                if action == ToolChange::Remove && !granted {
                    bail!("Tool directory has no grant.");
                }
                if action == ToolChange::Block && !granted {
                    // An exclusion can only narrow access. Never convert a linked
                    // or relative path into a different authority.
                    let root = authorize_real_directory(path, "Tool directory")?;
                    if root.parent().is_none()
                        || environment.iter().any(|(key, dir)| {
                            key.eq_ignore_ascii_case("SystemRoot")
                                && paths_overlap(&root, Path::new(dir))
                        })
                    {
                        bail!("Cannot block required system directories.");
                    }
                }
                project.tool_roots.retain(|item| !same(item));
                if project
                    .tool_roots
                    .iter()
                    .any(|entry| paths_overlap(entry, path))
                {
                    bail!("Revoke overlapping manual grants first.");
                }
                if !project.excluded_tool_roots.iter().any(same) {
                    project.excluded_tool_roots.push(path.to_owned());
                }
            }
            ToolChange::Restore => {
                if !project.excluded_tool_roots.iter().any(same) {
                    bail!("Tool directory is not blocked.");
                }
                project.excluded_tool_roots.retain(|item| !same(item));
            }
            ToolChange::Automatic(enabled) => project.auto_user_tools = enabled,
            ToolChange::Environment(id) => {
                let mut draft = EnvironmentDraft::stored(project);
                draft.ids = id.to_owned();
                draft.mode = ScriptMode::Off;
                draft.apply(project, environment)?;
            }
            ToolChange::ImportEnvironment => {
                let mut draft = EnvironmentDraft::stored(project);
                let mode = if draft.script.is_some() && draft.mode == ScriptMode::Exclusive {
                    ScriptMode::Exclusive
                } else {
                    ScriptMode::Append
                };
                draft.script = Some(ToolEnvironment::import(path)?);
                draft.mode = mode;
                draft.apply(project, environment)?;
            }
            ToolChange::Configure(draft) => draft.apply(project, environment)?,
            ToolChange::ClearEnvironment => {
                let mut draft = EnvironmentDraft::stored(project);
                draft.ids.clear();
                draft.mode = ScriptMode::Off;
                draft.apply(project, environment)?;
            }
        }
        let updated = project.clone();
        increment_generation(&mut next)?;
        validate_document(&next, &self.data_root)?;
        save_document(&self.data_root, &next)?;
        self.document = next;
        Ok(updated)
    }

    /// The registry lock serializes local changes. If a gateway only has a
    /// cached context, ask it to drop that context, then take the same OS
    /// lease required for every update. A notice alone never grants access.
    pub(crate) fn lease_for_update(&self, project_id: Uuid) -> Result<File> {
        lease_after_idle_release(&self.data_root, project_id)
    }

    fn require_no_broker_operation(&self) -> Result<()> {
        if fs::symlink_metadata(self.data_root.join(BROKER_OPERATION_FILE)).is_ok() {
            bail!(
                "Broker relocation is incomplete; recover it before changing project registrations."
            );
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) fn idle_release_request(data_root: &Path) -> Option<Uuid> {
    let mut file =
        forgemcp_platform::read_transient_request(&data_root.join(RELEASE_REQUEST)).ok()?;
    let info = file_inspection(&file).ok()?;
    if !info.is_file || info.identity.reparse_point || info.bytes != 16 {
        return None;
    }
    let mut id = [0; 16];
    file.read_exact(&mut id).ok()?;
    Some(Uuid::from_bytes(id))
}

// A second local client may acquire the lease of an idle process only.
// Never open two histories or mutation gates for one project concurrently.
pub(crate) fn lease_after_idle_release(data_root: &Path, project_id: Uuid) -> Result<File> {
    if let Some(lease) = try_project_lease(data_root, project_id)? {
        return Ok(lease);
    }
    #[cfg(windows)]
    {
        let mut request =
            forgemcp_platform::create_transient_request(&data_root.join(RELEASE_REQUEST))
                .context("Could not request an idle project release")?;
        request.write_all(project_id.as_bytes())?;
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if let Some(lease) = try_project_lease(data_root, project_id)? {
                return Ok(lease);
            }
        }
    }
    bail!("Project is active in a ForgeMCP Core process. Finish any running tasks and retry.")
}

pub(crate) fn acquire_project_lease(data_root: &Path, project_id: Uuid) -> Result<File> {
    try_project_lease(data_root, project_id)?
        .ok_or_else(|| anyhow::anyhow!("Project is active in a ForgeMCP Core process."))
}

fn try_project_lease(data_root: &Path, project_id: Uuid) -> Result<Option<File>> {
    let private_root = data_root.join(project_id.to_string());
    validate_private_removal_target(&private_root, data_root)?;
    fs::create_dir_all(&private_root).context("Project private root could not be created")?;
    set_private_directory(&private_root)?;
    match open_exclusive_lock_file(&private_root.join(PROJECT_LEASE_FILE)) {
        Ok(lease) => Ok(Some(lease)),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error).context("Project activity lease could not be acquired"),
    }
}

pub(crate) fn current_registry_marker(data_root: &Path) -> Result<Option<ProjectRegistryMarker>> {
    let path = data_root.join(REGISTRY_FILE);
    let file = match open_read_no_follow(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Project registry could not be opened"),
    };
    registry_marker(&file).map(Some)
}

fn prepare_data_root(configured_data_root: &Path) -> Result<PathBuf> {
    if !configured_data_root.is_absolute() {
        bail!("ForgeMCP data root must be an absolute path.");
    }
    fs::create_dir_all(configured_data_root)
        .context("ForgeMCP project registry root could not be created")?;
    set_private_directory(configured_data_root)?;
    let data_root = authorize_real_directory(configured_data_root, "ForgeMCP data root")?;
    if data_root.parent().is_none() {
        bail!("ForgeMCP data root must not be a filesystem volume root.");
    }
    Ok(data_root)
}

fn grant_directory(
    project: &mut ProjectRecord,
    path: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<()> {
    let root = authorize_real_directory(path, "Tool directory")?;
    crate::tool_discovery::validate_manual_root(&root, environment)?;
    if project
        .excluded_tool_roots
        .iter()
        .any(|item| paths_overlap(&root, item))
    {
        bail!("Tool directory overlaps a blocked directory.");
    }
    crate::config::assert_safe_tool_root(&root, environment)?;
    if tunnel_adapter_root(environment).is_some_and(|adapter| paths_overlap(&root, &adapter)) {
        bail!("Tool directory overlaps private state.");
    }
    if project
        .tool_roots
        .iter()
        .any(|existing| paths_overlap(existing, &root))
    {
        bail!("Tool directory already granted or overlapping.");
    }
    project.tool_roots.push(root);
    Ok(())
}

fn join_tool_relative(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('\\')
        .filter(|part| !part.is_empty())
        .fold(root.to_owned(), |path, part| path.join(part))
}

// Re-read static versions just before the commit. A missing or invalid
// metadata version is genuinely unknown; never execute candidate tools.
fn static_tool_version(root: &Path, key: &str) -> Result<Option<String>> {
    let name = match key {
        "jdk" => "release",
        "goroot" => "VERSION",
        "node" => "node.exe",
        "python" => "python.exe",
        "rust" => "bin\\rustc.exe",
        _ => return Ok(None),
    };
    let path = join_tool_relative(root, name);
    let parent = authorize_real_directory(
        path.parent().context("Missing metadata parent")?,
        "Tool metadata directory",
    )?;
    if !is_at_or_below(&parent, root) {
        bail!("Tool metadata is outside the selected directory.");
    }
    let path = parent.join(path.file_name().context("Missing metadata filename")?);
    let file = open_read_no_follow(&path)?;
    let info = file_inspection(&file)?;
    if !info.is_file || info.identity.reparse_point {
        return Ok(None);
    }
    if matches!(key, "node" | "rust" | "python") {
        return Ok(
            forgemcp_platform::pe_file_versions(&crate::mxc::runtime_compatible_path(&path))
                .iter()
                .find_map(|version| clean_version(key, version).map(str::to_owned)),
        );
    }
    if info.bytes > 64 * 1024 {
        return Ok(None);
    }
    let mut contents = String::new();
    if file
        .take(64 * 1024 + 1)
        .read_to_string(&mut contents)
        .is_err()
    {
        return Ok(None);
    }
    if contents.len() > 64 * 1024 {
        return Ok(None);
    }
    let contents = contents.trim_start_matches('\u{feff}');
    let value = if key == "jdk" {
        contents
            .lines()
            .find_map(|line| line.strip_prefix("JAVA_VERSION=\"")?.strip_suffix('"'))
    } else {
        contents.lines().next()
    };
    Ok(value.and_then(|v| clean_version(key, v)).map(str::to_owned))
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|c| c.is_ascii_digit())
}

/// Match the desktop's P1 metadata grammar. Do not store arbitrary metadata
/// text, local paths or build labels as version identifiers.
fn clean_version<'a>(key: &str, value: &'a str) -> Option<&'a str> {
    let value = value.trim();
    if value.is_empty() || value.len() > 128 {
        return None;
    }
    if key == "goroot" {
        let body = value.strip_prefix("go")?;
        let (base, suffix) = if let Some(parts) = body.split_once("beta") {
            parts
        } else if let Some(parts) = body.split_once("rc") {
            parts
        } else {
            (body, "0")
        };
        let parts: Vec<_> = base.split('.').collect();
        return ((2..=3).contains(&parts.len()) && parts.into_iter().all(digits) && digits(suffix))
            .then_some(value);
    }
    let version = if let Some((version, suffix)) = value.split_once(" (") {
        let suffix = suffix.strip_suffix(')')?;
        let (commit, date) = suffix.split_once(' ')?;
        if commit.is_empty()
            || !commit
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            || date.is_empty()
            || !date.bytes().all(|c| c.is_ascii_digit() || c == b'-')
        {
            return None;
        }
        version
    } else {
        value
    };
    let body = version.strip_prefix('v').unwrap_or(version);
    let number = if let Some(index) = body.find(['-', '+']) {
        let suffix = &body[index + 1..];
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".+-".contains(&c))
        {
            return None;
        }
        &body[..index]
    } else {
        body
    };
    number.split(['.', '_']).all(digits).then_some(version)
}

fn validate_bindings(
    id: &str,
    bindings: &BTreeMap<String, ToolBinding>,
    complete: bool,
) -> Result<()> {
    let definition = environments::lookup(id)?;
    if bindings.is_empty() || (complete && bindings.len() != definition.dependencies.len()) {
        bail!("Every dependency in a newly bound environment must be explicitly selected.");
    }
    for (key, binding) in bindings {
        let dependency = definition
            .dependencies
            .iter()
            .find(|dependency| dependency.key == key)
            .with_context(|| format!("Unknown selected dependency '{key}'."))?;
        let optional = environments::optional_binding(id, dependency.key);
        if let Some(path) = &binding.path {
            if !path.is_absolute()
                || path.parent().is_none()
                || path.to_string_lossy().contains([';', '"', '\r', '\n'])
            {
                bail!("Expected a single absolute selected tool directory.");
            }
        } else if !optional || binding.version.is_some() {
            bail!("Only an optional dependency may be omitted.");
        }
        if let Some(version) = &binding.version
            && (!matches!(
                dependency.key,
                "jdk" | "goroot" | "node" | "rust" | "python"
            ) || clean_version(dependency.key, version) != Some(version))
        {
            bail!("Invalid selected tool version.");
        }
    }
    Ok(())
}

/// A local, explicit list of reviewed grants. Never resolve paths from a
/// project's files or from mutable desktop preferences at execution time.
#[derive(Clone, Debug, Eq, PartialEq)]
struct PreparedEnvironment {
    ids: String,
    roots: Vec<PathBuf>,
    bindings: EnvironmentBindings,
}

impl PreparedEnvironment {
    fn apply(
        self,
        project: &mut ProjectRecord,
        environment: &BTreeMap<String, String>,
    ) -> Result<()> {
        let mut draft = EnvironmentDraft::stored(project);
        // Older local prepare/bind commands select built-ins; preserve snapshots.
        if draft.mode == ScriptMode::Exclusive {
            draft.mode = ScriptMode::Off;
        }
        draft.ids = self.ids.clone();
        let selection = draft.selection()?;
        self.apply_bindings(project, environment)?;
        project.tool_environment = selection;
        Ok(())
    }

    fn apply_bindings(
        self,
        project: &mut ProjectRecord,
        environment: &BTreeMap<String, String>,
    ) -> Result<()> {
        for root in self.roots {
            if !root.is_absolute() {
                bail!("Expected an absolute tool directory.");
            }
            grant_directory(project, &root, environment)?;
        }
        for (id, bindings) in self.bindings {
            if !self.ids.split(',').any(|active| active == id) {
                bail!("Cannot bind an inactive build environment.");
            }
            let definition = environments::lookup(&id)?;
            validate_bindings(&id, &bindings, false)?;
            let mut normalized = bindings;
            for dependency in definition.dependencies {
                let Some(binding) = normalized.get_mut(dependency.key) else {
                    continue;
                };
                let Some(path) = &binding.path else { continue };
                let root = authorize_real_directory(path, "Selected tool directory")?;
                if dependency.key == "python"
                    && !crate::tool_discovery::is_python_installation(&root)
                {
                    bail!(
                        "Select a complete Windows x64 CPython installation with venv and ensurepip."
                    );
                }
                for marker in dependency.markers {
                    let marker_path = join_tool_relative(&root, marker);
                    let exists = if marker.ends_with('\\') {
                        authorize_real_directory(&marker_path, "Tool marker directory").is_ok()
                    } else {
                        marker_path.parent().is_some_and(|parent| {
                            authorize_real_directory(parent, "Tool marker parent").is_ok()
                        }) && open_read_no_follow(&marker_path)
                            .and_then(|file| file_inspection(&file))
                            .is_ok_and(|info| info.is_file && !info.identity.reparse_point)
                    };
                    if !exists {
                        bail!(
                            "Selected dependency '{}' is missing a required marker.",
                            dependency.key
                        );
                    }
                }
                for relative in dependency.grants {
                    let grant = authorize_real_directory(
                        &join_tool_relative(&root, relative),
                        "Selected tool grant",
                    )?;
                    if project
                        .excluded_tool_roots
                        .iter()
                        .any(|item| paths_overlap(item, &grant))
                    {
                        bail!(
                            "Selected dependency '{}' overlaps a blocked directory.",
                            dependency.key
                        );
                    }
                    // Existing covering grants are retained. A partial overlap with
                    // a narrower grant still fails rather than silently widening it.
                    if !project
                        .tool_roots
                        .iter()
                        .any(|existing| is_at_or_below(&grant, existing))
                    {
                        grant_directory(project, &grant, environment)?;
                    }
                }
                if binding.version != static_tool_version(&root, dependency.key)? {
                    bail!(
                        "Selected dependency '{}' changed version. Refresh and confirm again.",
                        dependency.key
                    );
                }
                binding.path = Some(root);
            }
            let entries = project.environment_bindings.entry(id.clone()).or_default();
            entries.extend(normalized);
            validate_bindings(&id, entries, true)?;
        }
        if serde_json::to_vec(&project.environment_bindings)?.len() > MAX_BINDING_BYTES {
            bail!("Selected tool bindings exceed the maximum size.");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ToolChange {
    Prepare(PreparedEnvironment),
    Environment(&'static str),
    ImportEnvironment,
    Configure(EnvironmentDraft),
    ClearEnvironment,
    Add,
    Remove,
    Block,
    Restore,
    Automatic(bool),
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ProjectCliCommand {
    Add {
        project_root: PathBuf,
        alias: Option<String>,
        enable_shell: bool,
        setup: Option<PreparedEnvironment>,
    },
    List,
    ListJson {
        include_environments: bool,
    },
    Shell {
        alias: String,
        enabled: bool,
    },
    Access {
        alias: String,
        client: String,
        access: Option<WorkspaceMode>,
    },
    Network {
        alias: String,
        client: String,
        role: ShellNetworkRole,
        switches: NetworkSwitches,
        expected_version: u64,
    },
    CheckTools {
        alias: String,
        name: Option<String>,
        probe: Option<String>,
        include: Vec<String>,
    },
    Tools {
        alias: String,
        path: PathBuf,
        action: ToolChange,
    },
    Show {
        alias: String,
    },
    Bindings {
        alias: String,
    },
    EnvironmentDraft {
        alias: String,
    },
    ConfigureEnvironment {
        alias: String,
    },
    Remove {
        alias: String,
        confirmed: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ProjectCli {
    data_root: Option<PathBuf>,
    command: ProjectCliCommand,
}

pub fn handles_project_cli(arguments: &[String]) -> bool {
    arguments.first().is_some_and(|argument| {
        argument == "project" || argument == "--data-root" || argument.starts_with("--data-root=")
    })
}

pub async fn run_project_cli(arguments: &[String]) -> Result<()> {
    let environment = std::env::vars().collect::<BTreeMap<_, _>>();
    let cwd = std::env::current_dir()?;
    let (arguments, expected_id) =
        if arguments.len() >= 2 && arguments[arguments.len() - 2] == "--project-id" {
            (
                &arguments[..arguments.len() - 2],
                Some(Uuid::parse_str(arguments.last().unwrap())?),
            )
        } else {
            (arguments, None)
        };
    let parsed = parse_project_cli(arguments)?;
    let configured_data_root = parsed
        .data_root
        .map_or_else(|| default_data_root(&environment), Ok)?;
    let data_root = absolute_path(&configured_data_root, &cwd)?;
    let mut registry = ProjectRegistry::open(&data_root)?;

    if expected_id.is_none()
        && (matches!(
            &parsed.command,
            ProjectCliCommand::Bindings { .. }
                | ProjectCliCommand::EnvironmentDraft { .. }
                | ProjectCliCommand::ConfigureEnvironment { .. }
                | ProjectCliCommand::Network { .. }
        ) || matches!(&parsed.command, ProjectCliCommand::Tools { action: ToolChange::Prepare(setup), .. } if !setup.bindings.is_empty()))
    {
        bail!("Explicit bindings and Shell network updates require --project-id.");
    }
    if let Some(id) = expected_id {
        let alias = match &parsed.command {
            ProjectCliCommand::Bindings { alias }
            | ProjectCliCommand::EnvironmentDraft { alias }
            | ProjectCliCommand::ConfigureEnvironment { alias }
            | ProjectCliCommand::Tools { alias, .. }
            | ProjectCliCommand::Shell { alias, .. }
            | ProjectCliCommand::Remove { alias, .. }
            | ProjectCliCommand::Access { alias, .. }
            | ProjectCliCommand::Network { alias, .. }
            | ProjectCliCommand::CheckTools { alias, .. } => alias,
            _ => bail!("--project-id requires a project management command with an alias."),
        };
        if registry.find(alias)?.project_id != id {
            bail!("Project registration changed. Refresh the project list.");
        }
    }

    match parsed.command {
        ProjectCliCommand::Add {
            project_root,
            alias,
            enable_shell,
            setup,
        } => {
            let project_root = if project_root.is_absolute() {
                project_root
            } else {
                cwd.join(project_root)
            };
            let result = registry.add_configured(
                &project_root,
                alias.as_deref(),
                enable_shell,
                &environment,
                setup,
            )?;
            let verb = if result.changed {
                "registered"
            } else {
                "already registered"
            };
            println!("Project '{}' {verb}.", result.record.alias);
            if enable_shell {
                let record =
                    crate::mxc::change_shell(&mut registry, &result.record.alias, true).await?;
                print_record(&record);
            } else {
                print_record(&result.record);
            }
        }
        ProjectCliCommand::Shell { alias, enabled } => {
            print_record(&crate::mxc::change_shell(&mut registry, &alias, enabled).await?);
        }
        ProjectCliCommand::Access {
            alias,
            client,
            access,
        } => {
            registry.change_client_access(&alias, &client, access)?;
            print_record(registry.find(&alias)?);
        }
        ProjectCliCommand::Network {
            alias,
            client,
            role,
            switches,
            expected_version,
        } => {
            let project_id = registry.find(&alias)?.project_id;
            registry.set_shell_network(project_id, &client, role, switches, expected_version)?;
            print_record(registry.find_by_id(project_id)?);
        }
        ProjectCliCommand::CheckTools {
            alias,
            name,
            probe,
            include,
        } => {
            crate::mxc::check_tools(
                &registry,
                &alias,
                name.as_deref(),
                probe.as_deref(),
                &include,
            )
            .await?
        }
        ProjectCliCommand::Tools {
            alias,
            path,
            action,
        } => {
            let path = absolute_path(&path, &cwd)?;
            print_record(&registry.change_tool_root(&alias, &path, action, &environment)?);
        }
        ProjectCliCommand::ListJson {
            include_environments,
        } => {
            let projects = registry
                .projects()
                .iter()
                .map(|project| {
                    let tools = project
                        .tool_roots
                        .iter()
                        .map(|path| crate::mxc::runtime_compatible_path(path))
                        .collect::<Vec<_>>();
                    serde_json::json!({
                        "alias": project.alias,
                        "projectRoot": crate::mxc::runtime_compatible_path(&project.project_root),
                        "gitAvailable": project.git_available,
                        "shellState": project.shell_state,
                        "projectId": project.project_id,
                        "toolRoots": tools,
                        "toolEnvironment": project.tool_environment.as_ref().map(ToolEnvironment::name).filter(|name| !name.is_empty()),
                        "excludedToolRoots": project.excluded_tool_roots.iter().map(|p| crate::mxc::runtime_compatible_path(p)).collect::<Vec<_>>(),
                        "clientAccess": project.client_access,
                        "autoUserTools": project.auto_user_tools,
                        "shellNetwork": {
                            "version": project.shell_network.policy_version(),
                            "grants": project.shell_network.grants().iter().filter_map(|grant| {
                                shell_network::shell_network_mode_name(grant.switches()).map(|mode| {
                                    serde_json::json!({
                                        "client": grant.client(),
                                        "role": shell_network::shell_network_role_name(grant.role()),
                                        "mode": mode,
                                        "version": grant.version(),
                                    })
                                })
                            }).collect::<Vec<_>>(),
                        }
                    })
                })
                .collect::<Vec<_>>();
            if include_environments {
                println!(
                    "{}",
                    serde_json::json!({
                        "projects": projects,
                        "environments": environments::CATALOG,
                    })
                );
            } else {
                println!("{}", serde_json::to_string(&projects)?);
            }
        }
        ProjectCliCommand::List => {
            println!("Registered projects: {}", registry.projects().len());
            for project in registry.projects() {
                println!(
                    "{}\t{}\tgit={}\tshell={}",
                    project.alias,
                    project.project_root.display(),
                    project.git_available,
                    project.shell_state.as_str()
                );
            }
        }
        ProjectCliCommand::Show { alias } => print_record(registry.find(&alias)?),
        ProjectCliCommand::Bindings { alias } => {
            let mut bindings = registry.find(&alias)?.environment_bindings.clone();
            for dependencies in bindings.values_mut() {
                for binding in dependencies.values_mut() {
                    if let Some(path) = &binding.path {
                        binding.path = Some(crate::mxc::runtime_compatible_path(path));
                    }
                }
            }
            println!("{}", serde_json::to_string(&bindings)?);
        }
        ProjectCliCommand::EnvironmentDraft { alias } => {
            // Local management only; do not place snapshot content in project listings.
            let project = registry.find(&alias)?;
            let mut draft = EnvironmentDraft::stored(project);
            draft.revision = Some(EnvironmentDraft::revision(project)?);
            println!("{}", serde_json::to_string(&draft)?);
        }
        ProjectCliCommand::ConfigureEnvironment { alias } => {
            // A reviewed UTF-8 snapshot is input data, never an executable command
            // or a CLI argument. Bounded JSON permits escaped characters.
            let draft = EnvironmentDraft::read(std::io::stdin().lock())?;
            print_record(&registry.change_tool_root(
                &alias,
                Path::new("configure"),
                ToolChange::Configure(draft),
                &environment,
            )?);
        }
        ProjectCliCommand::Remove { alias, confirmed } => {
            if !confirmed {
                bail!("project remove requires --confirm.");
            }
            let removed = registry.remove(&alias)?;
            println!("Project '{}' removed from the registry.", removed.alias);
            println!("ProjectRoot preserved: {}", removed.project_root.display());
        }
    }
    Ok(())
}

fn parse_project_cli(arguments: &[String]) -> Result<ProjectCli> {
    let mut index = 0;
    let mut data_root = None;
    if let Some(argument) = arguments.get(index)
        && (argument == "--data-root" || argument.starts_with("--data-root="))
    {
        let value = option_value(arguments, &mut index, "--data-root")?;
        data_root = Some(PathBuf::from(value));
        index += 1;
    }
    if arguments.get(index).map(String::as_str) != Some("project") {
        bail!("Expected the 'project' command after global options.");
    }
    index += 1;
    let operation = arguments.get(index).map(String::as_str).ok_or_else(|| {
        anyhow::anyhow!(
            "project requires add, list, show, access, network, shell, tools, or remove."
        )
    })?;
    index += 1;

    let command = match operation {
        "add" => {
            let mut project_root = None;
            let mut alias = None;
            let mut enable_shell = false;
            let mut profile = None;
            let mut roots = Vec::new();
            let mut bindings = None;
            while index < arguments.len() {
                let argument = &arguments[index];
                if argument == "--alias" || argument.starts_with("--alias=") {
                    if alias.is_some() {
                        bail!("--alias may only be specified once.");
                    }
                    alias = Some(option_value(arguments, &mut index, "--alias")?);
                } else if argument == "--environment" {
                    if profile.is_some() {
                        bail!("Specify --environment only once.");
                    }
                    profile = Some(option_value(arguments, &mut index, "--environment")?);
                } else if argument == "--bindings" {
                    if bindings.is_some() {
                        bail!("Specify --bindings only once.");
                    }
                    bindings = Some(parse_bindings(&option_value(
                        arguments,
                        &mut index,
                        "--bindings",
                    )?)?);
                } else if argument == "--tool-root" {
                    roots.push(PathBuf::from(option_value(
                        arguments,
                        &mut index,
                        "--tool-root",
                    )?));
                } else if argument == "--enable-shell" {
                    if enable_shell {
                        bail!("--enable-shell may only be specified once.");
                    }
                    enable_shell = true;
                } else if argument.starts_with('-') {
                    bail!("Unknown project add argument: {argument}");
                } else if project_root.replace(PathBuf::from(argument)).is_some() {
                    bail!("project add accepts exactly one project path.");
                }
                index += 1;
            }
            if profile.is_none() && (!roots.is_empty() || bindings.is_some()) {
                bail!("--tool-root and --bindings require --environment.");
            }
            if bindings.is_some() && !roots.is_empty() {
                bail!("--bindings derives its own grants; do not supply --tool-root.");
            }
            ProjectCliCommand::Add {
                setup: profile.map(|ids| PreparedEnvironment {
                    ids,
                    roots,
                    bindings: bindings.unwrap_or_default(),
                }),
                project_root: project_root
                    .ok_or_else(|| anyhow::anyhow!("project add requires a project path."))?,
                alias,
                enable_shell,
            }
        }
        "shell" if arguments.len() == index + 2 => {
            let enabled = match arguments[index + 1].as_str() {
                "enable" => true,
                "disable" => false,
                _ => bail!("Use project shell <alias> enable|disable."),
            };
            ProjectCliCommand::Shell {
                alias: arguments[index].clone(),
                enabled,
            }
        }
        "access" => {
            let [alias, client, mode] = &arguments[index..] else {
                bail!("Use project access <alias> <client> off|read-only|edit|sandboxed-exec.");
            };
            validate_client(client)?;
            let access = if mode == "off" {
                None
            } else {
                Some(parse_mode(mode)?)
            };
            ProjectCliCommand::Access {
                alias: alias.clone(),
                client: client.clone(),
                access,
            }
        }
        "network" => {
            let mut positional = Vec::new();
            let mut expected_version = None;
            while index < arguments.len() {
                let argument = &arguments[index];
                if argument == "--expected-version" || argument.starts_with("--expected-version=") {
                    if expected_version.is_some() {
                        bail!("--expected-version may only be specified once.");
                    }
                    let raw = option_value(arguments, &mut index, "--expected-version")?;
                    expected_version = Some(raw.parse::<u64>().map_err(|_| {
                        anyhow::anyhow!("--expected-version must be a non-negative integer.")
                    })?);
                } else if argument.starts_with('-') {
                    bail!("Unknown project network argument: {argument}");
                } else {
                    positional.push(argument.clone());
                }
                index += 1;
            }
            let [alias, client, raw_role, raw_mode] = positional.as_slice() else {
                bail!(
                    "Use project network <alias> <client> read-only|workspace-write none|host-only --expected-version <version> --project-id <uuid>."
                );
            };
            validate_client(client)?;
            let role = match raw_role.as_str() {
                "read-only" => ShellNetworkRole::ReadOnly,
                "workspace-write" => ShellNetworkRole::WorkspaceWrite,
                _ => bail!("Shell role must be read-only or workspace-write."),
            };
            let switches = match raw_mode.as_str() {
                "none" => NetworkSwitches::DISABLED,
                "host-only" => NetworkSwitches::HOST_ONLY,
                _ => bail!(
                    "Only 'none' (000) and 'host-only' (001) Shell network modes are supported."
                ),
            };
            let expected_version = expected_version.ok_or_else(|| {
                anyhow::anyhow!("project network requires --expected-version <version>.")
            })?;
            ProjectCliCommand::Network {
                alias: alias.clone(),
                client: client.clone(),
                role,
                switches,
                expected_version,
            }
        }
        "tools" if arguments.len() >= index + 2 => {
            let alias = arguments[index].clone();
            let args = &arguments[index + 2..];
            match (arguments[index + 1].as_str(), args) {
                ("bindings", []) => ProjectCliCommand::Bindings { alias },
                ("environment", []) => ProjectCliCommand::EnvironmentDraft { alias },
                ("configure", []) => ProjectCliCommand::ConfigureEnvironment { alias },
                ("bind", [ids, json]) => ProjectCliCommand::Tools {
                    alias,
                    path: PathBuf::from("bind"),
                    action: ToolChange::Prepare(PreparedEnvironment {
                        ids: ids.clone(),
                        roots: Vec::new(),
                        bindings: parse_bindings(json)?,
                    }),
                },
                ("prepare", [ids, roots @ ..]) => ProjectCliCommand::Tools {
                    alias,
                    path: PathBuf::from("prepare"),
                    action: ToolChange::Prepare(PreparedEnvironment {
                        ids: ids.clone(),
                        roots: roots.iter().map(PathBuf::from).collect(),
                        bindings: BTreeMap::new(),
                    }),
                },
                ("check", [flag, extra @ ..]) if flag == "--include" && !extra.is_empty() => {
                    let mut include = Vec::new();
                    let mut seen = std::collections::BTreeSet::new();
                    for name in extra {
                        include.extend(
                            crate::tool_discovery::names(name)?
                                .into_iter()
                                .filter(|file| seen.insert(file.to_lowercase())),
                        );
                    }
                    ProjectCliCommand::CheckTools {
                        alias,
                        name: None,
                        probe: None,
                        include,
                    }
                }
                ("check", [] | [_]) => ProjectCliCommand::CheckTools {
                    alias,
                    name: args.first().cloned(),
                    probe: None,
                    include: Vec::new(),
                },
                ("probe", [name, path]) => ProjectCliCommand::CheckTools {
                    alias,
                    name: Some(name.clone()),
                    probe: Some(path.clone()),
                    include: Vec::new(),
                },
                (op, [value]) => {
                    let action = match (op, value.as_str()) {
                        ("add", _) => ToolChange::Add,
                        ("remove", _) => ToolChange::Remove,
                        ("block", _) => ToolChange::Block,
                        ("restore", _) => ToolChange::Restore,
                        ("auto", "on") => ToolChange::Automatic(true),
                        ("auto", "off") => ToolChange::Automatic(false),
                        ("env", "off") => ToolChange::ClearEnvironment,
                        ("env", id)
                            if Path::new(id)
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("ps1")) =>
                        {
                            ToolChange::ImportEnvironment
                        }
                        ("env", id) => ToolChange::Environment(environments::lookup(id)?.id),
                        _ => bail!(
                            "Use project tools <alias> add|remove|block|restore <path>, auto on|off or env <built-in-id>|<setup.ps1>|off."
                        ),
                    };
                    ProjectCliCommand::Tools {
                        alias,
                        path: PathBuf::from(value),
                        action,
                    }
                }
                _ => bail!(
                    "Use project tools <alias> check [name | --include names...] or probe <name> <path>."
                ),
            }
        }
        "list" if arguments.get(index).is_some_and(|value| value == "--json") => {
            let include_environments = match &arguments[index + 1..] {
                [] => false,
                [flag] if flag == "--include-environments" => true,
                _ => bail!("Use project list --json [--include-environments]."),
            };
            ProjectCliCommand::ListJson {
                include_environments,
            }
        }
        "list" => {
            if index != arguments.len() {
                bail!("project list does not accept additional arguments.");
            }
            ProjectCliCommand::List
        }
        "show" => {
            let alias = one_positional(arguments, index, "project show requires one alias.")?;
            ProjectCliCommand::Show { alias }
        }
        "remove" => {
            let mut alias = None;
            let mut confirmed = false;
            while index < arguments.len() {
                let argument = &arguments[index];
                if argument == "--confirm" {
                    if confirmed {
                        bail!("--confirm may only be specified once.");
                    }
                    confirmed = true;
                } else if argument.starts_with('-') {
                    bail!("Unknown project remove argument: {argument}");
                } else if alias.replace(argument.to_owned()).is_some() {
                    bail!("project remove accepts exactly one alias.");
                }
                index += 1;
            }
            ProjectCliCommand::Remove {
                alias: alias
                    .ok_or_else(|| anyhow::anyhow!("project remove requires one alias."))?,
                confirmed,
            }
        }
        _ => bail!("Unknown project operation: {operation}"),
    };
    Ok(ProjectCli { data_root, command })
}

fn parse_bindings(json: &str) -> Result<EnvironmentBindings> {
    if json.len() > MAX_BINDING_BYTES {
        bail!("Selected tool bindings exceed the maximum size.");
    }
    let input: serde_json::Value =
        serde_json::from_str(json).context("Invalid build environment bindings JSON")?;
    let mut bindings: EnvironmentBindings = EnvironmentBindings::deserialize(&input)
        .context("Invalid build environment bindings JSON")?;
    if bindings.is_empty() {
        bail!("At least one environment binding is required.");
    }
    for (id, dependencies) in &mut bindings {
        validate_bindings(id, dependencies, false)?;
        for (key, binding) in dependencies {
            let entry = &input[id][key];
            if entry.get("path").is_none() {
                bail!("Supply a path or explicitly omit an optional dependency with null.");
            }
            // CLI callers may omit version to request detection. A desktop
            // preview sends explicit null for unknown, which must match at save.
            if entry.get("version").is_none()
                && let Some(path) = &binding.path
                && matches!(key.as_str(), "jdk" | "goroot" | "node" | "rust" | "python")
            {
                let root = authorize_real_directory(path, "Selected tool directory")?;
                binding.version = static_tool_version(&root, key)?;
            }
        }
    }
    Ok(bindings)
}

fn option_value(arguments: &[String], index: &mut usize, option: &str) -> Result<String> {
    let argument = &arguments[*index];
    let value = if let Some((_, value)) = argument.split_once('=') {
        value.trim()
    } else {
        *index += 1;
        arguments.get(*index).map_or("", |value| value.trim())
    };
    if value.is_empty() || value.starts_with("--") {
        bail!("{option} requires a value.");
    }
    Ok(value.to_owned())
}

fn one_positional(arguments: &[String], index: usize, error: &str) -> Result<String> {
    if arguments.len() != index + 1 || arguments[index].starts_with('-') {
        bail!("{error}");
    }
    Ok(arguments[index].to_owned())
}

fn print_record(record: &ProjectRecord) {
    println!("ProjectId:   {}", record.project_id);
    println!("Alias:       {}", record.alias);
    println!("ProjectRoot: {}", record.project_root.display());
    println!("StateRoot:   {}", record.state_root.display());
    println!("Git:         {}", record.git_available);
    println!("Shell:       {}", record.shell_state.as_str());
    if let Some(setup) = &record.tool_environment
        && !setup.name().is_empty()
    {
        println!("Environment: {}", setup.name());
    }
    for (client, mode) in &record.client_access {
        println!("Client:      {client} {}", mode.as_str());
    }
    if record.shell_network.grants().is_empty() {
        println!(
            "Network:     none (version={})",
            record.shell_network.policy_version()
        );
    } else {
        println!(
            "Network:     version={}",
            record.shell_network.policy_version()
        );
        for grant in record.shell_network.grants() {
            if let Some(mode) = shell_network::shell_network_mode_name(grant.switches()) {
                println!(
                    "  Grant:     {} {} {} (v{})",
                    grant.client(),
                    shell_network::shell_network_role_name(grant.role()),
                    mode,
                    grant.version()
                );
            }
        }
    }
}

fn load_document(data_root: &Path) -> Result<(RegistryDocument, Option<ProjectRegistryMarker>)> {
    let path = data_root.join(REGISTRY_FILE);
    let mut file = match open_read_no_follow(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((RegistryDocument::default(), None));
        }
        Err(error) => return Err(error).context("Project registry could not be opened"),
    };
    let marker = registry_marker(&file)?;
    if marker.bytes > MAX_REGISTRY_BYTES {
        bail!("Project registry is not a bounded regular file.");
    }
    let mut encoded = Vec::with_capacity(marker.bytes as usize);
    file.read_to_end(&mut encoded)
        .context("Project registry could not be read")?;
    let document = serde_json::from_slice(&encoded).context("Project registry JSON is invalid")?;
    Ok((document, Some(marker)))
}

fn registry_marker(file: &File) -> Result<ProjectRegistryMarker> {
    let inspection =
        file_inspection(file).context("Project registry metadata could not be inspected")?;
    if !inspection.is_file || inspection.identity.reparse_point {
        bail!("Project registry is not a bounded regular file.");
    }
    let modified = file
        .metadata()
        .and_then(|metadata| metadata.modified())
        .context("Project registry modification time could not be inspected")?;
    Ok(ProjectRegistryMarker {
        identity: inspection.identity,
        bytes: inspection.bytes,
        modified,
    })
}

fn save_document(data_root: &Path, document: &RegistryDocument) -> Result<()> {
    let mut encoded = serde_json::to_vec_pretty(document)?;
    encoded.push(b'\n');
    if encoded.len() as u64 > MAX_REGISTRY_BYTES {
        bail!("Project registry exceeds its maximum size.");
    }
    let temporary = data_root.join(".registry.json.tmp");
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    let mut file = options
        .open(&temporary)
        .context("Temporary project registry could not be created; stop Core and use offline sandbox recovery if an interrupted write remains")?;
    let persisted = file
        .write_all(&encoded)
        .and_then(|()| file.sync_all())
        .context("Temporary project registry could not be persisted")
        .and_then(|()| set_private_file(&temporary));
    drop(file);
    if let Err(error) = persisted {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = atomic_replace_file(&temporary, &data_root.join(REGISTRY_FILE)) {
        let _ = fs::remove_file(&temporary);
        return Err(error).context("Project registry could not be atomically replaced");
    }
    if let Ok(directory) = open_directory_no_follow(data_root) {
        let _ = directory.sync_all();
    }
    Ok(())
}

fn validate_document(document: &RegistryDocument, data_root: &Path) -> Result<()> {
    if document.format_version != REGISTRY_FORMAT_VERSION {
        bail!(
            "Project registry format version {} is unsupported.",
            document.format_version
        );
    }
    let mut aliases = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut roots = Vec::new();
    let mut previous_alias: Option<&str> = None;
    for project in &document.projects {
        if serde_json::to_vec(&project.environment_bindings)?.len() > MAX_BINDING_BYTES {
            bail!("Stored tool bindings exceed the maximum size.");
        }
        for (id, bindings) in &project.environment_bindings {
            validate_bindings(id, bindings, true)?;
        }
        if let Some(setup) = &project.tool_environment {
            setup.setup()?;
            if setup
                .active_ids()
                .is_some_and(|ids| ids.split(',').any(|id| id == "python-pip"))
                && !project.environment_bindings.contains_key("python-pip")
            {
                bail!("Python requires an explicitly selected interpreter.");
            }
        }
        if normalize_project_alias(&project.alias)? != project.alias {
            bail!("Project registry contains a non-canonical alias.");
        }
        if !aliases.insert(project.alias.clone()) || !ids.insert(project.project_id) {
            bail!("Project registry contains duplicate project identity.");
        }
        if previous_alias.is_some_and(|previous| previous >= project.alias.as_str()) {
            bail!("Project registry projects are not in canonical alias order.");
        }
        previous_alias = Some(&project.alias);
        if !project.project_root.is_absolute() || !project.state_root.is_absolute() {
            bail!("Project registry contains a non-absolute path.");
        }
        if paths_overlap(&project.project_root, data_root) {
            bail!("Registered project overlaps ForgeMCP data root.");
        }
        if project.client_access.len() > 64 {
            bail!("Up to 64 client profiles are supported per project.");
        }
        for client in project.client_access.keys() {
            validate_client(client)?;
        }
        project.shell_network.validate(project)?;
        // Reserve space for revoking every outstanding manual grant.
        if project.excluded_tool_roots.len() + project.tool_roots.len() > 128
            || project.excluded_tool_roots.iter().any(|p| {
                !p.is_absolute()
                    || p.parent().is_none()
                    || project.tool_roots.iter().any(|root| paths_overlap(root, p))
            })
        {
            bail!(
                "Invalid or overlapping tool directories (up to 128 grants and exclusions combined)."
            );
        }
        if project.tool_roots.len() > 64
            || project.tool_roots.iter().any(|root| {
                !root.is_absolute()
                    || root.parent().is_none()
                    || paths_overlap(root, data_root)
                    || document
                        .projects
                        .iter()
                        .any(|other| paths_overlap(root, &other.project_root))
            })
        {
            bail!(
                "Tool roots must be separate from registered projects and private state (up to 64)."
            );
        }
        let expected_state = data_root.join(project.project_id.to_string()).join("state");
        if comparable(&project.state_root) != comparable(&expected_state) {
            bail!("Project registry contains an invalid private StateRoot.");
        }
        if roots
            .iter()
            .any(|registered: &&PathBuf| paths_overlap(registered, &project.project_root))
        {
            bail!("Project registry contains overlapping ProjectRoots.");
        }
        roots.push(&project.project_root);
    }
    Ok(())
}

fn increment_generation(document: &mut RegistryDocument) -> Result<()> {
    document.generation = document
        .generation
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("Project registry generation is exhausted."))?;
    Ok(())
}

pub fn normalize_project_alias(value: &str) -> Result<String> {
    let normalized = value.trim().to_ascii_lowercase();
    let mut characters = normalized.chars();
    let valid_first = characters
        .next()
        .is_some_and(|character| character.is_ascii_lowercase() || character.is_ascii_digit());
    let valid_remaining = characters.all(|character| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '.' | '_' | '-')
    });
    if !valid_first || !valid_remaining || normalized.len() > 64 {
        bail!(
            "Project alias must start with a letter or digit, contain only letters, digits, dot, underscore, or hyphen, and be at most 64 characters."
        );
    }
    Ok(normalized)
}

fn default_project_alias(project_root: &Path) -> Result<String> {
    let name = project_root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("Project path requires an explicit --alias."))?;
    let mut normalized = String::new();
    let mut pending_separator = false;
    for character in name.trim().chars() {
        let character = character.to_ascii_lowercase();
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            if pending_separator && !normalized.is_empty() {
                normalized.push('-');
            }
            normalized.push(character);
            pending_separator = false;
        } else if matches!(character, '.' | '_' | '-') {
            if !normalized.is_empty() {
                normalized.push(character);
            }
            pending_separator = false;
        } else {
            pending_separator = true;
        }
    }
    while normalized.ends_with(['.', '_', '-']) {
        normalized.pop();
    }
    normalize_project_alias(&normalized).map_err(|_| {
        anyhow::anyhow!(
            "Project directory name cannot form a valid alias; pass --alias explicitly."
        )
    })
}

fn inspect_git_boundary(configured_project_root: &Path) -> Result<bool> {
    let path = configured_project_root.join(".git");
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir() && !metadata.file_type().is_symlink()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("Project Git boundary could not be inspected"),
    }
}

fn validate_private_removal_target(path: &Path, data_root: &Path) -> Result<()> {
    if path
        .parent()
        .is_none_or(|parent| comparable(parent) != comparable(data_root))
    {
        bail!("Project private state removal target is outside ForgeMCP data root.");
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("Project private state could not be inspected"),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!("Project private state is not a real directory; removal stopped.");
    }
    let handle = open_directory_no_follow(path)
        .context("Project private state could not be opened without following links")?;
    if file_identity(&handle)?.reparse_point {
        bail!("Project private state is a reparse point; removal stopped.");
    }
    Ok(())
}

pub(crate) fn default_data_root(environment: &BTreeMap<String, String>) -> Result<PathBuf> {
    let local_app_data =
        crate::config::environment_directory(environment, "LOCALAPPDATA", cfg!(windows))
            .ok_or_else(|| {
                anyhow::anyhow!("LOCALAPPDATA is unavailable; pass --data-root explicitly.")
            })?;
    Ok(PathBuf::from(local_app_data)
        .join("ForgeMCP-v4")
        .join("projects"))
}

fn tunnel_adapter_root(environment: &BTreeMap<String, String>) -> Option<PathBuf> {
    crate::config::environment_directory(environment, "LOCALAPPDATA", cfg!(windows))
        .map(PathBuf::from)
        .map(|root| root.join("ForgeMCP-TunnelAdapter-v4"))
}

fn absolute_path(path: &Path, cwd: &Path) -> Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    if !path.is_absolute() {
        bail!("ForgeMCP data root must resolve to an absolute path.");
    }
    Ok(path)
}

pub(crate) fn paths_overlap(first: &Path, second: &Path) -> bool {
    is_at_or_below(first, second) || is_at_or_below(second, first)
}

pub(crate) fn is_at_or_below(candidate: &Path, directory: &Path) -> bool {
    let candidate = comparable(candidate);
    let directory = comparable(directory);
    candidate == directory
        || candidate
            .strip_prefix(&directory)
            .is_some_and(|suffix| suffix.starts_with('/') || suffix.starts_with('\\'))
}

pub(crate) fn comparable(path: &Path) -> String {
    crate::config::comparable(path, cfg!(windows))
}

#[cfg(unix)]
fn set_private_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .context("ForgeMCP data root permissions could not be enforced")
}

#[cfg(not(unix))]
fn set_private_directory(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_private_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .context("Project registry permissions could not be enforced")
}

#[cfg(not(unix))]
fn set_private_file(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestTree {
        root: PathBuf,
    }

    impl TestTree {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("forgemcp-project-registry-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn project(&self, name: &str) -> PathBuf {
            let path = self.root.join("workspaces").join(name);
            fs::create_dir_all(&path).unwrap();
            path
        }

        fn data_root(&self) -> PathBuf {
            self.root.join("private").join("projects")
        }
    }

    impl Drop for TestTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn empty_environment() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    fn synthetic_go(root: &Path, version: &str) {
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("src/runtime")).unwrap();
        fs::create_dir_all(root.join("pkg/tool")).unwrap();
        fs::write(root.join("bin/go.exe"), b"synthetic").unwrap();
        fs::write(root.join("VERSION"), version).unwrap();
    }

    fn synthetic_python(root: &Path) {
        for marker in environments::PYTHON_MARKERS {
            let path = join_tool_relative(root, marker);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"marker").unwrap();
        }
        // Deliberately non-runnable, with no version resource.
        let mut header = [0u8; 70];
        header[..2].copy_from_slice(b"MZ");
        header[60] = 64;
        header[64..].copy_from_slice(b"PE\0\0\x64\x86");
        fs::write(root.join("python.exe"), header).unwrap();
    }

    fn python_selection(root: &Path, wheels: Option<&Path>) -> PreparedEnvironment {
        let json = serde_json::json!({"python-pip": {
            "python": {"path": root}, "wheels": {"path": wheels}
        }});
        PreparedEnvironment {
            ids: "python-pip".into(),
            roots: vec![],
            bindings: parse_bindings(&json.to_string()).unwrap(),
        }
    }

    #[test]
    fn python_binding_rejects_alias_venv_incomplete_and_wrong_architecture() {
        let tree = TestTree::new();
        let root = tree.project("Python313");
        let alias = tree.project("WindowsApps");
        synthetic_python(&alias);
        synthetic_python(&root);
        let valid = crate::tool_discovery::is_python_installation;
        assert!(valid(&root));
        assert!(!valid(&alias));
        fs::write(root.join("pyvenv.cfg"), "").unwrap();
        assert!(!valid(&root));
        fs::remove_file(root.join("pyvenv.cfg")).unwrap();
        for marker in environments::PYTHON_MARKERS {
            fs::remove_file(join_tool_relative(&root, marker)).unwrap();
            assert!(!valid(&root));
            synthetic_python(&root);
        }
        let exe = root.join("python.exe");
        let mut bytes = fs::read(&exe).unwrap();
        bytes[68..].copy_from_slice(&0x14cu16.to_le_bytes());
        fs::write(&exe, bytes).unwrap();
        assert!(!valid(&root));
        fs::write(&exe, b"MZ").unwrap();
        assert!(!valid(&root));
        let defs = environments::binding_definition("python-pip").unwrap();
        assert_eq!(defs["python"]["optional"], false);
        assert_eq!(defs["wheels"]["optional"], true);
        assert!(parse_bindings(r#"{"python-pip":{"python":{"path":null}}}"#).is_err());
    }

    #[test]
    fn python_bindings_require_consent_and_keep_independent_grants_after_restart() {
        let tree = TestTree::new();
        let env = empty_environment();
        let first = tree.project("Python A");
        let second = tree.project("Python B");
        let wheels = tree.project("专用 wheels");
        synthetic_python(&first);
        synthetic_python(&second);
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        let enable = ToolChange::Environment("python-pip");
        for (alias, selected, other) in [("one", &first, &second), ("two", &second, &first)] {
            registry
                .add(&tree.project(alias), Some(alias), false, &env)
                .unwrap();
            assert!(
                registry
                    .change_tool_root(alias, selected, enable.clone(), &env)
                    .is_err()
            );
            let mut partial = python_selection(selected, None);
            partial
                .bindings
                .get_mut("python-pip")
                .unwrap()
                .remove("wheels");
            assert!(
                registry
                    .change_tool_root(alias, selected, ToolChange::Prepare(partial), &env)
                    .is_err()
            );
            assert!(registry.find(alias).unwrap().tool_roots.is_empty());
            registry
                .change_tool_root(
                    alias,
                    selected,
                    ToolChange::Prepare(python_selection(selected, None)),
                    &env,
                )
                .unwrap();
            assert_eq!(registry.find(alias).unwrap().tool_roots.len(), 1);
            registry
                .change_tool_root(alias, other, ToolChange::Add, &env)
                .unwrap();
        }
        registry
            .change_tool_root("one", &first, ToolChange::ClearEnvironment, &env)
            .unwrap();
        assert!(registry.find("one").unwrap().tool_environment.is_none());
        registry
            .change_tool_root("one", &first, enable, &env)
            .unwrap();
        drop(registry);
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        for (alias, expected) in [("one", &first), ("two", &second)] {
            let project = registry.find(alias).unwrap();
            assert_eq!(project.tool_roots.len(), 2);
            let saved = &project.environment_bindings["python-pip"];
            assert_eq!(
                saved["python"].path.as_ref().unwrap(),
                &fs::canonicalize(expected).unwrap()
            );
            assert!(saved["wheels"].path.is_none());
        }
        let before = registry.find("one").unwrap().clone();
        let mut stale = python_selection(&second, Some(&wheels));
        stale
            .bindings
            .get_mut("python-pip")
            .unwrap()
            .get_mut("python")
            .unwrap()
            .version = Some("3.13.9".into());
        assert!(
            registry
                .change_tool_root("one", &second, ToolChange::Prepare(stale), &env)
                .is_err()
        );
        assert_eq!(registry.find("one").unwrap(), &before);
        registry
            .change_tool_root(
                "one",
                &first,
                ToolChange::Prepare(python_selection(&first, Some(&wheels))),
                &env,
            )
            .unwrap();
        assert!(
            registry
                .find("one")
                .unwrap()
                .tool_roots
                .contains(&fs::canonicalize(&wheels).unwrap())
        );
        assert_eq!(registry.find("two").unwrap().tool_roots.len(), 2);
    }

    #[test]
    fn static_version_grammar_matches_panel() {
        assert_eq!(
            clean_version("rust", "1.97.0 (abc123 2026-01-01)"),
            Some("1.97.0")
        );
        assert_eq!(
            clean_version("jdk", "25.0.5.1+1-b635.117"),
            Some("25.0.5.1+1-b635.117")
        );
        assert_eq!(clean_version("goroot", "go1.27rc2"), Some("go1.27rc2"));
        for version in [
            "abcFAKE1",
            "C:/jdk/21",
            "1.0 (arbitrary)",
            "1.0 (abc bad-date)",
            "1.0@example.invalid",
        ] {
            assert_eq!(clean_version("node", version), None);
        }
        assert_eq!(clean_version("goroot", "go1.27x"), None);
    }

    #[test]
    fn initial_bindings_require_explicit_choices_and_recheck_unknown_versions() {
        let tree = TestTree::new();
        let go = tree.project("go");
        synthetic_go(&go, "go1.25.1");
        let mut input = serde_json::json!({"go":{"goroot":{"path":go},"gomodcache":{"path":null}}});
        let detected = parse_bindings(&input.to_string()).unwrap();
        assert_eq!(
            detected["go"]["goroot"].version.as_deref(),
            Some("go1.25.1")
        );
        input["go"]["goroot"]["version"] = serde_json::Value::Null;
        let unknown = parse_bindings(&input.to_string()).unwrap();
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        for (ids, bindings, reason) in [
            ("go", unknown, "changed version"),
            ("go,node-npm", detected, "every enabled environment"),
        ] {
            let setup = PreparedEnvironment {
                ids: ids.into(),
                roots: vec![],
                bindings,
            };
            let result = registry.add_configured(
                &tree.project("app"),
                Some("app"),
                false,
                &empty_environment(),
                Some(setup),
            );
            assert!(result.unwrap_err().to_string().contains(reason));
            assert!(registry.find("app").is_err());
        }
        input["go"]["gomodcache"] = serde_json::json!({});
        assert!(parse_bindings(&input.to_string()).is_err());
        input["go"]["gomodcache"] = serde_json::json!({"path":go.join("a;b")});
        assert!(parse_bindings(&input.to_string()).is_err());
    }

    #[test]
    fn bindings_are_independent_atomic_persistent_and_retain_omissions() {
        let tree = TestTree::new();
        let env = empty_environment();
        let go1 = tree.project("go1");
        let go2 = tree.project("go2");
        let cache = tree.project("cache");
        synthetic_go(&go1, "go1.25.1");
        synthetic_go(&go2, "go1.26.1");
        fs::create_dir_all(cache.join("cache/download")).unwrap();
        let prepare = |root: &Path, cache: Option<&Path>| PreparedEnvironment {
            ids: "go".into(),
            roots: Vec::new(),
            bindings: BTreeMap::from([(
                "go".into(),
                BTreeMap::from([
                    (
                        "goroot".into(),
                        ToolBinding {
                            path: Some(root.to_owned()),
                            version: static_tool_version(
                                &authorize_real_directory(root, "Go").unwrap(),
                                "goroot",
                            )
                            .unwrap(),
                        },
                    ),
                    (
                        "gomodcache".into(),
                        ToolBinding {
                            path: cache.map(Path::to_owned),
                            version: None,
                        },
                    ),
                ]),
            )]),
        };
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        registry
            .add_configured(
                &tree.project("one"),
                Some("one"),
                false,
                &env,
                Some(prepare(&go1, None)),
            )
            .unwrap();
        registry
            .add_configured(
                &tree.project("two"),
                Some("two"),
                false,
                &env,
                Some(prepare(&go2, None)),
            )
            .unwrap();
        // Two projects may have access to the same pair; selections differ.
        registry
            .change_tool_root("one", &go2, ToolChange::Add, &env)
            .unwrap();
        registry
            .change_tool_root("two", &go1, ToolChange::Add, &env)
            .unwrap();
        assert_eq!(
            registry.find("one").unwrap().environment_bindings["go"]["goroot"]
                .version
                .as_deref(),
            Some("go1.25.1")
        );
        assert_eq!(
            registry.find("two").unwrap().environment_bindings["go"]["goroot"]
                .version
                .as_deref(),
            Some("go1.26.1")
        );
        registry
            .change_tool_root("one", Path::new("off"), ToolChange::ClearEnvironment, &env)
            .unwrap();
        registry
            .change_tool_root("one", Path::new("go"), ToolChange::Environment("go"), &env)
            .unwrap();
        assert!(
            registry.find("one").unwrap().environment_bindings["go"]["gomodcache"]
                .path
                .is_none()
        );
        registry
            .change_tool_root(
                "one",
                &cache.join("cache/download"),
                ToolChange::Block,
                &env,
            )
            .unwrap();
        let before = registry.find("one").unwrap().clone();
        let generation = registry.generation();
        assert!(
            registry
                .change_tool_root(
                    "one",
                    Path::new("bind"),
                    ToolChange::Prepare(prepare(&go2, Some(&cache))),
                    &env
                )
                .is_err()
        );
        assert_eq!(registry.find("one").unwrap(), &before);
        assert_eq!(registry.generation(), generation);
        registry
            .change_tool_root(
                "one",
                &cache.join("cache/download"),
                ToolChange::Restore,
                &env,
            )
            .unwrap();
        registry
            .change_tool_root(
                "one",
                Path::new("bind"),
                ToolChange::Prepare(prepare(&go2, Some(&cache))),
                &env,
            )
            .unwrap();
        assert_eq!(registry.find("one").unwrap().tool_roots.len(), 3);
        // Partial update touches only the explicitly selected tool. Unchecked,
        // revoked cache is not regranted (and its recorded choice is retained).
        registry
            .change_tool_root(
                "one",
                &cache.join("cache/download"),
                ToolChange::Remove,
                &env,
            )
            .unwrap();
        let update = PreparedEnvironment {
            ids: "go".into(),
            roots: Vec::new(),
            bindings: BTreeMap::from([(
                "go".into(),
                BTreeMap::from([(
                    "goroot".into(),
                    ToolBinding {
                        path: Some(go1.clone()),
                        version: Some("go1.25.1".into()),
                    },
                )]),
            )]),
        };
        registry
            .change_tool_root(
                "one",
                Path::new("bind"),
                ToolChange::Prepare(update.clone()),
                &env,
            )
            .unwrap();
        assert_eq!(registry.find("one").unwrap().tool_roots.len(), 2);
        assert!(
            registry.find("one").unwrap().environment_bindings["go"]["gomodcache"]
                .path
                .is_some()
        );
        assert!(
            registry
                .add_configured(
                    &tree.project("three"),
                    Some("three"),
                    false,
                    &env,
                    Some(update)
                )
                .is_err()
        );
        fs::write(go1.join("VERSION"), "go1.25.2").unwrap();
        let mut wrong = prepare(&go1, None);
        wrong
            .bindings
            .get_mut("go")
            .unwrap()
            .get_mut("goroot")
            .unwrap()
            .version = Some("go1.25.1".into());
        let unchanged = registry.find("one").unwrap().clone();
        assert!(
            registry
                .change_tool_root("one", Path::new("bind"), ToolChange::Prepare(wrong), &env)
                .is_err()
        );
        assert_eq!(registry.find("one").unwrap(), &unchanged);
        let one = registry.find("one").unwrap().clone();
        let two = registry.find("two").unwrap().clone();
        drop(registry);
        let registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        assert_eq!(registry.find("one").unwrap(), &one);
        assert_eq!(registry.find("two").unwrap(), &two);
    }

    #[test]
    fn build_setup_is_atomic_and_respects_exclusions() {
        let tree = TestTree::new();
        let env = empty_environment();
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        let app = tree.project("app");
        let sdk = tree.project("sdk");
        let jdk = tree.project("jdk");
        let setup = |second: &Path| PreparedEnvironment {
            ids: "android-gradle,node-npm".into(),
            roots: vec![jdk.clone(), second.to_owned()],
            bindings: BTreeMap::new(),
        };
        assert!(
            registry
                .add_configured(&app, Some("app"), false, &env, Some(setup(&app)))
                .is_err()
        );
        assert!(registry.projects().is_empty());
        registry
            .add_configured(&app, Some("app"), false, &env, Some(setup(&sdk)))
            .unwrap();
        assert_eq!(registry.find("app").unwrap().tool_roots.len(), 2);
        registry
            .change_tool_root("app", &sdk, ToolChange::Remove, &env)
            .unwrap();
        registry
            .change_tool_root("app", &jdk, ToolChange::Remove, &env)
            .unwrap();
        registry
            .change_tool_root("app", &jdk, ToolChange::Restore, &env)
            .unwrap();
        let prepare = || ToolChange::Prepare(setup(&sdk));
        let before = registry.generation();
        assert!(
            registry
                .change_tool_root("app", &app, prepare(), &env)
                .is_err()
        );
        assert_eq!(registry.generation(), before);
        assert!(registry.find("app").unwrap().tool_roots.is_empty());
        registry
            .change_tool_root("app", &sdk, ToolChange::Restore, &env)
            .unwrap();
        registry
            .change_tool_root("app", &app, prepare(), &env)
            .unwrap();
        assert_eq!(registry.find("app").unwrap().tool_roots.len(), 2);
        registry
            .add(&tree.project("other"), Some("other"), false, &env)
            .unwrap();
        assert!(registry.find("other").unwrap().tool_roots.is_empty());
    }

    #[test]
    #[cfg(windows)]
    fn program_files_allows_only_verified_tool_subdirectories() {
        let tree = TestTree::new();
        let programs = tree.project("Programs");
        let ide = programs.join("Android").join("Android Studio");
        let jbr = ide.join("jbr");
        fs::create_dir_all(jbr.join("bin")).unwrap();
        let env = BTreeMap::from([("ProgramFiles".into(), programs.display().to_string())]);
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        registry
            .add(&tree.project("app"), Some("app"), false, &env)
            .unwrap();
        for denied in [&programs, &ide, &jbr] {
            assert!(
                registry
                    .change_tool_root("app", denied, ToolChange::Add, &env)
                    .is_err()
            );
        }
        for file in ["java.exe", "javac.exe", "jar.exe"] {
            fs::write(jbr.join("bin").join(file), "marker").unwrap();
        }
        fs::write(jbr.join("release"), "marker").unwrap();
        assert!(registry.add(&jbr, Some("forbidden"), false, &env).is_err());
        registry
            .change_tool_root("app", &jbr, ToolChange::Add, &env)
            .unwrap();

        let go = programs.join("Go");
        let python = programs.join("Python313");
        synthetic_python(&python);
        assert!(registry.add(&python, Some("py"), false, &env).is_err());
        registry
            .change_tool_root("app", &python, ToolChange::Add, &env)
            .unwrap();
        for dir in ["bin", "src/runtime", "pkg/tool"] {
            fs::create_dir_all(go.join(dir)).unwrap();
        }
        fs::write(go.join("bin/go.exe"), "marker").unwrap();
        assert!(
            registry
                .change_tool_root("app", &go, ToolChange::Add, &env)
                .is_err()
        );
        fs::write(go.join("VERSION"), "go1.26").unwrap();
        assert!(registry.add(&go, Some("go"), false, &env).is_err());
        registry
            .change_tool_root("app", &go, ToolChange::Add, &env)
            .unwrap();
    }

    #[test]
    fn environment_selection_preserves_registry_and_cli_formats() {
        let parse = |value: &str| {
            parse_project_cli(&["project", "tools", "app", "env", value].map(str::to_owned))
                .map(|cli| cli.command)
        };
        for env in environments::CATALOG {
            let saved = serde_json::json!(env.id);
            let selected: ToolEnvironment = serde_json::from_value(saved.clone()).unwrap();
            assert_eq!(serde_json::to_value(&selected).unwrap(), saved);
            assert_eq!(selected.setup().unwrap().unwrap().ids(), [env.id]);
            assert!(matches!(parse(env.id).unwrap(), ProjectCliCommand::Tools {
                action: ToolChange::Environment(id), ..
            } if id == env.id));
        }
        let snapshot = serde_json::json!({"power-shell": "$env:TEST='snapshot'"});
        let selected: ToolEnvironment = serde_json::from_value(snapshot.clone()).unwrap();
        assert_eq!(selected.name(), "custom");
        assert!(matches!(
            selected.setup().unwrap(),
            Some(ToolSetup::Legacy { .. })
        ));
        assert_eq!(serde_json::to_value(selected).unwrap(), snapshot);
        assert!(matches!(
            parse("off").unwrap(),
            ProjectCliCommand::Tools {
                action: ToolChange::ClearEnvironment,
                ..
            }
        ));
        assert!(matches!(
            parse("mine.PS1").unwrap(),
            ProjectCliCommand::Tools {
                action: ToolChange::ImportEnvironment,
                ..
            }
        ));
        for unknown in ["custom", "not-registered", "../unknown"] {
            assert!(parse(unknown).is_err());
            assert!(ToolEnvironment::BuiltIn(unknown.into()).setup().is_err());
        }
    }

    #[test]
    fn tool_environment_is_local_bounded_and_reversible() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let project = tree.project("app");
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let env = empty_environment();
        let old = registry
            .add(&project, Some("app"), false, &env)
            .unwrap()
            .record;
        assert!(
            serde_json::to_value(&old)
                .unwrap()
                .get("toolEnvironment")
                .is_none()
        );
        let script = tree.root.join("setup.ps1");
        for bad in [
            String::new(),
            "x\0y".into(),
            "x".repeat(MAX_SETUP_BYTES + 1),
        ] {
            fs::write(&script, bad).unwrap();
            assert!(
                registry
                    .change_tool_root("app", &script, ToolChange::ImportEnvironment, &env)
                    .is_err()
            );
            assert_eq!(registry.find("app").unwrap(), &old);
        }
        fs::write(&script, "\u{feff}$env:BUILD='local'").unwrap();
        registry
            .change_tool_root("app", &script, ToolChange::ImportEnvironment, &env)
            .unwrap();
        fs::write(&script, "exit 1").unwrap();
        drop(registry);
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let record = registry.find("app").unwrap();
        assert_eq!(
            EnvironmentDraft::stored(record).script.as_deref(),
            Some("$env:BUILD='local'")
        );
        assert_eq!(EnvironmentDraft::stored(record).mode, ScriptMode::Append);
        assert!(record.tool_roots.is_empty());
        registry
            .change_tool_root(
                "app",
                Path::new("android-gradle"),
                ToolChange::Environment("android-gradle"),
                &env,
            )
            .unwrap();
        let stored = EnvironmentDraft::stored(registry.find("app").unwrap());
        assert_eq!(stored.ids, "android-gradle");
        assert_eq!(stored.mode, ScriptMode::Off);
        assert_eq!(stored.script.as_deref(), Some("$env:BUILD='local'"));
        drop(registry);
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let before = registry.find("app").unwrap().clone();
        assert_eq!(
            before.tool_environment.as_ref().unwrap().name(),
            "android-gradle"
        );
        assert!(
            registry
                .change_tool_root(
                    "app",
                    Path::new("unknown"),
                    ToolChange::Environment("unknown"),
                    &env
                )
                .is_err()
        );
        assert_eq!(registry.find("app").unwrap(), &before);
        let restored = registry
            .change_tool_root("app", Path::new("off"), ToolChange::ClearEnvironment, &env)
            .unwrap();
        assert_eq!(restored.tool_environment.as_ref().unwrap().name(), "");
        assert!(
            restored
                .tool_environment
                .as_ref()
                .unwrap()
                .setup()
                .unwrap()
                .is_none()
        );
        assert_eq!(
            EnvironmentDraft::stored(&restored).script.as_deref(),
            Some("$env:BUILD='local'")
        );
        let mut without_snapshot = restored;
        without_snapshot.tool_environment = None;
        assert_eq!(without_snapshot, old);
    }

    #[test]
    fn p5_desktop_input_accepts_utf8_with_or_without_bom() {
        let json = r#"{"ids":"go","mode":"append","script":"$env:LANG='中文'","bindings":{}}"#;
        let draft = EnvironmentDraft::read(json.as_bytes()).unwrap();
        assert_eq!(draft.script.as_deref(), Some("$env:LANG='中文'"));
        assert_eq!(
            EnvironmentDraft::read(format!("\u{feff}{json}").as_bytes()).unwrap(),
            draft
        );
        assert!(EnvironmentDraft::read(&br#"{"ids":"","mode":"off"}"#[..]).is_err());
        assert!(
            EnvironmentDraft::read(format!("{json}{}", " ".repeat(128 * 1024)).as_bytes()).is_err()
        );
    }

    #[test]
    fn p5_snapshot_modes_are_atomic_and_utf8_bounded() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let app = tree.project("app");
        let env = empty_environment();
        let mut registry = ProjectRegistry::open(&data).unwrap();
        registry.add(&app, Some("app"), false, &env).unwrap();

        let apply = |registry: &mut ProjectRegistry, draft: EnvironmentDraft| {
            registry.change_tool_root(
                "app",
                Path::new("configure"),
                ToolChange::Configure(draft),
                &env,
            )
        };
        let mut draft = EnvironmentDraft {
            revision: None,
            ids: "node-npm,go".into(),
            mode: ScriptMode::Append,
            script: Some("$env:FIXTURE='中文'".into()),
            bindings: BTreeMap::new(),
        };
        let original = apply(&mut registry, draft.clone()).unwrap();
        let setup = original.tool_environment.as_ref().unwrap();
        assert_eq!(setup.active_ids(), Some("node-npm,go"));
        assert_eq!(
            setup.setup().unwrap(),
            Some(ToolSetup::Append {
                ids: vec!["node-npm".into(), "go".into()],
                snapshot: draft.script.clone().unwrap(),
            })
        );

        let mut stale = draft.clone();
        stale.revision = Some(EnvironmentDraft::revision(&original).unwrap());
        draft.mode = ScriptMode::Exclusive;
        let exclusive = apply(&mut registry, draft.clone()).unwrap();
        assert!(apply(&mut registry, stale).is_err());
        assert_eq!(registry.find("app").unwrap(), &exclusive);
        assert_eq!(
            exclusive.tool_environment.as_ref().unwrap().active_ids(),
            None
        );
        assert_eq!(
            exclusive
                .tool_environment
                .as_ref()
                .unwrap()
                .setup()
                .unwrap(),
            Some(ToolSetup::Exclusive {
                snapshot: draft.script.clone().unwrap()
            })
        );
        assert_eq!(EnvironmentDraft::stored(&exclusive), draft);

        drop(registry);
        let mut registry = ProjectRegistry::open(&data).unwrap();
        draft.mode = ScriptMode::Off;
        let disabled = apply(&mut registry, draft.clone()).unwrap();
        assert_eq!(
            disabled.tool_environment.as_ref().unwrap().active_ids(),
            Some("node-npm,go")
        );
        assert_eq!(EnvironmentDraft::stored(&disabled), draft);
        assert_eq!(
            disabled.tool_environment.as_ref().unwrap().setup().unwrap(),
            Some(ToolSetup::BuiltIn {
                ids: vec!["node-npm".into(), "go".into()]
            })
        );

        draft.mode = ScriptMode::Append;
        let restored = apply(&mut registry, draft.clone()).unwrap();
        assert_eq!(restored, original);
        let python = tree.project("Python313");
        synthetic_python(&python);
        registry
            .change_tool_root(
                "app",
                &python,
                ToolChange::Prepare(python_selection(&python, None)),
                &env,
            )
            .unwrap();
        draft.ids = forgemcp_protocol::tool_setup::BUILT_INS.join(",");
        for mode in [ScriptMode::Append, ScriptMode::Exclusive, ScriptMode::Off] {
            draft.mode = mode;
            let mut exact = "#".to_owned() + &"中".repeat((MAX_SETUP_BYTES - 1) / 3);
            assert_eq!(exact.len(), MAX_SETUP_BYTES);
            draft.script = Some(exact[1..].to_owned());
            let below = apply(&mut registry, draft.clone()).unwrap();
            assert_eq!(EnvironmentDraft::stored(&below), draft);
            draft.script = Some(exact.clone());
            let boundary = apply(&mut registry, draft.clone()).unwrap();
            assert_eq!(EnvironmentDraft::stored(&boundary), draft);
            exact.push('x');
            draft.script = Some(exact);
            assert!(apply(&mut registry, draft.clone()).is_err());
            assert_eq!(registry.find("app").unwrap(), &boundary);
        }
    }

    // Exercise both registry readers against a real on-disk pre-binding document.
    // Keep the filesystem identities from a temporary registration; no host settings.
    #[test]
    fn p6_first_read_preserves_legacy_bytes_generation_and_grants() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let file = data.join(REGISTRY_FILE);
        let env = empty_environment();
        let sdk1 = tree.project("sdk1");
        let sdk2 = tree.project("sdk2");
        synthetic_go(&sdk1, "go1.25.1");
        synthetic_go(&sdk2, "go1.26.1");
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let id = registry
            .add(&tree.project("old"), Some("old"), false, &env)
            .unwrap()
            .record
            .project_id;
        for root in [&sdk1, &sdk2] {
            registry
                .change_tool_root("old", root, ToolChange::Add, &env)
                .unwrap();
        }
        let roots = registry.find("old").unwrap().tool_roots.clone();
        let excluded = tree.project("excluded");
        registry
            .change_tool_root("old", &excluded, ToolChange::Block, &env)
            .unwrap();
        let generation = registry.generation();
        drop(registry);
        let baseline: serde_json::Value =
            serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        for (setup, ids, mode, script) in [
            (None, "", ScriptMode::Off, None),
            (Some(serde_json::json!("go")), "go", ScriptMode::Off, None),
            (
                Some(serde_json::json!("node-npm,go")),
                "node-npm,go",
                ScriptMode::Off,
                None,
            ),
            (
                Some(serde_json::json!({"power-shell":"# 旧快照"})),
                "",
                ScriptMode::Exclusive,
                Some("# 旧快照"),
            ),
        ] {
            let mut legacy = baseline.clone();
            let record = legacy["projects"][0].as_object_mut().unwrap();
            for field in ["environmentBindings", "toolEnvironment", "autoUserTools"] {
                record.remove(field);
            }
            if let Some(setup) = setup {
                record.insert("toolEnvironment".into(), setup);
            }
            let bytes = serde_json::to_vec(&legacy).unwrap();
            fs::write(&file, &bytes).unwrap();
            let snapshot = ProjectRegistrySnapshot::load(&data).unwrap();
            let registry = ProjectRegistry::open(&data).unwrap();
            for project in [&snapshot.projects()[0], registry.find("old").unwrap()] {
                assert_eq!(project.project_id, id);
                assert_eq!(project.tool_roots, roots);
                assert_eq!(project.excluded_tool_roots, std::slice::from_ref(&excluded));
                assert!(project.environment_bindings.is_empty());
                assert!(!project.auto_user_tools);
                let draft = EnvironmentDraft::stored(project);
                assert_eq!(
                    (draft.ids.as_str(), draft.mode, draft.script.as_deref()),
                    (ids, mode, script)
                );
                assert_eq!(
                    project
                        .tool_environment
                        .as_ref()
                        .and_then(ToolEnvironment::active_ids),
                    (!ids.is_empty()).then_some(ids)
                );
            }
            assert_eq!(registry.generation(), generation);
            assert_eq!(snapshot.generation(), generation);
            assert_eq!(fs::read(&file).unwrap(), bytes);
        }
    }

    #[test]
    fn p6_reused_alias_has_no_prior_uuid_bindings_grants_or_private_data() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let env = empty_environment();
        let go = tree.project("goroot");
        synthetic_go(&go, "go1.26.1");
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let setup = PreparedEnvironment {
            ids: "go".into(),
            roots: vec![],
            bindings: BTreeMap::from([(
                "go".into(),
                BTreeMap::from([
                    (
                        "goroot".into(),
                        ToolBinding {
                            path: Some(go),
                            version: Some("go1.26.1".into()),
                        },
                    ),
                    (
                        "gomodcache".into(),
                        ToolBinding {
                            path: None,
                            version: None,
                        },
                    ),
                ]),
            )]),
        };
        let old = registry
            .add_configured(
                &tree.project("first"),
                Some("app"),
                false,
                &env,
                Some(setup),
            )
            .unwrap()
            .record;
        assert!(!old.tool_roots.is_empty());
        assert!(!old.environment_bindings.is_empty());
        let script = tree.root.join("previous.ps1");
        fs::write(&script, "$env:FIXTURE='previous'").unwrap();
        registry
            .change_tool_root("app", &script, ToolChange::ImportEnvironment, &env)
            .unwrap();
        registry
            .change_tool_root("app", &tree.project("blocked"), ToolChange::Block, &env)
            .unwrap();
        // MXC keeps persistent build data beside state, under <UUID>/tools.
        let storage = data.join(old.project_id.to_string());
        let tool_home = storage.join("tools");
        fs::create_dir_all(&tool_home).unwrap();
        fs::write(tool_home.join("fixture-cache"), b"old build state").unwrap();
        fs::create_dir_all(&old.state_root).unwrap();
        fs::write(old.state_root.join("fixture-cache"), b"old private state").unwrap();
        registry.remove("app").unwrap();
        registry
            .add(&tree.project("second"), Some("app"), false, &env)
            .unwrap();
        drop(registry);
        let registry = ProjectRegistry::open(&data).unwrap();
        let new = registry.find("app").unwrap();
        assert_ne!(new.project_id, old.project_id);
        assert_ne!(new.state_root, old.state_root);
        assert!(new.tool_environment.is_none() && new.environment_bindings.is_empty());
        assert!(new.tool_roots.is_empty() && new.excluded_tool_roots.is_empty());
        assert!(!new.state_root.join("fixture-cache").exists());
        assert!(!data.join(new.project_id.to_string()).join("tools").exists());
        assert!(!storage.exists());
    }

    #[test]
    fn p5_legacy_snapshot_is_exclusive_without_rewriting() {
        let old = serde_json::json!({"power-shell":"$env:FIXTURE='legacy'"});
        let setup: ToolEnvironment = serde_json::from_value(old.clone()).unwrap();
        let draft = setup.draft();
        assert_eq!(draft.ids, "");
        assert_eq!(draft.mode, ScriptMode::Exclusive);
        assert_eq!(draft.script.as_deref(), Some("$env:FIXTURE='legacy'"));
        assert_eq!(setup.active_ids(), None);
        assert_eq!(serde_json::to_value(setup).unwrap(), old);
        for args in [
            ["project", "tools", "app", "environment"],
            ["project", "tools", "app", "configure"],
        ] {
            assert!(parse_project_cli(&args.map(str::to_owned)).is_ok());
        }
    }

    #[cfg(windows)]
    #[test]
    fn p5_combined_powershell_steps_run_once_and_stop_on_error() {
        use std::process::Command;
        let tree = TestTree::new();
        let mixed = tree.project("mixed");
        let empty = tree.project("empty");
        fs::write(mixed.join("package.json"), "{}").unwrap();
        fs::write(mixed.join("go.mod"), "module test").unwrap();
        let node = tree.root.join("node");
        let npm = tree.root.join("npm");
        let go = tree.root.join("go");
        fs::create_dir_all(&node).unwrap();
        fs::write(node.join("node.exe"), "fixture").unwrap();
        fs::write(node.join("npm.cmd"), "fixture").unwrap();
        fs::create_dir_all(npm.join("_cacache")).unwrap();
        synthetic_go(&go, "go1.26.0");
        let home = tree.root.join("home");
        fs::create_dir_all(&home).unwrap();
        let roots = serde_json::to_string(&[node.clone(), npm.clone(), go.clone()]).unwrap();
        let limited = serde_json::to_string(std::slice::from_ref(&go)).unwrap();
        let node_only = serde_json::to_string(&[&node, &npm]).unwrap();

        // Exercise the shipped step launcher on synthetic markers. This does not test MXC.
        let runner = |ids: &str, snapshot: &str, cwd: &Path, tool_roots: &str| {
            let setup = ToolSetup::Append {
                ids: ids.split_terminator(',').map(str::to_owned).collect(),
                snapshot: snapshot.to_owned(),
            };
            let command = include_str!("../../../scripts/windows/environments/shell-bootstrap.ps1");
            Command::new("pwsh")
                .args(["-NoProfile", "-NonInteractive", "-Command", command])
                .current_dir(cwd)
                .envs(setup.step_environment().unwrap())
                .env("FORGEMCP_POWERSHELL_COMMAND", "Write-Output 'USER'")
                .env(
                    "FORGEMCP_BINDING_HELPER",
                    include_str!("../../../scripts/windows/environments/project-bindings.ps1"),
                )
                .env_remove("FORGEMCP_TOOL_BINDINGS")
                .env("FORGEMCP_TOOL_ROOTS", tool_roots)
                .env("FORGEMCP_TOOL_HOME", &home)
                .env("FIXTURE_GO", &go)
                .env("FIXTURE_NODE", &node)
                .env("HOME", &home)
                .env_remove("GOROOT")
                .env_remove("npm_config_offline")
                .output()
                .unwrap()
        };
        let snapshot = "if ($env:npm_config_offline -ne 'true' -or $env:GOROOT -ne $env:FIXTURE_GO -or $env:PATH.Split(';')[0] -ne (Join-Path $env:FIXTURE_GO 'bin')) { throw 'order' }; Write-Output CUSTOM";
        let output = runner("node-npm,go", snapshot, &mixed, &roots);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let lines = String::from_utf8_lossy(&output.stdout);
        assert_eq!(lines.lines().collect::<Vec<_>>(), ["CUSTOM", "USER"]);
        let reverse = runner(
            "go,node-npm",
            "if ($env:PATH.Split(';')[0] -ne $env:FIXTURE_NODE) {throw 'order'}; Write-Output CUSTOM",
            &mixed,
            &roots,
        );
        assert!(
            reverse.status.success(),
            "{}",
            String::from_utf8_lossy(&reverse.stderr)
        );
        let none = "if ($env:GOROOT -or $env:npm_config_offline) {throw 'unexpected profile'}; Write-Output CUSTOM";
        for (ids, cwd) in [("node-npm,go", empty.as_path()), ("", mixed.as_path())] {
            let output = runner(ids, none, cwd, &roots);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .collect::<Vec<_>>(),
                ["CUSTOM", "USER"]
            );
        }
        for (grants, failed_step) in [(&limited, "node-npm"), (&node_only, "go")] {
            let output = runner("node-npm,go", "Write-Output CUSTOM", &mixed, grants);
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr)
                    .contains(&format!("ForgeMCP setup {failed_step}"))
            );
            assert!(!String::from_utf8_lossy(&output.stdout).contains("CUSTOM"));
            assert!(!String::from_utf8_lossy(&output.stdout).contains("USER"));
        }
        for script in [
            "throw 'custom failure'",
            "private_marker {",
            "cmd.exe /d /c exit 7",
        ] {
            let output = runner("", script, &empty, &roots);
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("ForgeMCP setup custom"));
            assert!(!String::from_utf8_lossy(&output.stderr).contains("private_marker"));
            assert!(!String::from_utf8_lossy(&output.stdout).contains("USER"));
        }
        // Here-string delimiters in the snapshot remain literal data in transit.
        let output = runner("", "Write-Output @'\nCUSTOM\n'@", &empty, &roots);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .collect::<Vec<_>>(),
            ["CUSTOM", "USER"]
        );
    }

    #[test]
    fn broker_transaction_blocks_registry_mutations_and_reserved_root_registration() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let root = tree.project("example");
        let other = tree.project("other");
        let mut registry = ProjectRegistry::open(&data).unwrap();
        registry
            .add(&root, Some("example"), false, &empty_environment())
            .unwrap();
        let original = fs::read(data.join(REGISTRY_FILE)).unwrap();
        let journal = data.join(BROKER_OPERATION_FILE);
        fs::write(&journal, b"pending").unwrap();
        assert!(
            registry
                .add(&other, Some("other"), false, &empty_environment())
                .is_err()
        );
        assert!(registry.remove("example").is_err());
        assert!(
            registry
                .set_sandbox_state("example", ProjectShellState::Ready)
                .is_err()
        );
        assert_eq!(fs::read(data.join(REGISTRY_FILE)).unwrap(), original);
        fs::remove_file(journal).unwrap();
        let reserved = data.parent().unwrap().join("sandbox").join("nested");
        fs::create_dir_all(&reserved).unwrap();
        assert!(
            registry
                .add(&reserved, Some("reserved"), false, &empty_environment())
                .is_err()
        );
        assert_eq!(fs::read(data.join(REGISTRY_FILE)).unwrap(), original);
    }

    #[test]
    fn tool_grants_are_read_roots_separate_from_projects_and_private_state() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let root = tree.project("example");
        let tools = tree.project("tools");
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let env = empty_environment();
        let added = registry.add(&root, Some("example"), false, &env).unwrap();
        assert_eq!(added.record.shell_state, ProjectShellState::Disabled);
        assert!(
            registry
                .change_tool_root("example", &data, ToolChange::Add, &env)
                .is_err()
        );
        assert!(
            registry
                .change_tool_root("example", &root, ToolChange::Add, &env)
                .is_err()
        );
        registry
            .change_tool_root("example", &tools, ToolChange::Add, &env)
            .unwrap();
        assert!(registry.add(&tools, None, true, &env).is_err());
        registry
            .change_tool_root("example", &tools, ToolChange::Remove, &env)
            .unwrap();
        registry.add(&tools, None, true, &env).unwrap();
    }

    #[test]
    fn tool_exclusions_survive_restart_and_affect_only_the_selected_project() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let env = empty_environment();
        let tools = tree.project("工具 目录");
        let mut registry = ProjectRegistry::open(&data).unwrap();
        for name in ["my-app", "my-app-dev"] {
            registry
                .add(&tree.project(name), Some(name), false, &env)
                .unwrap();
            registry
                .change_tool_root(name, &tools, ToolChange::Add, &env)
                .unwrap();
        }
        let lease =
            acquire_project_lease(&data, registry.find("my-app").unwrap().project_id).unwrap();
        assert!(
            registry
                .change_tool_root("my-app", &tools, ToolChange::Remove, &env)
                .is_err()
        );
        drop(lease);
        registry
            .change_tool_root("my-app", &tools, ToolChange::Remove, &env)
            .unwrap();
        drop(registry);
        let mut registry = ProjectRegistry::open(&data).unwrap();
        assert_eq!(
            registry.find("my-app").unwrap().excluded_tool_roots.len(),
            1
        );
        let other = registry.find("my-app-dev").unwrap();
        assert_eq!(other.tool_roots.len(), 1);
        assert!(other.excluded_tool_roots.is_empty());
        registry
            .change_tool_root("my-app", &tools, ToolChange::Restore, &env)
            .unwrap();
        let record = registry.find("my-app").unwrap();
        assert!(record.tool_roots.is_empty() && record.excluded_tool_roots.is_empty());
        let mut old = serde_json::to_value(record).unwrap();
        old.as_object_mut().unwrap().remove("autoUserTools");
        assert!(
            !serde_json::from_value::<ProjectRecord>(old)
                .unwrap()
                .auto_user_tools
        );
    }

    #[test]
    fn legacy_client_defaults_never_include_new_identities_or_override_explicit_denials() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let root = tree.project("alpha");
        let original = registry
            .add(&root, None, false, &empty_environment())
            .unwrap()
            .record;
        assert_eq!(original.client_access.keys().collect::<Vec<_>>(), ["local"]);
        let mut old = serde_json::to_value(&original).unwrap();
        old.as_object_mut().unwrap().remove("clientAccess");
        old.as_object_mut().unwrap().remove("autoUserTools");
        let legacy: ProjectRecord = serde_json::from_value(old).unwrap();
        assert_eq!(legacy.client_access, legacy_client_access());
        assert!(!legacy.auto_user_tools);
        registry
            .change_client_access("alpha", "local", None)
            .unwrap();
        drop(registry);
        let mut registry = ProjectRegistry::open(&data).unwrap();
        assert!(registry.find("alpha").unwrap().client_access.is_empty());
        registry
            .change_client_access("alpha", "remote", Some(WorkspaceMode::Edit))
            .unwrap();
        registry.remove("alpha").unwrap();
        let new = registry
            .add(&root, None, false, &empty_environment())
            .unwrap()
            .record;
        assert_ne!(original.project_id, new.project_id);
        assert_eq!(new.client_access, original.client_access);
    }

    #[test]
    fn registers_fifty_projects_without_creating_project_state() {
        let tree = TestTree::new();
        let data_root = tree.data_root();
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        for index in 0..50 {
            let root = tree.project(&format!("project-{index:02}"));
            fs::write(root.join("marker.txt"), index.to_string()).unwrap();
            let result = registry
                .add(&root, None, false, &empty_environment())
                .unwrap();
            assert!(result.changed);
            assert!(
                !data_root
                    .join(result.record.project_id.to_string())
                    .exists()
            );
        }
        assert_eq!(registry.projects().len(), 50);
        assert_eq!(registry.generation(), 50);
        drop(registry);

        let reopened = ProjectRegistry::open(&data_root).unwrap();
        assert_eq!(reopened.projects().len(), 50);
        assert_eq!(reopened.generation(), 50);
    }

    #[test]
    fn repeated_registration_is_rejected_and_cannot_enable_shell() {
        let tree = TestTree::new();
        let root = tree.project("Example Project");
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        let first = registry
            .add(&root, None, false, &empty_environment())
            .unwrap();
        assert_eq!(first.record.alias, "example-project");
        assert_eq!(first.record.shell_state, ProjectShellState::Disabled);
        let generation = registry.generation();

        assert!(
            registry
                .add(&root, None, false, &empty_environment())
                .is_err()
        );
        assert_eq!(registry.generation(), generation);

        assert!(
            registry
                .add(&root, None, true, &empty_environment())
                .is_err()
        );
        assert_eq!(registry.generation(), generation);
        assert_eq!(
            registry.find("example-project").unwrap().shell_state,
            ProjectShellState::Disabled
        );
    }

    #[test]
    fn rejects_alias_root_and_data_boundary_conflicts() {
        let tree = TestTree::new();
        let first = tree.project("first");
        let second = tree.project("second");
        let nested = first.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        registry
            .add(&first, Some("alpha"), false, &empty_environment())
            .unwrap();
        assert!(
            registry
                .add(&second, Some("alpha"), false, &empty_environment())
                .is_err()
        );
        assert!(
            registry
                .add(&first, Some("other"), false, &empty_environment())
                .is_err()
        );
        assert!(
            registry
                .add(&nested, None, false, &empty_environment())
                .is_err()
        );
        assert!(
            registry
                .add(
                    first.parent().unwrap(),
                    Some("parent"),
                    false,
                    &empty_environment(),
                )
                .is_err()
        );
        assert!(
            registry
                .add(&tree.data_root(), None, false, &empty_environment())
                .is_err()
        );
    }

    #[test]
    fn remove_preserves_project_and_deletes_only_private_state() {
        let tree = TestTree::new();
        let root = tree.project("removable");
        let marker = root.join("marker.txt");
        fs::write(&marker, "preserve").unwrap();
        let data_root = tree.data_root();
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        let added = registry
            .add(&root, None, true, &empty_environment())
            .unwrap();
        let private_root = data_root.join(added.record.project_id.to_string());
        fs::create_dir_all(private_root.join("state")).unwrap();
        fs::write(private_root.join("state").join("private.txt"), "private").unwrap();

        assert!(registry.remove("removable").is_err());
        registry
            .set_sandbox_state("removable", ProjectShellState::Disabled)
            .unwrap();
        registry.remove("removable").unwrap();
        assert!(marker.exists());
        assert!(!private_root.exists());
        assert!(registry.projects().is_empty());
    }

    #[test]
    fn atomic_registry_replacement_preserves_interrupted_temporary_file() {
        let tree = TestTree::new();
        let data_root = tree.data_root();
        let first = tree.project("first");
        let second = tree.project("second");
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        registry
            .add(&first, None, false, &empty_environment())
            .unwrap();
        let temporary = data_root.join(".registry.json.tmp");
        fs::write(&temporary, b"{").unwrap();
        assert!(
            registry
                .add(&second, None, false, &empty_environment())
                .is_err()
        );
        assert_eq!(fs::read(&temporary).unwrap(), b"{");
        assert_eq!(registry.projects().len(), 1);
        // Offline removal discards only the uncommitted write, not registry.json.
        fs::remove_file(&temporary).unwrap();
        registry
            .add(&second, None, false, &empty_environment())
            .unwrap();
        drop(registry);

        let reopened = ProjectRegistry::open(&data_root).unwrap();
        assert_eq!(reopened.projects().len(), 2);
        let encoded = fs::read(data_root.join(REGISTRY_FILE)).unwrap();
        let document: RegistryDocument = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(document.generation, 2);
    }

    #[test]
    fn inventory_accepts_only_literal_supplementary_names() {
        let query = |name: &str| {
            let input = [
                "project",
                "tools",
                "alpha",
                "check",
                "--include",
                "node.exe",
                name,
            ];
            parse_project_cli(&input.map(str::to_owned))
        };
        let duplicate = query("NODE").unwrap();
        assert!(
            matches!(duplicate.command, ProjectCliCommand::CheckTools { include, .. }
            if include.len() == 4 && include[0] == "node.exe")
        );
        let parsed = query("helper").unwrap();
        assert!(matches!(parsed.command, ProjectCliCommand::CheckTools {
            name: None, probe: None, include, ..
        } if include.len() == 5 && include.contains(&"helper.cmd".to_owned())));
        for name in [
            "",
            "*",
            "--project-id",
            r"C:\folder\program.exe",
            "../fixture.exe",
            "a;exit",
        ] {
            assert!(query(name).is_err());
        }
    }

    #[test]
    fn project_cli_parser_keeps_data_root_global_and_requires_confirmation() {
        let parsed = parse_project_cli(&[
            "--data-root=D:/private".to_owned(),
            "project".to_owned(),
            "add".to_owned(),
            "D:/workspace/Example".to_owned(),
            "--alias".to_owned(),
            "example".to_owned(),
            "--enable-shell".to_owned(),
        ])
        .unwrap();
        assert_eq!(parsed.data_root, Some(PathBuf::from("D:/private")));
        assert!(matches!(
            parsed.command,
            ProjectCliCommand::Add {
                enable_shell: true,
                ..
            }
        ));

        let parsed = parse_project_cli(&[
            "project".to_owned(),
            "remove".to_owned(),
            "example".to_owned(),
        ])
        .unwrap();
        assert_eq!(
            parsed.command,
            ProjectCliCommand::Remove {
                alias: "example".to_owned(),
                confirmed: false
            }
        );
    }

    #[tokio::test]
    async fn pc5_cli_project_network_parses_enforces_cas_and_rejects_unverified_modes() {
        let parsed = parse_project_cli(&[
            "--data-root=D:/private".to_owned(),
            "project".to_owned(),
            "network".to_owned(),
            "alpha".to_owned(),
            "local".to_owned(),
            "read-only".to_owned(),
            "host-only".to_owned(),
            "--expected-version".to_owned(),
            "3".to_owned(),
        ])
        .unwrap();
        assert_eq!(
            parsed.command,
            ProjectCliCommand::Network {
                alias: "alpha".to_owned(),
                client: "local".to_owned(),
                role: ShellNetworkRole::ReadOnly,
                switches: NetworkSwitches::HOST_ONLY,
                expected_version: 3,
            }
        );

        for invalid in [
            vec![
                "project",
                "network",
                "alpha",
                "local",
                "read-only",
                "host-only",
            ],
            vec![
                "project",
                "network",
                "alpha",
                "local",
                "read-only",
                "internet-only",
                "--expected-version",
                "0",
            ],
            vec![
                "project",
                "network",
                "alpha",
                "local",
                "read-only",
                "custom",
                "--expected-version",
                "0",
            ],
            vec![
                "project",
                "network",
                "alpha",
                "local",
                "git",
                "host-only",
                "--expected-version",
                "0",
            ],
        ] {
            let owned = invalid.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(
                parse_project_cli(&owned).is_err(),
                "must reject invalid CLI args: {owned:?}"
            );
        }

        let tree = TestTree::new();
        let data = tree.data_root();
        let project = tree.project("alpha");
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let id = registry
            .add(&project, Some("alpha"), false, &BTreeMap::new())
            .unwrap()
            .record
            .project_id;
        registry
            .set_sandbox_state("alpha", ProjectShellState::Ready)
            .unwrap();
        drop(registry);

        let data_arg = data.to_string_lossy().into_owned();
        let id_arg = id.to_string();

        // Missing --project-id must fail.
        assert!(
            run_project_cli(&[
                "--data-root".into(),
                data_arg.clone(),
                "project".into(),
                "network".into(),
                "alpha".into(),
                "local".into(),
                "read-only".into(),
                "host-only".into(),
                "--expected-version".into(),
                "0".into(),
            ])
            .await
            .is_err()
        );

        // Valid grant advances policy version 0 -> 1.
        run_project_cli(&[
            "--data-root".into(),
            data_arg.clone(),
            "project".into(),
            "network".into(),
            "alpha".into(),
            "local".into(),
            "read-only".into(),
            "host-only".into(),
            "--expected-version".into(),
            "0".into(),
            "--project-id".into(),
            id_arg.clone(),
        ])
        .await
        .unwrap();

        // Stale expected version 0 must fail.
        assert!(
            run_project_cli(&[
                "--data-root".into(),
                data_arg.clone(),
                "project".into(),
                "network".into(),
                "alpha".into(),
                "local".into(),
                "read-only".into(),
                "none".into(),
                "--expected-version".into(),
                "0".into(),
                "--project-id".into(),
                id_arg.clone(),
            ])
            .await
            .is_err()
        );

        // Revoke at expected version 1 succeeds and advances to version 2.
        run_project_cli(&[
            "--data-root".into(),
            data_arg,
            "project".into(),
            "network".into(),
            "alpha".into(),
            "local".into(),
            "read-only".into(),
            "none".into(),
            "--expected-version".into(),
            "1".into(),
            "--project-id".into(),
            id_arg,
        ])
        .await
        .unwrap();

        let verified = ProjectRegistry::open(&data).unwrap();
        let slot = verified
            .shell_network_state(id, "local", ShellNetworkRole::ReadOnly)
            .unwrap();
        assert_eq!(slot.switches, NetworkSwitches::DISABLED);
        assert_eq!(slot.grant_version, None);
        assert_eq!(slot.policy_version, 2);
    }
}
