use crate::config::WorkspaceMode;
use crate::project_registry::shell_network::VERIFIED_EXECUTION_NETWORK_COMBINATIONS;
use crate::project_registry::{
    ProjectRecord, ProjectRegistrySnapshot, ShellNetworkLaunchGrant, current_registry_marker,
    lease_after_idle_release, normalize_project_alias,
};
use crate::read_limiter::{READ_BUSY_MESSAGE, ReadLimiter, ReadPermit};
use crate::task_manager::{ExecutionTaskManager, NetworkLaunchVerifier};
use anyhow::{Context, Result};
use forgemcp_history::ProjectHistory;
use forgemcp_protocol::shell_network_request::ShellNetworkRequestV1;
use forgemcp_runner::{IsolatedRunner, MxcRunner, NativeShellAccess, RunnerError};
use forgemcp_workspace::SafeFs;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use tokio::sync::{Mutex as AsyncMutex, OnceCell, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;

const MIN_EXECUTION_SLOTS: usize = 2;
const MAX_EXECUTION_SLOTS: usize = 5;
const CONTEXT_CANCELLED: &str = "The project read was cancelled.";
const GATEWAY_CLOSED: &str = "Project gateway is closed.";

pub struct ProjectExecution {
    pub runner: Arc<dyn IsolatedRunner>,
    pub tasks: Arc<ExecutionTaskManager>,
}

pub struct ProjectContext {
    pub record: ProjectRecord,
    pub mode: WorkspaceMode,
    pub workspace: Arc<SafeFs>,
    pub(crate) history: Option<Arc<ProjectHistory>>,
    pub(crate) mutation_gate: Arc<AsyncMutex<()>>,
    execution: OnceCell<Arc<ProjectExecution>>,
    execution_failed: AtomicBool,
    _lease: File,
}

impl ProjectContext {
    pub(crate) fn execution(&self) -> Option<&Arc<ProjectExecution>> {
        self.execution.get()
    }

    pub(crate) fn execution_failed(&self) -> bool {
        self.execution_failed.load(Ordering::Acquire)
    }

    // The gateway owns the context exclusively here. Handlers may still own
    // individual resources after dispatch, including detached blocking jobs.
    // An initialized task manager holds one extra workspace, gate and runner.
    #[cfg(windows)]
    fn idle(&mut self) -> bool {
        let mut owners = 1;
        if let Some(execution) = self.execution.get_mut() {
            let Some(execution) = Arc::get_mut(execution) else {
                return false;
            };
            if Arc::get_mut(&mut execution.tasks).is_none()
                || Arc::strong_count(&execution.runner) != 2
            {
                return false;
            }
            owners += 1;
        }
        Arc::strong_count(&self.workspace) == owners
            && Arc::strong_count(&self.mutation_gate) == owners
            && self
                .history
                .as_mut()
                .is_none_or(|history| Arc::get_mut(history).is_some())
    }

    fn execution_failure(
        &self,
        message: &'static str,
        error: impl std::fmt::Display,
    ) -> &'static str {
        // Full diagnostics stay local; MCP errors must not expose host paths.
        crate::diagnostics::execution_failure(&error);
        self.execution_failed.store(true, Ordering::Release);
        message
    }
}

struct ProjectEntry {
    record: ProjectRecord,
    context: OnceLock<Arc<ProjectContext>>,
    initialization: Arc<AsyncMutex<()>>,
}

struct GatewayState {
    snapshot: ProjectRegistrySnapshot,
    projects: BTreeMap<String, ProjectRecord>,
    entries: BTreeMap<String, Arc<ProjectEntry>>,
    closed: bool,
}

#[cfg(test)]
#[derive(Clone, Copy, Eq, PartialEq)]
enum InitializationPhase {
    BeforeLease,
    AfterLease,
    BeforePublish,
}

#[cfg(test)]
type InitializationHook = Arc<dyn Fn(&str, InitializationPhase) + Send + Sync>;

pub struct ProjectGateway {
    max_access: WorkspaceMode,
    client: String,
    data_root: std::path::PathBuf,
    helper_path: std::path::PathBuf,
    execution_limiter: Arc<Semaphore>,
    state: Mutex<GatewayState>,
    lifecycle: Arc<RwLock<()>>,
    shutdown: CancellationToken,
    #[cfg(test)]
    initialization_hook: Mutex<Option<InitializationHook>>,
}

impl ProjectGateway {
    #[cfg(test)]
    pub(crate) fn open(data_root: &Path, max_access: WorkspaceMode) -> Result<Self> {
        Self::open_for_client(data_root, max_access, "local")
    }

    pub fn open_for_client(
        data_root: &Path,
        max_access: WorkspaceMode,
        client: &str,
    ) -> Result<Self> {
        let helper_path = std::env::current_exe()
            .context("ForgeMCP executable path is unavailable")?
            .with_file_name(if cfg!(windows) {
                "forgemcp-native-sandbox.exe"
            } else {
                "forgemcp-native-sandbox"
            });
        Self::open_for_client_with_helper(data_root, max_access, client, helper_path)
    }

    pub fn open_for_client_with_helper(
        data_root: &Path,
        max_access: WorkspaceMode,
        client: &str,
        helper_path: std::path::PathBuf,
    ) -> Result<Self> {
        crate::config::validate_client(client)?;
        let snapshot = ProjectRegistrySnapshot::load(data_root)
            .context("ForgeMCP project registry could not be loaded")?;
        let projects = project_map(&snapshot, client);
        let execution_slots = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(MIN_EXECUTION_SLOTS)
            .clamp(MIN_EXECUTION_SLOTS, MAX_EXECUTION_SLOTS);
        Ok(Self {
            max_access,
            client: client.to_owned(),
            data_root: snapshot.data_root().to_path_buf(),
            helper_path,
            execution_limiter: Arc::new(Semaphore::new(execution_slots)),
            state: Mutex::new(GatewayState {
                snapshot,
                projects,
                entries: BTreeMap::new(),
                closed: false,
            }),
            lifecycle: Arc::new(RwLock::new(())),
            shutdown: CancellationToken::new(),
            #[cfg(test)]
            initialization_hook: Mutex::new(None),
        })
    }

