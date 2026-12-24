use thiserror::Error;

use crate::auth::error::AuthorizationError;
use crate::primitives::{AgentId, ProjectId, SandboxId, WorkflowRunId};
use crate::sandbox::error::SandboxError;
use crate::skill::SkillError;

use super::repo::AgentConstraintViolation;
use super::session::error::AgentSessionError;

#[derive(Error, Debug)]
pub enum AgentError {
    #[error("Agent not found")]
    NotFound,
    #[error("AgentError - Sqlx: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("AgentError - Write: {0}")]
    Write(#[from] es_entity::RepoWriteError<AgentConstraintViolation>),
    #[error("AgentError - Repository: {0}")]
    Repository(#[from] es_entity::RepoFault),
    #[error("AgentError - Session: {0}")]
    Session(#[from] AgentSessionError),
    #[error("AgentError - Sandbox: {0}")]
    Sandbox(#[from] SandboxError),
    #[error("AgentError - Skill: {0}")]
    Skill(#[from] SkillError),
    #[error("AgentError - prompt request channel closed")]
    PromptRequestChannelClosed,
    #[error("AgentError - role not configured: {0:?}")]
    RoleNotConfigured(super::entity::AgentRole),
    #[error("AgentError - model not configured: {0}")]
    ModelNotConfigured(String),
    #[error("AgentError - Authorization: {0}")]
    Authorization(#[from] AuthorizationError),
    #[error("AgentError - unauthorized")]
    Unauthorized,
    #[error(
        "AgentError - agent is already attached to sandbox {current}; detach it before attaching another"
    )]
    AlreadyAttachedToSandbox { current: SandboxId },
    #[error("AgentError - project lead cannot attach a sandbox")]
    LeadCannotAttachSandbox,
    #[error("AgentError - no lead agent found in project {0}")]
    NoLeadAgent(ProjectId),
    #[error("AgentError - workflow agents inherit their chain from the workflow definition")]
    WorkflowAgentChainImmutable,
    #[error(
        "AgentError - agent {agent_id} is a workflow agent (run {run_id}); \
         use `workflow cancel run_id={run_id}` instead — deleting it directly \
         would leave the run in a zombie `running` state"
    )]
    WorkflowAgentDeleteForbidden {
        agent_id: AgentId,
        run_id: WorkflowRunId,
    },
}
