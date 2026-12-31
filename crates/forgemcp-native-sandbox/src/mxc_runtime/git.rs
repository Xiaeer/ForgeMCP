use super::*;

mod identity;

fn git_tool(config: &RuntimeConfig) -> Result<&Tool, String> {
    config
        .git
        .as_ref()
        .ok_or_else(|| "Git is unavailable in the registered sandbox PATH".into())
}

fn common_git_args(project_root: &Path) -> Vec<String> {
    [
        "--no-pager".to_owned(),
        "--no-optional-locks".to_owned(),
        "--literal-pathspecs".to_owned(),
        "-c".to_owned(),
        "core.hooksPath=NUL".to_owned(),
        "-c".to_owned(),
        "core.fsmonitor=false".to_owned(),
        // Git's private object paths include the data root and per-call scratch.
        // Opt in for controlled Git only, without changing any saved config.
        "-c".to_owned(),
        "core.longpaths=true".to_owned(),
        "-c".to_owned(),
        "core.attributesFile=NUL".to_owned(),
        "-c".to_owned(),
        "core.excludesFile=NUL".to_owned(),
        "-c".to_owned(),
        "credential.helper=".to_owned(),
        "-c".to_owned(),
        "diff.external=".to_owned(),
        "-c".to_owned(),
        "diff.trustExitCode=false".to_owned(),
        "-c".to_owned(),
        "commit.gpgsign=false".to_owned(),
        "-c".to_owned(),
        "tag.gpgsign=false".to_owned(),
        "-c".to_owned(),
        "protocol.file.allow=never".to_owned(),
        "-c".to_owned(),
        "protocol.ext.allow=never".to_owned(),
        "-c".to_owned(),
        format!("safe.directory={}", project_root.display()),
        "-c".to_owned(),
        format!("core.worktree={}", project_root.display()),
        "-c".to_owned(),
        "core.bare=false".to_owned(),
        "-c".to_owned(),
        "submodule.recurse=false".to_owned(),
        "-c".to_owned(),
        "fetch.recurseSubmodules=false".to_owned(),
    ]
    .into_iter()
    .collect()
}

fn run_git(
    config: &RuntimeConfig,
    args: &[String],
    display: &str,
    extra_environment: &HashMap<String, String>,
) -> Result<CommandResult, String> {
    let cwd = working_directory(config, Path::new("."))?;
    let mut all = common_git_args(&config.project_root.path);
    all.extend_from_slice(args);
    let mut environment = extra_environment.clone();
    environment.insert("GIT_OPTIONAL_LOCKS".into(), "0".into());
    environment.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    environment.insert("GIT_CONFIG_GLOBAL".into(), "NUL".into());
    environment.insert(
        "GIT_DIR".into(),
        config
            .project_root
            .path
            .join(".git")
            .to_string_lossy()
            .into_owned(),
    );
    environment.insert(
        "GIT_WORK_TREE".into(),
        config.project_root.path.to_string_lossy().into_owned(),
    );
    Ok(run_command(
        config,
        git_tool(config)?,
        RunSpec {
            access: "git",
            args: &all,
            cwd: &cwd,
            display_command: display,
            timeout_seconds: 60,
            extra_environment: environment,
            allow_git_capability: true,
            shell_network: None,
        },
    )?
    .command)
}