    pub(crate) fn client(&self) -> &str {
        &self.client
    }

    pub(crate) fn max_access(&self) -> WorkspaceMode {
        self.max_access
    }

    pub(crate) fn list_projects(&self) -> Result<(u64, Vec<ProjectRecord>), &'static str> {
        let mut state = self.lock_state()?;
        if state.closed {
            return Err(GATEWAY_CLOSED);
        }
        self.refresh(&mut state)?;
        Ok((
            state.snapshot.generation(),
            state.projects.values().cloned().collect(),
        ))
    }

    pub async fn project_context(
        self: &Arc<Self>,
        alias: &str,
        reads: &ReadLimiter,
        read_permit: Option<&ReadPermit>,
        cancellation: &CancellationToken,
    ) -> Result<Arc<ProjectContext>, &'static str> {
        let shutdown = reads.shutdown_token();
        if cancellation.is_cancelled() || shutdown.is_cancelled() {
            return Err(CONTEXT_CANCELLED);
        }
        let alias = normalize_project_alias(alias).map_err(|_| "Project alias is invalid.")?;
        let registry_phase = crate::diagnostics::phase("project_registry");
        let entry = self.project_entry(&alias)?;
        drop(registry_phase);
        if let Some(context) = entry.context.get() {
            return Ok(context.clone());
        }
        // Capability calls only enter the read queue when their project is cold.
        let permit = match read_permit {
            Some(permit) => permit.clone(),
            None => {
                let _phase = crate::diagnostics::phase("project_read_queue_wait");
                tokio::select! {
                biased;
                () = self.shutdown.cancelled() => return Err(GATEWAY_CLOSED),
                permit = reads.acquire(cancellation) => permit.map_err(|error| {
                    if error.is_cancelled() { CONTEXT_CANCELLED } else { READ_BUSY_MESSAGE }
                })?,
                }
            }
        };
        let wait_phase = crate::diagnostics::phase("project_initialization_lock_wait");
        let initialization = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(GATEWAY_CLOSED),
            () = cancellation.cancelled() => return Err(CONTEXT_CANCELLED),
            () = shutdown.cancelled() => return Err(CONTEXT_CANCELLED),
            guard = entry.initialization.clone().lock_owned() => guard,
        };
        drop(wait_phase);
        if let Some(context) = entry.context.get() {
            self.validate_entry(&alias, &entry)?;
            return Ok(context.clone());
        }
        let wait_phase = crate::diagnostics::phase("project_lifecycle_lock_wait");
        let lifecycle = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(GATEWAY_CLOSED),
            () = cancellation.cancelled() => return Err(CONTEXT_CANCELLED),
            () = shutdown.cancelled() => return Err(CONTEXT_CANCELLED),
            guard = self.lifecycle.clone().read_owned() => guard,
        };
        drop(wait_phase);
        let gateway = self.clone();
        let work_phase = crate::diagnostics::phase("project_initialization");
        let mut work = tokio::task::spawn_blocking(move || {
            crate::diagnostics::blocking_phase(work_phase, || {
                // These guards belong to the real initialization, even if the async
                // caller is dropped. A replacement must not compete for its lease.
                let _initialization = initialization;
                let _lifecycle = lifecycle;
                let _permit = permit;
                gateway.initialize_context(&alias, &entry)
            })
        });
        tokio::select! {
            biased;
            () = self.shutdown.cancelled() => {
                let _ = work.await;
                Err(GATEWAY_CLOSED)
            }
            () = cancellation.cancelled() => {
                let _ = work.await;
                Err(CONTEXT_CANCELLED)
            }
            () = shutdown.cancelled() => {
                let _ = work.await;
                Err(CONTEXT_CANCELLED)
            }
            result = &mut work => result.map_err(|_| "Project initialization stopped unexpectedly.")?,
        }
    }

    fn project_entry(&self, alias: &str) -> Result<Arc<ProjectEntry>, &'static str> {
        let mut state = self.lock_state()?;
        if state.closed {
            return Err(GATEWAY_CLOSED);
        }
        self.refresh(&mut state)?;
        if let Some(entry) = state.entries.get(alias) {
            return Ok(entry.clone());
        }
        let record = state
            .projects
            .get(alias)
            .cloned()
            .ok_or("Project alias is not registered.")?;
        let entry = Arc::new(ProjectEntry {
            record,
            context: OnceLock::new(),
            initialization: Arc::new(AsyncMutex::new(())),
        });
        state.entries.insert(alias.to_owned(), entry.clone());
        Ok(entry)
    }

    fn validate_entry(&self, alias: &str, entry: &Arc<ProjectEntry>) -> Result<(), &'static str> {
        let mut state = self.lock_state()?;
        self.validate_entry_locked(&mut state, alias, entry)
    }

    fn validate_entry_locked(
        &self,
        state: &mut GatewayState,
        alias: &str,
        entry: &Arc<ProjectEntry>,
    ) -> Result<(), &'static str> {
        if state.closed {
            return Err(GATEWAY_CLOSED);
        }
        self.refresh(state)?;
        if !state
            .entries
            .get(alias)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
        {
            return Err("Project registration changed during initialization. Retry the request.");
        }
        Ok(())
    }

    fn initialize_context(
        &self,
        alias: &str,
        entry: &Arc<ProjectEntry>,
    ) -> Result<Arc<ProjectContext>, &'static str> {
        self.validate_entry(alias, entry)?;
        #[cfg(test)]
        self.initialization_checkpoint(alias, InitializationPhase::BeforeLease);
        let record = &entry.record;
        let lease = lease_after_idle_release(&self.data_root, record.project_id)
            .map_err(|_| "Project is active in another ForgeMCP Core process.")?;
        // Removal can win before the lease is acquired. Never open history or
        // publish a context from the stale registry snapshot in that case.
        self.validate_entry(alias, entry)?;
        #[cfg(test)]
        self.initialization_checkpoint(alias, InitializationPhase::AfterLease);
        let workspace = Arc::new(
            SafeFs::open(&record.project_root).map_err(|_| "Project workspace is unavailable.")?,
        );
        let identity = workspace.root_identity();
        if identity != (record.root_identity.device, record.root_identity.file) {
            return Err("Project root identity changed after registration.");
        }
        let mode = self.max_access.min(
            *record
                .client_access
                .get(&self.client)
                .ok_or("Project alias is not registered.")?,
        );
        let history = match mode {
            WorkspaceMode::ReadOnly => None,
            WorkspaceMode::Edit | WorkspaceMode::SandboxedExec => {
                std::fs::create_dir_all(&record.state_root)
                    .map_err(|_| "Project edit state is unavailable.")?;
                Some(Arc::new(
                    ProjectHistory::open(&workspace, &record.state_root)
                        .map_err(|_| "Project edit history is unavailable.")?,
                ))
            }
        };
        let context = Arc::new(ProjectContext {
            mode,
            record: record.clone(),
            workspace,
            history,
            mutation_gate: Arc::new(AsyncMutex::new(())),
            execution: OnceCell::new(),
            execution_failed: AtomicBool::new(false),
            _lease: lease,
        });
        #[cfg(test)]
        self.initialization_checkpoint(alias, InitializationPhase::BeforePublish);
        let mut state = self.lock_state()?;
        self.validate_entry_locked(&mut state, alias, entry)?;
        entry
            .context
            .set(context.clone())
            .map_err(|_| "Project context was initialized twice.")?;
        Ok(context)
    }

    pub async fn project_execution(
        &self,
        context: &Arc<ProjectContext>,
    ) -> Result<Arc<ProjectExecution>, &'static str> {
        let _lifecycle = tokio::select! {
            biased;
            () = self.shutdown.cancelled() => return Err(GATEWAY_CLOSED),
            guard = self.lifecycle.read() => guard,
        };
        if context.mode != WorkspaceMode::SandboxedExec {
            return Err("Project sandboxed execution is unavailable in this gateway mode.");
        }
        if context.record.shell_state != crate::project_registry::ProjectShellState::Ready {
            return Err(match context.record.shell_state {
                crate::project_registry::ProjectShellState::Disabled => {
                    "Project sandboxed execution is disabled."
                }
                crate::project_registry::ProjectShellState::Pending => {
                    "Project sandbox enrollment is pending or requires recovery."
                }
                crate::project_registry::ProjectShellState::Quarantined => {
                    "Project sandbox is quarantined."
                }
                crate::project_registry::ProjectShellState::Ready => unreachable!(),
            });
        }
        context
            .execution
            .get_or_try_init(|| async {
                let _phase = crate::diagnostics::phase("runner_initialization");
                let configuration = crate::mxc::configuration(
                    &self.data_root,
                    &context.record,
                    &self.helper_path,
                ).map_err(|error| {
                    context.execution_failure(
                        "MXC runtime unavailable. Run forgemcp doctor locally.",
                        error,
                    )
                })?;
                let runner: Arc<dyn IsolatedRunner> = Arc::new(
                    MxcRunner::open(configuration, self.execution_limiter.clone())
                        .map_err(|error| {
                            context.execution_failure(
                                "Project MXC runner could not be opened. Check Core stderr.",
                                error,
                            )
                        })?,
                );
                let verification_phase = crate::diagnostics::phase("runner_verification");
                runner
                    .verify_available(CancellationToken::new())
                    .await
                    .map_err(|error| {
                        context.execution_failure(
                            "MXC could not start PowerShell. Run forgemcp doctor locally. File tools remain available.",
                            error,
                        )
                    })?;
                drop(verification_phase);
                let verifier_data_root = self.data_root.clone();
                let verifier_project_id = context.record.project_id;
                let verifier_root_identity = context.record.root_identity;
                let verifier_client = self.client.clone();
                let verifier_max_access = self.max_access;
                let verifier_runner = Arc::downgrade(&runner);
                let verifier: NetworkLaunchVerifier = Arc::new(
                    move |grant: &ShellNetworkLaunchGrant, access: NativeShellAccess| {
                        if grant.project_id != verifier_project_id {
                            return Err(RunnerError::denied(
                                "Shell network grant does not belong to this project.",
                            ));
                        }
                        if grant.client != verifier_client
                            || grant.client_max_access != verifier_max_access
                        {
                            return Err(RunnerError::denied(
                                "Shell network grant does not match this client session.",
                            ));
                        }
                        if grant.role != access.role() {
                            return Err(RunnerError::denied(
                                "Shell network grant does not match this Shell role.",
                            ));
                        }
                        if !verifier_runner
                            .upgrade()
                            .is_some_and(|runner| runner.host_loopback_available())
                        {
                            return Err(RunnerError::denied(
                                "MXC host-loopback networking is unavailable on this runner.",
                            ));
                        }
                        let snapshot = ProjectRegistrySnapshot::load(&verifier_data_root)
                            .map_err(|_| RunnerError::denied("Project registry is unavailable."))?;
                        let Some(project) = snapshot
                            .projects()
                            .iter()
                            .find(|item| item.project_id == verifier_project_id)
                        else {
                            return Err(RunnerError::denied(
                                "Project registration is no longer active.",
                            ));
                        };
                        if project.root_identity != verifier_root_identity {
                            return Err(RunnerError::denied("Project root identity changed."));
                        }
                        let authorized = project
                            .authorize_shell_network(
                                grant.check(),
                                VERIFIED_EXECUTION_NETWORK_COMBINATIONS,
                            )
                            .map_err(|error| RunnerError::denied(error.to_string()))?;
                        ShellNetworkRequestV1::from_verified_switches(
                            authorized.switches(),
                            authorized.role(),
                            authorized.version(),
                        )
                        .map_err(RunnerError::denied)
                    },
                );
                let tasks = ExecutionTaskManager::new_gateway_with_network(
                    context.workspace.clone(),
                    runner.clone(),
                    context.mutation_gate.clone(),
                    verifier,
                );
                // Update within the OnceCell initializer so a failed caller
                // cannot overwrite the state of a later successful retry.
                context.execution_failed.store(false, Ordering::Release);
                Ok(Arc::new(ProjectExecution { runner, tasks }))
            })
            .await
            .cloned()
    }

    #[cfg(windows)]
    pub fn release_requested_idle_project(&self) {
        let Some(id) = crate::project_registry::idle_release_request(&self.data_root) else {
            return;
        };
        let Ok(mut state) = self.lock_state() else {
            return;
        };
        // No other caller may obtain this entry during the idle check. Do not
        // release the lease during initialization, recovery or an active task.
        state.entries.retain(|_, entry| {
            if entry.record.project_id != id {
                return true;
            }
            let context = Arc::get_mut(entry)
                .and_then(|entry| entry.context.get_mut())
                .and_then(Arc::get_mut);
            !context.is_some_and(ProjectContext::idle)
        });
    }

    pub async fn close(&self) -> Result<(), String> {
        self.lock_state().map_err(str::to_owned)?.closed = true;
        self.shutdown.cancel();
        let _lifecycle = self.lifecycle.write().await;
        let executions = {
            let state = self.lock_state().map_err(str::to_owned)?;
            state
                .entries
                .values()
                .filter_map(|entry| entry.context.get())
                .filter_map(|context| context.execution().cloned())
                .collect::<Vec<_>>()
        };
        for execution in executions {
            execution.tasks.close().await?;
        }
        Ok(())
    }

    fn lock_state(&self) -> Result<MutexGuard<'_, GatewayState>, &'static str> {
        self.state
            .lock()
            .map_err(|_| "Project gateway state is unavailable.")
    }

    fn refresh(&self, state: &mut GatewayState) -> Result<(), &'static str> {
        let marker = current_registry_marker(state.snapshot.data_root())
            .map_err(|_| "Project registry is unavailable.")?;
        if marker.as_ref() == state.snapshot.marker() {
            return Ok(());
        }
        let snapshot = ProjectRegistrySnapshot::load(state.snapshot.data_root())
            .map_err(|_| "Project registry is unavailable.")?;
        let projects = project_map(&snapshot, &self.client);
        state.entries.retain(|alias, entry| {
            projects
                .get(alias)
                .is_some_and(|record| record == &entry.record)
        });
        state.snapshot = snapshot;
        state.projects = projects;
        Ok(())
    }

    #[cfg(test)]
    fn context_count(&self) -> usize {
        self.state
            .lock()
            .expect("gateway state should not be poisoned")
            .entries
            .values()
            .filter(|entry| entry.context.get().is_some())
            .count()
    }

    #[cfg(test)]
    fn initialization_checkpoint(&self, alias: &str, phase: InitializationPhase) {
        let hook = self.initialization_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(alias, phase);
        }
    }
}

