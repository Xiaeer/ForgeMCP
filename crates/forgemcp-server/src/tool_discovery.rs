//! Local management only. Installation records and PATH are hints, never
//! commands. No host locations are added to the MCP catalogue.
use crate::mxc::runtime_compatible_path;
use crate::project_registry::{
    ProjectRecord, ProjectRegistrySnapshot, comparable, is_at_or_below, paths_overlap,
};
use crate::root_authorization::authorize_real_directory;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

const EXTENSIONS: [&str; 4] = ["com", "exe", "bat", "cmd"];

pub fn names(name: &str) -> Result<Vec<String>> {
    if name.is_empty()
        || name.len() > 180
        || name.starts_with(['.', '-'])
        || name.ends_with(['.', ' '])
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || "-_+. ".contains(c))
    {
        bail!("Enter only an application name, without paths, wildcards or arguments.");
    }
    if EXTENSIONS
        .iter()
        .any(|ext| name.to_ascii_lowercase().ends_with(&format!(".{ext}")))
    {
        Ok(vec![name.to_owned()])
    } else {
        Ok(EXTENSIONS.map(|ext| format!("{name}.{ext}")).to_vec())
    }
}

fn local_path(p: &Path) -> bool {
    p.is_absolute()
        && p.parent().is_some()
        && !p.to_string_lossy().contains([';', '"', '\r', '\n'])
        && !p.components().any(|c| matches!(c, Component::ParentDir))
        && (!cfg!(windows)
            || matches!(p.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), std::path::Prefix::Disk(_))))
}

fn sensitive(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(
            c.as_os_str()
                .to_string_lossy()
                .to_ascii_lowercase()
                .as_str(),
            ".aws"
                | ".ssh"
                | ".gnupg"
                | ".azure"
                | ".kube"
                | ".git"
                | ".codex"
                | ".config"
                | "windowsapps"
                | "user data"
                | "credentials"
                | ".env"
                | ".npmrc"
                | ".netrc"
                | ".git-credentials"
                | "local state"
                | "secrets"
        )
    })
}

pub fn validate_manual_root(path: &Path, env: &BTreeMap<String, String>) -> Result<()> {
    let path = runtime_compatible_path(path);
    if !local_path(&path)
        || sensitive(&path)
        || env.iter().any(|(key, dir)| {
            let root = Path::new(dir);
            !dir.is_empty()
                && match key.to_ascii_uppercase().as_str() {
                    "APPDATA" | "USERPROFILE" => is_at_or_below(root, &path),
                    "LOCALAPPDATA" => is_at_or_below(&root.join("Programs"), &path),
                    _ => false,
                }
        })
    {
        bail!("Choose a specific local tool directory outside private or sensitive data.");
    }
    Ok(())
}

fn real_dir(p: &Path) -> bool {
    local_path(p) && authorize_real_directory(p, "Tool directory").is_ok()
}

/// Allow a specific installed tool as an explicit setup root. This is
/// narrower than granting its IDE, vendor folder or Program Files.
pub(crate) fn is_build_installation(path: &Path) -> bool {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if name == "nodejs" {
        return executable(&path.join("node.exe")) && executable(&path.join("npm.cmd"));
    }
    if name.starts_with("python") {
        return is_python_installation(path);
    }
    if name == "go" {
        return ["bin", "src/runtime", "pkg/tool"]
            .iter()
            .all(|dir| real_dir(&runtime_compatible_path(&path.join(dir))))
            && executable(&path.join("VERSION"))
            && executable(&path.join("bin").join("go.exe"));
    }
    (name.starts_with("jdk") || name == "jbr" || name.starts_with("jbrsdk"))
        && real_dir(&runtime_compatible_path(&path.join("bin")))
        && executable(&path.join("release"))
        && ["java.exe", "javac.exe", "jar.exe"]
            .iter()
            .all(|file| executable(&path.join("bin").join(file)))
}