fn validate_git_repository(config: &RuntimeConfig) -> Result<&Path, String> {
    if config.git_metadata.kind != GitMetadataKind::Directory {
        return Err("controlled Git is unavailable for linked worktrees".into());
    }
    validate_git_boundary(&config.git_metadata)?;
    for forbidden in ["commondir", "objects/info/alternates", "modules"] {
        if config.git_metadata.path.join(forbidden).exists() {
            return Err("Git repository uses unsupported external metadata".into());
        }
    }
    let config_path = config.git_metadata.path.join("config");
    match fs::read_to_string(&config_path) {
        Ok(content) => {
            if content.len() > 1024 * 1024
                || content.lines().any(|line| {
                    let line = line.trim_start().to_ascii_lowercase();
                    !line.starts_with(['#', ';'])
                        && (line.starts_with("[include") || line.starts_with("include."))
                })
            {
                return Err("Git configuration includes are not supported".into());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Git configuration could not be inspected".into()),
    }
    let head = fs::read_to_string(config.git_metadata.path.join("HEAD"))
        .map_err(|_| "Git HEAD could not be read".to_string())?;
    if !head.trim().starts_with("ref: refs/heads/") {
        return Err("detached or external Git HEAD is not supported".into());
    }
    Ok(&config.git_metadata.path)
}

fn git_oid(result: &CommandResult, failure: &str) -> Result<String, String> {
    if result.timed_out {
        return Err(format!("{} timed out", result.command));
    }
    if result.truncated {
        return Err(format!("{} output was truncated", result.command));
    }
    if result.exit_code != Some(0) {
        // stderr can contain a host path or personal data.
        return Err(format!("{} failed", result.command));
    }
    let oid = result.stdout.trim();
    if !(oid.len() == 40 || oid.len() == 64) || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(failure.into());
    }
    Ok(oid.to_ascii_lowercase())
}

fn logical_index_revision(tree_oid: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"forgemcp-git-index-tree-v1\0");
    digest.update(tree_oid.as_bytes());
    hex::encode(digest.finalize())
}

fn git_scratch(config: &RuntimeConfig, label: &str) -> Result<PathBuf, String> {
    let nonce = GIT_SCRATCH_NONCE.fetch_add(1, Ordering::Relaxed);
    let path = config.scratch_root.join(format!("{label}-{nonce}"));
    fs::create_dir(&path).map_err(|_| "Git scratch could not be created".to_string())?;
    Ok(path)
}

