//! Local storage contract for per-project Shell network authorizations (PC3).
//!
//! Grants bind `(project_id, client, role)` to an explicit three-switch
//! selection and monotonic authorization version. Aliases and display names
//! never confer network access. Formal Shell execution remains offline in PC3.
use crate::config::{WorkspaceMode, validate_client};
use crate::project_registry::{ProjectRecord, ProjectShellState};
use anyhow::{Result, bail};
use forgemcp_protocol::shell_network::{NetworkSwitches, ShellNetworkRole};
use forgemcp_protocol::shell_network_request::ShellNetworkRequestV1;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

pub const SHELL_NETWORK_FORMAT_VERSION: u32 = 1;
const MAX_SHELL_NETWORK_GRANTS: usize = 128;

/// Public MCP single-call Shell network grant reference format (PC5).
/// Binds exact project UUID, client ID, Shell role, verified mode and monotonic version.
pub(crate) const SHELL_NETWORK_GRANT_PATTERN: &str = "^sn1:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}:[a-z][a-z0-9-]{0,39}:(read-only|workspace-write):host-only:v[1-9][0-9]*$";
pub(crate) const MAX_SHELL_NETWORK_GRANT_REF_CHARS: usize = 160;

/// Combinations verified in PC2 for per-call MXC execution (`001` host loopback).
/// Internet, private-network and custom combinations remain unverified and blocked.
pub const VERIFIED_EXECUTION_NETWORK_COMBINATIONS: &[NetworkSwitches] =
    &[NetworkSwitches::HOST_ONLY];

/// PC3 only handles default-deny (`000`) and host-only loopback (`001`).
/// Internet, private-network and custom combinations remain deferred.
pub const fn is_pc3_selectable(switches: NetworkSwitches) -> bool {
    !switches.egress_default && !switches.ingress_default
}

pub(crate) const fn shell_network_role_name(role: ShellNetworkRole) -> &'static str {
    match role {
        ShellNetworkRole::ReadOnly => "read-only",
        ShellNetworkRole::WorkspaceWrite => "workspace-write",
    }
}

pub(crate) const fn shell_network_mode_name(switches: NetworkSwitches) -> Option<&'static str> {
    if !switches.egress_default && !switches.ingress_default && switches.host_loopback {
        Some("host-only")
    } else {
        None
    }
}

pub(crate) fn format_shell_network_grant_reference(grant: &ShellNetworkGrant) -> Option<String> {
    if grant.version == 0 {
        return None;
    }
    let mode = shell_network_mode_name(grant.switches())?;
    Some(format!(
        "sn1:{}:{}:{}:{}:v{}",
        grant.project_id.hyphenated(),
        grant.client,
        shell_network_role_name(grant.role()),
        mode,
        grant.version
    ))
}

pub(crate) fn is_valid_shell_network_grant_reference_syntax(value: &str) -> bool {
    parse_shell_network_grant_reference(value, WorkspaceMode::SandboxedExec).is_ok()
}

