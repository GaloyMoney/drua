use thiserror::Error;

use super::repo::UserConstraintViolation;

#[derive(Error, Debug)]
pub enum UserError {
    #[error("UserError - Sqlx: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("UserError - Write: {0}")]
    Write(#[from] es_entity::RepoWriteError<UserConstraintViolation>),
    #[error("UserError - Repository: {0}")]
    Repository(#[from] es_entity::RepoFault),
}