/// Static preflight only. Neither a launcher alias nor a virtual environment
/// may be selected as the base interpreter. Never load a candidate DLL.
pub(crate) fn is_python_installation(root: &Path) -> bool {
    let root = runtime_compatible_path(root);
    if sensitive(&root)
        || !matches!(fs::symlink_metadata(root.join("pyvenv.cfg")), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return false;
    }
    for marker in crate::project_registry::environments::PYTHON_MARKERS {
        let path = marker
            .split('\\')
            .fold(root.clone(), |p, part| p.join(part));
        if !path.parent().is_some_and(real_dir) || !executable(&path) {
            return false;
        }
    }
    forgemcp_platform::open_read_no_follow(&root.join("python.exe"))
        .and_then(|mut file| {
            let mut dos = [0u8; 64];
            file.read_exact(&mut dos)?;
            let offset = u32::from_le_bytes(dos[60..].try_into().unwrap());
            if &dos[..2] != b"MZ" || !(64..=1024 * 1024).contains(&offset) {
                return Ok(false);
            }
            file.seek(SeekFrom::Start(offset.into()))?;
            let mut pe = [0u8; 6];
            file.read_exact(&mut pe)?;
            Ok(&pe == b"PE\0\0\x64\x86")
        })
        .unwrap_or(false)
}

fn executable(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|meta| meta.is_file())
        && forgemcp_platform::open_read_no_follow(p)
            .and_then(|f| forgemcp_platform::file_inspection(&f))
            .is_ok_and(|v| !v.identity.reparse_point && !v.is_directory)
}

// An installation hint does not make a data directory safe. Decline
// automatic access when the top level is unreadable, mixed with sensitive
// data, or too large to classify. The local owner can still review it.
fn dedicated_installation(root: &Path, registered: bool) -> bool {
    // The native helper searches these children even when only the parent
    // occurs in PATH. Check both before granting the recursive parent.
    clean_tool_directory(root, registered)
        && ["bin", "cmd"].iter().all(|name| {
            let child = root.join(name);
            match fs::symlink_metadata(&child) {
                Ok(meta) => !meta.is_dir() || clean_tool_directory(&child, true),
                Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            }
        })
}

fn clean_tool_directory(dir: &Path, registered: bool) -> bool {
    let Ok(items) = fs::read_dir(dir) else {
        return false;
    };
    let mut library = false;
    for (index, item) in items.enumerate() {
        let Ok(item) = item else { return false };
        if index >= 2048 || sensitive(&item.path()) {
            return false;
        }
        let Ok(metadata) = item.metadata() else {
            return false;
        };
        if metadata.is_symlink() {
            return false;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return false;
            }
        }
        let name = item.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with(".env.")
            || matches!(
                name.as_str(),
                "credentials.json" | "credentials.toml" | "id_rsa" | "id_ed25519"
            )
            || [".pem", ".pfx", ".p12", ".key", ".kdbx"]
                .iter()
                .any(|ext| name.ends_with(ext))
        {
            return false;
        }
        if metadata.is_file() {
            // A hard link can expose unrelated data under an innocent name.
            let Ok(info) = forgemcp_platform::open_read_no_follow(&item.path())
                .and_then(|file| forgemcp_platform::file_inspection(&file))
            else {
                return false;
            };
            if !info.is_file || info.identity.reparse_point || info.identity.links != 1 {
                return false;
            }
            library |= name.ends_with(".dll");
        }
    }
    registered || (library && real_dir(&dir.join("lib")))
}

fn has_program(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut items| {
        items.by_ref().take(1024).flatten().any(|file| {
            let path = file.path();
            path.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                && executable(&path)
        })
    })
}

#[cfg(windows)]
fn installations() -> Vec<PathBuf> {
    use winreg::{
        RegKey,
        enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE},
    };
    let mut paths = BTreeMap::new();
    for hive in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        for (section, field) in [("Uninstall", "InstallLocation"), ("App Paths", "")] {
            let Ok(key) = RegKey::predef(hive).open_subkey(format!(
                r"Software\Microsoft\Windows\CurrentVersion\{section}"
            )) else {
                continue;
            };
            for name in key.enum_keys().take(1024).flatten() {
                let Ok(value) = key
                    .open_subkey(name)
                    .and_then(|app| app.get_value::<String, _>(field))
                else {
                    continue;
                };
                let mut dir = PathBuf::from(value.trim().trim_matches('"'));
                if field.is_empty() && !dir.pop() {
                    continue;
                }
                if local_path(&dir) && !sensitive(&dir) {
                    paths.insert(comparable(&dir), dir);
                }
            }
        }
    }
    paths.into_values().collect()
}

#[cfg(not(windows))]
fn installations() -> Vec<PathBuf> {
    Vec::new()
}

struct Discovery {
    path: Vec<PathBuf>,
    path_available: bool,
    installed: Vec<PathBuf>,
    programs: Option<PathBuf>,
}

