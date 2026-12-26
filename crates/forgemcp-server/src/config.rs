use crate::diagnostics::{DiagnosticConfiguration, DiagnosticDestination, LogLevel};
use anyhow::{Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

// Declaration order is the access lattice used by the project gateway.
#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Deserialize, serde::Serialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceMode {
    ReadOnly,
    Edit,
    SandboxedExec,
}

impl WorkspaceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Edit => "edit",
            Self::SandboxedExec => "sandboxed-exec",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GatewayConfiguration {
    pub data_root: PathBuf,
    pub max_access: WorkspaceMode,
    pub client: String,
    pub diagnostics: DiagnosticConfiguration,
}

pub fn resolve_gateway_configuration_from(
    arguments: &[String],
    environment: &BTreeMap<String, String>,
    cwd: &Path,
    windows: bool,
) -> Result<GatewayConfiguration> {
    let mut data_root = None;
    let mut max_access = None;
    let mut client = "local".to_owned();
    let mut log_level = None;
    let mut log_file = None;
    let mut seen = BTreeSet::new();
    let mut index = 0;
    while index < arguments.len() {
        let argument = &arguments[index];
        let (option, inline_value) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(key, value)| (key, Some(value)));
        if !matches!(
            option,
            "--client" | "--data-root" | "--max-access" | "--log-level" | "--log-file"
        ) {
            bail!("Unknown serve argument: {argument}");
        }
        if !seen.insert(option.to_owned()) {
            bail!("{option} may only be specified once.");
        }
        let value = if let Some(value) = inline_value {
            value.trim()
        } else {
            index += 1;
            arguments.get(index).map_or("", |value| value.trim())
        };
        if value.is_empty() || (inline_value.is_none() && value.starts_with("--")) {
            bail!("{option} requires a value.");
        }
        match option {
            "--data-root" => data_root = Some(absolute_from(cwd, value)),
            "--max-access" => max_access = Some(parse_mode(value)?),
            "--client" => {
                validate_client(value)?;
                client = value.to_owned();
            }
            "--log-level" => log_level = Some(LogLevel::parse(value)?),
            "--log-file" => log_file = Some(value.to_owned()),
            _ => unreachable!("serve options were matched above"),
        }
        index += 1;
    }

    let explicit_data_root = data_root.is_some();
    let data_root = data_root.map_or_else(
        || crate::project_registry::default_data_root(environment),
        Ok,
    )?;
    if let Some(local_app_data) = environment_directory(environment, "LOCALAPPDATA", windows) {
        let base = PathBuf::from(local_app_data);
        if ["ForgeMCP-TunnelAdapter", "ForgeMCP-TunnelAdapter-v4"]
            .iter()
            .any(|part| roots_overlap(&data_root, &base.join(part), windows))
        {
            bail!("ForgeMCP data root must not overlap Tunnel adapter state.");
        }
    }
    let level = match log_level {
        Some(level) => level,
        None => environment_value(environment, "FORGEMCP_LOG_LEVEL")
            .map(|value| LogLevel::parse(&value))
            .transpose()?
            .unwrap_or_else(|| {
                if ["FORGEMCP_PHASE_TIMING", "FORGEMCP_NATIVE_PHASE_TIMING"]
                    .iter()
                    .any(|name| environment_value(environment, name).as_deref() == Some("1"))
                {
                    LogLevel::Debug
                } else {
                    LogLevel::Off
                }
            }),
    };
    let destination = match log_file.or_else(|| environment_value(environment, "FORGEMCP_LOG_FILE"))
    {
        Some(value) if value == "-" => DiagnosticDestination::Stderr,
        Some(value) => DiagnosticDestination::File(absolute_from(cwd, &value)),
        None => DiagnosticDestination::Directory(if explicit_data_root {
            data_root.join("logs")
        } else {
            data_root.with_file_name("logs")
        }),
    };
    Ok(GatewayConfiguration {
        data_root,
        client,
        max_access: max_access.unwrap_or(WorkspaceMode::ReadOnly),
        diagnostics: DiagnosticConfiguration { level, destination },
    })
}

pub(crate) fn validate_client(value: &str) -> Result<()> {
    if value.len() > 40
        || !value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || !value
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        bail!(
            "Use a client ID of 1-40 lowercase letters, digits or hyphens, starting with a letter."
        );
    }
    Ok(())
}

pub(crate) fn parse_mode(value: &str) -> Result<WorkspaceMode> {
    match value {
        "read-only" => Ok(WorkspaceMode::ReadOnly),
        "edit" => Ok(WorkspaceMode::Edit),
        "sandboxed-exec" => Ok(WorkspaceMode::SandboxedExec),
        _ => bail!("Max access must be one of: read-only, edit, sandboxed-exec."),
    }
}

