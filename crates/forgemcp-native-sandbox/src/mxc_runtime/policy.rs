//! Translate a local project grant into one typed MXC request. No policy
//! values, user environment or extra host paths come from the model.
use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Launch {
    project_root: Boundary,
    project_storage: PathBuf,
    scratch_root: PathBuf,
    tool_roots: Vec<PathBuf>,
    excluded_tool_roots: Vec<PathBuf>,
    request: Request,
}

pub(super) struct RuntimeConfig {
    pub(super) project_root: Boundary,
    pub(super) scratch_root: PathBuf,
    pub(super) git_metadata: GitBoundary,
    pub(super) shell: Tool,
    pub(super) git: Option<Tool>,
    tool_home: Option<PathBuf>,
    tool_roots: Vec<PathBuf>,
    read_roots: Vec<PathBuf>,
    path: Vec<PathBuf>,
    compiler_environment: BTreeMap<String, Vec<PathBuf>>,
    _locks: Vec<File>,
}

fn pin_directory(path: &Path) -> Result<File, String> {
    let file = open_directory_no_follow(path).map_err(|_| "MXC directory is unavailable")?;
    let inspected = file_inspection(&file).map_err(|_| "MXC cannot inspect directory")?;
    if !inspected.is_directory
        || inspected.identity.reparse_point
        || comparable(&fs::canonicalize(path).map_err(|_| "MXC path cannot be resolved")?)
            != comparable(path)
    {
        return Err("MXC requires a stable directory without redirects".into());
    }
    Ok(file)
}

fn inspect_git(root: &Path) -> Result<GitBoundary, String> {
    let path = root.join(".git");
    let kind = match fs::symlink_metadata(&path) {
        Ok(m) if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
            return Err("MXC refuses a redirected .git".into());
        }
        Ok(m) if m.is_dir() => GitMetadataKind::Directory,
        Ok(m) if m.is_file() => GitMetadataKind::IndirectionFile,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => GitMetadataKind::Missing,
        _ => return Err("MXC cannot inspect Git metadata".into()),
    };
    let identity = match kind {
        GitMetadataKind::Missing => None,
        _ => {
            let handle = if kind == GitMetadataKind::Directory {
                open_directory_no_follow(&path)
            } else {
                open_read_no_follow(&path)
            }
            .map_err(|_| "MXC cannot open Git metadata")?;
            let id = file_identity(&handle).map_err(|_| "MXC cannot verify Git metadata")?;
            Some(Identity {
                device: id.device,
                file: id.file,
            })
        }
    };
    Ok(GitBoundary {
        path,
        kind,
        identity,
    })
}

pub(super) fn validate_git_boundary(boundary: &GitBoundary) -> Result<(), String> {
    if let Some(identity) = &boundary.identity {
        return validate_boundary(
            &Boundary {
                path: boundary.path.clone(),
                identity: identity.clone(),
            },
            boundary.kind == GitMetadataKind::Directory,
        );
    }
    match fs::symlink_metadata(&boundary.path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => Err("Git metadata changed during MXC execution".into()),
    }
}

fn tool(path: PathBuf) -> Result<Tool, String> {
    let mut file = open_read_no_follow(&path).map_err(|_| "MXC cannot open launcher")?;
    let mut digest = Sha256::new();
    std::io::copy(&mut file, &mut digest).map_err(|_| "MXC cannot inspect launcher")?;
    Ok(Tool {
        path,
        sha256: hex::encode(digest.finalize()),
    })
}

// An entry in PATH is a search hint, never a recursive read grant on its
// own. Respect live system installation directories and local user grants.
fn system_tool_root(entry: &Path, programs: &[PathBuf]) -> Option<PathBuf> {
    for base in programs {
        if !is_at_or_below(entry, base) {
            continue;
        }
        let relative = entry.components().nth(base.components().count())?;
        if let Component::Normal(name) = relative {
            return Some(base.join(name));
        }
    }
    None
}

