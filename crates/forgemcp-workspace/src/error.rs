use std::fmt;
use std::io;

#[derive(Debug)]
pub struct WorkspaceError {
    message: String,
    not_found: bool,
    cancelled: bool,
}

impl WorkspaceError {
    pub fn denied(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            not_found: false,
            cancelled: false,
        }
    }

    pub(crate) fn io(operation: &'static str, error: io::Error) -> Self {
        let detail = match error.kind() {
            io::ErrorKind::NotFound => "The requested project path does not exist.",
            io::ErrorKind::PermissionDenied => "Project filesystem permission was denied.",
            io::ErrorKind::AlreadyExists => "The requested project path already exists.",
            io::ErrorKind::InvalidInput => "The project filesystem rejected the input.",
            _ => operation,
        };
        Self {
            message: detail.to_owned(),
            not_found: error.kind() == io::ErrorKind::NotFound,
            cancelled: false,
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn cancelled() -> Self {
        Self {
            message: "The project read was cancelled.".to_owned(),
            not_found: false,
            cancelled: true,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    pub(crate) fn is_not_found(&self) -> bool {
        self.not_found
    }
}

impl fmt::Display for WorkspaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for WorkspaceError {}

pub type WorkspaceResult<T> = Result<T, WorkspaceError>;
