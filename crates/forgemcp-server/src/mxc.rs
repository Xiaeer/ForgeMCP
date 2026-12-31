//! Local, user-selected project policy. The helper is a sibling binary,
//! never resolved through PATH or the registered project's working tree.
use crate::project_registry::{
    ProjectRecord, ProjectRegistry, ProjectRegistrySnapshot, ProjectShellState, ToolEnvironment,
    acquire_project_lease, paths_overlap,
};
use crate::root_authorization::authorize_real_directory;
use anyhow::{Context, Result, bail};
use forgemcp_runner::{
    IsolatedRunner, MxcRunner, MxcRunnerConfiguration, NativeShellAccess, RunnerLimits,
    ShellRequest,
};
use forgemcp_workspace::SafeFs;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(crate) fn runtime_compatible_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let rendered = path.to_string_lossy();
        if let Some(value) = rendered.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{value}"));
        }
        PathBuf::from(rendered.strip_prefix(r"\\?\").unwrap_or(&rendered))
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// A cold project has no helper result yet. Respect the same product-wide
/// exclusions as the launcher without starting a sandbox for a capability query.
pub(crate) fn controlled_git_available(project: &ProjectRecord) -> bool {
    project.git_available
        && (!cfg!(windows)
            || forgemcp_platform::windows_git_executable(
                &forgemcp_platform::windows_program_roots(),
                |root| {
                    !project
                        .excluded_tool_roots
                        .iter()
                        .any(|blocked| crate::project_registry::paths_overlap(root, blocked))
                },
            )
            .is_some())
}

// Neither the project nor its build setup supplies a scratch path. Normally
// dropping the UUID component is enough. A custom registry can itself be
// very deep, so also consider a reserved directory in the user's local Temp.
fn short_shell_parent(data_root: &Path, local: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    if !matches!(local.components().next(), Some(std::path::Component::Prefix(p))
        if matches!(p.kind(), std::path::Prefix::Disk(_)))
    {
        return None;
    }
    let candidate = local.join(crate::config::SHELL_TEMP);
    let temp = candidate.parent()?;
    if !local.is_absolute()
        || candidate.to_str()?.encode_utf16().count() >= data_root.to_str()?.encode_utf16().count()
        || paths_overlap(&candidate, data_root)
    {
        return None;
    }
    // Older registries may predate the reservation. Never use a location
    // already accessible to a project, including through a manual tool grant.
    let snapshot = ProjectRegistrySnapshot::load(data_root).ok()?;
    if snapshot.projects().iter().any(|project| {
        paths_overlap(&candidate, &project.project_root)
            || project
                .tool_roots
                .iter()
                .chain(&project.excluded_tool_roots)
                .any(|root| paths_overlap(&candidate, root))
    }) {
        return None;
    }
    authorize_real_directory(temp, "Local temporary directory").ok()?;
    match fs::create_dir(&candidate) {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(_) => return None,
    }
    let canonical = authorize_real_directory(&candidate, "Shell scratch parent").ok()?;
    Some(runtime_compatible_path(&canonical))
}

// Only active built-ins receive their selected tool data. Inactive choices stay
// in the registry; custom scripts and legacy projects receive no binding map.
fn active_tool_bindings(record: &ProjectRecord) -> Result<Option<String>> {
    let Some(ids) = record
        .tool_environment
        .as_ref()
        .and_then(ToolEnvironment::active_ids)
    else {
        return Ok(None);
    };
    let mut selected = std::collections::BTreeMap::new();
    let mut definitions = std::collections::BTreeMap::new();
    for id in ids.split(',') {
        if let Some(bindings) = record.environment_bindings.get(id) {
            let mut bindings = bindings.clone();
            for binding in bindings.values_mut() {
                if let Some(path) = &mut binding.path {
                    *path = runtime_compatible_path(path);
                }
            }
            selected.insert(id, bindings);
            definitions.insert(
                id,
                crate::project_registry::environments::binding_definition(id)?,
            );
        }
    }
    if selected.is_empty() {
        return Ok(None);
    }
    let json = serde_json::to_string(&serde_json::json!({
        "bindings": selected,
        "definitions": definitions,
    }))?;
    if json.len() > forgemcp_protocol::tool_setup::MAX_BINDINGS_BYTES {
        bail!("Selected build environment data exceeds its size limit.");
    }
    Ok(Some(json))
}

pub(crate) fn configuration(
    data_root: &Path,
    record: &ProjectRecord,
    helper_path: &Path,
) -> Result<MxcRunnerConfiguration> {
    if !cfg!(windows) {
        bail!("MXC execution requires Windows.");
    }
    if forgemcp_platform::is_process_elevated()? {
        bail!("Run ForgeMCP as a standard user.");
    }
    let mut helper = forgemcp_platform::open_read_no_follow(helper_path)
        .context("MXC helper missing. Reinstall the ForgeMCP package.")?;
    let mut digest = Sha256::new();
    std::io::copy(&mut helper, &mut digest)?;
    let registry = runtime_compatible_path(data_root);
    let shell_scratch_parent = std::env::var_os("LOCALAPPDATA")
        .and_then(|local| short_shell_parent(&registry, Path::new(&local)))
        .unwrap_or(registry);
    Ok(MxcRunnerConfiguration {
        helper_path: helper_path.to_path_buf(),
        helper_sha256: format!("{:x}", digest.finalize()),
        project_root: runtime_compatible_path(&record.project_root),
        project_device: record.root_identity.device,
        project_file: record.root_identity.file,
        private_root: runtime_compatible_path(&data_root.join(record.project_id.to_string())),
        shell_scratch_parent,
        tool_setup: record
            .tool_environment
            .as_ref()
            .map(|env| env.setup())
            .transpose()?
            .flatten(),
        tool_bindings: active_tool_bindings(record)?,
        tool_roots: {
            let project = record.clone();
            let data_root = data_root.to_owned();
            Arc::new(move || crate::tool_discovery::read_roots(&data_root, &project))
        },
        excluded_tool_roots: record
            .excluded_tool_roots
            .iter()
            .map(|root| runtime_compatible_path(root))
            .collect(),
        git_available: controlled_git_available(record),
        network: "none".into(),
        limits: RunnerLimits { workspace_bytes: 0 },
        revision_salt: format!("{:x}", Sha256::digest(serde_json::to_vec(record)?)),
    })
}

/// Exercise the installed helper and PowerShell, without opening a user's
/// registry, running project code, or requiring a configured project.
pub async fn doctor() -> Result<()> {
    let root = std::env::temp_dir().join(format!("forgemcp-doctor-{}", Uuid::new_v4()));
    fs::create_dir(&root)?;
    let result = check_temporary_project(&root).await;
    let cleanup = fs::remove_dir_all(&root);
    result?;
    cleanup?;
    println!(
        "{}",
        serde_json::json!({"ready":true,"version":env!("CARGO_PKG_VERSION"),"backend":"mxc-process-v1","network":"none"})
    );
    Ok(())
}

async fn check_temporary_project(root: &Path) -> Result<()> {
    let project = root.join("project");
    fs::create_dir(&project)?;
    let registry_dir = root.join("registry");
    let mut registry = ProjectRegistry::open(&registry_dir)?;
    let record = registry
        .add(&project, Some("check"), true, &std::env::vars().collect())?
        .record;
    let _lease = acquire_project_lease(&registry_dir, record.project_id)?;
    check_runner(&registry_dir, &record).await
}

fn open_runner(data_root: &Path, record: &ProjectRecord) -> Result<MxcRunner> {
    let helper = std::env::current_exe()?.with_file_name("forgemcp-native-sandbox.exe");
    let runner = MxcRunner::open(
        configuration(data_root, record, &helper)?,
        Arc::new(Semaphore::new(1)),
    )?;
    Ok(runner)
}

async fn check_runner(data_root: &Path, record: &ProjectRecord) -> Result<()> {
    open_runner(data_root, record)?
        .verify_available(CancellationToken::new())
        .await?;
    Ok(())
}

// One read-only query, even with thousands of programs. Never interpolate
// host filenames into a command or assume that the host's PATH works here.
// Group by the actual isolated PATH in search order to keep the result below
// the runner's frame limit. The budget allows for JSON's six-character escapes.
const TOOL_INVENTORY: &str = r#"
$folders = [ordered]@{}
$remaining = 150000
$partial = $false
foreach ($folder in $env:PATH.Split(';')) {
    if (!$folder) { continue }
    $key = [IO.Path]::GetFullPath($folder).TrimEnd('\')
    if ($folders.Contains($key)) { continue }
    $remaining -= $key.Length + 32
    if ($remaining -lt 0) { $partial = $true; break }
    $folders[$key] = [Collections.Generic.List[string]]::new()
}
foreach ($app in (Get-Command -Name '*' -CommandType Application -All -ErrorAction SilentlyContinue)) {
    $path = $app.Source
    if (!$path -or $path -notmatch '\.(exe|cmd|bat|com)$') { continue }
    $dir = [IO.Path]::GetDirectoryName($path)
    if (!$folders.Contains($dir)) { continue }
    $name = [IO.Path]::GetFileName($path)
    $remaining -= $name.Length + 4
    if ($remaining -lt 0) { $partial = $true; break }
    $folders[$dir].Add($name)
}
$inventory = foreach ($folder in $folders.Keys) {
    if ($folders[$folder].Count) {
        [ordered]@{ dir=$folder; names=$folders[$folder].ToArray() }
    }
}
[ordered]@{ shellVersion=$PSVersionTable.PSVersion.ToString(); inventory=@($inventory); partial=$partial } |
    ConvertTo-Json -Depth 4 -Compress
"#;

// No dynamic PowerShell fragments. Even filenames with Unicode quotes
// travel as data, not PowerShell syntax. Only an explicit, path-bound probe
// can launch an application, never an ordinary discovery request.
const TOOL_CHECK: &str = r#"
$query = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('QUERY_BASE64')) | ConvertFrom-Json
$tools = foreach ($name in $query.names) {
    $applications = @(Get-Command -Name $name -CommandType Application -ErrorAction SilentlyContinue)
    $path = if ($applications.Count) { $applications[0].Source } else { $null }
    $entry = [ordered]@{ name=$name; path=$path }
    if ($query.probe) {
        if (!$path -or ![String]::Equals($path,$query.probe,[StringComparison]::OrdinalIgnoreCase)) {
            $entry['status'] = 'changed'
        } else {
            try {
                $global:LASTEXITCODE = $null
                # On Windows PowerShell, native stderr can stop a pipeline.
                # Drain the pipe even after the excerpt is complete.
                $previousPreference = $ErrorActionPreference
                try {
                    $ErrorActionPreference = 'Continue'
                    # One lookahead line distinguishes a full excerpt from a short reply.
                    $messages = @(& $path --version 2>&1 | Select-Object -First 9 -Wait)
                } finally {
                    $ErrorActionPreference = $previousPreference
                }
                $entry['exitCode'] = $LASTEXITCODE
                $entry['status'] = if ($LASTEXITCODE -eq 0) { 'passed' } elseif ($null -eq $LASTEXITCODE) { 'start-failed' } else { 'nonzero' }
                $text = (($messages | Select-Object -First 8) -join [char]10).Trim()
                $end = [Math]::Min(320,$text.Length)
                if ($end -gt 0 -and [char]::IsHighSurrogate($text[$end-1])) { $end-- }
                $entry['output'] = $text.Substring(0,$end)
                $entry['outputTruncated'] = ($messages.Count -gt 8 -or $text.Length -gt $end)
            } catch {
                $entry['status'] = 'start-failed'
            }
            $global:LASTEXITCODE = 0
        }
    }
    $entry
}
[ordered]@{ shellVersion=$PSVersionTable.PSVersion.ToString(); tools=@($tools) } |
    ConvertTo-Json -Depth 4 -Compress
"#;

fn discovery_command(name: Option<&str>, probe: Option<&str>) -> Result<String> {
    use base64::Engine;
    let Some(name) = name else {
        if probe.is_some() {
            bail!("A version probe requires an application name.");
        }
        return Ok(TOOL_INVENTORY.to_owned());
    };
    let names = crate::tool_discovery::names(name)?;
    if let Some(path) = probe {
        let expected = Path::new(path);
        if names.len() != 1
            || !names[0].to_ascii_lowercase().ends_with(".exe")
            || !expected.is_absolute()
            || path.len() > 32768
            || !expected
                .file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case(&names[0]))
        {
            bail!(
                "A version probe requires the exact discovered application name and absolute EXE path."
            );
        }
    }
    let query = serde_json::to_vec(&serde_json::json!({"names":names,"probe":probe}))?;
    Ok(TOOL_CHECK.replace(
        "QUERY_BASE64",
        &base64::engine::general_purpose::STANDARD.encode(query),
    ))
}

pub(crate) async fn check_tools(
    registry: &ProjectRegistry,
    alias: &str,
    name: Option<&str>,
    probe: Option<&str>,
    include: &[String],
) -> Result<()> {
    let script = discovery_command(name, probe)?;
    let project = registry.find(alias)?;
    if project.shell_state != ProjectShellState::Ready {
        bail!("Enable Shell for this project before checking tools.");
    }
    let _lease = registry.lease_for_update(project.project_id)?;
    let workspace = Arc::new(SafeFs::open(&project.project_root)?);
    if workspace.root_identity() != (project.root_identity.device, project.root_identity.file) {
        bail!("Project root identity changed after registration.");
    }
    let runner = open_runner(registry.data_root(), project)?;
    let command = runner
        .execute_shell(
            workspace,
            ShellRequest {
                command: script,
                cwd: ".".to_owned(),
                access: NativeShellAccess::ReadOnly,
                timeout_seconds: 20,
                network: None,
            },
            CancellationToken::new(),
        )
        .await?
        .result;
    if command.exit_code != Some(0) || command.truncated || command.timed_out {
        bail!("MXC tool discovery failed. {}", command.stderr);
    }
    let mut report: serde_json::Value = serde_json::from_str(&command.stdout)
        .context("MXC tool discovery returned invalid JSON")?;
    if probe.is_none() {
        crate::tool_discovery::describe(&mut report, registry, project, name.is_none(), include)?;
    }
    println!("{report}");
    Ok(())
}

/// The registry is exclusively locked for this transaction. Take a lease too:
/// no grant may change under a running project. Persist Pending *first* so a
/// crash or failed check cannot leave an unchecked project ready to execute.
pub(crate) async fn change_shell(
    registry: &mut ProjectRegistry,
    alias: &str,
    enable: bool,
) -> Result<ProjectRecord> {
    let project = registry.find(alias)?;
    let _lease = registry.lease_for_update(project.project_id)?;
    if !enable {
        return registry.set_sandbox_state(alias, ProjectShellState::Disabled);
    }
    let pending = registry.set_sandbox_state(alias, ProjectShellState::Pending)?;
    if let Err(error) = check_runner(registry.data_root(), &pending).await {
        registry.set_sandbox_state(alias, ProjectShellState::Quarantined)?;
        return Err(
            error.context("Shell verification failed. Project registered for file tools only.")
        );
    }
    registry.set_sandbox_state(alias, ProjectShellState::Ready)
}

#[cfg(test)]
mod scratch_tests {
    use super::*;

    #[test]
    fn binding_data_includes_only_active_built_ins_and_catalog_dependencies() {
        use crate::project_registry::{ProjectRootIdentity, ToolBinding};
        use std::collections::BTreeMap;

        let chosen_path = PathBuf::from("C:/synthetic/JBR '25 [tool]");
        let mut record = ProjectRecord {
            project_id: Uuid::nil(),
            alias: "synthetic".into(),
            project_root: PathBuf::new(),
            root_identity: ProjectRootIdentity { device: 0, file: 0 },
            state_root: PathBuf::new(),
            git_available: false,
            tool_roots: Vec::new(),
            tool_environment: Some(ToolEnvironment::BuiltIn("android-gradle,node-npm".into())),
            environment_bindings: BTreeMap::from([
                (
                    "android-gradle".into(),
                    BTreeMap::from([(
                        "jdk".into(),
                        ToolBinding {
                            path: Some(chosen_path.clone()),
                            version: Some("25.0.1".into()),
                        },
                    )]),
                ),
                (
                    "go".into(),
                    BTreeMap::from([(
                        "goroot".into(),
                        ToolBinding {
                            path: Some(PathBuf::from("C:/synthetic/Go")),
                            version: None,
                        },
                    )]),
                ),
            ]),
            excluded_tool_roots: Vec::new(),
            auto_user_tools: false,
            client_access: BTreeMap::new(),
            shell_network: Default::default(),
            shell_state: ProjectShellState::Ready,
        };
        let payload = active_tool_bindings(&record).unwrap().unwrap();
        let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(
            value["bindings"]["android-gradle"]["jdk"]["path"],
            serde_json::to_value(runtime_compatible_path(&chosen_path)).unwrap()
        );
        assert!(value["bindings"].get("go").is_none());
        assert!(value["definitions"].get("node-npm").is_none());
        assert_eq!(
            value["definitions"]["android-gradle"]["jdk"]["markers"][0],
            r"bin\java.exe"
        );

        record.tool_environment = Some(ToolEnvironment::BuiltIn("node-npm".into()));
        assert!(active_tool_bindings(&record).unwrap().is_none());
        record.tool_environment = Some(ToolEnvironment::PowerShell("Write-Output 1".into()));
        assert!(active_tool_bindings(&record).unwrap().is_none());
        for (mode, active) in [("append", true), ("exclusive", false), ("off", true)] {
            record.tool_environment = Some(
                serde_json::from_value(serde_json::json!({
                    "custom":{"ids":"android-gradle","mode":mode,"script":"Write-Output 1"}
                }))
                .unwrap(),
            );
            assert_eq!(active_tool_bindings(&record).unwrap().is_some(), active);
        }
    }

    #[test]
    fn only_a_shorter_separate_local_temp_is_eligible() {
        let lab = std::env::temp_dir().join(format!("forge-scratch-{}", Uuid::new_v4()));
        fs::create_dir(&lab).unwrap();
        let lab = runtime_compatible_path(&fs::canonicalize(lab).unwrap());
        let local = lab.join("user");
        let data = lab.join("long-private-registry-directory");
        let temp = local.join("Temp");
        let reserved = local.join(crate::config::SHELL_TEMP);
        fs::create_dir(&data).unwrap();
        assert!(short_shell_parent(&data, &local).is_none());
        fs::create_dir_all(&temp).unwrap();
        assert!(short_shell_parent(&lab.join("db"), &local).is_none());
        assert!(short_shell_parent(&reserved.join("registry"), &local).is_none());
        assert!(!reserved.exists());
        fs::write(&reserved, "occupied").unwrap();
        assert!(short_shell_parent(&data, &local).is_none());
        assert_eq!(fs::read_to_string(&reserved).unwrap(), "occupied");
        fs::remove_file(&reserved).unwrap();
        for _ in 0..2 {
            assert_eq!(short_shell_parent(&data, &local).unwrap(), reserved);
        }
        fs::remove_dir_all(lab).unwrap();
    }

    #[test]
    fn existing_project_covering_the_candidate_keeps_its_files_private() {
        let lab = std::env::temp_dir().join(format!("forge-scratch-{}", Uuid::new_v4()));
        fs::create_dir(&lab).unwrap();
        let lab = runtime_compatible_path(&fs::canonicalize(lab).unwrap());
        let local = lab.join("user");
        let data = lab.join("long-private-registry-directory");
        let temp = local.join("Temp");
        fs::create_dir_all(&temp).unwrap();
        ProjectRegistry::open(&data)
            .unwrap()
            .add(&temp, Some("prior"), false, &Default::default())
            .unwrap();
        assert!(short_shell_parent(&data, &local).is_none());
        assert!(!local.join(crate::config::SHELL_TEMP).exists());
        fs::remove_dir_all(lab).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn pc3_stored_network_grant_keeps_formal_mxc_configuration_offline() {
        use forgemcp_protocol::shell_network::{NetworkSwitches, ShellNetworkRole};

        let lab = std::env::temp_dir().join(format!("forge-pc3-mxc-{}", Uuid::new_v4()));
        let project_root = lab.join("project");
        let data_root = lab.join("registry");
        let helper = lab.join("forgemcp-native-sandbox.exe");
        fs::create_dir_all(&project_root).unwrap();
        fs::write(&helper, b"synthetic-helper").unwrap();
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        let id = registry
            .add(&project_root, Some("app"), false, &Default::default())
            .unwrap()
            .record
            .project_id;
        registry
            .set_sandbox_state("app", ProjectShellState::Ready)
            .unwrap();
        registry
            .set_shell_network(
                id,
                "local",
                ShellNetworkRole::ReadOnly,
                NetworkSwitches::HOST_ONLY,
                0,
            )
            .unwrap();
        let record = registry.find_by_id(id).unwrap().clone();
        drop(registry);
        let config = configuration(&data_root, &record, &helper).unwrap();
        assert_eq!(config.network, "none");
        fs::remove_dir_all(lab).unwrap();
    }
}