fn push_unique(entries: &mut Vec<PathBuf>, path: PathBuf) {
    if !entries.iter().any(|p| comparable(p) == comparable(&path)) {
        entries.push(path)
    }
}

// Visual Studio keeps link.exe and the Windows SDK out of the normal
// Windows PATH. Use the same discovery library as the Rust build tools,
// importing only existing tool, library, and include directories.
fn msvc_environment(
    programs: &[PathBuf],
    explicit: &[PathBuf],
    excluded: &[PathBuf],
) -> BTreeMap<String, Vec<PathBuf>> {
    let mut result = BTreeMap::new();
    let Some(linker) = find_msvc_tools::find_tool(std::env::consts::ARCH, "link.exe") else {
        return result;
    };
    for (name, value) in linker.env() {
        let Some(name) = name.to_str() else { continue };
        if !matches!(name, "LIB" | "INCLUDE" | "PATH") {
            continue;
        }
        let paths = std::env::split_paths(value)
            .filter(|entry| {
                entry.is_absolute()
                    && !excluded.iter().any(|root| paths_overlap(entry, root))
                    && !entry
                        .components()
                        .any(|part| matches!(part, Component::ParentDir))
                    && (system_tool_root(entry, programs).is_some_and(|product| {
                        !excluded.iter().any(|root| paths_overlap(&product, root))
                    }) || explicit.iter().any(|root| is_at_or_below(entry, root)))
                    && real_directory(entry)
            })
            .collect::<Vec<_>>();
        if !paths.is_empty() {
            result.insert(name.to_string(), paths);
        }
    }
    result
}

impl Request {
    // Validate before creating directories, locking tools or opening MXC.
    fn validate_shell_network(&self) -> Result<(), String> {
        let Self::Shell {
            access,
            shell_network: Some(network),
            ..
        } = self
        else {
            return Ok(());
        };
        network.validate_for_access(access).map_err(str::to_owned)
    }

    // Validate before creating directories or granting the private tool home.
    fn has_tool_setup(&self) -> Result<bool, String> {
        let Self::Shell {
            access,
            tool_setup,
            tool_bindings,
            ..
        } = self
        else {
            return Ok(false);
        };
        let Some(setup) = tool_setup else {
            if tool_bindings.is_some() {
                return Err("MXC bindings require active built-ins".into());
            }
            return Ok(false);
        };
        if access != "workspace-write" {
            return Err("Invalid MXC tool environment access".into());
        }
        setup.validate()?;
        if let Some(raw) = tool_bindings {
            if raw.len() > forgemcp_protocol::tool_setup::MAX_BINDINGS_BYTES || raw.contains('\0') {
                return Err("Invalid MXC tool binding data".into());
            }
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct BindingData {
                bindings: BTreeMap<String, serde_json::Map<String, Value>>,
                definitions: BTreeMap<String, serde_json::Map<String, Value>>,
            }
            let data: BindingData =
                serde_json::from_str(raw).map_err(|_| "Invalid MXC tool binding data")?;
            if data.bindings.is_empty()
                || data.bindings.keys().ne(data.definitions.keys())
                || data.bindings.keys().any(|id| !setup.ids().contains(id))
            {
                return Err("MXC tool binding data does not match active environments".into());
            }
        }
        Ok(true)
    }
}