fn environment_value(environment: &BTreeMap<String, String>, name: &str) -> Option<String> {
    environment
        .get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

// The environment block preserves the caller's key spelling. A Windows
// directory can also be redirected outside its usual profile or volume.
pub(crate) fn environment_directory<'a>(
    environment: &'a BTreeMap<String, String>,
    name: &str,
    windows: bool,
) -> Option<&'a str> {
    environment
        .get(name)
        .or_else(|| {
            environment.iter().find_map(|(key, value)| {
                (windows && key.eq_ignore_ascii_case(name)).then_some(value)
            })
        })
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

// Relative to the current user's local application data, never an arbitrary
// TEMP supplied by a launcher or a project.
pub(crate) const SHELL_TEMP: &str = "Temp/ForgeMCP-v4";

pub fn assert_safe_authorization_root(
    configured_path: &Path,
    label: &str,
    environment: &BTreeMap<String, String>,
    windows: bool,
) -> Result<()> {
    check_root(configured_path, label, environment, windows, false)
}

pub(crate) fn assert_safe_tool_root(
    path: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<()> {
    check_root(path, "Tool directory", environment, cfg!(windows), true)
}

fn check_root(
    configured_path: &Path,
    label: &str,
    environment: &BTreeMap<String, String>,
    windows: bool,
    tool: bool,
) -> Result<()> {
    if configured_path.parent().is_none() {
        bail!("{label} must not be a filesystem volume root.");
    }
    let home = environment_directory(environment, "USERPROFILE", windows)
        .or_else(|| environment_directory(environment, "HOME", windows))
        .map(PathBuf::from);
    if home
        .as_deref()
        .is_some_and(|home| comparable(configured_path, windows) == comparable(home, windows))
    {
        bail!("{label} must not be the user home directory itself.");
    }

    let mut system_directories = Vec::new();
    if windows {
        for name in ["SystemRoot", "windir", "ProgramData"] {
            if let Some(value) = environment_directory(environment, name, true) {
                system_directories.push(PathBuf::from(value));
            }
        }
        let mut programs: Vec<_> = ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
            .into_iter()
            .filter_map(|key| environment_directory(environment, key, true))
            .map(PathBuf::from)
            .collect();
        if let Some(volume) = configured_path.ancestors().last() {
            programs.extend([
                volume.join("Program Files"),
                volume.join("Program Files (x86)"),
            ]);
            system_directories.extend([volume.join("Windows"), volume.join("ProgramData")]);
        }
        for base in programs {
            if is_at_or_below(configured_path, &base, true)
                && !(tool
                    && comparable(configured_path, true) != comparable(&base, true)
                    && crate::tool_discovery::is_build_installation(configured_path))
            {
                bail!("{label} must not be a system directory.");
            }
        }
    } else {
        system_directories.extend(
            [
                "/Applications",
                "/Library",
                "/System",
                "/bin",
                "/boot",
                "/dev",
                "/etc",
                "/proc",
                "/run",
                "/sbin",
                "/sys",
                "/usr",
                "/var",
            ]
            .into_iter()
            .map(PathBuf::from),
        );
    }
    if system_directories
        .iter()
        .any(|directory| is_at_or_below(configured_path, directory, windows))
    {
        bail!("{label} must not be a system directory.");
    }

    if windows {
        let forge_state_root = environment_directory(environment, "LOCALAPPDATA", true)
            .map(PathBuf::from)
            .or_else(|| {
                home.as_deref()
                    .map(|home| home.join("AppData").join("Local"))
            });
        if forge_state_root.as_deref().is_some_and(|local| {
            [
                "ForgeMCP",
                "ForgeMCP-v4",
                SHELL_TEMP,
                "ForgeMCP-TunnelAdapter",
                "ForgeMCP-TunnelAdapter-v4",
            ]
            .iter()
            .any(|part| roots_overlap(configured_path, &local.join(part), true))
        }) {
            bail!("{label} must not overlap ForgeMCP private state.");
        }
    }
    Ok(())
}

fn roots_overlap(first: &Path, second: &Path, windows: bool) -> bool {
    is_at_or_below(first, second, windows) || is_at_or_below(second, first, windows)
}

fn is_at_or_below(candidate: &Path, directory: &Path, windows: bool) -> bool {
    let candidate = comparable(candidate, windows);
    let directory = comparable(directory, windows);
    candidate == directory
        || candidate
            .strip_prefix(&directory)
            .is_some_and(|suffix| suffix.starts_with('/') || suffix.starts_with('\\'))
}

// Windows canonicalization returns verbatim paths, while environment
// variables normally use drive or UNC spelling. Compare like with like.
pub(crate) fn comparable(path: &Path, windows: bool) -> String {
    let text = path.to_string_lossy();
    let value = text.trim_end_matches(['/', '\\']);
    if !windows {
        return value.to_owned();
    }
    let value = value.replace('\\', "/").to_lowercase();
    if let Some(share) = value.strip_prefix("//?/unc/") {
        return format!("//{share}");
    }
    value.strip_prefix("//?/").unwrap_or(&value).to_owned()
}

fn absolute_from(cwd: &Path, value: &str) -> PathBuf {
    let path = Path::new(value);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(values: &[(&str, &str)]) -> BTreeMap<String, String> {
        values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn gateway_configuration_uses_data_root_and_bounded_max_access() {
        let cwd = Path::new("D:/workspace");
        let explicit = resolve_gateway_configuration_from(
            &[
                "--data-root=private/projects".to_owned(),
                "--max-access=sandboxed-exec".to_owned(),
                "--client=other-1".to_owned(),
            ],
            &BTreeMap::new(),
            cwd,
            true,
        )
        .unwrap();
        assert_eq!(explicit.data_root, cwd.join("private/projects"));
        assert_eq!(explicit.max_access, WorkspaceMode::SandboxedExec);
        assert_eq!(explicit.client, "other-1");

        let defaulted = resolve_gateway_configuration_from(
            &[],
            &environment(&[("LOCALAPPDATA", "C:/Users/test/AppData/Local")]),
            cwd,
            true,
        )
        .unwrap();
        assert_eq!(
            defaulted.data_root,
            Path::new("C:/Users/test/AppData/Local/ForgeMCP-v4/projects")
        );
        assert_eq!(defaulted.max_access, WorkspaceMode::ReadOnly);
        assert_eq!(defaulted.client, "local");
    }

    #[test]
    fn gateway_configuration_rejects_unknown_duplicate_and_unsafe_values() {
        let cwd = Path::new("D:/workspace");
        let environment = environment(&[("LOCALAPPDATA", "C:/Users/test/AppData/Local")]);
        for arguments in [
            vec!["--root=project".to_owned()],
            vec!["--client=../local".to_owned()],
            vec!["--client=Local".to_owned()],
            vec!["--client=a".to_owned(), "--client=b".to_owned()],
            vec!["--max-access=write".to_owned()],
            vec!["--data-root=a".to_owned(), "--data-root=b".to_owned()],
            vec!["--data-root".to_owned()],
            vec!["--log-level=verbose".to_owned()],
            vec!["--log-level=none".to_owned()],
            vec![
                "--log-level=info".to_owned(),
                "--log-level=debug".to_owned(),
            ],
            vec!["--log-file".to_owned()],
            vec!["--data-root=C:/Users/test/AppData/Local/ForgeMCP-TunnelAdapter/state".to_owned()],
        ] {
            assert!(
                resolve_gateway_configuration_from(&arguments, &environment, cwd, true).is_err(),
                "unexpectedly accepted {arguments:?}"
            );
        }
    }

    #[test]
    fn diagnostics_default_off_and_cli_overrides_core_environment_and_legacy_timing() {
        let cwd = Path::new("D:/workspace");
        let arguments = ["--data-root=private/projects".to_owned()];
        let defaulted =
            resolve_gateway_configuration_from(&arguments, &BTreeMap::new(), cwd, false).unwrap();
        assert_eq!(defaulted.diagnostics.level, LogLevel::Off);
        assert_eq!(
            defaulted.diagnostics.destination,
            DiagnosticDestination::Directory(cwd.join("private/projects/logs"))
        );
        let environment = environment(&[
            ("FORGEMCP_LOG_LEVEL", "debug"),
            ("FORGEMCP_LOG_FILE", "env.jsonl"),
            ("FORGEMCP_PHASE_TIMING", "1"),
        ]);
        let configured =
            resolve_gateway_configuration_from(&arguments, &environment, cwd, false).unwrap();
        assert_eq!(configured.diagnostics.level, LogLevel::Debug);
        assert_eq!(
            configured.diagnostics.destination,
            DiagnosticDestination::File(cwd.join("env.jsonl"))
        );
        let overridden = resolve_gateway_configuration_from(
            &[
                "--data-root=private/projects".to_owned(),
                "--log-level=off".to_owned(),
                "--log-file=cli.jsonl".to_owned(),
            ],
            &environment,
            cwd,
            false,
        )
        .unwrap();
        assert_eq!(overridden.diagnostics.level, LogLevel::Off);
        assert_eq!(
            overridden.diagnostics.destination,
            DiagnosticDestination::File(cwd.join("cli.jsonl"))
        );
    }

    #[test]
    fn diagnostics_use_core_logs_by_default_and_keep_custom_data_roots_self_contained() {
        let cwd = Path::new("D:/workspace");
        let environment = environment(&[
            ("LOCALAPPDATA", "C:/Users/test/AppData/Local"),
            ("FORGEMCP_LOG_LEVEL", "debug"),
            ("FORGEMCP_LOG_FILE", "  "),
        ]);
        let defaulted = resolve_gateway_configuration_from(&[], &environment, cwd, true).unwrap();
        assert_eq!(defaulted.diagnostics.level, LogLevel::Debug);
        assert_eq!(
            defaulted.diagnostics.destination,
            DiagnosticDestination::Directory(PathBuf::from(
                "C:/Users/test/AppData/Local/ForgeMCP-v4/logs"
            ))
        );
        let custom = resolve_gateway_configuration_from(
            &["--data-root=private/state".to_owned()],
            &environment,
            cwd,
            true,
        )
        .unwrap();
        assert_eq!(
            custom.diagnostics.destination,
            DiagnosticDestination::Directory(cwd.join("private/state/logs"))
        );
    }

    #[test]
    fn diagnostics_allow_explicit_stderr_and_cli_destination_overrides_environment() {
        let cwd = Path::new("D:/workspace");
        let environment = environment(&[
            ("FORGEMCP_LOG_LEVEL", "debug"),
            ("FORGEMCP_LOG_FILE", "env.jsonl"),
        ]);
        let configured = resolve_gateway_configuration_from(
            &[
                "--data-root=private/state".to_owned(),
                "--log-file=-".to_owned(),
            ],
            &environment,
            cwd,
            false,
        )
        .unwrap();
        assert_eq!(
            configured.diagnostics.destination,
            DiagnosticDestination::Stderr
        );
        let environment = BTreeMap::from([
            ("FORGEMCP_LOG_LEVEL".to_owned(), "debug".to_owned()),
            ("FORGEMCP_LOG_FILE".to_owned(), "-".to_owned()),
        ]);
        let configured = resolve_gateway_configuration_from(
            &["--data-root=private/state".to_owned()],
            &environment,
            cwd,
            false,
        )
        .unwrap();
        assert_eq!(
            configured.diagnostics.destination,
            DiagnosticDestination::Stderr
        );
    }

    #[test]
    fn mixed_case_windows_directories_keep_redirected_private_state_protected() {
        let env = environment(&[
            ("LocalAppData", "D:/Redirected"),
            ("UserProfile", "C:/Users/test"),
            ("PROGRAMFILES", "E:/Applications"),
        ]);
        for root in [
            "D:/Redirected/ForgeMCP-v4/projects",
            "D:/Redirected/ForgeMCP-TunnelAdapter-v4/state",
            "C:/Users/test",
            "E:/Applications/Editor",
        ] {
            assert!(
                assert_safe_authorization_root(Path::new(root), "Root", &env, true).is_err(),
                "{root}"
            );
        }
        assert!(
            resolve_gateway_configuration_from(
                &["--data-root=D:/Redirected/ForgeMCP-TunnelAdapter-v4/state".to_owned()],
                &env,
                Path::new("D:/workspace"),
                true,
            )
            .is_err()
        );
        #[cfg(windows)]
        assert_eq!(
            crate::project_registry::default_data_root(&env).unwrap(),
            PathBuf::from("D:/Redirected/ForgeMCP-v4/projects")
        );
    }

    #[test]
    fn authorization_roots_reject_host_and_private_state_boundaries() {
        let environment = environment(&[
            ("USERPROFILE", "C:/Users/test"),
            ("LOCALAPPDATA", "C:/Users/test/AppData/Local"),
            ("SystemRoot", "C:/Windows"),
        ]);
        for path in [
            "C:/",
            "C:/Windows/System32",
            "C:/Users/test",
            "C:/Users/test/AppData/Local/ForgeMCP/projects",
            "C:/Users/test/AppData/Local/Temp",
            "C:/Users/test/AppData/Local/Temp/ForgeMCP-v4/child",
            r"\\?\C:\Users\test",
            r"\\?\C:\Users\test\AppData\Local\ForgeMCP-v4\core",
            r"\\?\C:\Users\test\AppData\Local\ForgeMCP-TunnelAdapter-v4\state",
            r"\\?\C:\Users\test\AppData\Local\ForgeMCP\projects",
        ] {
            assert!(
                assert_safe_authorization_root(Path::new(path), "Root", &environment, true)
                    .is_err(),
                "unexpectedly accepted {path}"
            );
        }
        assert!(
            assert_safe_authorization_root(
                Path::new("D:/projects/example"),
                "Root",
                &environment,
                true
            )
            .is_ok()
        );
    }
}
