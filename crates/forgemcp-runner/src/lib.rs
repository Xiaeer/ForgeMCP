#![forbid(unsafe_code)]

mod bundle;
mod container;
mod mxc;
mod protocol;
mod remote;
mod types;

pub use bundle::{
    CreatedWorkspaceBundle, WorkspaceBundleIdentity, create_workspace_bundle,
    extract_workspace_bundle, remove_workspace_bundle,
};
pub use container::{ContainerConfiguration, ContainerRunner, build_container_launch_arguments};
pub use mxc::{MxcRunner, MxcRunnerConfiguration};
pub use protocol::*;
pub use remote::{RemoteRunner, RemoteRunnerConfiguration};
pub use types::*;

use forgemcp_workspace::SafeFs;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub type RunnerFuture<'a, T> = Pin<Box<dyn Future<Output = RunnerResult<T>> + Send + 'a>>;

pub trait IsolatedRunner: Send + Sync {
    fn describe(&self) -> RunnerDescription;

    fn is_native(&self) -> bool {
        false
    }

    fn is_quarantined(&self) -> bool {
        false
    }

    fn native_git_available(&self) -> bool {
        false
    }

    fn host_loopback_available(&self) -> bool {
        false
    }

    fn verify_available(&self, cancellation: CancellationToken) -> RunnerFuture<'_, ()>;

    fn git_status(
        &self,
        workspace: Arc<SafeFs>,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitStatusResult>;

    fn git_diff(
        &self,
        workspace: Arc<SafeFs>,
        relative_path: Option<&str>,
        staged: bool,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, CommandResult>;

    fn execute_shell(
        &self,
        _workspace: Arc<SafeFs>,
        _request: ShellRequest,
        _cancellation: CancellationToken,
    ) -> RunnerFuture<'_, ShellExecutionResult> {
        Box::pin(async {
            Err(RunnerError::denied(
                "Native shell execution is unavailable for this runner backend.",
            ))
        })
    }

    fn git_stage(
        &self,
        _workspace: Arc<SafeFs>,
        _paths: Vec<GitStagePath>,
        _precondition: GitPrecondition,
        _cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitMutationResult> {
        Box::pin(async {
            Err(RunnerError::denied(
                "Git mutations are unavailable for this runner backend.",
            ))
        })
    }

    fn git_unstage(
        &self,
        _paths: Vec<String>,
        _precondition: GitPrecondition,
        _cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitMutationResult> {
        Box::pin(async {
            Err(RunnerError::denied(
                "Git mutations are unavailable for this runner backend.",
            ))
        })
    }

    fn git_commit(
        &self,
        _message: &str,
        _precondition: GitPrecondition,
        _cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitCommitResult> {
        Box::pin(async {
            Err(RunnerError::denied(
                "Git mutations are unavailable for this runner backend.",
            ))
        })
    }
}
