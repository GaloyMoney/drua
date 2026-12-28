use thiserror::Error;

use crate::auth::error::AuthorizationError;

use super::repo::McpCredsConstraintViolation;

#[derive(Error, Debug)]
pub enum McpCredsError {
    #[error("McpCredsError - Sqlx: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("McpCredsError - Write: {0}")]
    Write(#[from] es_entity::RepoWriteError<McpCredsConstraintViolation>),
    #[error("McpCredsError - Repository: {0}")]
    Repository(#[from] es_entity::RepoFault),
    #[error("McpCredsError - AlreadyRevoked")]
    AlreadyRevoked,
    #[error("McpCredsError - Authorization: {0}")]
    Authorization(#[from] AuthorizationError),
}