impl Discovery {
    fn current(lookup_installed: bool) -> Self {
        let (raw, local) = match forgemcp_platform::current_user_tool_paths() {
            Ok((path, local)) => (Some(path), local),
            Err(_) => (None, None),
        };
        let programs = local
            .map(PathBuf::from)
            .filter(|root| local_path(root))
            .map(|p| p.join("Programs"));
        let mut seen = BTreeSet::new();
        let path: Vec<_> = raw
            .iter()
            .flat_map(std::env::split_paths)
            .filter(|dir| local_path(dir) && !sensitive(dir) && seen.insert(comparable(dir)))
            .collect();
        let need_installs = lookup_installed
            || programs
                .as_ref()
                .is_some_and(|base| path.iter().any(|entry| is_at_or_below(entry, base)));
        Self {
            path,
            path_available: raw.is_some(),
            programs,
            installed: if need_installs {
                installations()
            } else {
                Vec::new()
            },
        }
    }

    // Do not infer a product's root from a vendor name. A bin/cmd directory
    // may point at its parent only with independent installation evidence.
    fn automatic(
        &self,
        entry: &Path,
        protected: &[PathBuf],
        project: &ProjectRecord,
    ) -> Option<PathBuf> {
        let base = self.programs.as_deref()?;
        if !project.auto_user_tools
            || !is_at_or_below(entry, base)
            || comparable(entry) == comparable(base)
            || sensitive(entry)
            || !real_dir(entry)
            || !has_program(entry)
        {
            return None;
        }
        let registered = |dir: &Path| {
            self.installed
                .iter()
                .any(|p| comparable(p) == comparable(dir))
        };
        let root = if entry
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("bin") || n.eq_ignore_ascii_case("cmd"))
            && registered(entry.parent()?)
        {
            entry.parent()?
        } else {
            entry
        };
        if comparable(root) == comparable(base)
            || !real_dir(root)
            || !dedicated_installation(root, registered(root))
            || protected
                .iter()
                .chain(&project.tool_roots)
                .chain(&project.excluded_tool_roots)
                .any(|p| paths_overlap(p, root))
        {
            return None;
        }
        Some(root.to_owned())
    }

    fn auto_roots(&self, protected: &[PathBuf], project: &ProjectRecord) -> Vec<PathBuf> {
        let mut result: Vec<PathBuf> = Vec::new();
        for dir in &self.path {
            if let Some(root) = self.automatic(dir, protected, project)
                && !result.iter().any(|p| paths_overlap(p, &root))
            {
                result.push(root);
                if result.len() == 64 {
                    break;
                }
            }
        }
        result
    }
}

fn protected(data_root: &Path, projects: &[ProjectRecord]) -> Vec<PathBuf> {
    std::iter::once(data_root.to_owned())
        .chain(projects.iter().map(|p| p.project_root.clone()))
        .collect()
}

pub fn read_roots(data_root: &Path, project: &ProjectRecord) -> Vec<PathBuf> {
    let mut roots: Vec<_> = project
        .tool_roots
        .iter()
        .map(|r| runtime_compatible_path(r))
        .collect();
    if project.auto_user_tools {
        let discovery = Discovery::current(false);
        if discovery.programs.as_ref().is_some_and(|base| {
            discovery
                .path
                .iter()
                .any(|entry| is_at_or_below(entry, base))
        }) && let Ok(snapshot) = ProjectRegistrySnapshot::load(data_root)
            && snapshot.projects().contains(project)
        {
            roots.extend(discovery.auto_roots(&protected(data_root, snapshot.projects()), project));
        }
    }
    roots
}

fn program_root(dir: &Path, programs: &[PathBuf]) -> Option<PathBuf> {
    programs.iter().find_map(|base| {
        if !is_at_or_below(dir, base) {
            return None;
        }
        let Component::Normal(product) = dir.components().nth(base.components().count())? else {
            return None;
        };
        Some(base.join(product))
    })
}

// Keep the inventory local and bounded. A name lookup is always independent
// of these limits, so an unusually large SDK cannot make a program unreachable.
const MAX_HOST_FILES: usize = 16_384;
const MAX_DIRECTORY_ITEMS: usize = 32_768;
const MAX_REPORT_BYTES: usize = 3 * 1024 * 1024;

