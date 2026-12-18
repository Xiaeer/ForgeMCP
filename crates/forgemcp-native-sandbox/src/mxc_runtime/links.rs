//! MXC authorizes names. An existing NTFS file with multiple names can
//! otherwise expose project-external data or alias a protected .git file.
//! Walk metadata, never file contents or directory junction targets. Check
//! once per helper invocation (a Git operation may spawn several processes).
use super::*;
use forgemcp_platform::project_file_links;
use std::sync::Mutex;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;

struct LinkCheck<'a> {
    root: &'a Path,
    root_handle: &'a File,
    metadata: PathBuf,
    checked: Mutex<BTreeSet<(u64, u64)>>,
}

pub(super) fn validate_project_links(root: &Path, root_handle: &File) -> Result<(), String> {
    let check = LinkCheck {
        root,
        root_handle,
        metadata: root.join(".git"),
        checked: Mutex::default(),
    };
    // Keep each parent pinned until all its entries have been checked. Divide
    // the directories at each depth between a few workers. No trust survives
    // this helper invocation, including for build outputs and .git.
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    let mut pending = vec![root.to_owned()];
    while !pending.is_empty() {
        let dirs = std::mem::take(&mut pending);
        if workers == 1 || dirs.len() < 4 {
            for dir in dirs {
                check.directory(&dir, &mut pending)?;
            }
            continue;
        }
        let next = AtomicUsize::new(0);
        let scan = || -> Result<Vec<PathBuf>, String> {
            let mut children = Vec::new();
            while let Some(dir) = dirs.get(next.fetch_add(1, Ordering::Relaxed)) {
                check.directory(dir, &mut children)?;
            }
            Ok(children)
        };
        std::thread::scope(|scope| -> Result<(), String> {
            // The calling thread participates and handles any unclaimed work
            // if the OS cannot allocate an additional thread.
            let handles = (1..workers)
                .filter_map(|_| std::thread::Builder::new().spawn_scoped(scope, scan).ok())
                .collect::<Vec<_>>();
            pending = scan()?;
            for handle in handles {
                pending.extend(handle.join().map_err(|_| "MXC link check interrupted")??);
            }
            Ok(())
        })?;
    }
    Ok(())
}

impl LinkCheck<'_> {
    fn directory(&self, dir: &Path, pending: &mut Vec<PathBuf>) -> Result<(), String> {
        let pin =
            open_directory_no_follow(dir).map_err(|_| "MXC cannot check a project directory")?;
        if file_identity(&pin)
            .map_err(|_| "MXC directory identity unavailable")?
            .reparse_point
        {
            return Err("MXC project directory changed during validation".into());
        }
        let entries = fs::read_dir(dir).map_err(|_| "MXC cannot enumerate project links")?;
        let in_git = is_at_or_below(dir, &self.metadata);
        for entry in entries {
            let entry = entry.map_err(|_| "MXC cannot inspect a project entry")?;
            let path = entry.path();
            let info = match entry.metadata() {
                Ok(info) => info,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err("MXC cannot inspect a project entry".into()),
            };
            if info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                if in_git {
                    return Err("MXC refuses reparse points in Git metadata".into());
                }
                continue;
            }
            if info.is_dir() {
                pending.push(path);
                continue;
            }
            let file = match OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
                .open(&path)
            {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err("MXC cannot verify a project file's link count".into()),
            };
            let identity = file_identity(&file).map_err(|_| "MXC file identity unavailable")?;
            if identity.reparse_point || identity.links == 0 {
                return Err("MXC file changed during link validation".into());
            }
            if identity.links == 1
                || !self
                    .checked
                    .lock()
                    .map_err(|_| "MXC link check interrupted")?
                    .insert((identity.device, identity.file))
            {
                continue;
            }
            let error = || {
                format!(
                    "MXC refused a hard link outside the project or across the Git boundary: {}",
                    path.strip_prefix(self.root)
                        .unwrap_or(Path::new("unknown"))
                        .display()
                )
            };
            let aliases =
                project_file_links(self.root_handle, &file, identity).map_err(|_| error())?;
            let protected = in_git
                || entry
                    .file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(".git");
            if aliases.relative_paths().iter().any(|alias| {
                alias.components().next().is_some_and(|part| {
                    part.as_os_str()
                        .to_string_lossy()
                        .eq_ignore_ascii_case(".git")
                }) != protected
            }) {
                return Err(error());
            }
            // Drop link guards after classification. Keeping delete-denying
            // handles for the command would prevent Cargo updating its target.
        }
        Ok(())
    }
}
