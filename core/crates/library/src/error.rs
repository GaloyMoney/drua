#[derive(Debug, thiserror::Error)]
pub enum LibraryError {
    #[error("config: {0}")]
    Config(String),
    #[error("git: {0}")]
    Git(String),
    #[error("io: {0}")]
    Io(String),
    #[error("validation: {0}")]
    Validation(String),
    #[error(
        "ref {refname} changed underneath the caller: expected {expected}, origin now has {actual}"
    )]
    RefChanged {
        refname: String,
        expected: String,
        actual: String,
    },
    #[error("merge conflicts: {paths:?}")]
    MergeConflicts { paths: Vec<String> },
    #[error("main has no commits yet")]
    MainUnborn,
    #[error("head fence publish: {0}")]
    FencePublish(String),
    #[error(
        "replica behind acked write on {refname}: needs {required}, has {local:?}; catch-up timed out"
    )]
    StaleReplica {
        refname: String,
        required: String,
        local: Option<String>,
    },
    #[error("commit {oid} is not in this replica's clone yet")]
    MissingObject { oid: String },
    #[error("job: {0}")]
    Job(#[from] job::error::JobError),
    #[error("sqlx: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("LibraryError - Storage: {0}")]
    Storage(#[from] es_entity::RepoFault),
}

impl LibraryError {
    /// Repository hooks must preserve database faults so callers can retry transient failures.
    pub fn into_repo_fault(self) -> es_entity::RepoFault {
        use es_entity::errlanes::{Fatal, FatalKind};
        match self {
            Self::Sqlx(error) => error.into(),
            Self::Storage(error) => error,
            other => Fatal::from_error(FatalKind::Dependency, other).into(),
        }
    }
}