#[derive(Deserialize)]
struct IsolatedFolder {
    dir: PathBuf,
    names: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Program {
    name: String,
    path: Option<PathBuf>,
    #[serde(skip_deserializing)]
    host: Vec<HostProgram>,
    #[serde(skip_deserializing)]
    windows: bool,
}

#[derive(Serialize)]
struct HostProgram {
    path: PathBuf,
    source: &'static str,
    access: &'static str,
}

fn program_name(name: &str) -> bool {
    !name.starts_with('.')
        && !name.contains(['\\', '/', ':', '"', '*', '?', '\0'])
        && !name.chars().any(char::is_control)
        && name.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e))
        })
}

fn installation_paths(root: &Path) -> [PathBuf; 3] {
    [root.to_owned(), root.join("bin"), root.join("cmd")]
}

fn program<'a>(tools: &'a mut BTreeMap<String, Program>, name: &str) -> &'a mut Program {
    tools.entry(name.to_lowercase()).or_insert_with(|| Program {
        name: name.to_owned(),
        path: None,
        host: Vec::new(),
        windows: false,
    })
}

// The isolated process determines executable precedence. Its output never
// supplies a directory to read on the host or a permission to grant.
fn isolated_programs(
    folders: Vec<IsolatedFolder>,
    protected: &[PathBuf],
) -> BTreeMap<String, Program> {
    let mut tools = BTreeMap::new();
    for folder in folders {
        if !local_path(&folder.dir)
            || sensitive(&folder.dir)
            || protected.iter().any(|p| paths_overlap(p, &folder.dir))
        {
            continue;
        }
        for name in folder.names {
            if program_name(&name) {
                program(&mut tools, &name)
                    .path
                    .get_or_insert_with(|| folder.dir.join(&name));
            }
        }
    }
    tools
}

fn enumerate_programs(
    dir: &Path,
    remaining: &mut usize,
    partial: &mut bool,
    mut visit: impl FnMut(&str, PathBuf),
) {
    let Ok(files) = fs::read_dir(dir) else {
        *partial = true;
        return;
    };
    for (index, entry) in files.enumerate() {
        if index >= MAX_DIRECTORY_ITEMS || *remaining == 0 {
            *partial = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !program_name(&name) || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            if !entry
                .metadata()
                .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
            {
                continue;
            }
        }
        *remaining -= 1;
        visit(&name, entry.path());
    }
}

struct SearchScope<'a> {
    project: &'a ProjectRecord,
    protected: &'a [PathBuf],
    automatic: Vec<PathBuf>,
    system: Option<PathBuf>,
    programs: Vec<PathBuf>,
    environment: BTreeMap<String, String>,
}

impl SearchScope<'_> {
    fn windows(&self, path: &Path) -> bool {
        self.system
            .as_ref()
            .is_some_and(|s| is_at_or_below(path, s))
    }

    // Some package managers use a dedicated bin below ProgramData. A PATH
    // hit there may be listed locally even though broad system data is never
    // eligible for an automatic or manual grant.
    fn package_path(&self, dir: &Path) -> bool {
        self.environment.iter().any(|(key, path)| {
            let base = Path::new(path);
            key.eq_ignore_ascii_case("ProgramData")
                && base.is_absolute()
                && is_at_or_below(dir, base)
                && dir.components().count() >= base.components().count() + 2
                && validate_manual_root(dir, &self.environment).is_ok()
        })
    }

    fn permission(&self, dir: &Path, source: &str) -> (&'static str, PathBuf) {
        let product = program_root(dir, &self.programs);
        if self.project.excluded_tool_roots.iter().any(|p| {
            paths_overlap(dir, p) || product.as_ref().is_some_and(|root| paths_overlap(root, p))
        }) {
            return ("blocked", dir.to_owned());
        }
        if self
            .project
            .tool_roots
            .iter()
            .any(|p| is_at_or_below(dir, p))
        {
            return ("manual", dir.to_owned());
        }
        if let Some(root) = self.automatic.iter().find(|p| is_at_or_below(dir, p)) {
            return ("automatic", root.clone());
        }
        if self.windows(dir) {
            return ("system", dir.to_owned());
        }
        if let Some(root) = product
            && source != "install"
        {
            return ("system", root);
        }
        let allowed = validate_manual_root(dir, &self.environment).is_ok()
            && crate::config::assert_safe_tool_root(dir, &self.environment).is_ok();
        (
            if allowed { "pending" } else { "host-only" },
            dir.to_owned(),
        )
    }
}