impl RuntimeConfig {
    pub(super) fn prepare(launch: Launch) -> Result<(Self, Request), String> {
        let Launch {
            project_root,
            project_storage,
            scratch_root,
            tool_roots,
            excluded_tool_roots,
            request,
        } = launch;
        request.validate_shell_network()?;
        let has_setup = request.has_tool_setup()?;
        if !project_root.path.is_absolute()
            || !project_storage.is_absolute()
            || project_storage.parent().is_none()
            || paths_overlap(&project_root.path, &project_storage)
            || !scratch_root.is_absolute()
            || paths_overlap(&project_root.path, &scratch_root)
            || tool_roots.len() > MAX_TOOL_ROOTS
            || excluded_tool_roots.len() > MAX_TOOL_ROOTS
            || excluded_tool_roots.iter().any(|p| !p.is_absolute())
        {
            return Err("MXC local launch policy is invalid".into());
        }
        let mut locks = vec![
            pin_directory(&project_root.path)?,
            pin_directory(&scratch_root)?,
        ];
        validate_boundary(&project_root, true)?;
        let git_metadata = inspect_git(&project_root.path)?;
        links::validate_project_links(&project_root.path, &locks[0])?;
        let system =
            PathBuf::from(std::env::var_os("SystemRoot").ok_or("MXC SystemRoot unavailable")?);
        let programs = forgemcp_platform::windows_program_roots();
        let mut path = Vec::new();
        let mut roots = Vec::new();
        // A recursive read grant on an ancestor would also re-grant a
        // blocked child. Apply exclusions to every source of an optional root.
        let blocked = |root: &Path| excluded_tool_roots.iter().any(|p| paths_overlap(root, p));
        for root in tool_roots {
            if blocked(&root) {
                continue;
            }
            if !root.is_absolute()
                || root.parent().is_none()
                || paths_overlap(&root, &project_root.path)
                || paths_overlap(&root, &scratch_root)
            {
                return Err("MXC tool access overlaps protected storage".into());
            }
            // Uninstalling an optional application must not break Shell.
            if let Ok(lock) = pin_directory(&root) {
                locks.push(lock);
                push_unique(&mut roots, root);
            }
        }
        let explicit = roots.clone();
        let mut compiler_environment = if matches!(request, Request::Shell { .. }) {
            msvc_environment(&programs, &explicit, &excluded_tool_roots)
        } else {
            BTreeMap::new()
        };
        let mut candidates = forgemcp_platform::current_user_path()
            .ok()
            .map(|v| std::env::split_paths(&v).collect::<Vec<_>>())
            .unwrap_or_default();
        candidates.push(system.join("System32"));
        candidates.push(system.clone());
        candidates.extend(forgemcp_platform::windows_program_search_paths(&programs));
        for root in &explicit {
            candidates.push(root.clone());
            candidates.push(root.join("bin"));
            candidates.push(root.join("cmd"));
        }
        let mut compiler_paths = compiler_environment.remove("PATH").unwrap_or_default();
        for directory in compiler_environment
            .values()
            .flatten()
            .chain(&compiler_paths)
        {
            if let Ok(pin) = pin_directory(directory) {
                locks.push(pin);
                push_unique(&mut roots, directory.clone());
            }
        }
        compiler_paths.retain(|dir| roots.contains(dir));
        for directory in compiler_paths {
            push_unique(&mut path, directory);
        }
        for entry in candidates {
            if !entry.is_absolute()
                || entry
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
                || entry.to_string_lossy().contains([';', '"', '\r', '\n'])
            {
                continue;
            }
            let builtin = is_at_or_below(&entry, &system);
            let approved = explicit.iter().any(|p| is_at_or_below(&entry, p));
            let installed = system_tool_root(&entry, &programs);
            if !(builtin || approved || installed.is_some()) || !real_directory(&entry) {
                continue;
            }
            // An explicit nested installation (e.g. Android Studio\jbr)
            // must not introduce a recursive grant on its vendor directory.
            if let Some(root) = installed.filter(|_| !approved) {
                if blocked(&root)
                    || paths_overlap(&root, &project_root.path)
                    || paths_overlap(&root, &scratch_root)
                    || !real_directory(&root)
                {
                    continue;
                }
                if !roots.contains(&root) {
                    let Ok(lock) = pin_directory(&root) else {
                        continue;
                    };
                    locks.push(lock);
                    push_unique(&mut roots, root);
                }
            }
            if path.len() < MAX_PATH_ENTRIES {
                push_unique(&mut path, entry)
            }
        }
        // Require a pinned read grant for the whole installation. Blocking a
        // child also suppresses the recursive product grant, including
        // fallback launchers that would otherwise outlive their dependencies.
        let permitted = |root: &Path| roots.iter().any(|p| comparable(p) == comparable(root));
        let pwsh = programs
            .iter()
            .map(|p| p.join("PowerShell"))
            .filter(|product| permitted(product))
            .map(|product| product.join(r"7\pwsh.exe"))
            .find(|p| p.is_file())
            .unwrap_or_else(|| system.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));
        let shell = tool(pwsh)?;
        let git = forgemcp_platform::windows_git_executable(&programs, permitted)
            .and_then(|p| tool(p).ok());
        // Only a locally configured write shell gets persistent storage.
        // Never grant the parent containing history, leases or other scratch.
        let tool_home = if has_setup {
            // Per-call scratch can be outside the project UUID directory.
            // Only the controller's project storage owns persistent tool data.
            locks.push(pin_directory(&project_storage)?);
            let home = project_storage.join("tools");
            if paths_overlap(&home, &project_root.path)
                || paths_overlap(&home, &scratch_root)
                || roots.iter().any(|p| paths_overlap(p, &home))
            {
                return Err("MXC tool storage overlaps a protected directory".into());
            }
            match fs::create_dir(&home) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(_) => return Err("Cannot create private MXC tool storage".into()),
            }
            let pin = pin_directory(&home)?;
            links::validate_project_links(&home, &pin)?;
            locks.push(pin);
            Some(home)
        } else {
            None
        };
        Ok((
            Self {
                project_root,
                scratch_root,
                git_metadata,
                shell,
                git,
                tool_home,
                tool_roots: explicit,
                path,
                compiler_environment,
                read_roots: roots,
                _locks: locks,
            },
            request,
        ))
    }
}

