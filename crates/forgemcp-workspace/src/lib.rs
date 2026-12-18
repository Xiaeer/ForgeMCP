#![forbid(unsafe_code)]

mod error;
mod glob;
mod image;
mod model;
mod mutation;
mod path;
mod read_cancellation;
mod safe_fs;
mod search;
mod snapshot;

pub use error::{WorkspaceError, WorkspaceResult};
pub use model::*;
pub use mutation::{
    HistoryRestore, MutationPreparation, MutationWithSnapshots, TextChangesPlan, TextPatchPlan,
};
pub use read_cancellation::ReadCancellation;
pub use safe_fs::SafeFs;
pub use search::run_regex_worker_if_requested;
pub use snapshot::{ExecutionSnapshotMetadata, ExecutionSnapshotSink};