impl Discovery {
    fn describe(
        &self,
        report: &mut Value,
        scope: &SearchScope<'_>,
        inventory: bool,
        include: &[String],
    ) -> Result<()> {
        let mut tools = if inventory {
            isolated_programs(
                serde_json::from_value(report["inventory"].take())?,
                scope.protected,
            )
        } else {
            let exact: Vec<Program> = serde_json::from_value(report["tools"].take())?;
            exact
                .into_iter()
                .map(|p| (p.name.to_lowercase(), p))
                .collect()
        };
        let mut partial = report["partial"].as_bool().unwrap_or(false);
        let mut remaining = MAX_HOST_FILES;
        let mut directories = Vec::new();
        let mut shown = BTreeSet::new();
        let mut visited = BTreeSet::new();
        let manual = scope
            .project
            .tool_roots
            .iter()
            .map(|root| runtime_compatible_path(root));
        let granted = manual
            .chain(scope.automatic.iter().cloned())
            .flat_map(|p| installation_paths(&p))
            .map(|p| (p, "project"));
        let fallback = forgemcp_platform::windows_program_search_paths(&scope.programs)
            .map(|dir| (dir, "system"));
        // Registry entries supply exact-name hints only. Never enumerate the
        // contents of unrelated installations when opening the tools page.
        let installed = self
            .installed
            .iter()
            .filter(|_| !inventory || !include.is_empty())
            .flat_map(|dir| installation_paths(dir))
            .map(|p| (p, "install"));
        let lookups = self
            .path
            .iter()
            .cloned()
            .map(|dir| (dir, "path"))
            .chain(fallback)
            .chain(granted)
            .chain(installed);
        for (dir, source) in lookups {
            if !visited.insert(comparable(&dir))
                || sensitive(&dir)
                || scope.protected.iter().any(|root| paths_overlap(&dir, root))
                || !real_dir(&dir)
            {
                continue;
            }
            let (access, root) = scope.permission(&dir, source);
            let mut matched = false;
            if inventory && source == "install" {
                for name in include {
                    let path = dir.join(name);
                    if executable(&path) {
                        program(&mut tools, name).host.push(HostProgram {
                            path,
                            source,
                            access,
                        });
                        matched = true;
                    }
                }
            } else if inventory {
                // Broad user/private roots rejected by the permission policy
                // are not candidates for a general host directory listing.
                if access == "host-only" && !(source == "path" && scope.package_path(&dir)) {
                    continue;
                }
                enumerate_programs(&dir, &mut remaining, &mut partial, |name, path| {
                    program(&mut tools, name).host.push(HostProgram {
                        path,
                        source,
                        access,
                    });
                    matched = true;
                });
            } else {
                for tool in tools.values_mut() {
                    let path = dir.join(&tool.name);
                    if executable(&path) {
                        tool.host.push(HostProgram {
                            path,
                            source,
                            access,
                        });
                        matched = true;
                    }
                }
            }
            if scope.windows(&dir)
                || !matches!(access, "automatic" | "system" | "pending")
                || scope
                    .project
                    .tool_roots
                    .iter()
                    .any(|p| paths_overlap(p, &root))
                || (source == "install" && !matched)
                || (access == "pending" && !matched && (inventory || !has_program(&dir)))
                || !shown.insert(comparable(&root))
            {
                continue;
            }
            directories.push(json!({
                "root":root,
                "source":if access == "pending" && source == "install" { "install" } else { access }
            }));
        }
        // Keep the local JSON response within the desktop reader's limit.
        let mut size = serde_json::to_vec(&directories)?.len();
        let mut rows = Vec::new();
        for mut tool in tools.into_values() {
            tool.windows = (tool.path.is_some() || !tool.host.is_empty())
                && tool.path.as_deref().is_none_or(|p| scope.windows(p))
                && tool.host.iter().all(|p| scope.windows(&p.path));
            size += serde_json::to_vec(&tool)?.len() + 1;
            if size > MAX_REPORT_BYTES {
                partial = true;
                break;
            }
            rows.push(tool);
        }
        if !inventory {
            // Preserve the existing check <stem> order for local CLI consumers.
            rows.sort_by_key(|p| {
                EXTENSIONS.iter().position(|suffix| {
                    Path::new(&p.name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case(suffix))
                })
            });
        }
        *report = json!({
            "shellVersion": report["shellVersion"],
            "tools": rows,
            "directories": directories,
            "pathAvailable": self.path_available,
            "partial": partial,
        });
        Ok(())
    }
}