fn copy_index_snapshot(index: &Path, temporary: &Path) -> Result<(), String> {
    match File::open(index) {
        Ok(mut source) => {
            let metadata = source
                .metadata()
                .map_err(|_| "Git index snapshot could not be inspected".to_string())?;
            if !metadata.is_file()
                || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || metadata.len() > 512 * 1024 * 1024
            {
                return Err("Git index is not a bounded regular file".into());
            }
            let mut destination = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(temporary)
                .map_err(|_| "Git index snapshot could not be created".to_string())?;
            std::io::copy(&mut source, &mut destination)
                .map_err(|_| "Git index snapshot could not be copied".to_string())?;
            destination
                .sync_all()
                .map_err(|_| "Git index snapshot could not be synchronized".to_string())?;
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("Git index snapshot could not be opened".into()),
    }
}

fn git_index_revision(config: &RuntimeConfig, index: &Path) -> Result<String, String> {
    let scratch = git_scratch(config, "index-revision")?;
    let physical_index = scratch.join("index");
    let physical_objects = scratch.join("objects");
    fs::create_dir(&physical_objects)
        .map_err(|_| "Git object scratch could not be created".to_string())?;
    copy_index_snapshot(index, &physical_index)?;
    let mut environment = HashMap::new();
    environment.insert(
        "GIT_INDEX_FILE".into(),
        physical_index.to_string_lossy().into_owned(),
    );
    environment.insert(
        "GIT_OBJECT_DIRECTORY".into(),
        physical_objects.to_string_lossy().into_owned(),
    );
    environment.insert(
        "GIT_ALTERNATE_OBJECT_DIRECTORIES".into(),
        config
            .project_root
            .path
            .join(".git")
            .join("objects")
            .to_string_lossy()
            .into_owned(),
    );
    if !physical_index.exists() {
        let initialized = run_git(
            config,
            &["read-tree".into(), "--empty".into()],
            "git read-tree --empty",
            &environment,
        )?;
        if initialized.exit_code != Some(0) {
            return Err("Git empty index snapshot could not be initialized".into());
        }
    }
    let tree = run_git(
        config,
        &["write-tree".into()],
        "git write-tree",
        &environment,
    )?;
    if tree.exit_code != Some(0) {
        return Err("Git could not write the private index tree".into());
    }
    Ok(logical_index_revision(&git_oid(
        &tree,
        "Git staged tree returned an invalid object ID",
    )?))
}

fn git_revisions(config: &RuntimeConfig) -> Result<(String, String, String), String> {
    let git_dir = validate_git_repository(config)?;
    let head_text = fs::read_to_string(git_dir.join("HEAD"))
        .map_err(|_| "Git HEAD could not be read".to_string())?;
    let branch_ref = head_text
        .trim()
        .strip_prefix("ref: ")
        .ok_or("detached HEAD is not supported")?
        .to_owned();
    if !branch_ref.starts_with("refs/heads/") {
        return Err("Git HEAD reference is unsupported".into());
    }
    let result = run_git(
        config,
        &["rev-parse".into(), "--verify".into(), "HEAD".into()],
        "git rev-parse HEAD",
        &HashMap::new(),
    )?;
    let head = if result.exit_code == Some(0) {
        git_oid(&result, "Git HEAD returned an invalid object ID")?
    } else {
        "unborn".into()
    };
    let index = git_index_revision(config, &git_dir.join("index"))?;
    Ok((head, index, branch_ref))
}

fn require_git_revisions(
    actual: &(String, String, String),
    expected_head: &str,
    expected_index: &str,
) -> Result<(), String> {
    if actual.0 != expected_head || actual.1 != expected_index {
        return Err("Git HEAD or index revision changed; refresh git_status".into());
    }
    Ok(())
}

fn safe_git_relative(value: &str, allow_dot: bool) -> Result<String, String> {
    let path = safe_relative(value)?;
    if path == Path::new(".") {
        return if allow_dot {
            Ok(".".into())
        } else {
            Err("Git path must identify a project entry".into())
        };
    }
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        let part = part.to_string_lossy();
        if part.eq_ignore_ascii_case(".git")
            || part.eq_ignore_ascii_case(".forgemcp")
            || part.eq_ignore_ascii_case(".godot")
        {
            return Err("Git path addresses protected project metadata".into());
        }
        parts.push(part.into_owned());
    }
    if parts.is_empty() {
        Err("Git path must identify a project entry".into())
    } else {
        Ok(parts.join("/"))
    }
}

pub(super) fn git_status(config: &RuntimeConfig) -> Result<Value, String> {
    let baseline = git_revisions(config)?;
    let result = run_git(
        config,
        &[
            "status".into(),
            "--porcelain=v1".into(),
            "-z".into(),
            "--branch".into(),
            "--untracked-files=all".into(),
        ],
        "git status",
        &HashMap::new(),
    )?;
    if result.exit_code != Some(0) || result.truncated {
        return Err("Git status failed".into());
    }
    let current = git_revisions(config)?;
    if baseline != current {
        return Err(
            "Git HEAD or index changed while status was collected; retry git_status".into(),
        );
    }
    let records = result
        .stdout
        .split('\0')
        .filter(|item| !item.is_empty())
        .collect::<Vec<_>>();
    let mut entries = Vec::new();
    let mut branch = None;
    let mut cursor = 0usize;
    if records.first().is_some_and(|line| line.starts_with("## ")) {
        branch = Some(records[0][3..].to_owned());
        cursor = 1;
    }
    while cursor < records.len() {
        let line = records[cursor];
        if line.len() < 3 {
            return Err("Git status returned malformed data".into());
        }
        let x = &line[0..1];
        let y = &line[1..2];
        let path = safe_git_relative(&line[3..], false)?;
        entries.push(json!({ "indexStatus": x, "workTreeStatus": y, "path": path }));
        cursor += if matches!(x, "R" | "C") || matches!(y, "R" | "C") {
            2
        } else {
            1
        };
    }
    Ok(json!({
        "isRepository": true,
        "branch": branch,
        "headRevision": current.0,
        "indexRevision": current.1,
        "clean": entries.is_empty(),
        "entries": entries
    }))
}

