use super::{entity::NotificationCommandError, repo::NotificationConstraintViolation};

#[derive(thiserror::Error, Debug)]
pub enum NotificationError {
    #[error("NotificationError - Sqlx: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("NotificationError - Repository: {0}")]
    Repository(#[from] es_entity::RepoFault),
    #[error("NotificationError - Write: {0}")]
    Write(#[from] es_entity::RepoWriteError<NotificationConstraintViolation>),
    #[error("NotificationError - Command: {0}")]
    Command(#[from] NotificationCommandError),
}
