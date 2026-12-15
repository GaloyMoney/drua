use std::sync::Arc;

use drua_library::{
    DocType as DruaDocType, GitFileHash, LibraryImporter, SearchableFields, UpsertError,
};

use crate::primitives::{ProjectId, WorkflowDefinitionId};
use crate::project::Projects;
use crate::workflow::yaml::parse_workflow_yaml;
use crate::workflow::{WorkflowError, Workflows};

/// Adapter that lets the drua_library reverse-sync job route
/// `runtime/projects/*/workflows/*.yml` paths into the Workflows
/// service.
pub struct WorkflowsImporter {
    workflows: Arc<Workflows>,
    projects: Arc<Projects>,
}

impl WorkflowsImporter {
    pub fn new(workflows: Arc<Workflows>, projects: Arc<Projects>) -> Self {
        Self {
            workflows,
            projects,
        }
    }

    async fn resolve_delete_target(
        &self,
        path: &str,
        content: &[u8],
    ) -> Result<Option<(ProjectId, Option<WorkflowDefinitionId>)>, UpsertError> {
        let Some(project_name) = crate::workflow::yaml::project_name_from_workflow_path(path)
        else {
            return Ok(None);
        };
        let project = match self.projects.find_by_name(&project_name).await {
            Ok(Some(p)) => p,
            Ok(None) => {
                tracing::debug!(
                    project_name,
                    path,
                    "workflow delete references unknown project; skipping"
                );
                return Ok(None);
            }
            Err(e) => {
                return Err(UpsertError::Other(format!(
                    "project lookup failed for {project_name}: {e}"
                )))
            }
        };
        // Id-aware backstop to the projection trailer: only soft-delete when
        // the removed blob's embedded id matches the live workflow at this
        // (project, name) path. Unparseable content → `None` → skip (fail-safe).
        let removed_id = std::str::from_utf8(content)
            .ok()
            .and_then(|c| parse_workflow_yaml(c, path))
            .map(|p| p.workflow_id);
        Ok(Some((project.id, removed_id)))
    }
}

#[async_trait::async_trait]
impl LibraryImporter for WorkflowsImporter {
    fn matches(&self, path: &str) -> bool {
        if !path.ends_with(".yml") {
            return false;
        }
        let parts: Vec<&str> = path.split('/').collect();
        matches!(
            parts.as_slice(),
            ["runtime", "workflows", _] | ["runtime", "projects", _, "workflows", _]
        )
    }

    fn doc_type(&self) -> DruaDocType {
        DruaDocType::new("workflow")
    }

    async fn is_doc_live(&self, id: uuid::Uuid) -> Result<bool, UpsertError> {
        self.workflows
            .is_live(crate::primitives::WorkflowDefinitionId::from(id))
            .await
            .map_err(|e| UpsertError::Other(format!("workflow liveness check: {e}")))
    }

    async fn upsert_in_op(
        &self,
        op: &mut es_entity::DbOp<'_>,
        _old_file_hash: Option<GitFileHash>,
        _file_hash: GitFileHash,
        path: &str,
        content: &[u8],
    ) -> Result<Option<SearchableFields>, UpsertError> {
        let content_str = std::str::from_utf8(content)
            .map_err(|e| UpsertError::Parse(format!("non-utf8 workflow content: {e}")))?;
        let Some(parsed) = parse_workflow_yaml(content_str, path) else {
            return Ok(None);
        };

        let project_name = parsed
            .project_name
            .as_deref()
            .ok_or_else(|| UpsertError::Parse(format!("workflow at {path} requires a project")))?;

        let project = match self.projects.find_by_name(project_name).await {
            Ok(Some(p)) => p,
            Ok(None) => {
                tracing::warn!(
                    project_name,
                    path,
                    "workflow references unknown project; skipping"
                );
                return Ok(None);
            }
            Err(e) => {
                return Err(UpsertError::Other(format!(
                    "project lookup failed for {project_name}: {e}"
                )))
            }
        };

        // Always returns Ok(None): see SkillsImporter for the rationale
        // — the post_persist_hook (LibrarySyncHook) on the workflow
        // repo is the single source of truth for search+embed when
        // the entity changes; the importer is just the entity-persist
        // path.
        self.workflows
            .import_from_library(op, parsed, project.id)
            .await
            .map_err(|e| match e {
                WorkflowError::InvalidCronExpression(_)
                | WorkflowError::InvalidTimezone(_)
                | WorkflowError::InvalidCondition(_)
                | WorkflowError::InvalidSpaceWrites(_)
                | WorkflowError::InvalidTemplateRef(_)
                | WorkflowError::BuildEntity(_)
                | WorkflowError::InvalidDefinition(_)
                | WorkflowError::InvalidStep(_)
                | WorkflowError::DuplicateSandboxName(_)
                | WorkflowError::UndeclaredSandbox(_)
                | WorkflowError::DeletionPending(_) => UpsertError::InvalidContent(e.to_string()),
                _ => UpsertError::Other(format!("workflow upsert: {e}")),
            })?;

        Ok(None)
    }

    fn retry_failed_deletes(&self) -> bool {
        true
    }

    async fn prepare_delete(&self, path: &str, content: &[u8]) -> Result<(), UpsertError> {
        let Some((project_id, removed_id)) = self.resolve_delete_target(path, content).await?
        else {
            return Ok(());
        };
        self.workflows
            .prepare_delete_by_path(project_id, path, removed_id)
            .await
            .map_err(|e| UpsertError::Other(format!("workflow reverse-delete prepare: {e}")))
    }

    async fn delete_in_op(
        &self,
        op: &mut es_entity::DbOp<'_>,
        path: &str,
        content: &[u8],
    ) -> Result<Option<uuid::Uuid>, UpsertError> {
        let Some((project_id, removed_id)) = self.resolve_delete_target(path, content).await?
        else {
            return Ok(None);
        };
        let deleted = self
            .workflows
            .delete_by_path_in_op(op, project_id, path, removed_id)
            .await
            .map_err(|e| UpsertError::Other(format!("workflow reverse-delete: {e}")))?;
        Ok(deleted.map(uuid::Uuid::from))
    }
}