// Only called by the local project command, never while responding to MCP.
pub fn describe(
    report: &mut Value,
    registry: &crate::project_registry::ProjectRegistry,
    project: &ProjectRecord,
    inventory: bool,
    include: &[String],
) -> Result<()> {
    let d = Discovery::current(!inventory || !include.is_empty());
    let protected = protected(registry.data_root(), registry.projects());
    let scope = SearchScope {
        project,
        protected: &protected,
        automatic: d.auto_roots(&protected, project),
        environment: std::env::vars().collect(),
        system: std::env::var_os("SystemRoot").map(PathBuf::from),
        programs: forgemcp_platform::windows_program_roots(),
    };
    d.describe(report, &scope, inventory, include)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_registry::ProjectRegistry;
    use uuid::Uuid;

    #[test]
    fn inventory_merges_by_name_and_keeps_the_isolated_resolution() {
        let temp = std::env::temp_dir().join(format!("forge-inventory-{}", Uuid::new_v4()));
        let workspace = temp.join("workspace");
        let vault = temp.join("data");
        let manual = temp.join("项目 工具");
        let bin = manual.join("bin");
        let cmd = manual.join("cmd");
        let pending = temp.join("pending");
        let blocked = temp.join("blocked");
        let windows = temp.join("system");
        let hidden = temp.join(".ssh");
        let installed = temp.join("registered");
        let auto = temp.join("automatic");
        for p in [
            &workspace, &bin, &cmd, &pending, &blocked, &windows, &hidden, &installed, &auto,
        ] {
            fs::create_dir_all(p).unwrap();
        }
        let mut project = ProjectRegistry::open(&vault)
            .unwrap()
            .add(&workspace, Some("inventory"), false, &BTreeMap::new())
            .unwrap()
            .record;
        project.tool_roots.push(manual.clone());
        project.excluded_tool_roots.push(blocked.clone());
        let scope = SearchScope {
            project: &project,
            protected: &[vault.clone(), workspace.clone()],
            automatic: vec![auto.clone()],
            programs: Vec::new(),
            system: Some(windows.clone()),
            environment: BTreeMap::new(),
        };
        let discovery = Discovery {
            path: vec![
                pending.clone(),
                blocked.clone(),
                windows.clone(),
                pending.clone(),
                workspace.clone(),
                hidden.clone(),
                vault.clone(),
                auto.clone(),
            ],
            path_available: true,
            programs: None,
            installed: vec![installed.clone()],
        };
        fs::create_dir(pending.join("nested")).unwrap();
        for p in [
            pending.join("EDITOR.exe"),
            pending.join("compiler.BAT"),
            pending.join("readme.txt"),
            pending.join("nested").join("nested.exe"),
            blocked.join("disabled.cmd"),
            bin.join("editor.exe"),
            cmd.join("editor.exe"),
            manual.join("legacy.com"),
            cmd.join("分析 工具.cmd"),
            windows.join("system.exe"),
            windows.join("editor.exe"),
            vault.join("private.exe"),
            workspace.join("local.exe"),
            hidden.join("secret.exe"),
            installed.join("registered.exe"),
            auto.join("user.EXE"),
        ] {
            fs::write(p, "not executable").unwrap();
        }
        let mut report = json!({"shellVersion":"fixture","inventory":[
            {"dir":bin,"names":["editor.exe","../inject.exe"]},
            {"dir":cmd,"names":["editor.exe","分析 工具.cmd"]},
            {"dir":manual,"names":["legacy.com"]},
            {"dir":windows,"names":["system.exe","editor.exe"]},
            {"dir":workspace,"names":["local.exe"]},
            {"dir":auto,"names":["user.EXE"]}
        ]});
        discovery.describe(&mut report, &scope, true, &[]).unwrap();
        assert_eq!(report["partial"], false);
        let tools = report["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 7);
        let row = |name| tools.iter().find(|v| v["name"] == name).unwrap();
        assert_eq!(row("editor.exe")["path"], json!(bin.join("editor.exe")));
        assert_eq!(row("editor.exe")["host"].as_array().unwrap().len(), 4);
        assert_eq!(row("editor.exe")["windows"], false);
        assert_eq!(row("system.exe")["windows"], true);
        assert_eq!(row("compiler.BAT")["host"][0]["access"], "pending");
        assert!(row("compiler.BAT")["path"].is_null());
        assert_eq!(row("disabled.cmd")["host"][0]["access"], "blocked");
        assert_eq!(row("legacy.com")["host"][0]["access"], "manual");
        assert_eq!(row("分析 工具.cmd")["host"][0]["source"], "project");
        assert_eq!(row("user.EXE")["host"][0]["access"], "automatic");
        assert_eq!(report["directories"].as_array().unwrap().len(), 2);
        let mut lookup = json!({"tools":names("registered").unwrap().into_iter()
            .map(|name| json!({"name":name,"path":null})).collect::<Vec<_>>()});
        discovery.describe(&mut lookup, &scope, false, &[]).unwrap();
        let mut combined = json!({"inventory":[]});
        discovery
            .describe(&mut combined, &scope, true, &names("registered").unwrap())
            .unwrap();
        assert!(
            combined["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "registered.exe" && t["host"][0]["source"] == "install")
        );
        assert_eq!(lookup["tools"][0]["name"], "registered.com");
        assert_eq!(lookup["tools"][1]["name"], "registered.exe");
        assert_eq!(lookup["tools"][1]["host"][0]["source"], "install");
        assert_eq!(lookup["tools"][1]["host"][0]["access"], "pending");
        fs::remove_dir_all(temp).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn package_managers_on_path_can_be_listed_without_granting_system_data() {
        let temp = std::env::temp_dir().join(format!("forge-packages-{}", Uuid::new_v4()));
        let workspace = temp.join("workspace");
        let data = temp.join("ProgramData");
        let bin = data.join("PackageManager").join("bin");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let project = ProjectRegistry::open(&temp.join("state"))
            .unwrap()
            .add(&workspace, Some("packages"), false, &BTreeMap::new())
            .unwrap()
            .record;
        let scope = SearchScope {
            project: &project,
            protected: &[],
            automatic: vec![],
            programs: vec![],
            system: None,
            environment: BTreeMap::from([(
                "ProgramData".to_owned(),
                data.to_string_lossy().into_owned(),
            )]),
        };
        fs::write(bin.join("package.exe"), "not executable").unwrap();
        fs::write(data.join("not-a-tool.exe"), "not executable").unwrap();
        let discovery = Discovery {
            path: vec![data, bin],
            path_available: true,
            programs: None,
            installed: vec![],
        };
        let mut report = json!({"inventory":[]});
        discovery.describe(&mut report, &scope, true, &[]).unwrap();
        assert_eq!(report["tools"].as_array().unwrap().len(), 1);
        assert_eq!(report["tools"][0]["name"], "package.exe");
        assert!(report["tools"][0]["path"].is_null());
        assert_eq!(report["tools"][0]["host"][0]["access"], "host-only");
        assert_eq!(report["directories"], json!([]));
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn inventory_limits_do_not_run_programs_or_accept_paths_as_names() {
        for name in [
            "foo.dll",
            "helper.ps1",
            "bad.exe.txt",
            ".exe",
            "bad\nfile.exe",
            r"..\outside.cmd",
            "x:y.bat",
            "wild*.com",
            "any/program.exe",
        ] {
            assert!(!program_name(name), "{name}");
        }
        for name in [
            "tool-v1_2.exe",
            "工具 2.EXE",
            "Build (local).cmd",
            "go.bat",
            "old.COM",
        ] {
            assert!(program_name(name), "{name}");
        }
        let temp = std::env::temp_dir().join(format!("forge-bounded-{}", Uuid::new_v4()));
        fs::create_dir(&temp).unwrap();
        for file in ["a.exe", "b.cmd", "c.bat"] {
            fs::write(temp.join(file), "not executable").unwrap();
        }
        let mut partial = false;
        let mut found = Vec::new();
        enumerate_programs(&temp, &mut 2, &mut partial, |_, path| found.push(path));
        assert_eq!(found.len(), 2);
        assert!(partial);
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn name_search_never_takes_paths_commands_or_wildcards() {
        for name in [
            "",
            ".",
            "..",
            "*.exe",
            "a:exe",
            "a\nb",
            "x;exit",
            "x'",
            "x&y",
            "x$y",
            r"..\cmd.exe",
        ] {
            assert!(names(name).is_err(), "{name}");
        }
        assert_eq!(names("本地 工具.exe").unwrap(), ["本地 工具.exe"]);
        assert!(
            names("new-tool")
                .unwrap()
                .contains(&"new-tool.exe".to_owned())
        );
    }

    #[test]
    fn discovery_requires_local_evidence_and_never_broadens_a_grant() {
        let temp = std::env::temp_dir().join(format!("forge-path-{}", Uuid::new_v4()));
        let base = temp.join("Programs");
        let app = base.join("工具 测试");
        let bin = app.join("bin");
        let workspace = temp.join("workspace");
        for p in [&bin, &workspace] {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(bin.join("unlisted.exe"), "discovery only").unwrap();
        let mut project = ProjectRegistry::open(&temp.join("data"))
            .unwrap()
            .add(&workspace, Some("app"), false, &BTreeMap::new())
            .unwrap()
            .record;
        let mut source = Discovery {
            path: vec![bin.clone()],
            path_available: true,
            programs: Some(base.clone()),
            installed: vec![],
        };
        assert!(source.auto_roots(&[], &project).is_empty());
        // A folder called lib or PATH membership alone is insufficient.
        fs::create_dir(bin.join("lib")).unwrap();
        assert!(source.auto_roots(&[], &project).is_empty());
        fs::write(bin.join("runtime.dll"), "fixture").unwrap();
        assert_eq!(source.auto_roots(&[], &project), std::slice::from_ref(&bin));
        fs::write(bin.join(".env.private"), "synthetic").unwrap();
        assert!(source.auto_roots(&[], &project).is_empty());
        fs::remove_file(bin.join(".env.private")).unwrap();
        fs::remove_file(bin.join("runtime.dll")).unwrap();
        source.installed.push(app.clone());
        fs::create_dir(app.join("User Data")).unwrap();
        assert!(source.auto_roots(&[], &project).is_empty());
        fs::remove_dir(app.join("User Data")).unwrap();
        // If both the application and bin are on PATH, an eligible parent
        // must never undo the rejection of a mixed-use search directory.
        fs::write(app.join("launcher.exe"), "fixture").unwrap();
        source.path.insert(0, app.clone());
        fs::write(bin.join("credentials.json"), "synthetic").unwrap();
        assert!(
            source.auto_roots(&[], &project).is_empty(),
            "mixed bin under an apparent installation"
        );
        fs::remove_file(bin.join("credentials.json")).unwrap();
        source.path.pop();
        fs::create_dir(app.join("cmd")).unwrap();
        fs::write(app.join("cmd").join(".env"), "synthetic").unwrap();
        assert!(
            source.auto_roots(&[], &project).is_empty(),
            "implicit cmd search path"
        );
        fs::remove_file(app.join("cmd").join(".env")).unwrap();
        fs::write(workspace.join("marker.txt"), "synthetic").unwrap();
        fs::hard_link(workspace.join("marker.txt"), app.join("alias.txt")).unwrap();
        assert!(
            source.auto_roots(&[], &project).is_empty(),
            "hard-linked data"
        );
        fs::remove_file(app.join("alias.txt")).unwrap();
        fs::remove_file(app.join("launcher.exe")).unwrap();
        source.path = vec![bin.clone()];
        for file in [
            "id_ed25519",
            "credentials.toml",
            "archive.p12",
            "store.KDBX",
        ] {
            fs::write(app.join(file), "synthetic").unwrap();
            assert!(source.auto_roots(&[], &project).is_empty());
            fs::remove_file(app.join(file)).unwrap();
        }
        assert_eq!(source.auto_roots(&[], &project), std::slice::from_ref(&app));
        assert!(
            source
                .auto_roots(&[app.join("foreign project")], &project)
                .is_empty()
        );
        project.excluded_tool_roots.push(bin.clone());
        assert!(source.auto_roots(&[], &project).is_empty());
        project.excluded_tool_roots.clear();
        project.tool_roots.push(bin.clone());
        assert!(source.auto_roots(&[], &project).is_empty());
        project.tool_roots.clear();
        project.auto_user_tools = false;
        assert!(source.auto_roots(&[], &project).is_empty());
        project.auto_user_tools = true;
        source.programs = Some(app.clone());
        assert!(source.auto_roots(&[], &project).is_empty());
        source.programs = Some(base);
        let next = temp.join("Programs").join("另一版本");
        let newer_bin = next.join("bin");
        fs::create_dir_all(&newer_bin).unwrap();
        fs::write(newer_bin.join("unlisted.exe"), "new version").unwrap();
        source.path = vec![newer_bin.clone()];
        assert!(source.auto_roots(&[], &project).is_empty());
        source.installed = vec![next.clone()];
        assert_eq!(source.auto_roots(&[], &project), [next]);
        fs::remove_file(newer_bin.join("unlisted.exe")).unwrap();
        assert!(source.auto_roots(&[], &project).is_empty());
        fs::remove_dir_all(temp).unwrap();
    }
}
