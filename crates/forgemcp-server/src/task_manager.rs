use forgemcp_protocol::shell_network_request::ShellNetworkRequestV1;
use forgemcp_runner::{
    IsolatedRunner, NativeShellAccess, RunnerError, ShellExecutionResult, ShellRequest,
};
use forgemcp_workspace::SafeFs;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::diagnostics::{self, CallContext};
use crate::handler::command_output_value;
use crate::project_registry::ShellNetworkLaunchGrant;

pub(crate) type NetworkLaunchVerifier = Arc<
    dyn Fn(
            &ShellNetworkLaunchGrant,
            NativeShellAccess,
        ) -> Result<ShellNetworkRequestV1, RunnerError>
        + Send
        + Sync,
>;

const MAX_TASKS_PER_KIND: usize = 20;
const MAX_RUNNING_PER_KIND: usize = 2;
const TASK_TTL: Duration = Duration::from_secs(60 * 60);
pub(crate) const SHELL_WAIT_LIMIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TaskStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
    CleanupFailed,
}

impl TaskStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::TimedOut => "timed-out",
            Self::Cancelled => "cancelled",
            Self::CleanupFailed => "cleanup-failed",
        }
    }

    fn complete(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Clone)]
enum TaskKind {
    Shell {
        access: NativeShellAccess,
        network: Option<ShellNetworkLaunchGrant>,
        command: String,
        cwd: String,
        execution: Option<ShellExecutionResult>,
    },
}

struct ManagedTask {
    id: Uuid,
    kind: TaskKind,
    timeout_seconds: u64,
    status: TaskStatus,
    created_at: String,
    started_at: Option<String>,
    finished_at: Option<String>,
    finished_instant: Option<Instant>,
    error: Option<String>,
    cancellation: CancellationToken,
    completion: CancellationToken,
    waiting: Arc<AtomicBool>,
    diagnostic_context: Option<CallContext>,
}

impl ManagedTask {
    fn shell(
        command: String,
        cwd: String,
        access: NativeShellAccess,
        network: Option<ShellNetworkLaunchGrant>,
        timeout_seconds: u64,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            kind: TaskKind::Shell {
                access,
                network,
                command,
                cwd,
                execution: None,
            },
            timeout_seconds,
            status: TaskStatus::Queued,
            created_at: now(),
            started_at: None,
            finished_at: None,
            finished_instant: None,
            error: None,
            cancellation: CancellationToken::new(),
            completion: CancellationToken::new(),
            waiting: Arc::new(AtomicBool::new(false)),
            diagnostic_context: diagnostics::capture_call(),
        }
    }

    fn public(&self) -> TaskToolResult {
        match &self.kind {
            TaskKind::Shell { execution, .. } => {
                let mut value = json!({
                    "taskId": self.id,
                    "kind": "shell",
                    "status": self.status.as_str(),
                    "createdAt": self.created_at,
                });
                insert_optional(&mut value, "startedAt", self.started_at.as_ref());
                insert_optional(&mut value, "finishedAt", self.finished_at.as_ref());
                insert_optional(&mut value, "error", self.error.as_ref());
                if let Some(execution) = execution {
                    let mut output = command_output_value(&execution.result);
                    output["changes"] = json!(execution.changes);
                    output["changesTruncated"] = json!(execution.truncated);
                    value["output"] = output;
                }
                TaskToolResult { structured: value }
            }
        }
    }
}

pub struct TaskToolResult {
    pub structured: Value,
}

pub enum ShellWaitResult {
    Completed(ShellExecutionResult),
    Task(TaskToolResult),
}

// Keep an in-flight wait result from being pruned. Dropping a request before
// handing its task ID to the caller must still cancel the running command.
struct ShellWaitGuard {
    cancellation: CancellationToken,
    completion: CancellationToken,
    waiting: Arc<AtomicBool>,
    cancel_on_drop: bool,
}

impl ShellWaitGuard {
    fn new(task: &ManagedTask) -> Self {
        task.waiting.store(true, Ordering::Release);
        Self {
            cancellation: task.cancellation.clone(),
            completion: task.completion.clone(),
            waiting: task.waiting.clone(),
            cancel_on_drop: true,
        }
    }
}

impl Drop for ShellWaitGuard {
    fn drop(&mut self) {
        if self.cancel_on_drop {
            self.cancellation.cancel();
        }
        self.waiting.store(false, Ordering::Release);
    }
}

struct TaskState {
    tasks: HashMap<Uuid, ManagedTask>,
    active_shells: usize,
    closing: bool,
}

pub struct ExecutionTaskManager {
    workspace: Arc<SafeFs>,
    runner: Arc<dyn IsolatedRunner>,
    mutation_gate: Arc<Mutex<()>>,
    network_verifier: Option<NetworkLaunchVerifier>,
    state: Mutex<TaskState>,
    shutdown: CancellationToken,
    activity: Notify,
}

