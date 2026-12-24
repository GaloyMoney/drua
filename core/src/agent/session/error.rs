use thiserror::Error;

use super::repo::AgentSessionConstraintViolation;

#[derive(Error, Debug)]
pub enum AgentSessionError {
    #[error("AgentSessionError - Sqlx: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("AgentSessionError - Write: {0}")]
    Write(#[from] es_entity::RepoWriteError<AgentSessionConstraintViolation>),
    #[error("AgentSessionError - Repository: {0}")]
    Repository(#[from] es_entity::RepoFault),
    #[error("AgentSessionError - cannot append a user message after another user message")]
    ConsecutiveUserMessages,
    #[error("AgentSessionError - thread not found")]
    ThreadNotFound,
    #[error("AgentSessionError - received assistant response but it is not the assistant's turn")]
    NotAssistantTurn,
    #[error("AgentSessionError - received tool results but no tool use is pending")]
    NotToolUseTurn,
    #[error("AgentSessionError - proposed model chain is invalid: {0}")]
    ModelChainInvalid(String),
    #[error("AgentSessionError - breaker tripped: {reason}")]
    BreakerTripped { reason: String },
}