pub(super) fn git_diff(
    config: &RuntimeConfig,
    path: Option<&str>,
    staged: bool,
) -> Result<Value, String> {
    validate_git_repository(config)?;
    let mut args = vec![
        "diff".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--submodule=short".into(),
    ];
    if staged {
        args.push("--cached".into());
    }
    args.push("--".into());
    if let Some(path) = path {
        args.push(safe_git_relative(path, true)?);
    }
    serde_json::to_value(run_git(config, &args, "git diff", &HashMap::new())?)
        .map_err(|_| "Git diff result could not be encoded".to_string())
}

struct LockedStageFile {
    file: File,
    sha256: String,
    bytes: u64,
}

fn hash_locked_file(file: &mut File) -> Result<(u64, String), String> {
    file.seek(SeekFrom::Start(0))
        .map_err(|_| "Git stage path could not be rewound".to_string())?;
    let mut total = 0u64;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|_| "Git stage path could not be read".to_string())?;
        if read == 0 {
            break;
        }
        total = total
            .checked_add(read as u64)
            .ok_or("Git stage path size overflowed")?;
        if total > MAX_GIT_STAGE_FILE_BYTES {
            return Err("Git stage file byte limit was exceeded".into());
        }
        digest.update(&buffer[..read]);
    }
    Ok((total, hex::encode(digest.finalize())))
}

fn lock_stage_file(path: &Path, expected: Option<&str>) -> Result<Option<LockedStageFile>, String> {
    let mut file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ_ONLY)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && expected.is_none() => {
            return Ok(None);
        }
        Err(_) => return Err("Git stage path could not be locked".into()),
    };
    let metadata = file
        .metadata()
        .map_err(|_| "Git stage path could not be inspected".to_string())?;
    let identity = file_identity(&file)
        .map_err(|_| "Git stage path identity could not be inspected".to_string())?;
    if !metadata.is_file()
        || identity.reparse_point
        || identity.links != 1
        || metadata.len() > MAX_GIT_STAGE_FILE_BYTES
    {
        return Err("Git stage accepts only bounded single-link regular files".into());
    }
    let (bytes, sha256) = hash_locked_file(&mut file)?;
    if expected.is_some_and(|value| value != sha256) {
        return Err("Git stage path revision changed; refresh git_status".into());
    }
    Ok(Some(LockedStageFile {
        file,
        sha256,
        bytes,
    }))
}

fn revalidate_stage_file(file: &mut LockedStageFile) -> Result<(), String> {
    let (bytes, sha256) = hash_locked_file(&mut file.file)?;
    if bytes != file.bytes || sha256 != file.sha256 {
        return Err("Git stage path changed while the index was prepared".into());
    }
    Ok(())
}

fn root_stage_candidates(config: &RuntimeConfig) -> Result<Vec<String>, String> {
    let result = run_git(
        config,
        &[
            "ls-files".into(),
            "-c".into(),
            "-o".into(),
            "--exclude-standard".into(),
            "-z".into(),
            "--".into(),
            ".".into(),
        ],
        "git stage candidates",
        &HashMap::new(),
    )?;
    if result.exit_code != Some(0) || result.truncated {
        return Err("Git stage candidates could not be collected".into());
    }
    let mut paths = BTreeSet::new();
    for path in result.stdout.split('\0').filter(|path| !path.is_empty()) {
        paths.insert(safe_git_relative(path, false)?);
        if paths.len() > MAX_GIT_PATHS {
            return Err("Git root staging exceeded the path limit".into());
        }
    }
    Ok(paths.into_iter().collect())
}