pub(crate) fn parse_shell_network_grant_reference(
    value: &str,
    client_max_access: WorkspaceMode,
) -> Result<ShellNetworkLaunchGrant> {
    if value.is_empty() || value.len() > MAX_SHELL_NETWORK_GRANT_REF_CHARS || !value.is_ascii() {
        bail!("Shell network grant reference is invalid.");
    }
    let parts = value.split(':').collect::<Vec<_>>();
    let [prefix, raw_id, client, raw_role, raw_mode, raw_version] = parts.as_slice() else {
        bail!("Shell network grant reference is invalid.");
    };
    if *prefix != "sn1" {
        bail!("Shell network grant reference version is unsupported.");
    }
    let project_id = Uuid::parse_str(raw_id)
        .map_err(|_| anyhow::anyhow!("Shell network grant reference is invalid."))?;
    if project_id.hyphenated().to_string() != *raw_id {
        bail!("Shell network grant reference project identifier must be canonical lowercase UUID.");
    }
    validate_client(client)
        .map_err(|_| anyhow::anyhow!("Shell network grant reference client is invalid."))?;
    let role = match *raw_role {
        "read-only" => ShellNetworkRole::ReadOnly,
        "workspace-write" => ShellNetworkRole::WorkspaceWrite,
        _ => bail!("Shell network grant reference Shell role is invalid."),
    };
    let switches = match *raw_mode {
        "host-only" => NetworkSwitches::HOST_ONLY,
        _ => bail!("Requested Shell network combination is unsupported."),
    };
    let Some(digits) = raw_version.strip_prefix('v') else {
        bail!("Shell network grant reference version is invalid.");
    };
    if digits.is_empty()
        || digits.starts_with('0')
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!("Shell network grant reference version is invalid.");
    }
    let grant_version = digits
        .parse::<u64>()
        .map_err(|_| anyhow::anyhow!("Shell network grant reference version is invalid."))?;
    if grant_version == 0 {
        bail!("Shell network grant reference version must be positive.");
    }
    Ok(ShellNetworkLaunchGrant {
        project_id,
        client: (*client).to_owned(),
        client_max_access,
        role,
        switches,
        grant_version,
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
enum StoredShellRole {
    ReadOnly,
    WorkspaceWrite,
}

impl From<ShellNetworkRole> for StoredShellRole {
    fn from(role: ShellNetworkRole) -> Self {
        match role {
            ShellNetworkRole::ReadOnly => Self::ReadOnly,
            ShellNetworkRole::WorkspaceWrite => Self::WorkspaceWrite,
        }
    }
}

impl From<StoredShellRole> for ShellNetworkRole {
    fn from(role: StoredShellRole) -> Self {
        match role {
            StoredShellRole::ReadOnly => Self::ReadOnly,
            StoredShellRole::WorkspaceWrite => Self::WorkspaceWrite,
        }
    }
}

/// Explicit on-disk switch triple. All three fields are required; never infer
/// defaults from a missing field or store a mutable display name.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredNetworkSwitches {
    egress_default: bool,
    ingress_default: bool,
    host_loopback: bool,
}

impl From<NetworkSwitches> for StoredNetworkSwitches {
    fn from(switches: NetworkSwitches) -> Self {
        Self {
            egress_default: switches.egress_default,
            ingress_default: switches.ingress_default,
            host_loopback: switches.host_loopback,
        }
    }
}

impl From<StoredNetworkSwitches> for NetworkSwitches {
    fn from(switches: StoredNetworkSwitches) -> Self {
        Self {
            egress_default: switches.egress_default,
            ingress_default: switches.ingress_default,
            host_loopback: switches.host_loopback,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ShellNetworkGrant {
    project_id: Uuid,
    client: String,
    role: StoredShellRole,
    switches: StoredNetworkSwitches,
    version: u64,
}

impl ShellNetworkGrant {
    pub fn project_id(&self) -> Uuid {
        self.project_id
    }

    pub fn client(&self) -> &str {
        &self.client
    }

    pub fn role(&self) -> ShellNetworkRole {
        self.role.into()
    }

    pub fn switches(&self) -> NetworkSwitches {
        self.switches.into()
    }

    pub fn version(&self) -> u64 {
        self.version
    }
}

/// Per-project stored Shell network authorization table.
///
/// Only active non-disabled grants appear in `grants`; absence means `000`.
/// `version` is a project-wide monotonic watermark incremented on every grant
/// or revocation so revoked versions cannot be replayed after re-granting and
/// concurrent local edits detect stale state (including ABA transitions).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ShellNetworkPolicy {
    format_version: u32,
    version: u64,
    grants: Vec<ShellNetworkGrant>,
}

impl Default for ShellNetworkPolicy {
    fn default() -> Self {
        Self {
            format_version: SHELL_NETWORK_FORMAT_VERSION,
            version: 0,
            grants: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShellNetworkSlotState {
    pub project_id: Uuid,
    pub role: ShellNetworkRole,
    pub switches: NetworkSwitches,
    pub grant_version: Option<u64>,
    pub policy_version: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShellNetworkChange {
    pub project_id: Uuid,
    pub role: ShellNetworkRole,
    pub switches: NetworkSwitches,
    pub grant_version: Option<u64>,
    pub policy_version: u64,
    pub changed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShellNetworkAuthorizationCheck<'a> {
    pub project_id: Uuid,
    pub client: &'a str,
    pub client_max_access: WorkspaceMode,
    pub role: ShellNetworkRole,
    pub requested_switches: NetworkSwitches,
    pub expected_grant_version: u64,
}

/// Per-call authorization snapshot captured at admission and re-checked right
/// before launching the one-shot helper (shared by `wait` and `background`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ShellNetworkLaunchGrant {
    pub project_id: Uuid,
    pub client: String,
    pub client_max_access: WorkspaceMode,
    pub role: ShellNetworkRole,
    pub switches: NetworkSwitches,
    pub grant_version: u64,
}

impl ShellNetworkLaunchGrant {
    pub fn check(&self) -> ShellNetworkAuthorizationCheck<'_> {
        ShellNetworkAuthorizationCheck {
            project_id: self.project_id,
            client: &self.client,
            client_max_access: self.client_max_access,
            role: self.role,
            requested_switches: self.switches,
            expected_grant_version: self.grant_version,
        }
    }

    pub fn to_wire_request(&self) -> Result<ShellNetworkRequestV1> {
        ShellNetworkRequestV1::from_verified_switches(self.switches, self.role, self.grant_version)
            .map_err(anyhow::Error::msg)
    }
}

impl ProjectRecord {
    fn shell_network_grant(
        &self,
        client: &str,
        role: ShellNetworkRole,
    ) -> Option<&ShellNetworkGrant> {
        self.shell_network.grants.iter().find(|entry| {
            entry.project_id == self.project_id && entry.client == client && entry.role() == role
        })
    }

    pub fn shell_network_state(
        &self,
        client: &str,
        role: ShellNetworkRole,
    ) -> ShellNetworkSlotState {
        let grant = self.shell_network_grant(client, role);
        ShellNetworkSlotState {
            project_id: self.project_id,
            role,
            switches: grant
                .map(ShellNetworkGrant::switches)
                .unwrap_or(NetworkSwitches::DISABLED),
            grant_version: grant.map(ShellNetworkGrant::version),
            policy_version: self.shell_network.version,
        }
    }

    /// Evaluate whether an explicit non-offline network call matches a valid,
    /// backend-verified stored grant. Never produces permission for unverified
    /// combinations, stale versions, downgraded clients or wrong project/role.
    pub fn authorize_shell_network(
        &self,
        request: ShellNetworkAuthorizationCheck<'_>,
        verified_combinations: &[NetworkSwitches],
    ) -> Result<ShellNetworkGrant> {
        validate_client(request.client)?;
        if request.requested_switches.is_disabled() {
            bail!("Offline Shell execution does not use a network authorization grant.");
        }
        if !is_pc3_selectable(request.requested_switches) {
            bail!("Requested Shell network combination is unsupported.");
        }
        if !verified_combinations.contains(&request.requested_switches) {
            bail!("Requested Shell network combination is not verified for this backend.");
        }
        if self.project_id != request.project_id {
            bail!("Shell network request does not match this project.");
        }
        self.shell_network.validate(self)?;
        if self.shell_state != ProjectShellState::Ready {
            bail!("Project Shell is not ready for network authorization.");
        }
        let Some(&project_access) = self.client_access.get(request.client) else {
            bail!("Client is not authorized for this project.");
        };
        if project_access.min(request.client_max_access) != WorkspaceMode::SandboxedExec {
            bail!("Client does not have sandboxed-exec access for Shell network authorization.");
        }
        let Some(grant) = self.shell_network_grant(request.client, request.role) else {
            bail!("Shell network access is not authorized for this client and Shell role.");
        };
        if grant.switches() != request.requested_switches {
            bail!("Requested Shell network combination does not match the stored authorization.");
        }
        if grant.version != request.expected_grant_version {
            bail!("Shell network authorization version is stale.");
        }
        Ok(grant.clone())
    }
}

impl ShellNetworkPolicy {
    pub fn is_default(&self) -> bool {
        self.format_version == SHELL_NETWORK_FORMAT_VERSION
            && self.version == 0
            && self.grants.is_empty()
    }

    pub fn policy_version(&self) -> u64 {
        self.version
    }

    pub fn grants(&self) -> &[ShellNetworkGrant] {
        &self.grants
    }

    // A pending verification cannot authorize a launch. Keep the watermark
    // so even an interrupted check cannot reuse a previous grant version.
    pub(super) fn suspended(&self) -> Self {
        Self {
            version: self.version,
            ..Self::default()
        }
    }

    pub(super) fn validate(&self, project: &ProjectRecord) -> Result<()> {
        if self.format_version != SHELL_NETWORK_FORMAT_VERSION {
            bail!(
                "Shell network authorization format version {} is unsupported.",
                self.format_version
            );
        }
        if self.grants.len() > MAX_SHELL_NETWORK_GRANTS {
            bail!("Project exceeds the maximum number of Shell network grants.");
        }
        if self.version == 0 && !self.grants.is_empty() {
            bail!("Shell network grants require a positive authorization version.");
        }
        if !self.grants.is_empty() && project.shell_state != ProjectShellState::Ready {
            bail!("Active Shell network grants require a ready project sandbox.");
        }
        let mut previous_key: Option<(&str, StoredShellRole)> = None;
        let mut seen_versions = BTreeSet::new();
        for grant in &self.grants {
            if grant.project_id != project.project_id {
                bail!("Shell network grant project ID does not match its registered project.");
            }
            validate_client(&grant.client)?;
            let key = (grant.client.as_str(), grant.role);
            if previous_key.is_some_and(|previous| previous >= key) {
                bail!("Shell network grants are duplicated or not in canonical order.");
            }
            previous_key = Some(key);
            if project.client_access.get(&grant.client).copied()
                != Some(WorkspaceMode::SandboxedExec)
            {
                bail!("Shell network grant requires sandboxed-exec access for its client.");
            }
            if grant.version == 0 || grant.version > self.version {
                bail!("Shell network grant version is outside the project's version range.");
            }
            if !seen_versions.insert(grant.version) {
                bail!("Shell network grants contain a duplicate authorization version.");
            }
            let switches = grant.switches();
            if switches.is_disabled() {
                bail!("Disabled Shell network state must not be stored as an active grant.");
            }
            if !is_pc3_selectable(switches) {
                bail!("Stored Shell network combination is unverified and unsupported.");
            }
        }
        Ok(())
    }

    pub(super) fn set_grant(
        &mut self,
        project_id: Uuid,
        client: &str,
        role: ShellNetworkRole,
        switches: NetworkSwitches,
        expected_version: u64,
    ) -> Result<ShellNetworkChange> {
        if self.version != expected_version {
            bail!(
                "Shell network authorization changed (expected version {expected_version}, current {}). Refresh and retry.",
                self.version
            );
        }
        if !is_pc3_selectable(switches) {
            bail!(
                "Only disabled (000) and host-only loopback (001) Shell network combinations are supported."
            );
        }
        let stored_role = StoredShellRole::from(role);
        let existing_index = self
            .grants
            .iter()
            .position(|entry| entry.client == client && entry.role == stored_role);

        if switches.is_disabled() {
            let Some(index) = existing_index else {
                return Ok(ShellNetworkChange {
                    project_id,
                    role,
                    switches: NetworkSwitches::DISABLED,
                    grant_version: None,
                    policy_version: self.version,
                    changed: false,
                });
            };
            self.grants.remove(index);
            self.increment_version()?;
            return Ok(ShellNetworkChange {
                project_id,
                role,
                switches: NetworkSwitches::DISABLED,
                grant_version: None,
                policy_version: self.version,
                changed: true,
            });
        }

        let stored_switches = StoredNetworkSwitches::from(switches);
        if let Some(index) = existing_index {
            if self.grants[index].switches == stored_switches {
                return Ok(ShellNetworkChange {
                    project_id,
                    role,
                    switches,
                    grant_version: Some(self.grants[index].version),
                    policy_version: self.version,
                    changed: false,
                });
            }
            self.increment_version()?;
            self.grants[index].switches = stored_switches;
            self.grants[index].version = self.version;
            return Ok(ShellNetworkChange {
                project_id,
                role,
                switches,
                grant_version: Some(self.version),
                policy_version: self.version,
                changed: true,
            });
        }

        if self.grants.len() >= MAX_SHELL_NETWORK_GRANTS {
            bail!("Project exceeds the maximum number of Shell network grants.");
        }
        self.increment_version()?;
        self.grants.push(ShellNetworkGrant {
            project_id,
            client: client.to_owned(),
            role: stored_role,
            switches: stored_switches,
            version: self.version,
        });
        self.grants
            .sort_by(|left, right| (&left.client, left.role).cmp(&(&right.client, right.role)));
        Ok(ShellNetworkChange {
            project_id,
            role,
            switches,
            grant_version: Some(self.version),
            policy_version: self.version,
            changed: true,
        })
    }

    pub(super) fn revoke_client(&mut self, client: &str) -> Result<bool> {
        let before = self.grants.len();
        self.grants.retain(|grant| grant.client != client);
        if self.grants.len() == before {
            return Ok(false);
        }
        self.increment_version()?;
        Ok(true)
    }

    pub(super) fn revoke_all(&mut self) -> Result<bool> {
        if self.grants.is_empty() {
            return Ok(false);
        }
        self.grants.clear();
        self.increment_version()?;
        Ok(true)
    }

    fn increment_version(&mut self) -> Result<()> {
        self.version = self
            .version
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Shell network authorization version is exhausted."))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_registry::{
        BROKER_OPERATION_FILE, ProjectRegistry, ProjectRegistrySnapshot, REGISTRY_FILE,
        acquire_project_lease,
    };
    use forgemcp_protocol::shell_network::NetworkMode;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};
    use std::thread;

    struct TestTree {
        root: PathBuf,
    }

    impl TestTree {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("forgemcp-shell-network-pc3-{}", Uuid::new_v4()));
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

    fn ready_project(registry: &mut ProjectRegistry, tree: &TestTree, alias: &str) -> Uuid {
        let env = BTreeMap::new();
        let record = registry
            .add(&tree.project(alias), Some(alias), false, &env)
            .unwrap()
            .record;
        registry
            .set_sandbox_state(alias, ProjectShellState::Ready)
            .unwrap();
        record.project_id
    }

    #[tokio::test]
    async fn pc5_reverification_preserves_grants_only_on_success() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let id = ready_project(&mut registry, &tree, "app");
        registry
            .change_client_access("app", "gateway", Some(WorkspaceMode::SandboxedExec))
            .unwrap();
        let role = ShellNetworkRole::ReadOnly;
        let host = NetworkSwitches::HOST_ONLY;
        registry
            .set_shell_network(id, "local", role, host, 0)
            .unwrap();
        registry
            .set_shell_network(id, "gateway", ShellNetworkRole::WorkspaceWrite, host, 1)
            .unwrap();
        let before = registry.find("app").unwrap().shell_network.clone();

        registry
            .verify_sandbox("app", async |root, pending| {
                let snapshot = ProjectRegistrySnapshot::load(root)?;
                assert_eq!(&snapshot.projects()[0], pending);
                assert_eq!(pending.shell_state, ProjectShellState::Pending);
                assert!(pending.shell_network.grants().is_empty());
                assert!(acquire_project_lease(root, id).is_err());
                Ok(true)
            })
            .await
            .unwrap();
        drop(registry);
        let mut registry = ProjectRegistry::open(&data).unwrap();
        assert_eq!(registry.find("app").unwrap().shell_network, before);
        assert!(
            registry
                .verify_sandbox("app", async |_, _| bail!("synthetic verification failure"))
                .await
                .is_err()
        );
        let failed = registry.find("app").unwrap();
        assert_eq!(failed.shell_state, ProjectShellState::Quarantined);
        assert!(failed.shell_network.grants().is_empty());
        assert_eq!(failed.shell_network.policy_version(), 3);
        let recovered = registry
            .verify_sandbox("app", async |_, _| Ok(true))
            .await
            .unwrap();
        assert!(recovered.shell_network.grants().is_empty());
        assert!(
            registry
                .set_shell_network(id, "local", role, host, 2)
                .is_err()
        );
        let fresh = registry
            .set_shell_network(id, "local", role, host, 3)
            .unwrap();
        assert_eq!(fresh.grant_version, Some(4));
    }

    #[test]
    fn pc3_legacy_first_read_and_new_registrations_default_offline_without_writeback() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let file = data.join(REGISTRY_FILE);
        let env = BTreeMap::new();
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let id = ready_project(&mut registry, &tree, "legacy");
        let generation = registry.generation();
        // New registrations omit shellNetwork and default to disabled.
        assert!(registry.find_by_id(id).unwrap().shell_network.is_default());
        let raw: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert!(raw["projects"][0].get("shellNetwork").is_none());
        drop(registry);

        // Simulate legacy registrations with and without clientAccess/autoUserTools.
        for strip_client_access in [false, true] {
            let mut legacy = raw.clone();
            let record = legacy["projects"][0].as_object_mut().unwrap();
            record.remove("shellNetwork");
            record.remove("autoUserTools");
            if strip_client_access {
                record.remove("clientAccess");
            }
            let bytes = serde_json::to_vec(&legacy).unwrap();
            fs::write(&file, &bytes).unwrap();

            let snapshot = ProjectRegistrySnapshot::load(&data).unwrap();
            let registry = ProjectRegistry::open(&data).unwrap();
            for project in [&snapshot.projects()[0], registry.find_by_id(id).unwrap()] {
                assert!(project.shell_network.is_default());
                assert_eq!(project.shell_network.policy_version(), 0);
                assert!(project.shell_network.grants().is_empty());
                for client in ["local", "gateway", "gemini", "custom-app"] {
                    for role in [ShellNetworkRole::ReadOnly, ShellNetworkRole::WorkspaceWrite] {
                        let slot = project.shell_network_state(client, role);
                        assert_eq!(slot.switches, NetworkSwitches::DISABLED);
                        assert_eq!(slot.grant_version, None);
                        assert_eq!(slot.policy_version, 0);
                    }
                }
            }
            assert_eq!(snapshot.generation(), generation);
            assert_eq!(registry.generation(), generation);
            assert_eq!(fs::read(&file).unwrap(), bytes);
        }

        // Unrelated access elevation never writes shellNetwork or passively grants access.
        let mut registry = ProjectRegistry::open(&data).unwrap();
        registry
            .change_client_access("legacy", "gemini", Some(WorkspaceMode::SandboxedExec))
            .unwrap();
        let after: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert!(after["projects"][0].get("shellNetwork").is_none());
        assert_eq!(
            registry
                .shell_network_state(id, "gemini", ShellNetworkRole::ReadOnly)
                .unwrap()
                .switches,
            NetworkSwitches::DISABLED
        );
        // Adding a brand-new project with enable_shell=true also defaults offline.
        let fresh = registry
            .add(&tree.project("fresh"), Some("fresh"), true, &env)
            .unwrap()
            .record;
        assert!(fresh.shell_network.is_default());
    }

    #[test]
    fn pc3_storage_contract_binds_uuid_client_role_explicit_switches_and_version() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let id = ready_project(&mut registry, &tree, "app");
        let change = registry
            .set_shell_network(
                id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                0,
            )
            .unwrap();
        assert!(change.changed);
        assert_eq!(change.project_id, id);
        assert_eq!(change.role, ShellNetworkRole::ReadOnly);
        assert_eq!(change.switches, NetworkSwitches::HOST_ONLY);
        assert_eq!(change.grant_version, Some(1));
        assert_eq!(change.policy_version, 1);

        let disk: Value =
            serde_json::from_slice(&fs::read(data.join(REGISTRY_FILE)).unwrap()).unwrap();
        assert_eq!(
            disk["projects"][0]["shellNetwork"],
            json!({
                "formatVersion": 1,
                "version": 1,
                "grants": [{
                    "projectId": id,
                    "client": "local",
                    "role": "read-only",
                    "switches": {
                        "egressDefault": false,
                        "ingressDefault": false,
                        "hostLoopback": true
                    },
                    "version": 1
                }]
            })
        );

        // Invalid client names and unknown UUIDs are rejected.
        for bad_client in ["", "Local", "../local", "*", "a_b"] {
            assert!(
                registry
                    .shell_network_state(id, bad_client, ShellNetworkRole::ReadOnly)
                    .is_err()
            );
            assert!(
                registry
                    .set_shell_network(
                        id,
                        bad_client,
                        ShellNetworkRole::ReadOnly,
                        NetworkSwitches::HOST_ONLY,
                        1
                    )
                    .is_err()
            );
        }
        assert!(
            registry
                .set_shell_network(
                    Uuid::new_v4(),
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    0
                )
                .is_err()
        );
    }

    #[test]
    fn pc3_role_and_client_isolation_revocation_and_repeated_save() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let id = ready_project(&mut registry, &tree, "app");
        registry
            .change_client_access("app", "gateway", Some(WorkspaceMode::SandboxedExec))
            .unwrap();
        registry
            .change_client_access("app", "gemini", Some(WorkspaceMode::SandboxedExec))
            .unwrap();

        let local_ro = registry
            .set_shell_network(
                id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                0,
            )
            .unwrap();
        assert_eq!(local_ro.grant_version, Some(1));
        assert_eq!(local_ro.policy_version, 1);
        // Same client, other role remains disabled. Other clients remain disabled.
        assert_eq!(
            registry
                .shell_network_state(id, "local", ShellNetworkRole::WorkspaceWrite)
                .unwrap()
                .switches,
            NetworkSwitches::DISABLED
        );
        assert_eq!(
            registry
                .shell_network_state(id, "gateway", ShellNetworkRole::ReadOnly)
                .unwrap()
                .switches,
            NetworkSwitches::DISABLED
        );

        let gateway_rw = registry
            .set_shell_network(
                id,
                "gateway",
                ShellNetworkRole::WorkspaceWrite,
                NetworkSwitches::HOST_ONLY,
                1,
            )
            .unwrap();
        assert_eq!(gateway_rw.grant_version, Some(2));
        assert_eq!(gateway_rw.policy_version, 2);

        // Repeated save with matching version is idempotent and does not rewrite disk.
        let generation = registry.generation();
        let before_bytes = fs::read(data.join(REGISTRY_FILE)).unwrap();
        let repeated = registry
            .set_shell_network(
                id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                2,
            )
            .unwrap();
        assert!(!repeated.changed);
        assert_eq!(repeated.grant_version, Some(1));
        assert_eq!(repeated.policy_version, 2);
        assert_eq!(registry.generation(), generation);
        assert_eq!(fs::read(data.join(REGISTRY_FILE)).unwrap(), before_bytes);

        // Repeated save with a stale version is rejected.
        assert!(
            registry
                .set_shell_network(
                    id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    1
                )
                .is_err()
        );

        // Revoking local read-only increments policy version and leaves gateway intact.
        let revoked = registry
            .revoke_shell_network(id, "local", ShellNetworkRole::ReadOnly, 2)
            .unwrap();
        assert!(revoked.changed);
        assert_eq!(revoked.switches, NetworkSwitches::DISABLED);
        assert_eq!(revoked.grant_version, None);
        assert_eq!(revoked.policy_version, 3);
        assert_eq!(
            registry
                .shell_network_state(id, "gateway", ShellNetworkRole::WorkspaceWrite)
                .unwrap()
                .grant_version,
            Some(2)
        );

        // Repeated revocation with current version is idempotent; stale version fails.
        let generation = registry.generation();
        let repeat_revoke = registry
            .revoke_shell_network(id, "local", ShellNetworkRole::ReadOnly, 3)
            .unwrap();
        assert!(!repeat_revoke.changed);
        assert_eq!(repeat_revoke.policy_version, 3);
        assert_eq!(registry.generation(), generation);
        assert!(
            registry
                .revoke_shell_network(id, "local", ShellNetworkRole::ReadOnly, 2)
                .is_err()
        );
        // ABA check: an older caller with version 0 cannot save after grant+revoke.
        assert!(
            registry
                .set_shell_network(
                    id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    0
                )
                .is_err()
        );

        // Persistence across restart and non-replayable version on re-grant.
        drop(registry);
        let mut registry = ProjectRegistry::open(&data).unwrap();
        assert_eq!(
            registry
                .find_by_id(id)
                .unwrap()
                .shell_network
                .policy_version(),
            3
        );
        let regranted = registry
            .set_shell_network(
                id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                3,
            )
            .unwrap();
        assert!(regranted.changed);
        assert_eq!(regranted.grant_version, Some(4));
        assert_ne!(regranted.grant_version, local_ro.grant_version);
        assert_eq!(regranted.policy_version, 4);
        assert_eq!(
            registry
                .shell_network_state(id, "gemini", ShellNetworkRole::ReadOnly)
                .unwrap()
                .switches,
            NetworkSwitches::DISABLED
        );

        // Stale grant version from before revocation cannot authorize after re-grant.
        let project = registry.find_by_id(id).unwrap();
        let verified = [NetworkSwitches::HOST_ONLY];
        let stale_call = ShellNetworkAuthorizationCheck {
            project_id: id,
            client: "local",
            client_max_access: WorkspaceMode::SandboxedExec,
            role: ShellNetworkRole::ReadOnly,
            requested_switches: NetworkSwitches::HOST_ONLY,
            expected_grant_version: local_ro.grant_version.unwrap(),
        };
        assert!(
            project
                .authorize_shell_network(stale_call, &verified)
                .is_err()
        );
        let current_call = ShellNetworkAuthorizationCheck {
            expected_grant_version: regranted.grant_version.unwrap(),
            ..stale_call
        };
        assert_eq!(
            project
                .authorize_shell_network(current_call, &verified)
                .unwrap()
                .version(),
            4
        );
        // Changing build environments or tool roots never alters Shell network grants.
        let env = BTreeMap::new();
        let tools = tree.project("tools");
        registry
            .change_tool_root(
                "app",
                &tools,
                crate::project_registry::ToolChange::Add,
                &env,
            )
            .unwrap();
        registry
            .change_tool_root(
                "app",
                std::path::Path::new("go"),
                crate::project_registry::ToolChange::Environment("go"),
                &env,
            )
            .unwrap();
        assert_eq!(
            registry
                .shell_network_state(id, "local", ShellNetworkRole::ReadOnly)
                .unwrap()
                .grant_version,
            Some(4)
        );
        assert_eq!(
            registry
                .shell_network_state(id, "local", ShellNetworkRole::WorkspaceWrite)
                .unwrap()
                .switches,
            NetworkSwitches::DISABLED
        );

        // Exhausted authorization version counter never wraps back to 0.
        let mut exhausted = ShellNetworkPolicy {
            format_version: SHELL_NETWORK_FORMAT_VERSION,
            version: u64::MAX,
            grants: Vec::new(),
        };
        assert!(
            exhausted
                .set_grant(
                    id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    u64::MAX
                )
                .is_err()
        );
        assert_eq!(exhausted.policy_version(), u64::MAX);
        assert!(exhausted.grants().is_empty());
    }

    #[test]
    fn pc3_downgrade_shell_disable_recreate_and_alias_reuse_never_inherit_grants() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let env = BTreeMap::new();
        let first_dir = tree.project("first");
        let second_dir = tree.project("second");
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let old_id = registry
            .add(&first_dir, Some("app"), false, &env)
            .unwrap()
            .record
            .project_id;

        // Cannot grant while Shell is disabled, pending or quarantined.
        for state in [
            ProjectShellState::Disabled,
            ProjectShellState::Pending,
            ProjectShellState::Quarantined,
        ] {
            registry.set_sandbox_state("app", state).unwrap();
            assert!(
                registry
                    .set_shell_network(
                        old_id,
                        "local",
                        ShellNetworkRole::ReadOnly,
                        NetworkSwitches::HOST_ONLY,
                        0
                    )
                    .is_err()
            );
        }
        registry
            .set_sandbox_state("app", ProjectShellState::Ready)
            .unwrap();

        // Cannot grant to absent, read-only or edit clients.
        for (client, mode) in [
            ("absent", None),
            ("reader", Some(WorkspaceMode::ReadOnly)),
            ("editor", Some(WorkspaceMode::Edit)),
        ] {
            if let Some(mode) = mode {
                registry
                    .change_client_access("app", client, Some(mode))
                    .unwrap();
            }
            assert!(
                registry
                    .set_shell_network(
                        old_id,
                        client,
                        ShellNetworkRole::ReadOnly,
                        NetworkSwitches::HOST_ONLY,
                        0
                    )
                    .is_err()
            );
        }

        // Grant to local (both roles) and gateway (read-only).
        registry
            .change_client_access("app", "gateway", Some(WorkspaceMode::SandboxedExec))
            .unwrap();
        registry
            .set_shell_network(
                old_id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                0,
            )
            .unwrap();
        registry
            .set_shell_network(
                old_id,
                "local",
                ShellNetworkRole::WorkspaceWrite,
                NetworkSwitches::HOST_ONLY,
                1,
            )
            .unwrap();
        registry
            .set_shell_network(
                old_id,
                "gateway",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                2,
            )
            .unwrap();

        // Downgrading local to Edit revokes both of local's grants and keeps gateway's.
        registry
            .change_client_access("app", "local", Some(WorkspaceMode::Edit))
            .unwrap();
        let record = registry.find_by_id(old_id).unwrap();
        assert_eq!(record.shell_network.policy_version(), 4);
        assert_eq!(
            record
                .shell_network_state("local", ShellNetworkRole::ReadOnly)
                .switches,
            NetworkSwitches::DISABLED
        );
        assert_eq!(
            record
                .shell_network_state("local", ShellNetworkRole::WorkspaceWrite)
                .switches,
            NetworkSwitches::DISABLED
        );
        assert_eq!(
            record
                .shell_network_state("gateway", ShellNetworkRole::ReadOnly)
                .grant_version,
            Some(3)
        );
        // Re-upgrading local does not restore its old grants.
        registry
            .change_client_access("app", "local", Some(WorkspaceMode::SandboxedExec))
            .unwrap();
        assert_eq!(
            registry
                .shell_network_state(old_id, "local", ShellNetworkRole::ReadOnly)
                .unwrap()
                .switches,
            NetworkSwitches::DISABLED
        );
        let regranted = registry
            .set_shell_network(
                old_id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                4,
            )
            .unwrap();
        assert_eq!(regranted.grant_version, Some(5));

        // Removing client access also revokes its network grant.
        registry.change_client_access("app", "local", None).unwrap();
        assert_eq!(
            registry
                .find_by_id(old_id)
                .unwrap()
                .shell_network
                .policy_version(),
            6
        );
        registry
            .change_client_access("app", "local", Some(WorkspaceMode::SandboxedExec))
            .unwrap();
        assert_eq!(
            registry
                .shell_network_state(old_id, "local", ShellNetworkRole::ReadOnly)
                .unwrap()
                .switches,
            NetworkSwitches::DISABLED
        );

        // Quarantining or disabling Shell revokes all active project grants.
        registry
            .set_sandbox_state("app", ProjectShellState::Quarantined)
            .unwrap();
        assert!(
            registry
                .find_by_id(old_id)
                .unwrap()
                .shell_network
                .grants()
                .is_empty()
        );
        assert_eq!(
            registry
                .find_by_id(old_id)
                .unwrap()
                .shell_network
                .policy_version(),
            7
        );
        // Re-enabling Shell stays offline; users never passively inherit old grants.
        registry
            .set_sandbox_state("app", ProjectShellState::Ready)
            .unwrap();
        assert!(
            registry
                .find_by_id(old_id)
                .unwrap()
                .shell_network
                .grants()
                .is_empty()
        );
        registry
            .set_shell_network(
                old_id,
                "local",
                ShellNetworkRole::WorkspaceWrite,
                NetworkSwitches::HOST_ONLY,
                7,
            )
            .unwrap();
        registry
            .set_sandbox_state("app", ProjectShellState::Disabled)
            .unwrap();
        assert!(
            registry
                .find_by_id(old_id)
                .unwrap()
                .shell_network
                .grants()
                .is_empty()
        );

        // Delete and recreate the exact same directory: new UUID, clean defaults.
        registry.remove("app").unwrap();
        let recreated = registry
            .add(&first_dir, Some("app"), false, &env)
            .unwrap()
            .record;
        assert_ne!(recreated.project_id, old_id);
        assert!(recreated.shell_network.is_default());
        assert!(
            registry
                .set_shell_network(
                    old_id,
                    "local",
                    ShellNetworkRole::WorkspaceWrite,
                    NetworkSwitches::HOST_ONLY,
                    0
                )
                .is_err()
        );

        // Delete and reuse alias for a different directory: new UUID, clean defaults.
        registry
            .set_sandbox_state("app", ProjectShellState::Ready)
            .unwrap();
        registry
            .set_shell_network(
                recreated.project_id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                0,
            )
            .unwrap();
        registry
            .set_sandbox_state("app", ProjectShellState::Disabled)
            .unwrap();
        registry.remove("app").unwrap();
        let reused = registry
            .add(&second_dir, Some("app"), false, &env)
            .unwrap()
            .record;
        assert_ne!(reused.project_id, recreated.project_id);
        assert!(reused.shell_network.is_default());
        assert!(
            registry
                .set_shell_network(
                    recreated.project_id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    0
                )
                .is_err()
        );
    }

    #[test]
    fn pc3_rejects_unknown_fields_corrupted_records_bad_format_and_unverified_combinations() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let file = data.join(REGISTRY_FILE);
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let id = ready_project(&mut registry, &tree, "app");
        let other_id = ready_project(&mut registry, &tree, "other");
        registry
            .change_client_access("app", "gateway", Some(WorkspaceMode::SandboxedExec))
            .unwrap();

        // All six deferred/unverified combinations are rejected on write.
        for switches in [
            NetworkMode::InternetOnly.switches(),
            NetworkMode::InternetAndHost.switches(),
            NetworkSwitches {
                egress_default: false,
                ingress_default: true,
                host_loopback: false,
            },
            NetworkSwitches {
                egress_default: false,
                ingress_default: true,
                host_loopback: true,
            },
            NetworkSwitches {
                egress_default: true,
                ingress_default: true,
                host_loopback: false,
            },
            NetworkSwitches {
                egress_default: true,
                ingress_default: true,
                host_loopback: true,
            },
        ] {
            assert!(
                registry
                    .set_shell_network(id, "local", ShellNetworkRole::ReadOnly, switches, 0)
                    .is_err(),
                "{switches:?}"
            );
        }
        assert!(registry.find_by_id(id).unwrap().shell_network.is_default());

        // Establish a valid baseline grant to mutate on disk.
        registry
            .set_shell_network(
                id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                0,
            )
            .unwrap();
        let baseline: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        drop(registry);

        let valid_grant = |client: &str, role: &str, version: u64, e: bool, i: bool, h: bool| {
            json!({
                "projectId": id,
                "client": client,
                "role": role,
                "switches": {
                    "egressDefault": e,
                    "ingressDefault": i,
                    "hostLoopback": h
                },
                "version": version
            })
        };

        let mut invalid_documents: Vec<(&str, Value)> = vec![
            ("null shellNetwork", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"] = Value::Null;
                d
            }),
            ("empty shellNetwork object", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"] = json!({});
                d
            }),
            ("formatVersion 0", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["formatVersion"] = json!(0);
                d
            }),
            ("formatVersion 2", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["formatVersion"] = json!(2);
                d
            }),
            ("unknown field on shellNetwork", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["proxy"] = json!("http://127.0.0.1:8080");
                d
            }),
            ("unknown alias field on grant", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"][0]["alias"] = json!("app");
                d
            }),
            ("unknown displayName field on grant", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"][0]["displayName"] = json!("仅访问本机");
                d
            }),
            ("unknown field on switches", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"][0]["switches"]["allow"] =
                    json!(["127.0.0.1"]);
                d
            }),
            ("missing switch field", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"][0]["switches"]
                    .as_object_mut()
                    .unwrap()
                    .remove("egressDefault");
                d
            }),
            ("non-boolean switch value", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"][0]["switches"]["hostLoopback"] =
                    json!(1);
                d
            }),
            ("disabled 000 stored as active grant", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"] =
                    json!([valid_grant("local", "read-only", 1, false, false, false)]);
                d
            }),
            ("invalid git role", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"][0]["role"] = json!("git");
                d
            }),
            ("invalid client id", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"][0]["client"] = json!("Local");
                d
            }),
            ("cross-project projectId mismatch", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"][0]["projectId"] = json!(other_id);
                d
            }),
            ("policy version 0 with active grant", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["version"] = json!(0);
                d
            }),
            ("grant version 0", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"][0]["version"] = json!(0);
                d
            }),
            ("grant version exceeds policy version", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"][0]["version"] = json!(2);
                d
            }),
            ("duplicate grant version", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["version"] = json!(2);
                d["projects"][0]["shellNetwork"]["grants"] = json!([
                    valid_grant("local", "read-only", 1, false, false, true),
                    valid_grant("local", "workspace-write", 1, false, false, true)
                ]);
                d
            }),
            ("duplicate client and role", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["version"] = json!(2);
                d["projects"][0]["shellNetwork"]["grants"] = json!([
                    valid_grant("local", "read-only", 1, false, false, true),
                    valid_grant("local", "read-only", 2, false, false, true)
                ]);
                d
            }),
            ("non-canonical grant order", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["version"] = json!(2);
                d["projects"][0]["shellNetwork"]["grants"] = json!([
                    valid_grant("local", "read-only", 1, false, false, true),
                    valid_grant("gateway", "read-only", 2, false, false, true)
                ]);
                d
            }),
            ("grant for client without sandboxed-exec", {
                let mut d = baseline.clone();
                d["projects"][0]["clientAccess"]["local"] = json!("edit");
                d
            }),
            ("grant for absent client", {
                let mut d = baseline.clone();
                d["projects"][0]["shellNetwork"]["grants"] =
                    json!([valid_grant("gemini", "read-only", 1, false, false, true)]);
                d
            }),
            ("grant when shell is disabled", {
                let mut d = baseline.clone();
                d["projects"][0]["shellState"] = json!("disabled");
                d
            }),
            ("grant when shell is pending", {
                let mut d = baseline.clone();
                d["projects"][0]["shellState"] = json!("pending");
                d
            }),
            ("grant when shell is quarantined", {
                let mut d = baseline.clone();
                d["projects"][0]["shellState"] = json!("quarantined");
                d
            }),
        ];

        for (label, e, i, h) in [
            ("unverified 010", false, true, false),
            ("unverified 011", false, true, true),
            ("unverified 100", true, false, false),
            ("unverified 101", true, false, true),
            ("unverified 110", true, true, false),
            ("unverified 111", true, true, true),
        ] {
            let mut d = baseline.clone();
            d["projects"][0]["shellNetwork"]["grants"] =
                json!([valid_grant("local", "read-only", 1, e, i, h)]);
            invalid_documents.push((label, d));
        }

        for (label, doc) in invalid_documents {
            fs::write(&file, serde_json::to_vec(&doc).unwrap()).unwrap();
            assert!(
                ProjectRegistrySnapshot::load(&data).is_err(),
                "snapshot unexpectedly accepted: {label}"
            );
            assert!(
                ProjectRegistry::open(&data).is_err(),
                "registry unexpectedly accepted: {label}"
            );
        }

        // Truncated/corrupted JSON fails closed.
        fs::write(&file, b"{\"formatVersion\":2,\"projects\":[").unwrap();
        assert!(ProjectRegistrySnapshot::load(&data).is_err());
        assert!(ProjectRegistry::open(&data).is_err());

        // Restore valid baseline and verify execution-authorization gating.
        fs::write(&file, serde_json::to_vec(&baseline).unwrap()).unwrap();
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let project = registry.find_by_id(id).unwrap();
        let check = ShellNetworkAuthorizationCheck {
            project_id: id,
            client: "local",
            client_max_access: WorkspaceMode::SandboxedExec,
            role: ShellNetworkRole::ReadOnly,
            requested_switches: NetworkSwitches::HOST_ONLY,
            expected_grant_version: 1,
        };
        // An empty verified set rejects even a stored 001 grant.
        assert!(project.authorize_shell_network(check, &[]).is_err());
        // With the PC2-verified set, only an exact project/client/role/switch/version matches.
        let verified = VERIFIED_EXECUTION_NETWORK_COMBINATIONS;
        let authorized = project.authorize_shell_network(check, verified).unwrap();
        assert_eq!(authorized.version(), 1);
        let other = registry
            .shell_network_state(other_id, check.client, check.role)
            .unwrap();
        assert_eq!(other.project_id, other_id);
        assert_eq!(other.switches, NetworkSwitches::DISABLED);
        for wrong in [
            ShellNetworkAuthorizationCheck {
                project_id: other_id,
                ..check
            },
            ShellNetworkAuthorizationCheck {
                client: "gateway",
                ..check
            },
            ShellNetworkAuthorizationCheck {
                client_max_access: WorkspaceMode::Edit,
                ..check
            },
            ShellNetworkAuthorizationCheck {
                role: ShellNetworkRole::WorkspaceWrite,
                ..check
            },
            ShellNetworkAuthorizationCheck {
                requested_switches: NetworkSwitches::DISABLED,
                ..check
            },
            ShellNetworkAuthorizationCheck {
                requested_switches: NetworkMode::InternetAndHost.switches(),
                ..check
            },
            ShellNetworkAuthorizationCheck {
                expected_grant_version: 0,
                ..check
            },
            ShellNetworkAuthorizationCheck {
                expected_grant_version: 2,
                ..check
            },
        ] {
            assert!(
                project.authorize_shell_network(wrong, verified).is_err(),
                "{wrong:?}"
            );
        }
        registry
            .revoke_shell_network(id, check.client, check.role, 1)
            .unwrap();
        let revoked = registry.find_by_id(id).unwrap();
        assert!(revoked.authorize_shell_network(check, verified).is_err());
    }

    #[test]
    fn pc3_active_lease_blocks_grant_and_revocation_until_released() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let file = data.join(REGISTRY_FILE);
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let id = ready_project(&mut registry, &tree, "app");

        // Active lease blocks granting.
        let lease = acquire_project_lease(&data, id).unwrap();
        let before_bytes = fs::read(&file).unwrap();
        let before_gen = registry.generation();
        assert!(
            registry
                .set_shell_network(
                    id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    0
                )
                .is_err()
        );
        assert_eq!(registry.generation(), before_gen);
        assert_eq!(fs::read(&file).unwrap(), before_bytes);
        assert!(registry.find_by_id(id).unwrap().shell_network.is_default());
        drop(lease);

        registry
            .set_shell_network(
                id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                0,
            )
            .unwrap();

        // Active lease blocks revocation and preserves existing authorization until released.
        let lease = acquire_project_lease(&data, id).unwrap();
        let granted_bytes = fs::read(&file).unwrap();
        let granted_gen = registry.generation();
        assert!(
            registry
                .revoke_shell_network(id, "local", ShellNetworkRole::ReadOnly, 1)
                .is_err()
        );
        assert_eq!(registry.generation(), granted_gen);
        assert_eq!(fs::read(&file).unwrap(), granted_bytes);
        assert_eq!(
            registry
                .shell_network_state(id, "local", ShellNetworkRole::ReadOnly)
                .unwrap()
                .grant_version,
            Some(1)
        );
        drop(lease);

        let revoked = registry
            .revoke_shell_network(id, "local", ShellNetworkRole::ReadOnly, 1)
            .unwrap();
        assert!(revoked.changed);
        assert_eq!(revoked.policy_version, 2);
        assert_eq!(revoked.switches, NetworkSwitches::DISABLED);
    }

    #[test]
    fn pc3_concurrent_modifications_serialize_and_reject_stale_versions() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let id = ready_project(&mut registry, &tree, "app");
        registry
            .change_client_access("app", "gateway", Some(WorkspaceMode::SandboxedExec))
            .unwrap();
        // Overlapping registry open fails cleanly while registry.lock is held.
        assert!(ProjectRegistry::open(&data).is_err());
        drop(registry);

        let barrier = Arc::new(Barrier::new(4));
        let targets = [
            ("local", ShellNetworkRole::ReadOnly),
            ("local", ShellNetworkRole::WorkspaceWrite),
            ("gateway", ShellNetworkRole::ReadOnly),
            ("gateway", ShellNetworkRole::WorkspaceWrite),
        ];
        let handles: Vec<_> = targets
            .into_iter()
            .map(|(client, role)| {
                let data = data.clone();
                let barrier = barrier.clone();
                thread::spawn(move || {
                    barrier.wait();
                    let mut registry = ProjectRegistry::open(&data)?;
                    registry.set_shell_network(id, client, role, NetworkSwitches::HOST_ONLY, 0)
                })
            })
            .collect();
        let mut successes = 0usize;
        for handle in handles {
            if let Ok(change) = handle.join().unwrap() {
                assert!(change.changed);
                assert_eq!(change.policy_version, 1);
                assert_eq!(change.grant_version, Some(1));
                successes += 1;
            }
        }
        assert_eq!(
            successes, 1,
            "exactly one concurrent updater may advance version 0 -> 1"
        );
        let reopened = ProjectRegistry::open(&data).unwrap();
        let record = reopened.find_by_id(id).unwrap();
        assert_eq!(record.shell_network.policy_version(), 1);
        assert_eq!(record.shell_network.grants().len(), 1);
    }

    #[test]
    fn pc3_write_failures_preserve_state_and_recover_cleanly() {
        let tree = TestTree::new();
        let data = tree.data_root();
        let file = data.join(REGISTRY_FILE);
        let temporary = data.join(".registry.json.tmp");
        let journal = data.join(BROKER_OPERATION_FILE);
        let mut registry = ProjectRegistry::open(&data).unwrap();
        let id = ready_project(&mut registry, &tree, "app");

        // Interrupted temporary file blocks granting and preserves disk and memory state.
        let before = fs::read(&file).unwrap();
        let before_gen = registry.generation();
        fs::write(&temporary, b"{").unwrap();
        assert!(
            registry
                .set_shell_network(
                    id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    0
                )
                .is_err()
        );
        assert_eq!(fs::read(&temporary).unwrap(), b"{");
        assert_eq!(fs::read(&file).unwrap(), before);
        assert_eq!(registry.generation(), before_gen);
        assert!(registry.find_by_id(id).unwrap().shell_network.is_default());

        // Removing the stale temp file restores normal writes.
        fs::remove_file(&temporary).unwrap();
        registry
            .set_shell_network(
                id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                0,
            )
            .unwrap();

        // Pending broker journal blocks both revocation and idempotent calls.
        let granted = fs::read(&file).unwrap();
        let granted_gen = registry.generation();
        fs::write(&journal, b"pending").unwrap();
        assert!(
            registry
                .revoke_shell_network(id, "local", ShellNetworkRole::ReadOnly, 1)
                .is_err()
        );
        assert!(
            registry
                .set_shell_network(
                    id,
                    "local",
                    ShellNetworkRole::ReadOnly,
                    NetworkSwitches::HOST_ONLY,
                    1
                )
                .is_err()
        );
        assert_eq!(fs::read(&file).unwrap(), granted);
        assert_eq!(registry.generation(), granted_gen);
        fs::remove_file(&journal).unwrap();

        // Temporary file conflict also blocks revocation cleanly, then recovers.
        fs::write(&temporary, b"partial").unwrap();
        assert!(
            registry
                .revoke_shell_network(id, "local", ShellNetworkRole::ReadOnly, 1)
                .is_err()
        );
        assert_eq!(fs::read(&file).unwrap(), granted);
        assert_eq!(
            registry
                .shell_network_state(id, "local", ShellNetworkRole::ReadOnly)
                .unwrap()
                .grant_version,
            Some(1)
        );
        fs::remove_file(&temporary).unwrap();

        let revoked = registry
            .revoke_shell_network(id, "local", ShellNetworkRole::ReadOnly, 1)
            .unwrap();
        assert!(revoked.changed);
        assert_eq!(revoked.policy_version, 2);
        drop(registry);

        let reopened = ProjectRegistry::open(&data).unwrap();
        assert_eq!(
            reopened
                .shell_network_state(id, "local", ShellNetworkRole::ReadOnly)
                .unwrap(),
            ShellNetworkSlotState {
                project_id: id,
                role: ShellNetworkRole::ReadOnly,
                switches: NetworkSwitches::DISABLED,
                grant_version: None,
                policy_version: 2,
            }
        );
    }

    #[test]
    fn pc5_grant_reference_format_and_strict_parsing() {
        let project_id = Uuid::new_v4();
        let grant = ShellNetworkGrant {
            project_id,
            client: "local".to_owned(),
            role: StoredShellRole::ReadOnly,
            switches: StoredNetworkSwitches::from(NetworkSwitches::HOST_ONLY),
            version: 7,
        };
        let reference = format_shell_network_grant_reference(&grant).expect("valid reference");
        assert_eq!(
            reference,
            format!("sn1:{project_id}:local:read-only:host-only:v7")
        );
        let parsed =
            parse_shell_network_grant_reference(&reference, WorkspaceMode::SandboxedExec).unwrap();
        assert_eq!(parsed.project_id, project_id);
        assert_eq!(parsed.client, "local");
        assert_eq!(parsed.role, ShellNetworkRole::ReadOnly);
        assert_eq!(parsed.switches, NetworkSwitches::HOST_ONLY);
        assert_eq!(parsed.grant_version, 7);

        let upper_id = project_id.to_string().to_uppercase();
        for invalid in [
            "".to_owned(),
            "host-only".to_owned(),
            "001".to_owned(),
            "custom".to_owned(),
            "none".to_owned(),
            format!("sn2:{project_id}:local:read-only:host-only:v1"),
            format!("sn1:{upper_id}:local:read-only:host-only:v1"),
            format!("sn1:{project_id}:LOCAL:read-only:host-only:v1"),
            format!("sn1:{project_id}:local:git:host-only:v1"),
            format!("sn1:{project_id}:local:read-only:internet-only:v1"),
            format!("sn1:{project_id}:local:read-only:custom:v1"),
            format!("sn1:{project_id}:local:read-only:host-only:v0"),
            format!("sn1:{project_id}:local:read-only:host-only:v01"),
            format!("sn1:{project_id}:local:read-only:host-only:1"),
            format!("sn1:{project_id}:local:read-only:host-only:v1:extra"),
        ] {
            assert!(
                parse_shell_network_grant_reference(&invalid, WorkspaceMode::SandboxedExec)
                    .is_err(),
                "must reject invalid grant reference: {invalid}"
            );
        }
    }
}