pub(super) fn environment(
    config: &RuntimeConfig,
    extra: &HashMap<String, String>,
) -> Result<Vec<(String, String)>, String> {
    let scratch = &config.scratch_root;
    let mut values = BTreeMap::<String, String>::new();
    for (name, dirs) in &config.compiler_environment {
        if let Ok(joined) = std::env::join_paths(dirs) {
            values.insert(name.clone(), joined.to_string_lossy().into_owned());
        }
    }
    values.insert(
        "PATH".into(),
        std::env::join_paths(&config.path)
            .map_err(|_| "MXC cannot encode PATH")?
            .to_string_lossy()
            .into_owned(),
    );
    values.insert("PATHEXT".into(), ".COM;.EXE;.BAT;.CMD".into());
    if let Some(home) = &config.tool_home {
        values.insert("FORGEMCP_TOOL_HOME".into(), home.display().to_string());
        let roots =
            serde_json::to_string(&config.tool_roots).map_err(|_| "Invalid MXC tool roots")?;
        values.insert("FORGEMCP_TOOL_ROOTS".into(), roots);
    }
    for key in [
        "SystemRoot",
        "WINDIR",
        "ComSpec",
        "SystemDrive",
        "ProgramData",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "PROCESSOR_ARCHITECTURE",
        "NUMBER_OF_PROCESSORS",
    ] {
        if let Ok(value) = std::env::var(key) {
            values.insert(key.into(), value);
        }
    }
    let scratch = scratch
        .to_str()
        .ok_or("sandbox scratch root is not Unicode")?
        .to_owned();
    for key in [
        "HOME",
        "USERPROFILE",
        "TEMP",
        "TMP",
        "APPDATA",
        "LOCALAPPDATA",
    ] {
        values.insert(key.into(), scratch.clone());
    }
    values.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    values.insert("GIT_CONFIG_SYSTEM".into(), "NUL".into());
    values.insert("GIT_CONFIG_GLOBAL".into(), "NUL".into());
    values.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    values.insert("GCM_INTERACTIVE".into(), "Never".into());
    values.insert("GIT_OPTIONAL_LOCKS".into(), "0".into());
    for (name, value) in extra {
        values.insert(name.clone(), value.clone());
    }
    values.insert("POWERSHELL_TELEMETRY_OPTOUT".into(), "1".into());
    values.insert("DOTNET_CLI_TELEMETRY_OPTOUT".into(), "1".into());
    Ok(values.into_iter().collect())
}

