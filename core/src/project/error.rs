use thiserror::Error;

use drua_library::SpaceError;

use crate::agent::AgentError;
use crate::auth::error::AuthorizationError;
use crate::changeset::ChangesetError;
use crate::library::LibraryError;
use crate::note::NoteError;
use crate::project_secret::ProjectSecretError;
use crate::sandbox::SandboxError;
use crate::skill::SkillError;

use super::repo::ProjectConstraintViolation;

#[derive(Error, Debug)]
pub enum ProjectError {
    #[error("Project not found")]
    NotFound,
    #[error("ProjectError - Sqlx: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("ProjectError - Write: {0}")]
    Write(#[from] es_entity::RepoWriteError<ProjectConstraintViolation>),
    #[error("ProjectError - Repository: {0}")]
    Repository(#[from] es_entity::RepoFault),
    #[error("ProjectError - Agent: {0}")]
    Agent(#[from] AgentError),
    #[error("ProjectError - Authorization: {0}")]
    Authorization(#[from] AuthorizationError),
    #[error("ProjectError - Library: {0}")]
    Library(#[from] LibraryError),
    #[error("ProjectError - Drua: {0}")]
    Drua(#[from] drua_library::LibraryError),
    #[error("ProjectError - Space: {0}")]
    Space(#[from] SpaceError),
    #[error("ProjectError - Sandbox: {0}")]
    Sandbox(#[from] SandboxError),
    #[error("ProjectError - Skill: {0}")]
    Skill(#[from] SkillError),
    #[error("ProjectError - Note: {0}")]
    Note(#[from] NoteError),
    #[error("ProjectError - ProjectSecret: {0}")]
    ProjectSecret(#[from] ProjectSecretError),
    #[error("ProjectError - Changeset: {0}")]
    Changeset(#[from] ChangesetError),
}
