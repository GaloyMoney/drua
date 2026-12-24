use thiserror::Error;

use crate::auth::error::AuthorizationError;

use super::repo::SkillConstraintViolation;

#[derive(Error, Debug)]
pub enum SkillError {
    #[error("SkillError - Write: {0}")]
    Write(es_entity::RepoWriteError<SkillConstraintViolation>),
    #[error("SkillError - Repository: {0}")]
    Repository(#[from] es_entity::RepoFault),
    #[error("SkillError - Sqlx: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("SkillError - SandboxLookup: {0}")]
    SandboxLookup(String),
    #[error("SkillError - BuildEntity: {0}")]
    BuildEntity(String),
    #[error("SkillError - Library: {0}")]
    Library(#[from] crate::library::LibraryError),
    #[error("SkillError - Drua: {0}")]
    Drua(#[from] drua_library::LibraryError),
    #[error("SkillError - Authorization: {0}")]
    Authorization(#[from] AuthorizationError),
    #[error("SkillError - skill is space-scoped; delete via the spaces tool")]
    SpaceScopedDeleteViaSpaces,
    #[error(
        "SkillError - skill `{name}` is owned by space `{space_slug}`; \
         edit it via the spaces tool (`spaces edit op=write slug={space_slug} \
         path={path}`) — the project surface only manages project-scoped skills"
    )]
    SpaceScopedEditViaSpaces {
        name: String,
        space_slug: String,
        path: String,
    },
    /// A name + scope collision tripped one of the partial unique indexes
    /// (`idx_skills_global_name`, `idx_skills_project_name`, or
    /// `idx_skills_space_name`). Surfaced as a typed variant so callers
    /// can render a clear message instead of leaking a generic SQL error.
    #[error("SkillError - duplicate name in scope: {0}")]
    DuplicateName(String),
}

impl From<es_entity::RepoWriteError<SkillConstraintViolation>> for SkillError {
    fn from(error: es_entity::RepoWriteError<SkillConstraintViolation>) -> Self {
        use es_entity::errlanes::Fail::Rejected;
        use SkillConstraintViolation::*;
        match error {
            Rejected(IdxSkillsGlobalName(conflict)) => {
                Self::DuplicateName(conflict.attempted.unwrap_or_default())
            }
            Rejected(IdxSkillsProjectName(conflict)) => {
                Self::DuplicateName(conflict.attempted.map(|key| key.name).unwrap_or_default())
            }
            Rejected(IdxSkillsSpaceName(conflict)) => {
                Self::DuplicateName(conflict.attempted.map(|key| key.name).unwrap_or_default())
            }
            other => Self::Write(other),
        }
    }
}