pub(super) fn container_request(
    config: &RuntimeConfig,
    access: &str,
    command: String,
    cwd: &Path,
    timeout_seconds: u64,
    environment: Vec<(String, String)>,
    shell_network: Option<ShellNetworkRequestV1>,
) -> Result<ContainerRequest, String> {
    if let Some(network) = shell_network {
        if access == "git" {
            return Err("Controlled Git cannot use Shell networking".into());
        }
        network.validate_for_access(access).map_err(str::to_owned)?;
    }
    let mut filesystem = FilesystemPolicy::default();
    let root = config.project_root.path.display().to_string();
    let git = config.git_metadata.path.display().to_string();
    filesystem
        .readwrite_paths
        .push(config.scratch_root.display().to_string());
    for tool in &config.read_roots {
        filesystem.readonly_paths.push(tool.display().to_string());
    }
    match access {
        "read-only" => filesystem.readonly_paths.push(root),
        "workspace-write" => {
            filesystem.readwrite_paths.push(root);
            if let Some(home) = &config.tool_home {
                filesystem.readwrite_paths.push(home.display().to_string());
            }
            // Reserve the metadata name even in a plain, non-Git folder.
            filesystem.readonly_paths.push(git);
        }
        "git" if config.git_metadata.kind == GitMetadataKind::Directory => {
            filesystem.readonly_paths.push(root);
            filesystem.readwrite_paths.push(git);
        }
        _ => return Err("MXC access role is unavailable".into()),
    }
    let host_loopback = match shell_network {
        None => NetworkAction::Deny,
        Some(ShellNetworkRequestV1::HostOnly { .. }) => NetworkAction::Allow,
    };
    Ok(ContainerRequest {
        filesystem: Some(filesystem),
        containment: Containment::ProcessContainer(ProcessContainerConfig::default()),
        network: Some(NetworkPolicy {
            egress: Some(NetworkEgressPolicy {
                default: Some(NetworkAction::Deny),
                allow: None,
                deny: None,
            }),
            ingress: Some(NetworkIngressPolicy {
                default: Some(NetworkAction::Deny),
                host_loopback: Some(host_loopback),
            }),
            runtime_config: None,
        }),
        // Disabling all Win32k calls prevents even the noninteractive
        // PowerShell startup check on Windows. Keep MXC's clipboard and
        // input injection restrictions while allowing Win32k calls.
        ui: Some(UiPolicy {
            disable: false,
            ..Default::default()
        }),
        timeout_ms: Some((timeout_seconds * 1000) as u32),
        working_directory: Some(cwd.display().to_string()),
        environment: Some(environment),
        ..ContainerRequest::new(command)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_requests_reject_network_overrides() {
        for access in ["read-only", "workspace-write"] {
            let shell = json!({
                "operation":"shell", "access":access,
                "command":"unused", "cwd":".", "timeoutSeconds":2
            });
            assert!(serde_json::from_value::<Request>(shell.clone()).is_ok());
            for (field, value) in [
                ("network", json!("internet")),
                ("network", json!({"egress":{"default":"allow"}})),
                ("hostLoopback", json!(true)),
                ("networkProxy", json!("http://127.0.0.1:12345")),
            ] {
                let mut request = shell.clone();
                request[field] = value;
                assert!(
                    serde_json::from_value::<Request>(request).is_err(),
                    "{field}"
                );
            }
        }
    }

    #[test]
    fn container_requests_keep_all_roles_offline() {
        // Exercise the production builder in memory, without preparing or launching MXC.
        let config = RuntimeConfig {
            project_root: Boundary {
                path: "project".into(),
                identity: Identity { device: 1, file: 1 },
            },
            scratch_root: "scratch".into(),
            git_metadata: GitBoundary {
                path: "project/.git".into(),
                identity: Some(Identity { device: 1, file: 2 }),
                kind: GitMetadataKind::Directory,
            },
            shell: Tool {
                path: "shell".into(),
                sha256: String::new(),
            },
            git: None,
            tool_home: None,
            tool_roots: vec![],
            read_roots: vec![],
            path: vec![],
            compiler_environment: BTreeMap::new(),
            _locks: vec![],
        };
        for access in ["read-only", "workspace-write", "git"] {
            let request = container_request(
                &config,
                access,
                "unused".into(),
                Path::new("."),
                2,
                vec![],
                None,
            )
            .unwrap();
            let network = request.network.unwrap();
            let egress = network.egress.unwrap();
            let ingress = network.ingress.unwrap();
            assert_eq!(egress.default, Some(NetworkAction::Deny), "{access}");
            assert_eq!(ingress.default, Some(NetworkAction::Deny), "{access}");
            assert_eq!(ingress.host_loopback, Some(NetworkAction::Deny), "{access}");
            assert!(egress.allow.is_none() && egress.deny.is_none(), "{access}");
            assert!(network.runtime_config.is_none(), "{access}");
        }
    }

    #[test]
    fn shell_network_v1_validates_role_version_and_builds_explicit_001_policy() {
        let config = RuntimeConfig {
            project_root: Boundary {
                path: "project".into(),
                identity: Identity { device: 1, file: 1 },
            },
            scratch_root: "scratch".into(),
            git_metadata: GitBoundary {
                path: "project/.git".into(),
                identity: Some(Identity { device: 1, file: 2 }),
                kind: GitMetadataKind::Directory,
            },
            shell: Tool {
                path: "shell".into(),
                sha256: String::new(),
            },
            git: None,
            tool_home: None,
            tool_roots: vec![],
            read_roots: vec![],
            path: vec![],
            compiler_environment: BTreeMap::new(),
            _locks: vec![],
        };
        for (access, role) in [
            ("read-only", ShellNetworkRole::ReadOnly),
            ("workspace-write", ShellNetworkRole::WorkspaceWrite),
        ] {
            let valid = ShellNetworkRequestV1::host_only(role, 2).unwrap();
            let request = container_request(
                &config,
                access,
                "unused".into(),
                Path::new("."),
                2,
                vec![],
                Some(valid),
            )
            .unwrap();
            let network = request.network.unwrap();
            let egress = network.egress.unwrap();
            let ingress = network.ingress.unwrap();
            assert_eq!(egress.default, Some(NetworkAction::Deny), "{access}");
            assert_eq!(ingress.default, Some(NetworkAction::Deny), "{access}");
            assert_eq!(
                ingress.host_loopback,
                Some(NetworkAction::Allow),
                "{access}"
            );
            assert!(egress.allow.is_none() && egress.deny.is_none(), "{access}");
            assert!(network.runtime_config.is_none(), "{access}");

            let other_role = if role == ShellNetworkRole::ReadOnly {
                ShellNetworkRole::WorkspaceWrite
            } else {
                ShellNetworkRole::ReadOnly
            };
            let mismatched = ShellNetworkRequestV1::host_only(other_role, 2).unwrap();
            assert!(container_request(
                &config,
                access,
                "unused".into(),
                Path::new("."),
                2,
                vec![],
                Some(mismatched),
            )
            .is_err());
        }
        // Controlled Git can never carry Shell networking.
        let ro = ShellNetworkRequestV1::host_only(ShellNetworkRole::ReadOnly, 1).unwrap();
        assert!(container_request(
            &config,
            "git",
            "unused".into(),
            Path::new("."),
            2,
            vec![],
            Some(ro),
        )
        .is_err());

        // Wire schema rejects unknown versions, unverified modes, role mismatches and Git/Verify injection.
        for bad in [
            json!({"operation":"verify","shellNetworkV1":{"mode":"host-only","role":"read-only","grantVersion":1}}),
            json!({"operation":"git-status","shellNetworkV1":{"mode":"host-only","role":"read-only","grantVersion":1}}),
            json!({"operation":"shell","access":"read-only","command":"echo ok","cwd":".","timeoutSeconds":2,"shellNetwork":{"mode":"host-only","role":"read-only","grantVersion":1}}),
            json!({"operation":"shell","access":"read-only","command":"echo ok","cwd":".","timeoutSeconds":2,"shellNetworkV2":{"mode":"host-only","role":"read-only","grantVersion":1}}),
            json!({"operation":"shell","access":"read-only","command":"echo ok","cwd":".","timeoutSeconds":2,"shellNetworkV1":{"mode":"internet-only","role":"read-only","grantVersion":1}}),
        ] {
            assert!(
                serde_json::from_value::<Request>(bad.clone()).is_err(),
                "{bad}"
            );
        }
        for bad in [
            json!({"operation":"shell","access":"read-only","command":"echo ok","cwd":".","timeoutSeconds":2,"shellNetworkV1":{"mode":"host-only","role":"workspace-write","grantVersion":1}}),
            json!({"operation":"shell","access":"read-only","command":"echo ok","cwd":".","timeoutSeconds":2,"shellNetworkV1":{"mode":"host-only","role":"read-only","grantVersion":0}}),
        ] {
            let parsed: Request = serde_json::from_value(bad).unwrap();
            assert!(parsed.validate_shell_network().is_err());
        }
    }

    #[test]
    fn setup_requires_a_versioned_write_request_and_matching_bindings() {
        let mut shell = json!({
            "operation":"shell", "access":"workspace-write",
            "command":"echo ok", "cwd":".", "timeoutSeconds":2
        });
        let validate = |input: &Value| {
            serde_json::from_value::<Request>(input.clone())
                .map_err(|e| e.to_string())?
                .has_tool_setup()
        };
        assert_eq!(validate(&shell), Ok(false));
        shell["toolSetup"] = json!("legacy unversioned script");
        assert!(validate(&shell).is_err());
        shell.as_object_mut().unwrap().remove("toolSetup");
        let bindings = json!({"bindings":{"go":{}},"definitions":{"go":{}}}).to_string();
        shell["toolBindings"] = json!(bindings);
        assert!(validate(&shell).is_err());
        shell["toolSetupV1"] = json!({"mode":"built-in","ids":["go"]});
        assert_eq!(validate(&shell), Ok(true));
        shell["access"] = json!("read-only");
        assert!(validate(&shell).is_err());
        shell["access"] = json!("workspace-write");
        for bad in [
            "invalid".to_owned(),
            json!({"bindings":{"go":{}},"definitions":{}}).to_string(),
            json!({"bindings":{"node-npm":{}},"definitions":{"node-npm":{}}}).to_string(),
            format!("{bindings}{}", " ".repeat(16 * 1024)),
        ] {
            shell["toolBindings"] = json!(bad);
            assert!(validate(&shell).is_err());
        }
        shell["toolBindings"] = json!(bindings);
        shell["toolSetupV1"] = json!({"mode":"exclusive","snapshot":"#"});
        assert!(validate(&shell).is_err());
        shell.as_object_mut().unwrap().remove("toolBindings");
        assert_eq!(validate(&shell), Ok(true));
        shell["access"] = json!("read-only");
        assert!(validate(&shell).is_err());
        shell["access"] = json!("workspace-write");
        shell["toolSetupV1"] = json!({"mode":"built-in","ids":["go","go"]});
        assert!(validate(&shell).is_err());
        shell["toolSetupV2"] = shell
            .as_object_mut()
            .unwrap()
            .remove("toolSetupV1")
            .unwrap();
        assert!(validate(&shell).is_err());
    }
}
