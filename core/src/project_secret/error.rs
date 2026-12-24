use thiserror::Error;

use crate::auth::error::AuthorizationError;
use crate::encryption::EncryptionError;

use super::repo::ProjectSecretConstraintViolation;

#[derive(Error, Debug)]
pub enum ProjectSecretError {
    #[error("ProjectSecretError - Sqlx: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("ProjectSecretError - Write: {0}")]
    Write(#[from] es_entity::RepoWriteError<ProjectSecretConstraintViolation>),
    #[error("ProjectSecretError - Repository: {0}")]
    Repository(#[from] es_entity::RepoFault),
    #[error("ProjectSecretError - Encryption: {0}")]
    Encryption(#[from] EncryptionError),
    #[error("ProjectSecretError - Authorization: {0}")]
    Authorization(#[from] AuthorizationError),
}