impl ExecutionTaskManager {
    pub fn new(
        workspace: Arc<SafeFs>,
        runner: Arc<dyn IsolatedRunner>,
        mutation_gate: Arc<Mutex<()>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            workspace,
            runner,
            mutation_gate,
            network_verifier: None,
            state: Mutex::new(TaskState {
                tasks: HashMap::new(),
                active_shells: 0,
                closing: false,
            }),
            shutdown: CancellationToken::new(),
            activity: Notify::new(),
        })
    }

    pub(crate) fn new_gateway_with_network(
        workspace: Arc<SafeFs>,
        runner: Arc<dyn IsolatedRunner>,
        mutation_gate: Arc<Mutex<()>>,
        network_verifier: NetworkLaunchVerifier,
    ) -> Arc<Self> {
        Arc::new(Self {
            workspace,
            runner,
            mutation_gate,
            network_verifier: Some(network_verifier),
            state: Mutex::new(TaskState {
                tasks: HashMap::new(),
                active_shells: 0,
                closing: false,
            }),
            shutdown: CancellationToken::new(),
            activity: Notify::new(),
        })
    }

    fn verify_network_launch(
        &self,
        grant: &ShellNetworkLaunchGrant,
        access: NativeShellAccess,
    ) -> Result<ShellNetworkRequestV1, RunnerError> {
        let Some(verifier) = &self.network_verifier else {
            return Err(RunnerError::denied(
                "Shell network authorization verifier is unavailable.",
            ));
        };
        verifier(grant, access)
    }

    #[cfg(test)]
    pub(crate) async fn execute_shell(
        self: &Arc<Self>,
        command: String,
        cwd: String,
        access: NativeShellAccess,
        timeout_seconds: u64,
        request_cancellation: CancellationToken,
    ) -> Result<ShellWaitResult, String> {
        self.execute_shell_with_network(
            command,
            cwd,
            access,
            None,
            timeout_seconds,
            request_cancellation,
        )
        .await
    }

    pub async fn execute_shell_with_network(
        self: &Arc<Self>,
        command: String,
        cwd: String,
        access: NativeShellAccess,
        network: Option<ShellNetworkLaunchGrant>,
        timeout_seconds: u64,
        request_cancellation: CancellationToken,
    ) -> Result<ShellWaitResult, String> {
        self.execute_shell_with_wait_limit(
            command,
            cwd,
            access,
            network,
            timeout_seconds,
            request_cancellation,
            SHELL_WAIT_LIMIT,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_shell_with_wait_limit(
        self: &Arc<Self>,
        command: String,
        cwd: String,
        access: NativeShellAccess,
        network: Option<ShellNetworkLaunchGrant>,
        timeout_seconds: u64,
        request_cancellation: CancellationToken,
        wait_limit: Duration,
    ) -> Result<ShellWaitResult, String> {
        validate_timeout(timeout_seconds)?;
        if let Some(grant) = &network {
            self.verify_network_launch(grant, access)
                .map_err(|error| error.message().to_owned())?;
        }
        let (id, mut wait_guard) = {
            let mut state = self.state.lock().await;
            admit_shell(&mut state, true)?;
            let mut task = ManagedTask::shell(command, cwd, access, network, timeout_seconds);
            task.status = TaskStatus::Running;
            task.started_at = Some(now());
            let id = task.id;
            let wait_guard = ShellWaitGuard::new(&task);
            state.tasks.insert(id, task);
            state.active_shells += 1;
            (id, wait_guard)
        };
        self.spawn_task(id);
        let result = tokio::select! {
            biased;
            () = request_cancellation.cancelled() => {
                wait_guard.cancellation.cancel();
                wait_guard.completion.cancelled().await;
                self.take_wait_result(id).await.map(ShellWaitResult::Completed)
            }
            () = wait_guard.completion.cancelled() => {
                self.take_wait_result(id).await.map(ShellWaitResult::Completed)
            }
            () = tokio::time::sleep(wait_limit) => {
                let task = self.get(id).await?;
                diagnostics::task_wait_handoff(id);
                Ok(ShellWaitResult::Task(task))
            }
        };
        wait_guard.cancel_on_drop = false;
        result
    }

    async fn take_wait_result(&self, id: Uuid) -> Result<ShellExecutionResult, String> {
        let mut state = self.state.lock().await;
        if let Some(task) = state.tasks.get(&id)
            && task.status == TaskStatus::CleanupFailed
        {
            return Err(task
                .error
                .clone()
                .unwrap_or_else(|| "Isolated task cleanup was not confirmed.".to_owned()));
        }
        let task = state
            .tasks
            .remove(&id)
            .ok_or_else(|| "Project task was not found or has expired.".to_owned())?;
        let TaskKind::Shell { execution, .. } = task.kind;
        execution.ok_or_else(|| {
            task.error
                .unwrap_or_else(|| RunnerError::cancelled().message().to_owned())
        })
    }

    pub async fn start_shell(
        self: &Arc<Self>,
        command: String,
        cwd: String,
        access: NativeShellAccess,
        timeout_seconds: u64,
    ) -> Result<TaskToolResult, String> {
        self.start_shell_with_network(command, cwd, access, None, timeout_seconds)
            .await
    }

    pub async fn start_shell_with_network(
        self: &Arc<Self>,
        command: String,
        cwd: String,
        access: NativeShellAccess,
        network: Option<ShellNetworkLaunchGrant>,
        timeout_seconds: u64,
    ) -> Result<TaskToolResult, String> {
        validate_timeout(timeout_seconds)?;
        if let Some(grant) = &network {
            self.verify_network_launch(grant, access)
                .map_err(|error| error.message().to_owned())?;
        }
        let mut state = self.state.lock().await;
        admit_shell(&mut state, false)?;
        let task = ManagedTask::shell(command, cwd, access, network, timeout_seconds);
        let id = task.id;
        state.tasks.insert(id, task);
        let result = state.tasks[&id].public();
        drop(state);
        diagnostics::task_queued(id);
        self.pump().await;
        Ok(result)
    }

    pub async fn get(&self, id: Uuid) -> Result<TaskToolResult, String> {
        let mut state = self.state.lock().await;
        prune(&mut state);
        state
            .tasks
            .get(&id)
            .map(ManagedTask::public)
            .ok_or_else(|| "Project task was not found or has expired.".to_owned())
    }

    pub async fn cancel(&self, id: Uuid) -> Result<TaskToolResult, String> {
        let completion = {
            let mut state = self.state.lock().await;
            prune(&mut state);
            let task = state
                .tasks
                .get_mut(&id)
                .ok_or_else(|| "Project task was not found or has expired.".to_owned())?;
            if !matches!(task.status, TaskStatus::Queued | TaskStatus::Running) {
                return Err("Only queued or running project tasks can be cancelled.".to_owned());
            }
            let was_running = task.status == TaskStatus::Running;
            task.status = TaskStatus::Cancelled;
            if !was_running {
                task.finished_at = Some(now());
                task.finished_instant = Some(Instant::now());
                task.completion.cancel();
            }
            task.cancellation.cancel();
            was_running.then(|| task.completion.clone())
        };
        if let Some(completion) = completion {
            completion.cancelled().await;
        }
        let state = self.state.lock().await;
        let task = state
            .tasks
            .get(&id)
            .ok_or_else(|| "Project task was not found or has expired.".to_owned())?;
        if task.status == TaskStatus::CleanupFailed {
            return Err(task
                .error
                .clone()
                .unwrap_or_else(|| "Isolated task cleanup was not confirmed.".to_owned()));
        }
        Ok(task.public())
    }

    pub async fn close(&self) -> Result<(), String> {
        self.shutdown.cancel();
        let completions = {
            let mut state = self.state.lock().await;
            state.closing = true;
            let mut completions = Vec::new();
            for task in state.tasks.values_mut() {
                if !matches!(task.status, TaskStatus::Queued | TaskStatus::Running) {
                    continue;
                }
                let running = task.status == TaskStatus::Running;
                task.status = TaskStatus::Cancelled;
                task.cancellation.cancel();
                if running {
                    completions.push(task.completion.clone());
                } else {
                    task.finished_at = Some(now());
                    task.finished_instant = Some(Instant::now());
                    task.completion.cancel();
                }
            }
            completions
        };
        for completion in completions {
            completion.cancelled().await;
        }
        loop {
            let notified = self.activity.notified();
            let active = {
                let state = self.state.lock().await;
                state.active_shells
            };
            if active == 0 {
                break;
            }
            notified.await;
        }
        let state = self.state.lock().await;
        if state
            .tasks
            .values()
            .any(|task| task.status == TaskStatus::CleanupFailed)
        {
            return Err("One or more isolated tasks did not shut down safely.".to_owned());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn invoke_shell(
        &self,
        command: String,
        cwd: String,
        access: NativeShellAccess,
        network: Option<ShellNetworkLaunchGrant>,
        timeout_seconds: u64,
        cancellation: CancellationToken,
        task_id: Option<Uuid>,
    ) -> Result<ShellExecutionResult, RunnerError> {
        let network_mode = if network.is_some() {
            "host-only"
        } else {
            "none"
        };
        let mut command_log =
            diagnostics::start_command(&cwd, access, network_mode, timeout_seconds, task_id);
        let log_cancellation = command_log.as_ref().map(|_| cancellation.clone());
        let result = if access == NativeShellAccess::WorkspaceWrite {
            let wait_phase = crate::diagnostics::phase("mutation_lock_wait");
            let _guard = self.mutation_gate.lock().await;
            drop(wait_phase);
            // Re-verify authorization right before launching after queue/lock wait.
            let verified_network = match &network {
                Some(grant) => Some(self.verify_network_launch(grant, access)?),
                None => None,
            };
            let request = ShellRequest {
                command,
                cwd,
                access,
                timeout_seconds,
                network: verified_network,
            };
            let _phase = crate::diagnostics::phase("runner_request");
            self.runner
                .execute_shell(self.workspace.clone(), request, cancellation)
                .await
        } else {
            let verified_network = match &network {
                Some(grant) => Some(self.verify_network_launch(grant, access)?),
                None => None,
            };
            let request = ShellRequest {
                command,
                cwd,
                access,
                timeout_seconds,
                network: verified_network,
            };
            let _phase = crate::diagnostics::phase("runner_request");
            self.runner
                .execute_shell(self.workspace.clone(), request, cancellation)
                .await
        };
        if let Some(log) = &mut command_log {
            log.finish(
                &result,
                log_cancellation
                    .as_ref()
                    .is_some_and(CancellationToken::is_cancelled),
            );
        }
        result
    }

    async fn pump(self: &Arc<Self>) {
        let starts = {
            let mut state = self.state.lock().await;
            if state.closing {
                return;
            }
            let mut starts = Vec::new();
            let mut ids = state.tasks.keys().copied().collect::<Vec<_>>();
            ids.sort_by_key(|id| state.tasks[id].created_at.clone());
            for id in ids {
                let Some(task) = state.tasks.get(&id) else {
                    continue;
                };
                if task.status != TaskStatus::Queued {
                    continue;
                }
                if state.active_shells >= MAX_RUNNING_PER_KIND {
                    continue;
                }
                let Some(task) = state.tasks.get_mut(&id) else {
                    continue;
                };
                task.status = TaskStatus::Running;
                task.started_at = Some(now());
                state.active_shells += 1;
                starts.push(id);
            }
            starts
        };
        for id in starts {
            self.spawn_task(id);
        }
    }

    fn spawn_task(self: &Arc<Self>, id: Uuid) {
        let manager = self.clone();
        tokio::spawn(async move { manager.run_task(id).await });
    }

    async fn run_task(self: Arc<Self>, id: Uuid) {
        let (kind, timeout, cancellation, diagnostic_context) = {
            let state = self.state.lock().await;
            let Some(task) = state.tasks.get(&id) else {
                return;
            };
            (
                task.kind.clone(),
                task.timeout_seconds,
                task.cancellation.clone(),
                task.diagnostic_context.clone(),
            )
        };
        let outcome = diagnostics::with_call_context(diagnostic_context, async {
            match kind {
                TaskKind::Shell {
                    access,
                    network,
                    command,
                    cwd,
                    ..
                } => {
                    self.invoke_shell(
                        command,
                        cwd,
                        access,
                        network,
                        timeout,
                        cancellation,
                        Some(id),
                    )
                    .await
                }
            }
        })
        .await;
        {
            let mut state = self.state.lock().await;
            let Some(task) = state.tasks.get_mut(&id) else {
                return;
            };
            if task.cancellation.is_cancelled() {
                task.status = TaskStatus::Cancelled;
            }
            finish_task(task, outcome);
            task.finished_at.get_or_insert_with(now);
            task.finished_instant.get_or_insert_with(Instant::now);
            task.completion.cancel();
            state.active_shells = state.active_shells.saturating_sub(1);
        }
        self.activity.notify_one();
        self.schedule_pump();
    }

    fn schedule_pump(self: &Arc<Self>) {
        let manager = self.clone();
        tokio::spawn(async move { manager.pump().await });
    }
}

fn finish_task(task: &mut ManagedTask, outcome: Result<ShellExecutionResult, RunnerError>) {
    let was_cancelled = task.status == TaskStatus::Cancelled;
    match (&mut task.kind, outcome) {
        (TaskKind::Shell { execution, .. }, Ok(value)) => {
            if !was_cancelled {
                task.status = command_status(&value.result);
                *execution = Some(value);
            }
        }
        (_, Err(error)) => {
            if was_cancelled {
                if !error.is_cancelled() {
                    task.status = TaskStatus::CleanupFailed;
                    task.error = Some(error.message().to_owned());
                }
            } else {
                task.status = TaskStatus::Failed;
                task.error = Some(error.message().to_owned());
            }
        }
    }
}

fn command_status(result: &forgemcp_runner::CommandResult) -> TaskStatus {
    if result.timed_out {
        TaskStatus::TimedOut
    } else if result.exit_code == Some(0) {
        TaskStatus::Succeeded
    } else {
        TaskStatus::Failed
    }
}

fn prune(state: &mut TaskState) {
    let now = Instant::now();
    state.tasks.retain(|_, task| {
        task.waiting.load(Ordering::Acquire)
            || !task.status.complete()
            || task
                .finished_instant
                .is_none_or(|finished| now.duration_since(finished) < TASK_TTL)
    });
    while state.tasks.len() >= MAX_TASKS_PER_KIND {
        let oldest = state
            .tasks
            .values()
            .filter(|task| task.finished_instant.is_some() && !task.waiting.load(Ordering::Acquire))
            .min_by_key(|task| task.created_at.clone())
            .map(|task| task.id);
        let Some(oldest) = oldest else {
            break;
        };
        state.tasks.remove(&oldest);
    }
}

fn admit_shell(state: &mut TaskState, wait: bool) -> Result<(), String> {
    if state.closing {
        return Err("Shell task manager is shutting down.".to_owned());
    }
    if wait && state.active_shells >= MAX_RUNNING_PER_KIND {
        return Err(format!(
            "At most {MAX_RUNNING_PER_KIND} native shell tasks may run concurrently."
        ));
    }
    prune(state);
    if state.tasks.len() >= MAX_TASKS_PER_KIND {
        return Err(format!(
            "At most {MAX_TASKS_PER_KIND} shell tasks may be retained."
        ));
    }
    Ok(())
}

fn insert_optional(value: &mut Value, key: &str, item: Option<&String>) {
    if let Some(item) = item {
        value[key] = json!(item);
    }
}

fn validate_timeout(value: u64) -> Result<(), String> {
    if value == 0 || value > forgemcp_runner::MAX_RUNNER_TIMEOUT_SECONDS {
        return Err(format!(
            "timeoutSeconds must be an integer from 1 through {}.",
            forgemcp_runner::MAX_RUNNER_TIMEOUT_SECONDS
        ));
    }
    Ok(())
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgemcp_runner::{
        CommandResult, GitStatusResult, RunnerDescription, RunnerFuture, RunnerLimits,
    };
    use forgemcp_workspace::{WorkspaceChange, WorkspaceChangeStatus};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    struct DeniedRunner;

    impl IsolatedRunner for DeniedRunner {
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
                limits: RunnerLimits {
                    workspace_bytes: 1024,
                },
                revision_salt: "test".to_owned(),
                manifest_revision: None,
                identities: None,
            }
        }

        fn verify_available(&self, _cancellation: CancellationToken) -> RunnerFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn git_status(
            &self,
            _workspace: Arc<SafeFs>,
            _cancellation: CancellationToken,
        ) -> RunnerFuture<'_, GitStatusResult> {
            Box::pin(async { Err(RunnerError::denied("unused test operation")) })
        }

        fn git_diff(
            &self,
            _workspace: Arc<SafeFs>,
            _relative_path: Option<&str>,
            _staged: bool,
            _cancellation: CancellationToken,
        ) -> RunnerFuture<'_, CommandResult> {
            Box::pin(async { Err(RunnerError::denied("unused test operation")) })
        }

        fn execute_shell(
            &self,
            _workspace: Arc<SafeFs>,
            _request: ShellRequest,
            _cancellation: CancellationToken,
        ) -> RunnerFuture<'_, ShellExecutionResult> {
            Box::pin(async { Ok(shell_result(Some(0), false)) })
        }
    }

    struct GatedRunner {
        base: DeniedRunner,
        started: CancellationToken,
        release: CancellationToken,
        cancelled: AtomicUsize,
        timeouts: Mutex<Vec<u64>>,
        result: ShellExecutionResult,
    }

    impl GatedRunner {
        fn new(result: ShellExecutionResult) -> Arc<Self> {
            Arc::new(Self {
                base: DeniedRunner,
                started: CancellationToken::new(),
                release: CancellationToken::new(),
                cancelled: AtomicUsize::new(0),
                timeouts: Mutex::new(Vec::new()),
                result,
            })
        }
    }

    impl IsolatedRunner for GatedRunner {
        fn describe(&self) -> RunnerDescription {
            self.base.describe()
        }

        fn verify_available(&self, cancellation: CancellationToken) -> RunnerFuture<'_, ()> {
            self.base.verify_available(cancellation)
        }

        fn git_status(
            &self,
            workspace: Arc<SafeFs>,
            cancellation: CancellationToken,
        ) -> RunnerFuture<'_, GitStatusResult> {
            self.base.git_status(workspace, cancellation)
        }

        fn git_diff(
            &self,
            workspace: Arc<SafeFs>,
            relative_path: Option<&str>,
            staged: bool,
            cancellation: CancellationToken,
        ) -> RunnerFuture<'_, CommandResult> {
            self.base
                .git_diff(workspace, relative_path, staged, cancellation)
        }

        fn execute_shell(
            &self,
            _workspace: Arc<SafeFs>,
            request: ShellRequest,
            cancellation: CancellationToken,
        ) -> RunnerFuture<'_, ShellExecutionResult> {
            Box::pin(async move {
                self.timeouts.lock().await.push(request.timeout_seconds);
                self.started.cancel();
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => {
                        self.cancelled.fetch_add(1, Ordering::Relaxed);
                        Err(RunnerError::cancelled())
                    }
                    () = self.release.cancelled() => Ok(self.result.clone()),
                }
            })
        }
    }

    struct TaskTree {
        root: PathBuf,
    }

    impl TaskTree {
        fn new() -> Self {
            let root = std::env::temp_dir()
                .join(format!("forgemcp-task-isolation-test-{}", Uuid::new_v4()));
            fs::create_dir_all(root.join("alpha")).unwrap();
            fs::create_dir_all(root.join("beta")).unwrap();
            Self { root }
        }
    }

    impl Drop for TaskTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn shell_task(status: TaskStatus) -> ManagedTask {
        ManagedTask {
            id: Uuid::new_v4(),
            kind: TaskKind::Shell {
                access: NativeShellAccess::ReadOnly,
                network: None,
                command: "dir".to_owned(),
                cwd: ".".to_owned(),
                execution: None,
            },
            timeout_seconds: 30,
            status,
            created_at: now(),
            started_at: Some(now()),
            finished_at: None,
            finished_instant: None,
            error: None,
            cancellation: CancellationToken::new(),
            completion: CancellationToken::new(),
            waiting: Arc::new(AtomicBool::new(false)),
            diagnostic_context: None,
        }
    }

    fn shell_result(exit_code: Option<u32>, timed_out: bool) -> ShellExecutionResult {
        ShellExecutionResult {
            changes: Vec::new(),
            truncated: false,
            history_recorded: false,
            result: CommandResult {
                command: "dir".to_owned(),
                exit_code,
                signal: None,
                timed_out,
                truncated: false,
                output_limit_exceeded: false,
                termination_requested_by_server: timed_out,
                termination_reason: timed_out
                    .then_some(forgemcp_runner::CommandTerminationReason::Timeout),
                duration_ms: 1,
                stdout: String::new(),
                stderr: String::new(),
            },
        }
    }

    fn gated_manager(tree: &TaskTree, runner: Arc<GatedRunner>) -> Arc<ExecutionTaskManager> {
        ExecutionTaskManager::new(
            Arc::new(SafeFs::open(tree.root.join("alpha")).unwrap()),
            runner,
            Arc::new(Mutex::new(())),
        )
    }

    fn handoff_id(result: ShellWaitResult) -> Uuid {
        let ShellWaitResult::Task(task) = result else {
            panic!("A pending command must hand off its task ID.");
        };
        assert_eq!(task.structured["status"], "running");
        Uuid::parse_str(task.structured["taskId"].as_str().unwrap()).unwrap()
    }

    async fn wait_for_completion(manager: &ExecutionTaskManager, id: Uuid) {
        let completion = manager.state.lock().await.tasks[&id].completion.clone();
        tokio::time::timeout(Duration::from_secs(2), completion.cancelled())
            .await
            .expect("task completion");
    }

    #[tokio::test]
    async fn short_wait_returns_the_command_result_without_retaining_an_unused_task() {
        let tree = TaskTree::new();
        let mut expected = shell_result(Some(0), false);
        expected.result.stdout = "short output".to_owned();
        let runner = GatedRunner::new(expected);
        runner.release.cancel();
        let manager = gated_manager(&tree, runner.clone());
        let result = manager
            .execute_shell(
                "short".to_owned(),
                ".".to_owned(),
                NativeShellAccess::ReadOnly,
                120,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let ShellWaitResult::Completed(execution) = result else {
            panic!("A short command must return its result directly.");
        };
        assert_eq!(execution.result.exit_code, Some(0));
        assert_eq!(execution.result.stdout, "short output");
        assert_eq!(*runner.timeouts.lock().await, [120]);
        assert!(manager.state.lock().await.tasks.is_empty());
        assert_eq!(manager.state.lock().await.active_shells, 0);
        manager.close().await.unwrap();
    }

    #[tokio::test]
    async fn wait_handoff_keeps_the_original_command_and_its_late_timeout_output() {
        let tree = TaskTree::new();
        let mut expected = shell_result(Some(124), true);
        expected.result.stdout = "partial stdout".to_owned();
        expected.result.stderr = "partial stderr".to_owned();
        let runner = GatedRunner::new(expected);
        let manager = gated_manager(&tree, runner.clone());
        let request_cancellation = CancellationToken::new();
        let result = manager
            .execute_shell_with_wait_limit(
                "long".to_owned(),
                ".".to_owned(),
                NativeShellAccess::ReadOnly,
                None,
                120,
                request_cancellation.clone(),
                Duration::from_millis(1),
            )
            .await
            .unwrap();
        let id = handoff_id(result);
        request_cancellation.cancel();
        runner.release.cancel();
        wait_for_completion(&manager, id).await;
        let task = manager.get(id).await.unwrap().structured;
        assert_eq!(task["status"], "timed-out");
        assert_eq!(task["output"]["exitCode"], 124);
        assert_eq!(task["output"]["timedOut"], true);
        assert_eq!(task["output"]["terminationRequestedByServer"], true);
        assert_eq!(task["output"]["terminationReason"], "timeout");
        assert_eq!(task["output"]["stdout"], "partial stdout");
        assert_eq!(task["output"]["stderr"], "partial stderr");
        assert_eq!(*runner.timeouts.lock().await, [120]);
        assert_eq!(runner.cancelled.load(Ordering::Relaxed), 0);
        assert_eq!(manager.state.lock().await.active_shells, 0);
        manager.close().await.unwrap();
    }

    #[tokio::test]
    async fn handed_off_wait_can_be_cancelled_and_the_next_command_can_run() {
        let tree = TaskTree::new();
        let runner = GatedRunner::new(shell_result(Some(0), false));
        let manager = gated_manager(&tree, runner.clone());
        let result = manager
            .execute_shell_with_wait_limit(
                "long".to_owned(),
                ".".to_owned(),
                NativeShellAccess::WorkspaceWrite,
                None,
                300,
                CancellationToken::new(),
                Duration::from_millis(1),
            )
            .await
            .unwrap();
        let id = handoff_id(result);
        assert_eq!(
            manager.cancel(id).await.unwrap().structured["status"],
            "cancelled"
        );
        assert_eq!(runner.cancelled.load(Ordering::Relaxed), 1);
        assert_eq!(manager.state.lock().await.active_shells, 0);
        runner.release.cancel();
        let result = manager
            .execute_shell(
                "next".to_owned(),
                ".".to_owned(),
                NativeShellAccess::ReadOnly,
                15,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(matches!(result, ShellWaitResult::Completed(_)));
        assert_eq!(*runner.timeouts.lock().await, [300, 15]);
        manager.close().await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_or_closing_a_wait_finishes_cleanup_before_returning() {
        for close in [false, true] {
            let tree = TaskTree::new();
            let runner = GatedRunner::new(shell_result(Some(0), false));
            let manager = gated_manager(&tree, runner.clone());
            let request_cancellation = CancellationToken::new();
            let request_manager = manager.clone();
            let request_token = request_cancellation.clone();
            let request = tokio::spawn(async move {
                request_manager
                    .execute_shell(
                        "cancel".to_owned(),
                        ".".to_owned(),
                        NativeShellAccess::ReadOnly,
                        120,
                        request_token,
                    )
                    .await
            });
            runner.started.cancelled().await;
            if close {
                tokio::time::timeout(Duration::from_secs(2), manager.close())
                    .await
                    .expect("close must wake every completion waiter")
                    .unwrap();
            } else {
                request_cancellation.cancel();
            }
            let result = tokio::time::timeout(Duration::from_secs(2), request)
                .await
                .unwrap()
                .unwrap();
            assert!(result.is_err());
            assert_eq!(runner.cancelled.load(Ordering::Relaxed), 1);
            assert_eq!(manager.state.lock().await.active_shells, 0);
            assert!(manager.state.lock().await.tasks.is_empty());
            manager.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn dropping_a_wait_before_handoff_cancels_its_command() {
        let tree = TaskTree::new();
        let runner = GatedRunner::new(shell_result(Some(0), false));
        let manager = gated_manager(&tree, runner.clone());
        let request_manager = manager.clone();
        let request = tokio::spawn(async move {
            request_manager
                .execute_shell(
                    "drop".to_owned(),
                    ".".to_owned(),
                    NativeShellAccess::ReadOnly,
                    120,
                    CancellationToken::new(),
                )
                .await
        });
        runner.started.cancelled().await;
        request.abort();
        assert!(request.await.err().unwrap().is_cancelled());
        tokio::time::timeout(Duration::from_secs(2), manager.close())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(runner.cancelled.load(Ordering::Relaxed), 1);
        let state = manager.state.lock().await;
        assert_eq!(state.active_shells, 0);
        assert!(
            state
                .tasks
                .values()
                .all(|task| !task.waiting.load(Ordering::Acquire))
        );
    }

    #[test]
    fn pruning_keeps_unconsumed_wait_results_and_unfinished_cancellations() {
        let mut state = TaskState {
            tasks: HashMap::new(),
            active_shells: 0,
            closing: false,
        };
        let waiting = shell_task(TaskStatus::Succeeded);
        waiting.waiting.store(true, Ordering::Release);
        let waiting_id = waiting.id;
        state.tasks.insert(waiting_id, waiting);
        let cancelled = shell_task(TaskStatus::Cancelled);
        let cancelled_id = cancelled.id;
        state.tasks.insert(cancelled_id, cancelled);
        for _ in 2..MAX_TASKS_PER_KIND {
            let mut task = shell_task(TaskStatus::Succeeded);
            task.finished_instant = Some(Instant::now());
            state.tasks.insert(task.id, task);
        }
        prune(&mut state);
        assert!(state.tasks.contains_key(&waiting_id));
        assert!(state.tasks.contains_key(&cancelled_id));
        assert_eq!(state.tasks.len(), MAX_TASKS_PER_KIND - 1);
    }

    #[test]
    fn task_lifecycle_maps_success_failure_and_timeout() {
        for (result, expected) in [
            (shell_result(Some(0), false), TaskStatus::Succeeded),
            (shell_result(Some(2), false), TaskStatus::Failed),
            (shell_result(None, true), TaskStatus::TimedOut),
        ] {
            let mut task = shell_task(TaskStatus::Running);
            finish_task(&mut task, Ok(result));
            assert_eq!(task.status, expected);
        }
    }

    #[test]
    fn cancellation_distinguishes_runner_cancel_signal_from_reported_cleanup_failure() {
        let mut cancelled = shell_task(TaskStatus::Cancelled);
        finish_task(&mut cancelled, Err(RunnerError::cancelled()));
        assert_eq!(cancelled.status, TaskStatus::Cancelled);

        let mut failed = shell_task(TaskStatus::Cancelled);
        finish_task(&mut failed, Err(RunnerError::denied("cleanup failed")));
        assert_eq!(failed.status, TaskStatus::CleanupFailed);
        assert_eq!(failed.error.as_deref(), Some("cleanup failed"));
    }

    #[test]
    fn completed_task_exposes_streams_only_in_structured_output() {
        let mut task = shell_task(TaskStatus::Succeeded);
        let mut execution = shell_result(Some(0), false);
        execution.result.stdout = "background stdout marker".to_owned();
        execution.result.stderr = "background stderr marker".to_owned();
        let TaskKind::Shell {
            execution: stored, ..
        } = &mut task.kind;
        *stored = Some(execution);

        let public = task.public();
        assert_eq!(
            public.structured["output"]["stdout"],
            "background stdout marker"
        );
        assert_eq!(
            public.structured["output"]["stderr"],
            "background stderr marker"
        );
        assert!(public.structured["output"].get("command").is_none());
    }

    #[test]
    fn task_output_keeps_changes_without_workspace_revisions() {
        let mut task = shell_task(TaskStatus::Succeeded);
        let mut execution = shell_result(Some(0), false);
        execution.changes.push(WorkspaceChange {
            path: "src/main.rs".to_owned(),
            status: WorkspaceChangeStatus::Modified,
        });
        let TaskKind::Shell {
            execution: stored, ..
        } = &mut task.kind;
        *stored = Some(execution);

        let public = task.public();
        let output = &public.structured["output"];
        assert!(output.get("workspaceRevision").is_none());
        assert!(output.get("newWorkspaceRevision").is_none());
        assert_eq!(output["changes"][0]["path"], "src/main.rs");
    }

    #[tokio::test]
    async fn task_ids_are_resolved_only_by_the_selected_project_manager() {
        let tree = TaskTree::new();
        let runner: Arc<dyn IsolatedRunner> = Arc::new(DeniedRunner);
        let alpha = ExecutionTaskManager::new(
            Arc::new(SafeFs::open(tree.root.join("alpha")).unwrap()),
            runner.clone(),
            Arc::new(Mutex::new(())),
        );
        let beta = ExecutionTaskManager::new(
            Arc::new(SafeFs::open(tree.root.join("beta")).unwrap()),
            runner,
            Arc::new(Mutex::new(())),
        );
        let task = alpha
            .start_shell(
                "$null".to_owned(),
                ".".to_owned(),
                NativeShellAccess::ReadOnly,
                30,
            )
            .await
            .unwrap();
        let task_id = task.structured["taskId"]
            .as_str()
            .and_then(|value| Uuid::parse_str(value).ok())
            .expect("task id");

        assert!(alpha.get(task_id).await.is_ok());
        let error = match beta.get(task_id).await {
            Ok(_) => panic!("another project manager resolved the task id"),
            Err(error) => error,
        };
        assert_eq!(error, "Project task was not found or has expired.");
        for _ in 0..100 {
            let status = alpha.get(task_id).await.unwrap().structured["status"]
                .as_str()
                .unwrap()
                .to_owned();
            if !matches!(status.as_str(), "queued" | "running") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        alpha.close().await.unwrap();
        beta.close().await.unwrap();
    }

    #[tokio::test]
    async fn queued_background_commands_keep_the_original_call_after_its_response_has_returned() {
        use crate::diagnostics::{
            DiagnosticConfiguration, DiagnosticDestination, Diagnostics, LogLevel,
        };
        use rmcp::model::{CallToolResult, RequestId};

        let tree = TaskTree::new();
        let log_file = tree.root.join("commands.jsonl");
        let (logger, worker) = Diagnostics::start(&DiagnosticConfiguration {
            level: LogLevel::Debug,
            destination: DiagnosticDestination::File(log_file.clone()),
        })
        .unwrap();
        let mutation_gate = Arc::new(Mutex::new(()));
        let blocker = mutation_gate.lock().await;
        let manager = ExecutionTaskManager::new(
            Arc::new(SafeFs::open(tree.root.join("alpha")).unwrap()),
            Arc::new(DeniedRunner),
            mutation_gate.clone(),
        );
        let mut ids = Vec::new();
        for index in 1..=3 {
            let command = format!("Write-Output 'background-{index}'");
            let arguments =
                json!({"project":"alpha", "command":command, "executionMode":"background"});
            let mut id = None;
            diagnostics::run_call(
                logger.start_call(
                    &RequestId::Number(0),
                    "execute_project_shell_write",
                    arguments.as_object(),
                ),
                &CancellationToken::new(),
                async {
                    let result = manager
                        .start_shell(
                            command,
                            ".".to_owned(),
                            NativeShellAccess::WorkspaceWrite,
                            30,
                        )
                        .await
                        .unwrap();
                    id = Some(
                        Uuid::parse_str(result.structured["taskId"].as_str().unwrap()).unwrap(),
                    );
                    Ok(CallToolResult::success(vec![]))
                },
            )
            .await
            .unwrap();
            ids.push(id.unwrap());
        }
        assert_eq!(
            manager.get(ids[2]).await.unwrap().structured["status"],
            "queued"
        );
        drop(blocker);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let mut complete = true;
                for id in &ids {
                    let status = manager.get(*id).await.unwrap().structured["status"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    complete &= status == "succeeded";
                }
                if complete {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        manager.close().await.unwrap();
        drop(manager);
        drop(logger);
        worker.unwrap().finish();
        let records = fs::read_to_string(log_file)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        for (index, id) in ids.iter().enumerate() {
            let commands = records
                .iter()
                .filter(|record| {
                    record["event"] == "command_end" && record["taskId"] == id.to_string()
                })
                .collect::<Vec<_>>();
            assert_eq!(commands.len(), 1);
            assert_eq!(commands[0]["callId"], index + 1);
            assert_eq!(commands[0]["project"], "alpha");
            assert_eq!(commands[0]["executionMode"], "background");
            assert_eq!(commands[0]["exitCode"], 0);
            let accepted = records
                .iter()
                .position(|record| record["event"] == "tool_end" && record["callId"] == index + 1)
                .unwrap();
            let completed = records
                .iter()
                .position(|record| {
                    record["event"] == "command_end" && record["taskId"] == id.to_string()
                })
                .unwrap();
            assert!(accepted < completed);
        }
    }

    #[tokio::test]
    async fn pc4_queued_background_and_wait_reverify_network_grant_before_launch_without_side_effects()
     {
        use crate::config::WorkspaceMode;
        use forgemcp_protocol::shell_network::{NetworkSwitches, ShellNetworkRole};
        use std::sync::atomic::AtomicU64;

        struct RecordingRunner {
            calls: Arc<AtomicUsize>,
            last_network: Arc<std::sync::Mutex<Vec<Option<ShellNetworkRequestV1>>>>,
        }

        impl IsolatedRunner for RecordingRunner {
            fn describe(&self) -> RunnerDescription {
                DeniedRunner.describe()
            }

            fn verify_available(&self, _c: CancellationToken) -> RunnerFuture<'_, ()> {
                Box::pin(async { Ok(()) })
            }

            fn git_status(
                &self,
                _w: Arc<SafeFs>,
                _c: CancellationToken,
            ) -> RunnerFuture<'_, GitStatusResult> {
                Box::pin(async { Err(RunnerError::denied("unused")) })
            }

            fn git_diff(
                &self,
                _w: Arc<SafeFs>,
                _p: Option<&str>,
                _s: bool,
                _c: CancellationToken,
            ) -> RunnerFuture<'_, CommandResult> {
                Box::pin(async { Err(RunnerError::denied("unused")) })
            }

            fn execute_shell(
                &self,
                _w: Arc<SafeFs>,
                request: ShellRequest,
                _c: CancellationToken,
            ) -> RunnerFuture<'_, ShellExecutionResult> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.last_network.lock().unwrap().push(request.network);
                Box::pin(async move {
                    Ok(ShellExecutionResult {
                        changes: Vec::new(),
                        truncated: false,
                        history_recorded: false,
                        result: CommandResult {
                            command: request.command,
                            exit_code: Some(0),
                            signal: None,
                            timed_out: false,
                            truncated: false,
                            output_limit_exceeded: false,
                            termination_requested_by_server: false,
                            termination_reason: None,
                            duration_ms: 1,
                            stdout: "ok".into(),
                            stderr: String::new(),
                        },
                    })
                })
            }
        }

        let tree = TaskTree::new();
        let workspace = Arc::new(SafeFs::open(&tree.root).unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let last_network = Arc::new(std::sync::Mutex::new(Vec::new()));
        let runner = Arc::new(RecordingRunner {
            calls: calls.clone(),
            last_network: last_network.clone(),
        });
        let current_version = Arc::new(AtomicU64::new(1));
        let verifier_version = current_version.clone();
        let verifier: NetworkLaunchVerifier = Arc::new(move |grant, access| {
            let live = verifier_version.load(Ordering::Acquire);
            if grant.grant_version != live {
                return Err(RunnerError::denied(
                    "Shell network authorization version is stale.",
                ));
            }
            if grant.role != access.role() {
                return Err(RunnerError::denied("Shell network role mismatch."));
            }
            grant
                .to_wire_request()
                .map_err(|e| RunnerError::denied(e.to_string()))
        });
        let mutation_gate = Arc::new(Mutex::new(()));
        let manager = ExecutionTaskManager::new_gateway_with_network(
            workspace,
            runner,
            mutation_gate.clone(),
            verifier,
        );
        let project_id = Uuid::new_v4();
        let write_grant = ShellNetworkLaunchGrant {
            project_id,
            client: "local".into(),
            client_max_access: WorkspaceMode::SandboxedExec,
            role: ShellNetworkRole::WorkspaceWrite,
            switches: NetworkSwitches::HOST_ONLY,
            grant_version: 1,
        };

        // Admission rejects role mismatch and stale version immediately with zero launches.
        assert!(
            manager
                .execute_shell_with_network(
                    "echo bad-role".into(),
                    ".".into(),
                    NativeShellAccess::ReadOnly,
                    Some(write_grant.clone()),
                    10,
                    CancellationToken::new(),
                )
                .await
                .is_err()
        );
        let mut stale = write_grant.clone();
        stale.grant_version = 99;
        assert!(
            manager
                .start_shell_with_network(
                    "echo stale".into(),
                    ".".into(),
                    NativeShellAccess::WorkspaceWrite,
                    Some(stale),
                    10,
                )
                .await
                .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        // Queue a background write task while mutation_gate is held, then revoke/bump version.
        let gate_guard = mutation_gate.lock().await;
        let queued = manager
            .start_shell_with_network(
                "echo revoked-in-queue".into(),
                ".".into(),
                NativeShellAccess::WorkspaceWrite,
                Some(write_grant.clone()),
                10,
            )
            .await
            .unwrap();
        let queued_id = Uuid::parse_str(queued.structured["taskId"].as_str().unwrap()).unwrap();
        current_version.store(2, Ordering::Release);
        drop(gate_guard);

        let status = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let current = manager.get(queued_id).await.unwrap().structured;
                if current["status"] != "running" && current["status"] != "queued" {
                    break current;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(status["status"], "failed");
        assert!(status["error"].as_str().unwrap().contains("stale"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "revoked queued task must never launch the helper or fall back to offline"
        );

        // Offline task still succeeds after revocation, and a freshly versioned grant succeeds.
        let offline = manager
            .execute_shell_with_network(
                "echo offline".into(),
                ".".into(),
                NativeShellAccess::WorkspaceWrite,
                None,
                10,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(matches!(offline, ShellWaitResult::Completed(_)));
        let mut updated = write_grant;
        updated.grant_version = 2;
        let online = manager
            .execute_shell_with_network(
                "echo online".into(),
                ".".into(),
                NativeShellAccess::WorkspaceWrite,
                Some(updated),
                10,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(matches!(online, ShellWaitResult::Completed(_)));
        let recorded = last_network.lock().unwrap().clone();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0], None);
        assert_eq!(
            recorded[1],
            Some(ShellNetworkRequestV1::host_only(ShellNetworkRole::WorkspaceWrite, 2).unwrap())
        );
        manager.close().await.unwrap();
    }
}