fn reject_git_filters(config: &RuntimeConfig, paths: &[String]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    let mut args = vec![
        "check-attr".into(),
        "-z".into(),
        "filter".into(),
        "--".into(),
    ];
    args.extend(paths.iter().cloned());
    let result = run_git(config, &args, "git check-attr filter", &HashMap::new())?;
    if result.exit_code != Some(0) || result.truncated || !result.stderr.is_empty() {
        return Err("Git stage filter attributes could not be inspected".into());
    }
    let mut fields = result.stdout.split('\0').collect::<Vec<_>>();
    if fields.last() == Some(&"") {
        fields.pop();
    }
    if fields.len() != paths.len() * 3 {
        return Err("Git stage filter attributes returned malformed data".into());
    }
    for record in fields.chunks_exact(3) {
        if record[1] != "filter" || !matches!(record[2], "unspecified" | "unset") {
            return Err("Git stage rejects repository-controlled filters".into());
        }
    }
    Ok(())
}

struct IndexLock {
    path: PathBuf,
    installed: bool,
}

impl IndexLock {
    fn acquire(git_dir: &Path) -> Result<Self, String> {
        let path = git_dir.join("index.lock");
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|_| "Git index is locked by another operation".to_string())?;
        Ok(Self {
            path,
            installed: false,
        })
    }

    fn install<T>(
        mut self,
        temporary: &Path,
        git_dir: &Path,
        verify: impl FnOnce(&Path) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut source = File::open(temporary)
            .map_err(|_| "Git temporary index could not be opened".to_string())?;
        let mut destination = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.path)
            .map_err(|_| "Git index lock could not be opened".to_string())?;
        std::io::copy(&mut source, &mut destination)
            .map_err(|_| "Git index lock could not be written".to_string())?;
        destination
            .sync_all()
            .map_err(|_| "Git index lock could not be synchronized".to_string())?;
        drop(destination);
        // Compute the receipt from the pending bytes. If verification fails,
        // Drop removes only index.lock and the live index is still untouched.
        let receipt = verify(&self.path)?;
        atomic_replace_file(&self.path, &git_dir.join("index"))
            .map_err(|_| "Git index could not be atomically installed".to_string())?;
        self.installed = true;
        Ok(receipt)
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if !self.installed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(super) fn git_stage_or_unstage(
    config: &RuntimeConfig,
    paths: &[GitStagePath],
    expected_head: &str,
    expected_index: &str,
    unstage: bool,
) -> Result<Value, String> {
    if paths.is_empty() || paths.len() > MAX_GIT_PATHS {
        return Err("Git path count is outside the allowed range".into());
    }
    let safe_paths = paths
        .iter()
        .map(|path| safe_git_relative(&path.path, true))
        .collect::<Result<Vec<_>, _>>()?;
    let root = safe_paths.iter().any(|path| path == ".");
    if root && safe_paths.len() != 1 {
        return Err("Git root staging must be the sole path".into());
    }
    let git_dir = validate_git_repository(config)?;
    let index_lock = IndexLock::acquire(git_dir)?;
    let baseline = git_revisions(config)?;
    require_git_revisions(&baseline, expected_head, expected_index)?;
    let candidates = if unstage {
        Vec::new()
    } else if root {
        root_stage_candidates(config)?
    } else {
        safe_paths.clone()
    };
    reject_git_filters(config, &candidates)?;
    let mut locked = Vec::new();
    let mut aggregate = 0u64;
    if !unstage {
        for candidate in &candidates {
            let expected = if root {
                None
            } else {
                paths[safe_paths
                    .iter()
                    .position(|path| path == candidate)
                    .unwrap()]
                .expected_revision
                .as_deref()
            };
            let file = lock_stage_file(&config.project_root.path.join(candidate), expected)?;
            if let Some(file) = file {
                aggregate = aggregate
                    .checked_add(file.bytes)
                    .ok_or("Git stage aggregate size overflowed")?;
                if aggregate > MAX_GIT_STAGE_BYTES {
                    return Err("Git stage aggregate byte limit was exceeded".into());
                }
                locked.push(file);
            }
        }
    }
    let scratch = git_scratch(config, if unstage { "unstage" } else { "stage" })?;
    let physical_temporary = scratch.join("index");
    copy_index_snapshot(&git_dir.join("index"), &physical_temporary)?;
    let mut environment = HashMap::new();
    environment.insert(
        "GIT_INDEX_FILE".into(),
        physical_temporary.to_string_lossy().into_owned(),
    );
    if !physical_temporary.exists() {
        let initialized = run_git(
            config,
            &["read-tree".into(), "--empty".into()],
            "git read-tree --empty",
            &environment,
        )?;
        if initialized.exit_code != Some(0) {
            return Err("Git temporary index could not be initialized".into());
        }
    }
    let mut args = if unstage {
        vec!["reset".into(), "-q".into(), "HEAD".into(), "--".into()]
    } else {
        vec!["add".into(), "--all".into(), "--".into()]
    };
    args.extend(safe_paths.iter().cloned());
    let result = run_git(
        config,
        &args,
        if unstage { "git unstage" } else { "git stage" },
        &environment,
    )?;
    if result.exit_code != Some(0) || result.truncated {
        return Err(if unstage {
            "Git unstage failed"
        } else {
            "Git stage failed"
        }
        .into());
    }
    for file in &mut locked {
        revalidate_stage_file(file)?;
    }
    let (head, index) = index_lock.install(&physical_temporary, git_dir, |pending| {
        let index = git_index_revision(config, pending)?;
        let current = git_revisions(config)?;
        require_git_revisions(&current, expected_head, expected_index)?;
        if current.2 != baseline.2 {
            return Err("Git branch changed concurrently; refresh git_status".into());
        }
        Ok((current.0, index))
    })?;
    Ok(json!({
        "headRevision": head,
        "indexRevision": index,
        "paths": safe_paths
    }))
}