fn project_map(
    snapshot: &ProjectRegistrySnapshot,
    client: &str,
) -> BTreeMap<String, ProjectRecord> {
    snapshot
        .projects()
        .iter()
        .filter(|project| project.client_access.contains_key(client))
        .cloned()
        .map(|project| (project.alias.clone(), project))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_registry::{ProjectRegistry, acquire_project_lease};
    use std::collections::BTreeMap;
    use std::fs;
    use std::future::Future;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context as TaskContext, Poll, Waker};
    use std::time::Duration;
    use uuid::Uuid;

    struct TestTree {
        root: PathBuf,
    }

    impl TestTree {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("forgemcp-project-gateway-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }

        fn project(&self, name: &str, marker: &str) -> PathBuf {
            let path = self.root.join("workspaces").join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("marker.txt"), marker).unwrap();
            path
        }

        fn data_root(&self) -> PathBuf {
            self.root.join("private").join("projects")
        }

        fn gateway(&self, mode: WorkspaceMode) -> Arc<ProjectGateway> {
            let mut registry = ProjectRegistry::open(&self.data_root()).unwrap();
            for alias in ["alpha", "beta"] {
                registry
                    .add(
                        &self.project(alias, alias),
                        Some(alias),
                        false,
                        &BTreeMap::new(),
                    )
                    .unwrap();
            }
            drop(registry);
            Arc::new(ProjectGateway::open(&self.data_root(), mode).unwrap())
        }
    }

    impl Drop for TestTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    async fn context(
        gateway: &Arc<ProjectGateway>,
        alias: &str,
    ) -> Result<Arc<ProjectContext>, &'static str> {
        gateway
            .project_context(
                alias,
                &ReadLimiter::default(),
                None,
                &CancellationToken::new(),
            )
            .await
    }

    async fn within<F: Future>(future: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .expect("test operation must complete")
    }

    fn pause_initialization(
        gateway: &ProjectGateway,
        phase: InitializationPhase,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
        Arc<AtomicUsize>,
    ) {
        let (started, ready) = tokio::sync::oneshot::channel();
        let started = Mutex::new(Some(started));
        let (release, finish) = std::sync::mpsc::channel();
        let finish = Mutex::new(finish);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        *gateway.initialization_hook.lock().unwrap() = Some(Arc::new(move |alias, current| {
            if alias == "alpha" && current == phase {
                observed.fetch_add(1, Ordering::SeqCst);
                if let Some(started) = started.lock().unwrap().take() {
                    started.send(()).unwrap();
                    finish
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap();
                }
            }
        }));
        (ready, release, calls)
    }

    #[tokio::test]
    async fn cold_initialization_keeps_other_projects_and_the_async_runtime_available() {
        let tree = TestTree::new();
        let gateway = tree.gateway(WorkspaceMode::SandboxedExec);
        let (ready, release, calls) =
            pause_initialization(&gateway, InitializationPhase::AfterLease);
        let first_gateway = gateway.clone();
        let first = tokio::spawn(async move { context(&first_gateway, "alpha").await });
        within(ready).await.unwrap();

        assert_eq!(
            gateway.context_count(),
            0,
            "a partially opened context must remain private"
        );
        assert_eq!(gateway.list_projects().unwrap().1.len(), 2);
        let beta = within(context(&gateway, "beta")).await.unwrap();
        assert!(
            beta.history.is_some(),
            "history must be ready before any read can use this context"
        );
        assert!(Arc::ptr_eq(
            &beta,
            &within(context(&gateway, "beta")).await.unwrap()
        ));
        assert!(!first.is_finished());
        release.send(()).unwrap();
        let alpha = within(first).await.unwrap().unwrap();
        assert!(alpha.history.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(gateway.context_count(), 2);
    }

    #[tokio::test]
    async fn aborted_initializer_keeps_its_lease_and_read_slot_until_shared_initialization_finishes()
     {
        let tree = TestTree::new();
        let gateway = tree.gateway(WorkspaceMode::Edit);
        let reads = ReadLimiter::default();
        let token = CancellationToken::new();
        let first_permit = reads.acquire(&token).await.unwrap();
        let (ready, release, calls) =
            pause_initialization(&gateway, InitializationPhase::AfterLease);
        let first_gateway = gateway.clone();
        let first_reads = reads.clone();
        let first_token = token.clone();
        let first = tokio::spawn(async move {
            first_gateway
                .project_context("alpha", &first_reads, Some(&first_permit), &first_token)
                .await
        });
        within(ready).await.unwrap();
        first.abort();
        assert!(within(first).await.err().unwrap().is_cancelled());

        let mut occupied = Vec::new();
        for _ in 0..7 {
            occupied.push(within(reads.acquire(&token)).await.unwrap());
        }
        let mut waiting_slot = Box::pin(reads.acquire(&token));
        assert!(matches!(
            waiting_slot
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop())),
            Poll::Pending
        ));
        let mut replacement =
            Box::pin(gateway.project_context("alpha", &reads, Some(&occupied[0]), &token));
        assert!(matches!(
            replacement
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop())),
            Poll::Pending
        ));
        let record = gateway
            .list_projects()
            .unwrap()
            .1
            .into_iter()
            .find(|record| record.alias == "alpha")
            .unwrap();
        assert!(acquire_project_lease(&tree.data_root(), record.project_id).is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        release.send(()).unwrap();
        let initialized = within(replacement).await.unwrap();
        let slot = within(waiting_slot).await.unwrap();
        assert!(initialized.history.is_some());
        assert!(Arc::ptr_eq(
            &initialized,
            &context(&gateway, "alpha").await.unwrap()
        ));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        drop(slot);
        drop(occupied);
    }

    #[tokio::test]
    async fn cold_capabilities_acquire_read_capacity_before_the_project_gate() {
        let tree = TestTree::new();
        let gateway = tree.gateway(WorkspaceMode::ReadOnly);
        let warm = context(&gateway, "beta").await.unwrap();
        let reads = ReadLimiter::default();
        let token = CancellationToken::new();
        let mut occupied = Vec::new();
        for _ in 0..8 {
            occupied.push(reads.acquire(&token).await.unwrap());
        }
        // Cached capabilities remain available even while every read slot is in use.
        assert!(Arc::ptr_eq(
            &warm,
            &within(gateway.project_context("beta", &reads, None, &token))
                .await
                .unwrap()
        ));
        let mut capability = Box::pin(gateway.project_context("alpha", &reads, None, &token));
        assert!(matches!(
            capability
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop())),
            Poll::Pending
        ));
        let read = within(gateway.project_context("alpha", &reads, Some(&occupied[0]), &token))
            .await
            .unwrap();
        occupied.pop();
        let capability = within(capability).await.unwrap();
        assert!(Arc::ptr_eq(&read, &capability));
        assert!(read.history.is_none());
    }

    #[tokio::test]
    async fn cancelled_initializer_finishes_recovery_before_releasing_its_waiter() {
        let tree = TestTree::new();
        let gateway = tree.gateway(WorkspaceMode::Edit);
        let token = CancellationToken::new();
        let (ready, release, _) = pause_initialization(&gateway, InitializationPhase::AfterLease);
        let task_gateway = gateway.clone();
        let task_token = token.clone();
        let task = tokio::spawn(async move {
            task_gateway
                .project_context("alpha", &ReadLimiter::default(), None, &task_token)
                .await
        });
        within(ready).await.unwrap();
        token.cancel();
        tokio::task::yield_now().await;
        assert!(
            !task.is_finished(),
            "shared recovery must retain its worker until completion"
        );
        release.send(()).unwrap();
        assert_eq!(within(task).await.unwrap().err(), Some(CONTEXT_CANCELLED));
        assert!(context(&gateway, "alpha").await.unwrap().history.is_some());
        assert_eq!(gateway.context_count(), 1);
    }

    #[tokio::test]
    async fn close_waits_for_initialization_and_rejects_late_publication() {
        let tree = TestTree::new();
        let gateway = tree.gateway(WorkspaceMode::Edit);
        let (ready, release, _) =
            pause_initialization(&gateway, InitializationPhase::BeforePublish);
        let task_gateway = gateway.clone();
        let task = tokio::spawn(async move { context(&task_gateway, "alpha").await });
        within(ready).await.unwrap();
        let mut closing = Box::pin(gateway.close());
        assert!(matches!(
            closing
                .as_mut()
                .poll(&mut TaskContext::from_waker(Waker::noop())),
            Poll::Pending
        ));
        assert_eq!(context(&gateway, "beta").await.err(), Some(GATEWAY_CLOSED));
        release.send(()).unwrap();
        within(closing).await.unwrap();
        assert_eq!(within(task).await.unwrap().err(), Some(GATEWAY_CLOSED));
        assert_eq!(gateway.context_count(), 0);
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        registry.remove("alpha").unwrap();
    }

    #[tokio::test]
    async fn removed_registration_is_rechecked_after_obtaining_the_lease() {
        let tree = TestTree::new();
        let gateway = tree.gateway(WorkspaceMode::Edit);
        let (ready, release, _) = pause_initialization(&gateway, InitializationPhase::BeforeLease);
        let task_gateway = gateway.clone();
        let task = tokio::spawn(async move { context(&task_gateway, "alpha").await });
        within(ready).await.unwrap();
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        let removed = registry.remove("alpha").unwrap();
        let replacement_root = tree.project("replacement", "new alpha");
        let replacement = registry
            .add(&replacement_root, Some("alpha"), false, &BTreeMap::new())
            .unwrap()
            .record;
        drop(registry);
        release.send(()).unwrap();
        assert_eq!(
            within(task).await.unwrap().err(),
            Some("Project registration changed during initialization. Retry the request.")
        );
        assert_eq!(gateway.context_count(), 0);
        assert!(
            !removed.state_root.exists(),
            "stale initialization must not create edit history"
        );
        let initialized = context(&gateway, "alpha").await.unwrap();
        assert_eq!(initialized.record.project_id, replacement.project_id);
        assert_ne!(initialized.record.project_id, removed.project_id);
    }

    #[tokio::test]
    async fn changed_registration_is_rechecked_before_publishing_recovered_history() {
        let tree = TestTree::new();
        let gateway = tree.gateway(WorkspaceMode::Edit);
        let (ready, release, _) =
            pause_initialization(&gateway, InitializationPhase::BeforePublish);
        let task_gateway = gateway.clone();
        let task = tokio::spawn(async move { context(&task_gateway, "alpha").await });
        within(ready).await.unwrap();
        let mut registry = ProjectRegistry::open(&tree.data_root()).unwrap();
        registry
            .set_sandbox_state("alpha", crate::project_registry::ProjectShellState::Pending)
            .unwrap();
        drop(registry);
        release.send(()).unwrap();
        assert_eq!(
            within(task).await.unwrap().err(),
            Some("Project registration changed during initialization. Retry the request.")
        );
        assert_eq!(gateway.context_count(), 0);
        let initialized = context(&gateway, "alpha").await.unwrap();
        assert_eq!(
            initialized.record.shell_state,
            crate::project_registry::ProjectShellState::Pending
        );
        assert!(initialized.history.is_some());
    }

    #[tokio::test]
    async fn corrupt_history_blocks_initial_reads_and_failed_initialization_can_retry() {
        for mode in [WorkspaceMode::Edit, WorkspaceMode::SandboxedExec] {
            let tree = TestTree::new();
            let gateway = tree.gateway(mode);
            let record = gateway
                .list_projects()
                .unwrap()
                .1
                .into_iter()
                .find(|record| record.alias == "alpha")
                .unwrap();
            let workspace = SafeFs::open(&record.project_root).unwrap();
            fs::create_dir_all(&record.state_root).unwrap();
            drop(ProjectHistory::open(&workspace, &record.state_root).unwrap());
            let checkpoint = record
                .state_root
                .join(workspace.history_state_key())
                .join(".retention-checkpoint.json");
            let original = fs::read(&checkpoint).unwrap();
            fs::write(&checkpoint, b"{}").unwrap();
            assert_eq!(
                context(&gateway, "alpha").await.err(),
                Some("Project edit history is unavailable.")
            );
            assert_eq!(gateway.context_count(), 0);
            drop(acquire_project_lease(&tree.data_root(), record.project_id).unwrap());
            assert!(context(&gateway, "beta").await.unwrap().history.is_some());

            let readonly =
                Arc::new(ProjectGateway::open(&tree.data_root(), WorkspaceMode::ReadOnly).unwrap());
            assert!(context(&readonly, "alpha").await.unwrap().history.is_none());
            drop(readonly);
            fs::write(&checkpoint, original).unwrap();
            assert!(context(&gateway, "alpha").await.unwrap().history.is_some());
            assert_eq!(gateway.context_count(), 2);
        }
    }

    #[test]
    fn opening_sandboxed_gateway_with_fifty_idle_projects_creates_no_contexts_or_runners() {
        let tree = TestTree::new();
        let data_root = tree.data_root();
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        let mut roots = Vec::new();
        for index in 0..50 {
            let root = tree.project(&format!("project-{index:02}"), "marker");
            registry.add(&root, None, false, &BTreeMap::new()).unwrap();
            roots.push(root);
        }
        drop(registry);
        for root in roots {
            fs::remove_dir_all(root).unwrap();
        }

        let gateway = ProjectGateway::open(&data_root, WorkspaceMode::SandboxedExec).unwrap();
        assert_eq!(gateway.list_projects().unwrap().1.len(), 50);
        assert_eq!(gateway.context_count(), 0);
    }

    #[tokio::test]
    async fn contexts_are_lazy_isolated_and_registry_additions_reload() {
        let tree = TestTree::new();
        let data_root = tree.data_root();
        let first = tree.project("alpha", "alpha");
        let second = tree.project("beta", "beta");
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        registry.add(&first, None, false, &BTreeMap::new()).unwrap();
        drop(registry);

        let gateway = Arc::new(ProjectGateway::open(&data_root, WorkspaceMode::ReadOnly).unwrap());
        assert_eq!(gateway.context_count(), 0);
        let alpha = context(&gateway, "alpha").await.unwrap();
        assert_eq!(gateway.context_count(), 1);
        assert_eq!(
            alpha
                .workspace
                .read_text_file(&forgemcp_workspace::ReadTextInput {
                    path: "marker.txt".to_owned(),
                    start_line: None,
                    end_line: None,
                })
                .unwrap()
                .content,
            "alpha"
        );

        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        registry
            .add(&second, None, false, &BTreeMap::new())
            .unwrap();
        drop(registry);
        assert_eq!(gateway.list_projects().unwrap().1.len(), 2);
        let beta = context(&gateway, "beta").await.unwrap();
        assert_eq!(
            beta.workspace
                .read_text_file(&forgemcp_workspace::ReadTextInput {
                    path: "marker.txt".to_owned(),
                    start_line: None,
                    end_line: None,
                })
                .unwrap()
                .content,
            "beta"
        );
    }

    #[tokio::test]
    async fn invalid_and_unregistered_aliases_fail_without_a_context() {
        let tree = TestTree::new();
        let gateway =
            Arc::new(ProjectGateway::open(&tree.data_root(), WorkspaceMode::ReadOnly).unwrap());
        assert_eq!(
            context(&gateway, "C:/absolute").await.err(),
            Some("Project alias is invalid.")
        );
        assert_eq!(
            context(&gateway, "missing").await.err(),
            Some("Project alias is not registered.")
        );
        assert_eq!(gateway.context_count(), 0);
    }

    #[tokio::test]
    async fn mutation_gates_are_shared_within_one_project_and_distinct_between_projects() {
        let tree = TestTree::new();
        let data_root = tree.data_root();
        let alpha_root = tree.project("alpha", "alpha");
        let beta_root = tree.project("beta", "beta");
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        registry
            .add(&alpha_root, Some("alpha"), false, &BTreeMap::new())
            .unwrap();
        registry
            .add(&beta_root, Some("beta"), false, &BTreeMap::new())
            .unwrap();
        drop(registry);

        let gateway = Arc::new(ProjectGateway::open(&data_root, WorkspaceMode::Edit).unwrap());
        let alpha = context(&gateway, "alpha").await.unwrap();
        let alpha_again = context(&gateway, "alpha").await.unwrap();
        let beta = context(&gateway, "beta").await.unwrap();
        assert!(Arc::ptr_eq(
            &alpha.mutation_gate,
            &alpha_again.mutation_gate
        ));
        assert!(!Arc::ptr_eq(&alpha.mutation_gate, &beta.mutation_gate));

        let alpha_guard = alpha.mutation_gate.lock().await;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(25),
                alpha_again.mutation_gate.lock()
            )
            .await
            .is_err(),
            "a second mutation in one project must wait"
        );
        let beta_guard = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            beta.mutation_gate.lock(),
        )
        .await
        .expect("another project mutation gate should remain available");
        drop(beta_guard);
        drop(alpha_guard);
    }

    #[tokio::test]
    async fn unavailable_sandbox_states_fail_per_project_without_blocking_read_access() {
        let tree = TestTree::new();
        let data_root = tree.data_root();
        let disabled_root = tree.project("disabled", "disabled");
        let pending_root = tree.project("pending", "pending");
        let quarantined_root = tree.project("quarantined", "quarantined");
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        registry
            .add(&disabled_root, Some("disabled"), false, &BTreeMap::new())
            .unwrap();
        registry
            .add(&pending_root, Some("pending"), false, &BTreeMap::new())
            .unwrap();
        registry
            .add(
                &quarantined_root,
                Some("quarantined"),
                false,
                &BTreeMap::new(),
            )
            .unwrap();
        registry
            .set_sandbox_state(
                "pending",
                crate::project_registry::ProjectShellState::Pending,
            )
            .unwrap();
        registry
            .set_sandbox_state(
                "quarantined",
                crate::project_registry::ProjectShellState::Quarantined,
            )
            .unwrap();
        drop(registry);

        let gateway =
            Arc::new(ProjectGateway::open(&data_root, WorkspaceMode::SandboxedExec).unwrap());
        for (alias, expected) in [
            ("disabled", "Project sandboxed execution is disabled."),
            (
                "pending",
                "Project sandbox enrollment is pending or requires recovery.",
            ),
            ("quarantined", "Project sandbox is quarantined."),
        ] {
            let context = context(&gateway, alias).await.unwrap();
            assert_eq!(
                context
                    .workspace
                    .read_text_file(&forgemcp_workspace::ReadTextInput {
                        path: "marker.txt".to_owned(),
                        start_line: None,
                        end_line: None,
                    })
                    .unwrap()
                    .content,
                alias
            );
            assert_eq!(
                gateway.project_execution(&context).await.err(),
                Some(expected)
            );
            assert!(context.execution().is_none());
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn idle_release_never_evicts_a_dispatched_worker_or_another_project() {
        let tree = TestTree::new();
        let gateway = tree.gateway(WorkspaceMode::Edit);
        let alpha = context(&gateway, "alpha").await.unwrap();
        let _beta = context(&gateway, "beta").await.unwrap();
        let id = alpha.record.project_id;
        let worker = alpha.workspace.clone();
        drop(alpha);

        let data_root = tree.data_root();
        let update = tokio::task::spawn_blocking(move || {
            let registry = ProjectRegistry::open(&data_root).unwrap();
            registry.lease_for_update(id)
        });
        within(async {
            while crate::project_registry::idle_release_request(&tree.data_root()) != Some(id) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        gateway.release_requested_idle_project();
        assert_eq!(gateway.context_count(), 2);
        assert!(acquire_project_lease(&tree.data_root(), id).is_err());
        drop(worker);
        gateway.release_requested_idle_project();
        drop(within(update).await.unwrap().expect("idle handoff"));
        assert_eq!(gateway.context_count(), 1);
        assert!(crate::project_registry::idle_release_request(&tree.data_root()).is_none());
    }

    #[tokio::test]
    async fn active_project_context_blocks_registry_removal_until_the_context_closes() {
        let tree = TestTree::new();
        let data_root = tree.data_root();
        let root = tree.project("active", "active");
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        registry
            .add(&root, Some("active"), false, &BTreeMap::new())
            .unwrap();
        drop(registry);

        let gateway = Arc::new(ProjectGateway::open(&data_root, WorkspaceMode::ReadOnly).unwrap());
        let context = context(&gateway, "active").await.unwrap();
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        let error = registry.remove("active").unwrap_err().to_string();
        assert!(error.contains("active in a ForgeMCP Core process"));
        drop(registry);

        drop(context);
        drop(gateway);
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        registry.remove("active").unwrap();
        assert!(registry.projects().is_empty());
        assert!(root.is_dir(), "project root must be preserved");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pc3_active_gateway_task_blocks_network_revocation_and_revocation_invalidates_context()
    {
        use crate::project_registry::ProjectShellState;
        use forgemcp_protocol::shell_network::{NetworkSwitches, ShellNetworkRole};

        let tree = TestTree::new();
        let data_root = tree.data_root();
        let mut registry = ProjectRegistry::open(&data_root).unwrap();
        let alpha_root = tree.project("alpha", "alpha");
        let id = registry
            .add(&alpha_root, Some("alpha"), false, &BTreeMap::new())
            .unwrap()
            .record
            .project_id;
        registry
            .set_sandbox_state("alpha", ProjectShellState::Ready)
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
        drop(registry);

        let gateway =
            Arc::new(ProjectGateway::open(&data_root, WorkspaceMode::SandboxedExec).unwrap());
        let first = context(&gateway, "alpha").await.unwrap();
        assert_eq!(
            first
                .record
                .shell_network_state("local", ShellNetworkRole::ReadOnly)
                .grant_version,
            Some(1)
        );
        // Keep an active worker handle so the project context is busy.
        let active_worker = first.workspace.clone();
        drop(first);

        // An active task blocks revocation even when idle-release requests are processed.
        let busy_data = data_root.clone();
        let blocked = tokio::task::spawn_blocking(move || {
            let mut registry = ProjectRegistry::open(&busy_data).unwrap();
            registry.revoke_shell_network(id, "local", ShellNetworkRole::ReadOnly, 1)
        });
        within(async {
            while crate::project_registry::idle_release_request(&data_root) != Some(id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        gateway.release_requested_idle_project();
        assert_eq!(gateway.context_count(), 1);
        assert!(within(blocked).await.unwrap().is_err());

        // Once the active worker finishes, an idle handoff lets revocation complete.
        let retry_data = data_root.clone();
        let revoke = tokio::task::spawn_blocking(move || {
            let mut registry = ProjectRegistry::open(&retry_data).unwrap();
            registry.revoke_shell_network(id, "local", ShellNetworkRole::ReadOnly, 1)
        });
        within(async {
            while crate::project_registry::idle_release_request(&data_root) != Some(id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        drop(active_worker);
        gateway.release_requested_idle_project();
        let change = within(revoke).await.unwrap().expect("revocation succeeds");
        assert!(change.changed);
        assert_eq!(change.policy_version, 2);
        assert_eq!(change.switches, NetworkSwitches::DISABLED);
        assert_eq!(gateway.context_count(), 0);

        // Next access reloads fresh state with the revoked grant and bumped version.
        let reloaded = context(&gateway, "alpha").await.unwrap();
        let slot = reloaded
            .record
            .shell_network_state("local", ShellNetworkRole::ReadOnly);
        assert_eq!(slot.switches, NetworkSwitches::DISABLED);
        assert_eq!(slot.grant_version, None);
        assert_eq!(slot.policy_version, 2);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pc4_initialized_execution_with_network_verifier_remains_idle_releasable() {
        use forgemcp_runner::{
            CommandResult, GitStatusResult, RunnerDescription, RunnerFuture, RunnerLimits,
            ShellExecutionResult, ShellRequest,
        };

        struct DummyRunner;

        impl IsolatedRunner for DummyRunner {
            fn describe(&self) -> RunnerDescription {
                RunnerDescription {
                    kind: "test".to_owned(),
                    engine: "test".to_owned(),
                    available: true,
                    control_plane: "test".to_owned(),
                    production_separated: true,
                    security_level: "test".to_owned(),
                    warning: String::new(),
                    network: "none".to_owned(),
                    configured_images: Vec::new(),
                    limits: RunnerLimits { workspace_bytes: 0 },
                    revision_salt: "test".to_owned(),
                    manifest_revision: None,
                    identities: None,
                }
            }

            fn host_loopback_available(&self) -> bool {
                true
            }

            fn verify_available(&self, _: CancellationToken) -> RunnerFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }

            fn git_status(
                &self,
                _: Arc<SafeFs>,
                _: CancellationToken,
            ) -> RunnerFuture<'_, GitStatusResult> {
                Box::pin(async { Err(RunnerError::denied("unused")) })
            }

            fn git_diff(
                &self,
                _: Arc<SafeFs>,
                _: Option<&str>,
                _: bool,
                _: CancellationToken,
            ) -> RunnerFuture<'_, CommandResult> {
                Box::pin(async { Err(RunnerError::denied("unused")) })
            }

            fn execute_shell(
                &self,
                _: Arc<SafeFs>,
                _: ShellRequest,
                _: CancellationToken,
            ) -> RunnerFuture<'_, ShellExecutionResult> {
                Box::pin(async { Err(RunnerError::denied("unused")) })
            }
        }

        let tree = TestTree::new();
        let gateway = tree.gateway(WorkspaceMode::SandboxedExec);
        let alpha = context(&gateway, "alpha").await.unwrap();
        let id = alpha.record.project_id;
        let runner: Arc<dyn IsolatedRunner> = Arc::new(DummyRunner);
        let weak_runner = Arc::downgrade(&runner);
        let verifier: NetworkLaunchVerifier = Arc::new(move |_, _| {
            assert!(
                weak_runner
                    .upgrade()
                    .is_some_and(|r| r.host_loopback_available())
            );
            Err(RunnerError::denied("unused"))
        });
        let tasks = ExecutionTaskManager::new_gateway_with_network(
            alpha.workspace.clone(),
            runner.clone(),
            alpha.mutation_gate.clone(),
            verifier,
        );
        alpha
            .execution
            .set(Arc::new(ProjectExecution { runner, tasks }))
            .ok()
            .unwrap();
        drop(alpha);

        let data_root = tree.data_root();
        let lease_task = tokio::task::spawn_blocking(move || {
            let registry = ProjectRegistry::open(&data_root).unwrap();
            registry.lease_for_update(id)
        });
        within(async {
            while crate::project_registry::idle_release_request(&tree.data_root()) != Some(id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        gateway.release_requested_idle_project();
        drop(
            within(lease_task)
                .await
                .unwrap()
                .expect("initialized execution with network verifier must release when idle"),
        );
        assert_eq!(gateway.context_count(), 0);
    }
}