pub(super) fn git_commit(
    config: &RuntimeConfig,
    message: &str,
    expected_head: &str,
    expected_index: &str,
) -> Result<Value, String> {
    if message.trim().is_empty() || message.len() > 10_000 || message.contains('\0') {
        return Err("Git commit message is invalid".into());
    }
    let baseline = git_revisions(config)?;
    require_git_revisions(&baseline, expected_head, expected_index)?;
    let identity = identity::commit_environment(config)?;
    let tree = run_git(
        config,
        &["write-tree".into()],
        "git write-tree",
        &HashMap::new(),
    )?;
    let tree = git_oid(&tree, "Git staged tree returned an invalid object ID")?;
    if baseline.0 != "unborn" {
        let parent_tree = run_git(
            config,
            &["rev-parse".into(), "--verify".into(), "HEAD^{tree}".into()],
            "git rev-parse HEAD tree",
            &HashMap::new(),
        )?;
        if git_oid(
            &parent_tree,
            "Git parent tree returned an invalid object ID",
        )? == tree
        {
            return Err("Git staged tree has no changes to commit".into());
        }
    }
    let mut args = vec!["commit-tree".into(), tree, "-m".into(), message.to_owned()];
    if baseline.0 != "unborn" {
        args.extend(["-p".into(), baseline.0.clone()]);
    }
    let commit = run_git(config, &args, "git commit-tree", &identity)?;
    let oid = git_oid(&commit, "Git commit-tree returned an invalid object ID")?;
    let current = git_revisions(config)?;
    require_git_revisions(&current, expected_head, expected_index)?;
    if current.2 != baseline.2 {
        return Err("Git branch changed concurrently; refresh git_status".into());
    }
    let old = if baseline.0 == "unborn" {
        "0000000000000000000000000000000000000000".to_owned()
    } else {
        baseline.0.clone()
    };
    let update = run_git(
        config,
        &["update-ref".into(), baseline.2.clone(), oid, old],
        "git update-ref",
        &identity,
    )?;
    if update.exit_code != Some(0) || update.truncated {
        return Err("Git reference update failed".into());
    }
    let updated = git_revisions(config)?;
    if updated.1 != expected_index {
        return Err("Git index changed while the commit was created".into());
    }
    Ok(json!({
        "previousHeadRevision": baseline.0,
        "headRevision": updated.0,
        "indexRevision": updated.1,
        "message": message
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_commit_is_distinct_from_invalid_success_output() {
        let mut result = CommandResult {
            command: "git commit-tree".into(),
            exit_code: Some(128),
            signal: None,
            timed_out: false,
            truncated: false,
            output_limit_exceeded: false,
            termination_requested_by_server: false,
            termination_reason: None,
            duration_ms: 1,
            stdout: String::new(),
            stderr: "private diagnostics".into(),
        };
        assert_eq!(
            git_oid(&result, "invalid OID").unwrap_err(),
            "git commit-tree failed"
        );
        result.exit_code = Some(0);
        assert_eq!(git_oid(&result, "invalid OID").unwrap_err(), "invalid OID");
        result.stdout = "a".repeat(40);
        assert_eq!(git_oid(&result, "invalid OID").unwrap(), result.stdout);
    }

    #[test]
    fn failed_candidate_verification_preserves_index_and_releases_lock() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("forgemcp-index-{}-{unique}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let index = dir.join("index");
        let candidate = dir.join("candidate");
        fs::write(&index, b"original").unwrap();
        fs::write(&candidate, b"pending").unwrap();

        let error = IndexLock::acquire(&dir)
            .unwrap()
            .install(&candidate, &dir, |pending| {
                assert_eq!(fs::read(pending).unwrap(), b"pending");
                assert_eq!(fs::read(&index).unwrap(), b"original");
                Err::<(), _>("tree failed".to_owned())
            })
            .unwrap_err();
        assert_eq!(error, "tree failed");
        assert_eq!(fs::read(&index).unwrap(), b"original");
        assert!(!dir.join("index.lock").exists());

        let receipt = IndexLock::acquire(&dir)
            .unwrap()
            .install(&candidate, &dir, |pending| Ok(fs::read(pending).unwrap()))
            .unwrap();
        assert_eq!(receipt, b"pending");
        assert_eq!(fs::read(&index).unwrap(), receipt);
        assert!(!dir.join("index.lock").exists());
        fs::remove_file(candidate).unwrap();
        fs::remove_file(index).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn controlled_git_policy_disables_external_code_and_recursive_transport() {
        let project_root = Path::new(r"D:\project");
        let args = common_git_args(project_root);
        for required in [
            "core.hooksPath=NUL",
            "core.longpaths=true",
            "credential.helper=",
            "diff.external=",
            "commit.gpgsign=false",
            "protocol.file.allow=never",
            "protocol.ext.allow=never",
            "submodule.recurse=false",
            "fetch.recurseSubmodules=false",
        ] {
            assert!(
                args.iter().any(|argument| argument == required),
                "{required}"
            );
        }
        for required in [
            format!("safe.directory={}", project_root.display()),
            format!("core.worktree={}", project_root.display()),
        ] {
            assert!(
                args.iter().any(|argument| argument == &required),
                "{required}"
            );
        }
    }

    #[test]
    fn controlled_git_paths_reject_metadata_and_escape() {
        assert_eq!(
            safe_git_relative("src/main.rs", false).unwrap(),
            "src/main.rs"
        );
        assert!(safe_git_relative(".git/config", false).is_err());
        assert!(safe_git_relative("src/.git/config", false).is_err());
        assert!(safe_git_relative("../outside", false).is_err());
        assert!(safe_git_relative(".", false).is_err());
        assert_eq!(safe_git_relative(".", true).unwrap(), ".");
    }
}
