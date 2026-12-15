use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use es_entity::context::{EventContext, WithEventContext};
use tracing::Instrument;

use crate::agent::session::message::{LastResponseStatus, StopReason, SUBMIT_OUTPUT_TOOL_NAME};
use crate::agent::{Agent, Agents};
use crate::auth::AuthSubject;
use crate::primitives::{
    AgentId, ChatOutputEvent, ProjectId, SandboxId, WorkflowDefinitionId, WorkflowRunId,
};
use crate::sandbox::{Sandbox, SandboxAgentMode, SandboxSpecs, SandboxState, Sandboxes};
use crate::skill::Skills;
use crate::toolset::ToolSets;

use super::abandon_run_draft;
use super::definition::{SpaceWritesMode, WorkflowSandboxDecl, WorkflowStepDef};
use super::entity::WorkflowDefinition;
use super::error::WorkflowError;
use super::repo::WorkflowDefinitionRepo;
use super::run::entity::SpaceWritesOutcome;
use super::run::{StepResult, WorkflowRun, WorkflowRunRepo, WorkflowRunState};
use super::template::{
    format_template_diagnostics, template_diagnostics, ConditionOutcome, TemplateContext,
};
use crate::changeset::ChangesetError;
use crate::primitives::ChangesetId;

/// Hard cap on the pre-flight per-sandbox readiness wait. Protects the
/// queue from a stuck infrastructure step.
const SANDBOX_READY_TIMEOUT: Duration = Duration::from_secs(180);

/// Default per-`ToolStep` dispatch timeout when the step doesn't
/// specify one. Same shape as the agent step's idle timeout default.
const DEFAULT_TOOL_STEP_TIMEOUT_SECS: u64 = 300;

/// Build the `steps` slice of the template context from the run's
/// recorded step results. Completed steps surface their structured
/// `output`; skipped / errored / pending steps surface as
/// `Value::Null`. Including the latter keeps CEL from raising
/// `NoSuchKey` when a downstream `${{ steps.<skipped>.outputs.X }}`
/// or `condition: steps.<skipped>.outputs.X` refers to a step that
/// didn't produce one — the access becomes `null.outputs.X` which
/// CEL coerces to `false` per the same quirk documented at
/// `template::TemplateContext::build_cel_context`. Net effect: the
/// "downstream null-coalesce" contract documented in memo
/// `019e06a1` falls out for free.
pub(super) fn collect_step_outputs(results: &[StepResult]) -> HashMap<String, serde_json::Value> {
    let mut out = HashMap::with_capacity(results.len());
    for r in results {
        match &r.output {
            Some(value) => {
                out.insert(r.name.clone(), value.clone());
            }
            None => {
                out.insert(r.name.clone(), serde_json::Value::Null);
            }
        }
    }
    out
}

fn first_text_content(result: &rmcp::model::CallToolResult) -> Option<String> {
    result.content.iter().find_map(|c| match &c.raw {
        rmcp::model::RawContent::Text(t) => Some(t.text.clone()),
        _ => None,
    })
}

fn short_run_id(run_id: WorkflowRunId) -> String {
    run_id.to_string().chars().take(8).collect()
}

fn short_changeset_id(id: ChangesetId) -> String {
    id.to_string().chars().take(8).collect()
}

fn type_label(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

pub struct Executor {
    runs: WorkflowRunRepo,
    definitions: WorkflowDefinitionRepo,
    agents: Arc<Agents>,
    skills: Arc<Skills>,
    sandboxes: Arc<Sandboxes>,
    /// Used by `ToolStep` dispatch; held here rather than passed per
    /// call so the agent-step path is unchanged.
    toolsets: Arc<ToolSets>,
    changesets: Option<Arc<crate::changeset::Changesets>>,
}

impl Executor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        runs: WorkflowRunRepo,
        definitions: WorkflowDefinitionRepo,
        agents: Arc<Agents>,
        skills: Arc<Skills>,
        sandboxes: Arc<Sandboxes>,
        toolsets: Arc<ToolSets>,
        changesets: Option<Arc<crate::changeset::Changesets>>,
    ) -> Self {
        Self {
            runs,
            definitions,
            agents,
            skills,
            sandboxes,
            toolsets,
            changesets,
        }
    }

    /// Resumable: idempotent mutations + skipping already-terminal steps
    /// make this safe to invoke repeatedly after a crash.
    /// `Ok(())` whenever a terminal state was recorded; `Err(_)` only on
    /// load/persist failure or cooperative cancellation
    /// ([`WorkflowError::Cancelled`]).
    ///
    /// `cancel` is polled between steps; when set, the run aborts cleanly
    /// without recording `step_errored` so the next attempt resumes the
    /// in-progress step. Callers that don't need cancellation pass a
    /// fresh `Arc<AtomicBool>` initialized to `false`.
    #[tracing::instrument(name = "core.workflow.execute_run", skip_all, fields(run_id = %run_id))]
    pub async fn run(
        &self,
        run_id: WorkflowRunId,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), WorkflowError> {
        let mut run = self.runs.find_by_id(run_id).await?;

        // Terminal on load (including an externally-issued `Cancelled`):
        // nothing left to do. A run cancelled mid-flight lands here on the
        // job's next attempt and completes cleanly, freeing the queue slot.
        if run.state.is_terminal() {
            return Ok(());
        }

        let project_id = run.project_id;
        let workflow_id = run.definition_id;
        let trigger_context = run.trigger_context.clone();
        let steps = run.steps_snapshot.clone();
        let run_context = serde_json::json!({
            "id": run_id.to_string(),
            "started_at": run.started_at().to_rfc3339(),
            "date": run.started_at().format("%Y-%m-%d").to_string(),
        });

        // Stamp every audit row recorded during this run so they can be
        // queried by the `workflow_run_id` column.
        crate::audit::Audit::record_project_id(project_id);
        crate::audit::Audit::record_workflow_id(workflow_id);
        crate::audit::Audit::record_workflow_run_id(run_id);

        // Re-read the latest declarations so a recently-edited workflow
        // sees its updated sandbox list on the next trigger.
        let definition = self.definitions.find_by_id(workflow_id).await?;
        if definition.deletion_pending {
            let err = WorkflowError::DeletionPending(workflow_id);
            let step_name = "<pre-flight>".to_string();
            if run.step_started(step_name.clone()).did_execute() {
                self.runs.update(&mut run).await?;
            }
            if run.step_errored(step_name, err.to_string()).did_execute() {
                self.runs.update(&mut run).await?;
            }
            if run.changeset.is_some() {
                self.finish_space_writes(
                    &mut run,
                    project_id,
                    workflow_id,
                    run_id,
                    &definition,
                    &trigger_context,
                    &run_context,
                )
                .await;
            }
            if run.run_completed().did_execute() {
                self.runs.update(&mut run).await?;
            }
            return Ok(());
        }
        let sandbox_decls = definition.sandboxes.clone();

        let space_writes_decl = definition.space_writes.clone();
        if space_writes_decl.opens_draft() && run.changeset.is_none() {
            let open_result = match &self.changesets {
                Some(changesets) => {
                    let executor_sub =
                        AuthSubject::workflow_executor(project_id, workflow_id, run_id);
                    let title = format!("{} run {}", definition.name, short_run_id(run_id));
                    changesets
                        .draft_for(&executor_sub, Some(title), None, None)
                        .await
                        .map_err(|e| e.to_string())
                }
                None => Err(
                    "workflow has space_writes.mode != read_only but this executor has no \
                     Changesets service configured"
                        .to_string(),
                ),
            };
            match open_result {
                Ok(cs) => {
                    if run
                        .changeset_opened(cs.id, space_writes_decl.on_failure)
                        .did_execute()
                    {
                        self.runs.update(&mut run).await?;
                    }
                }
                Err(err) => {
                    let step_name = "<pre-flight>".to_string();
                    if run.step_started(step_name.clone()).did_execute() {
                        self.runs.update(&mut run).await?;
                    }
                    if run
                        .step_errored(step_name, format!("space draft open failed: {err}"))
                        .did_execute()
                    {
                        self.runs.update(&mut run).await?;
                    }
                    if run.run_completed().did_execute() {
                        self.runs.update(&mut run).await?;
                    }
                    return Ok(());
                }
            }
        }

        // Pre-flight: bring all declared sandboxes to Ready. If this
        // fails the run terminates as Failed without running any step.
        // The synthetic `<pre-flight>` step keeps the diagnostic visible
        // in `runs` listings.
        let (sandbox_ids, preexisting_ids) = match self
            .ensure_sandboxes_ready(project_id, workflow_id, &sandbox_decls)
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                let step_name = "<pre-flight>".to_string();
                if run.step_started(step_name.clone()).did_execute() {
                    self.runs.update(&mut run).await?;
                }
                if run.step_errored(step_name, err.to_string()).did_execute() {
                    self.runs.update(&mut run).await?;
                }
                if run.changeset.is_some() {
                    self.finish_space_writes(
                        &mut run,
                        project_id,
                        workflow_id,
                        run_id,
                        &definition,
                        &trigger_context,
                        &run_context,
                    )
                    .await;
                }
                if run.run_completed().did_execute() {
                    self.runs.update(&mut run).await?;
                }
                self.suspend_workflow_sandboxes(project_id, workflow_id, &HashSet::new())
                    .await;
                return Ok(());
            }
        };

        // Preexisting sandboxes the workflow successfully attached to.
        // Drives the post-flight suspend decision: a Preexisting sandbox
        // is suspended at end-of-run only if (a) we attached at least
        // once during the run AND (b) no other agent (workflow or user)
        // is still attached at post-flight time.
        let mut borrowed_preexisting: HashSet<SandboxId> = HashSet::new();

        for step in &steps {
            let step_name = step.name().to_string();

            if run.step_already_terminal(&step_name) {
                continue;
            }

            if cancel.load(Ordering::Relaxed) {
                return Err(WorkflowError::Cancelled);
            }

            // Condition gate. Evaluated BEFORE `step_started`: a
            // skipped step never enters Running state — it's
            // terminally Skipped from the start. `evaluate_condition`
            // folds parse + execute into one call; create-time
            // validation guarantees the body compiles, so an `Err`
            // here is a CEL runtime error (type mismatch, etc.).
            if let Some(body) = step.condition() {
                let step_outputs = collect_step_outputs(&run.step_results);
                let ctx = TemplateContext {
                    trigger: &trigger_context,
                    steps: &step_outputs,
                    run: &run_context,
                };
                match ctx.evaluate_condition(body) {
                    Ok(ConditionOutcome::True) => {
                        // Fall through to step_started + execute_step.
                    }
                    Ok(ConditionOutcome::False) => {
                        if run.step_skipped(step_name, body.to_string()).did_execute() {
                            self.runs.update(&mut run).await?;
                        }
                        continue;
                    }
                    Ok(ConditionOutcome::NotBoolean(rendered)) => {
                        let err = WorkflowError::ConditionNotBoolean {
                            step: step_name.clone(),
                            body: body.to_string(),
                            value: rendered,
                        };
                        if run.step_errored(step_name, err.to_string()).did_execute() {
                            self.runs.update(&mut run).await?;
                        }
                        break;
                    }
                    Err(e) => {
                        let err =
                            WorkflowError::InvalidCondition(format!("step '{step_name}': {e}"));
                        if run.step_errored(step_name, err.to_string()).did_execute() {
                            self.runs.update(&mut run).await?;
                        }
                        break;
                    }
                }
            }

            if let WorkflowStepDef::Wait { provider, .. } = step {
                if run
                    .step_waiting(step_name.clone(), provider.clone())
                    .did_execute()
                {
                    self.runs.update(&mut run).await?;
                }
                self.suspend_workflow_sandboxes(project_id, workflow_id, &borrowed_preexisting)
                    .await;
                return Ok(());
            }

            if run.step_started(step_name.clone()).did_execute() {
                self.runs.update(&mut run).await?;
            }

            let step_outputs = collect_step_outputs(&run.step_results);
            let step_context = EventContext::current().data();
            let outcome = self
                .execute_step(
                    project_id,
                    workflow_id,
                    run_id,
                    step,
                    &trigger_context,
                    &step_outputs,
                    &run_context,
                    &sandbox_ids,
                    &preexisting_ids,
                    &mut borrowed_preexisting,
                    &definition,
                )
                .with_event_context(step_context)
                .instrument(tracing::info_span!("core.workflow.step", step = %step_name))
                .await;

            match outcome {
                Ok(output) => {
                    if run.step_completed(step_name, output).did_execute() {
                        self.runs.update(&mut run).await?;
                    }
                }
                Err(err) => {
                    if run.step_errored(step_name, err.to_string()).did_execute() {
                        self.runs.update(&mut run).await?;
                    }
                    break;
                }
            }
        }

        self.finish_space_writes(
            &mut run,
            project_id,
            workflow_id,
            run_id,
            &definition,
            &trigger_context,
            &run_context,
        )
        .await;

        if run.run_completed().did_execute() {
            self.runs.update(&mut run).await?;
        }

        // Post-flight: always runs (even when a step failed).
        // Best-effort. Workflow-scoped sandboxes always suspend; borrowed
        // preexisting sandboxes only suspend if uncontested.
        self.suspend_workflow_sandboxes(project_id, workflow_id, &borrowed_preexisting)
            .await;

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_space_writes(
        &self,
        run: &mut WorkflowRun,
        project_id: ProjectId,
        workflow_id: WorkflowDefinitionId,
        run_id: WorkflowRunId,
        definition: &WorkflowDefinition,
        trigger_context: &serde_json::Value,
        run_context: &serde_json::Value,
    ) {
        let Some(changesets) = &self.changesets else {
            return;
        };
        let cs = match changesets.open_draft_for_run(run_id).await {
            Ok(Some(cs)) => cs,
            Ok(None) => {
                if definition.space_writes.opens_draft() {
                    tracing::warn!(
                        run_id = %run_id,
                        "finish_space_writes: no run draft open to close (a human may have \
                         closed it already)"
                    );
                }
                return;
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    run_id = %run_id,
                    "finish_space_writes: draft lookup failed; leaving it as-is"
                );
                return;
            }
        };
        let id = cs.id;
        let sub = AuthSubject::workflow_executor(project_id, workflow_id, run_id);

        let cancelled_concurrently = matches!(
            self.runs.find_by_id(run_id).await,
            Ok(fresh) if fresh.state == WorkflowRunState::Cancelled
        );

        if cancelled_concurrently || !run.would_succeed() {
            abandon_run_draft(
                changesets,
                &sub,
                run,
                id,
                definition.space_writes.message.as_ref(),
                trigger_context,
                run_context,
            )
            .await;
            if let Err(e) = self.runs.update(run).await {
                tracing::warn!(
                    error = %e,
                    run_id = %run_id,
                    "finish_space_writes: failed to persist the run after abandoning its draft"
                );
            }
            return;
        }

        let decl = &definition.space_writes;
        let step_outputs = collect_step_outputs(&run.step_results);
        let ctx = TemplateContext {
            trigger: trigger_context,
            steps: &step_outputs,
            run: run_context,
        };
        let message = match decl.message.as_ref().map(|m| {
            let title = ctx.substitute_in_string(&m.title)?;
            let body = m
                .body
                .as_ref()
                .map(|b| ctx.substitute_in_string(b))
                .transpose()?;
            Ok::<_, super::template::TemplateError>((title, body))
        }) {
            None => None,
            Some(Ok(pair)) => Some(pair),
            Some(Err(e)) => {
                self.fail_space_writes(run, id, decl.mode, format!("space_writes.message: {e}"))
                    .await;
                return;
            }
        };
        let (title, body) = match message {
            Some((t, b)) => (Some(t), b),
            None => (None, None),
        };

        let action_result: Result<SpaceWritesOutcome, ChangesetError> = match decl.mode {
            SpaceWritesMode::Merge => changesets
                .apply(&sub, id, title, body)
                .await
                .map(|(_, merge_oid)| SpaceWritesOutcome::Merged { merge_oid }),
            SpaceWritesMode::OpenPr => changesets
                .submit(
                    &sub,
                    id,
                    title.unwrap_or_default(),
                    body.unwrap_or_default(),
                )
                .await
                .map(|cs| SpaceWritesOutcome::PrOpened {
                    pr_number: cs.pr_number.unwrap_or_default(),
                    pr_url: cs.pr_url.unwrap_or_default(),
                }),
            SpaceWritesMode::ReadOnly => return,
        };

        match action_result {
            Ok(outcome) => {
                if run.changeset_closed(id, Some(outcome)).did_execute() {
                    if let Err(e) = self.runs.update(run).await {
                        tracing::warn!(
                            error = %e,
                            changeset_id = %id,
                            run_id = %run_id,
                            "finish_space_writes: failed to record changeset_closed on the run \
                             (best effort; the exit action itself already landed)"
                        );
                    }
                }
            }
            Err(ChangesetError::Empty { .. }) => {
                match changesets
                    .discard(&sub, id, Some("no space writes".to_string()))
                    .await
                {
                    Ok(_) => {
                        if run
                            .changeset_closed(
                                id,
                                Some(SpaceWritesOutcome::Discarded {
                                    reason: "no space writes".to_string(),
                                }),
                            )
                            .did_execute()
                        {
                            if let Err(e) = self.runs.update(run).await {
                                tracing::warn!(error = %e, changeset_id = %id, run_id = %run_id, "finish_space_writes: failed to record the empty-draft discard");
                            }
                        }
                        tracing::info!(changeset_id = %id, run_id = %run_id, "finish_space_writes: discarded an empty run draft");
                    }
                    Err(e) => {
                        self.fail_space_writes(run, id, decl.mode, e.to_string())
                            .await;
                    }
                }
            }
            Err(e) => {
                self.fail_space_writes(run, id, decl.mode, e.to_string())
                    .await;
            }
        }
    }

    async fn fail_space_writes(
        &self,
        run: &mut WorkflowRun,
        id: ChangesetId,
        mode: SpaceWritesMode,
        reason: String,
    ) {
        let (verb, cmd) = match mode {
            SpaceWritesMode::Merge => ("merge", "merge-draft"),
            SpaceWritesMode::OpenPr => ("open-pr", "open-pr"),
            SpaceWritesMode::ReadOnly => ("space-writes", "discard-draft"),
        };
        let step_name = "<space-writes>".to_string();
        let msg = format!(
            "{verb} failed: {reason}; draft {} is kept open — finish it with \
             `drua_admin_spaces {cmd}` or `discard-draft`",
            short_changeset_id(id)
        );
        if run.step_started(step_name.clone()).did_execute() {
            let _ = self.runs.update(run).await;
        }
        if run.step_errored(step_name, msg).did_execute() {
            let _ = self.runs.update(run).await;
        }
    }

    /// For each declared sandbox: find or create scoped to the workflow,
    /// restart if Suspended, then wait until Ready. Returns a name → id
    /// map plus the set of Preexisting sandbox ids (used by post-flight
    /// to apply the borrowed-and-uncontested suspend rule).
    async fn ensure_sandboxes_ready(
        &self,
        project_id: ProjectId,
        workflow_id: WorkflowDefinitionId,
        decls: &[WorkflowSandboxDecl],
    ) -> Result<(HashMap<String, SandboxId>, HashSet<SandboxId>), WorkflowError> {
        // The run may have been queued before a deletion claimed its workflow.
        let mut op = self.runs.begin_op().await?;
        self.definitions
            .lock_for_run_in_op(&mut op, workflow_id)
            .await?;
        op.commit().await?;

        let mut ids: HashMap<String, SandboxId> = HashMap::with_capacity(decls.len());
        let mut preexisting_ids: HashSet<SandboxId> = HashSet::new();
        for decl in decls {
            let (decl_name, sandbox) = match decl {
                // Reference an already-existing sandbox in the project
                // by its (unique) name. Auto-restart if Suspended or
                // Errored — borrowed sandboxes share the workflow-scoped
                // wake-up lifecycle: the user might have suspended it
                // explicitly or via a prior workflow's post-flight, and
                // the next trigger should bring it back to Ready.
                WorkflowSandboxDecl::Preexisting { name } => {
                    let sb = self
                        .sandboxes
                        .find_by_name_in_project_unchecked(project_id, name)
                        .await
                        .map_err(|e| {
                            WorkflowError::SandboxNotFound(format!(
                                "preexisting sandbox '{name}': {e}"
                            ))
                        })?;
                    let sb = self.restart_if_dormant(sb, name, None).await?;
                    (name, sb)
                }
                // Workflow-scoped sandbox: find / create / restart.
                WorkflowSandboxDecl::Provisioned { name, mode, specs } => {
                    let existing = self
                        .sandboxes
                        .find_for_workflow(project_id, workflow_id, name)
                        .await?;

                    let sandbox = match existing {
                        None => {
                            let specs = specs.clone().unwrap_or_else(|| SandboxSpecs {
                                cpu: "500m".to_string(),
                                memory: "512Mi".to_string(),
                                disk_size: "10Gi".to_string(),
                            });
                            let mut op = self.sandboxes.begin_op().await?;
                            self.definitions
                                .lock_for_run_in_op(&mut op, workflow_id)
                                .await?;
                            let sandbox = self
                                .sandboxes
                                .create_for_workflow_in_op(
                                    &mut op,
                                    project_id,
                                    workflow_id,
                                    name.clone(),
                                    specs,
                                    mode.clone(),
                                )
                                .await?;
                            op.commit().await?;
                            self.sandboxes.spawn_sandbox_creation(sandbox.id);
                            sandbox
                        }
                        Some(sb) => self.restart_if_dormant(sb, name, Some(workflow_id)).await?,
                    };
                    (name, sandbox)
                }
            };

            self.sandboxes
                .wait_until_ready(sandbox.id, SANDBOX_READY_TIMEOUT)
                .await
                .map_err(|e| WorkflowError::SandboxNotReady {
                    name: decl_name.clone(),
                    state: e.to_string(),
                })?;
            if matches!(decl, WorkflowSandboxDecl::Preexisting { .. }) {
                preexisting_ids.insert(sandbox.id);
            }
            ids.insert(decl_name.clone(), sandbox.id);
        }
        Ok((ids, preexisting_ids))
    }

    /// Wakes a Suspended or Errored sandbox so the workflow can attach.
    /// Errored is logged at warn so the prior failure stays visible in
    /// observability.
    async fn restart_if_dormant(
        &self,
        sandbox: Sandbox,
        decl_name: &str,
        owned_workflow_id: Option<WorkflowDefinitionId>,
    ) -> Result<Sandbox, WorkflowError> {
        if !matches!(
            sandbox.state,
            SandboxState::Suspended | SandboxState::Errored
        ) {
            return Ok(sandbox);
        }
        if sandbox.state == SandboxState::Errored {
            tracing::warn!(
                sandbox_id = %sandbox.id,
                sandbox_name = %decl_name,
                last_error = ?sandbox.last_error,
                "pre-flight: restarting sandbox in Errored state",
            );
        }
        if let Some(workflow_id) = owned_workflow_id {
            let mut op = self.sandboxes.begin_op().await?;
            self.definitions
                .lock_for_run_in_op(&mut op, workflow_id)
                .await?;
            let restarted = self.sandboxes.restart_in_op(&mut op, sandbox.id).await?;
            op.commit().await?;
            self.sandboxes.spawn_sandbox_creation(restarted.id);
            return Ok(restarted);
        }
        Ok(self.sandboxes.restart_for_workflow(sandbox.id).await?)
    }

    async fn suspend_workflow_sandboxes(
        &self,
        project_id: ProjectId,
        workflow_id: WorkflowDefinitionId,
        borrowed_preexisting: &HashSet<SandboxId>,
    ) {
        let definition = match self.definitions.find_by_id(workflow_id).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "post-flight: failed to load definition; skipping suspend");
                return;
            }
        };
        let mut op = match self.sandboxes.begin_op().await {
            Ok(op) => op,
            Err(e) => {
                tracing::warn!(error = %e, "post-flight: begin_op failed; skipping suspend");
                return;
            }
        };
        for decl in &definition.sandboxes {
            let (name, sandbox) = match decl {
                // Workflow-private; always suspend.
                WorkflowSandboxDecl::Provisioned { name, .. } => {
                    match self
                        .sandboxes
                        .find_for_workflow(project_id, workflow_id, name)
                        .await
                    {
                        Ok(Some(sb)) => (name, sb),
                        Ok(None) => continue,
                        Err(e) => {
                            tracing::warn!(error = %e, sandbox = %name, "post-flight: lookup failed");
                            continue;
                        }
                    }
                }
                // Borrowed-and-uncontested: suspend iff (a) the workflow
                // attached to this sandbox at least once during the run
                // AND (b) no other agent (workflow or user) is currently
                // attached. Whichever run is the last one out flips it
                // to Suspended.
                WorkflowSandboxDecl::Preexisting { name } => {
                    let sb = match self
                        .sandboxes
                        .find_by_name_in_project_unchecked(project_id, name)
                        .await
                    {
                        Ok(sb) => sb,
                        Err(e) => {
                            tracing::warn!(error = %e, sandbox = %name, "post-flight: lookup failed");
                            continue;
                        }
                    };
                    if !borrowed_preexisting.contains(&sb.id) {
                        continue;
                    }
                    if !sb.attached_agents.is_empty() {
                        tracing::info!(
                            sandbox_id = %sb.id,
                            sandbox = %name,
                            still_attached = sb.attached_agents.len(),
                            "post-flight: deferring suspend; other agents still attached",
                        );
                        continue;
                    }
                    (name, sb)
                }
            };
            if sandbox.state == SandboxState::Suspended {
                continue;
            }
            if let Err(e) = self.sandboxes.suspend_in_op(&mut op, sandbox.id).await {
                tracing::warn!(
                    error = %e,
                    sandbox_id = %sandbox.id,
                    sandbox = %name,
                    "post-flight: suspend failed",
                );
            }
        }
        if let Err(e) = op.commit().await {
            tracing::warn!(error = %e, "post-flight: suspend commit failed");
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_step(
        &self,
        project_id: ProjectId,
        workflow_id: WorkflowDefinitionId,
        run_id: WorkflowRunId,
        step: &WorkflowStepDef,
        trigger_context: &serde_json::Value,
        step_outputs: &HashMap<String, serde_json::Value>,
        run_context: &serde_json::Value,
        sandbox_ids: &HashMap<String, SandboxId>,
        preexisting_ids: &HashSet<SandboxId>,
        borrowed_preexisting: &mut HashSet<SandboxId>,
        definition: &super::entity::WorkflowDefinition,
    ) -> Result<serde_json::Value, WorkflowError> {
        // Recorded here rather than by the caller: this call runs inside
        // the `.with_event_context(step_context)` scope the caller wraps
        // this future in, which is what makes the write actually persist
        // in the ambient `EventContext` for everything downstream (tool
        // calls included) to see. A bare call on the caller's own
        // unwrapped context is thrown away the instant it returns.
        crate::audit::Audit::record_workflow_step(step.name());
        match step {
            WorkflowStepDef::AgentStep {
                name,
                skill,
                sandbox,
                sandbox_mode,
                timeout_seconds,
                output_schema,
                ..
            } => {
                let attach_sandbox = match sandbox.as_deref() {
                    Some(sandbox_name) => {
                        let id = sandbox_ids.get(sandbox_name).copied().ok_or_else(|| {
                            WorkflowError::UndeclaredSandbox(sandbox_name.to_string())
                        })?;
                        Some((id, sandbox_mode.unwrap_or(SandboxAgentMode::Write)))
                    }
                    None => None,
                };

                let sandbox_id = attach_sandbox.map(|(id, _)| id);

                // Two-pass interpolation, ORDER MATTERS for security:
                //
                //   1. Resolve `${{ trigger.X }}` / `${{ steps.<n>.outputs.Y }}`
                //      against the raw skill body. The skill author's
                //      template references resolve here.
                //   2. Then splice in the JSON-serialised trigger payload as
                //      OPAQUE text. A literal `${{ … }}` in user-controlled
                //      payload content (a commit message, a webhook field, …)
                //      survives this expansion but is no longer re-evaluated,
                //      so an attacker cannot leak prior step outputs into the
                //      prompt by smuggling templates through the trigger.
                // The append-vs-interpolate split avoids exposing the body
                // to bare `$N` substitution unless the skill opts in.
                let raw_body: String = self
                    .skills
                    .find_by_name(skill, Some(project_id), sandbox_id)
                    .await
                    .map_err(|e| WorkflowError::Skill(e.to_string()))?
                    .ok_or_else(|| WorkflowError::SkillNotFound(skill.clone()))?
                    .into();
                let template_ctx = TemplateContext {
                    trigger: trigger_context,
                    steps: step_outputs,
                    run: run_context,
                };
                let templated_body = template_ctx
                    .substitute_in_string(&raw_body)
                    .map_err(|e| WorkflowError::Skill(e.to_string()))?;
                let pretty = serde_json::to_string_pretty(trigger_context)
                    .unwrap_or_else(|_| trigger_context.to_string());
                let run_pretty = serde_json::to_string_pretty(run_context)
                    .unwrap_or_else(|_| run_context.to_string());
                let run_context_block = format!("\n\nRUN_CONTEXT:\n```json\n{run_pretty}\n```");
                let prompt = if templated_body.contains("$ARGUMENTS") {
                    format!(
                        "{}{run_context_block}",
                        crate::skill::SkillBody::new(templated_body).interpolate(Some(&pretty))
                    )
                } else {
                    format!(
                        "{templated_body}\n\nTRIGGER_CONTEXT:\n```json\n{pretty}\n```{run_context_block}"
                    )
                };

                let agent_name = format!("workflow-{}-{name}", run_id.short());
                let mut op = self.agents.begin_op().await?;

                let existing = self
                    .agents
                    .find_for_workflow_step_in_op(&mut op, run_id, &agent_name)
                    .await?;

                let (agent, detached_agents) = if let Some(agent) = existing {
                    (agent, Vec::new())
                } else {
                    let detached_agents = match attach_sandbox {
                        Some((sandbox_id, mode)) => {
                            self.agents
                                .detach_conflicting_writer_in_op(
                                    &mut op,
                                    sandbox_id,
                                    mode,
                                    Some(workflow_id),
                                )
                                .await?
                        }
                        None => Vec::new(),
                    };
                    let chain_override = definition.resolve_step_chain(step);
                    let compaction_override = definition.resolve_step_compaction(step);
                    let agent = self
                        .agents
                        .create_for_workflow_run_in_op(
                            &mut op,
                            project_id,
                            workflow_id,
                            run_id,
                            &agent_name,
                            attach_sandbox,
                            chain_override,
                            compaction_override,
                            output_schema.as_ref().clone(),
                            definition.space_writes.mode,
                        )
                        .await?;
                    (agent, detached_agents)
                };
                op.commit().await?;

                if let Some((sandbox_id, _)) = attach_sandbox {
                    if preexisting_ids.contains(&sandbox_id) {
                        borrowed_preexisting.insert(sandbox_id);
                    }
                }

                for prior in detached_agents {
                    self.agents.invalidate_agent_cache(prior);
                }

                // Reset the workspace repo so leftover state from a prior
                // workflow run (stale `bot/*` branches, dirty checkout)
                // doesn't leak into this agent's view of HEAD. Runs after
                // `notify_sandbox_attach` (which fired in
                // `create_for_workflow_run_in_op` above) so the freshly
                // refreshed token is available for `git fetch`. Best-effort.
                if let Some((sandbox_id, _)) = attach_sandbox {
                    self.sandboxes.reset_for_workflow_step(sandbox_id).await;
                }

                let result = self
                    .run_agent_until_submit_output(&agent, prompt, name, *timeout_seconds)
                    .await;

                // Detach the sandbox unconditionally so the next step can
                // attach (Write mode is single-writer). Best-effort; the
                // step-level result still propagates.
                if let Some((sandbox_id, _)) = attach_sandbox {
                    self.detach_step_sandbox(sandbox_id, agent.id).await;
                }

                result
            }
            WorkflowStepDef::ScriptStep {
                name,
                script,
                entry,
                args,
                timeout_seconds,
                max_tool_calls,
                output_schema,
                ..
            } => {
                let mut run_context = run_context.clone();
                run_context["step"] = serde_json::json!(name);
                let args = TemplateContext {
                    trigger: trigger_context,
                    steps: step_outputs,
                    run: &run_context,
                }
                .substitute(args)
                .map_err(|e| WorkflowError::StepErrored {
                    step: name.clone(),
                    reason: e.to_string(),
                })?;
                let source = script_step_source(
                    script,
                    entry.as_deref().unwrap_or("run"),
                    &args,
                    &run_context,
                );
                // `timeout_seconds` unset falls back to the same
                // `DEFAULT_TOOL_STEP_TIMEOUT_SECS` a `tool_step` uses;
                // `for_script` clamps whatever we pass to the configured
                // `script_step` ceiling, so no separate clamp is needed
                // here.
                let timeout_ms = timeout_seconds
                    .unwrap_or(DEFAULT_TOOL_STEP_TIMEOUT_SECS)
                    .saturating_mul(1000);
                let subject = AuthSubject::workflow_script(project_id, workflow_id, run_id);
                let dispatch_started = Instant::now();
                let dispatch_result = dispatch_step(
                    name,
                    "compose",
                    None,
                    self.toolsets.call_compose_for_workflow(
                        &subject,
                        source,
                        *max_tool_calls,
                        Some(timeout_ms),
                    ),
                    "",
                    true,
                )
                .await;
                let envelope = match dispatch_result {
                    Ok(envelope) => envelope,
                    Err(err) => {
                        tracing::warn!(
                            %run_id,
                            step = %name,
                            script = %script,
                            entry = %entry.as_deref().unwrap_or("run"),
                            elapsed_ms = dispatch_started.elapsed().as_millis() as u64,
                            error = %err,
                            "script_step: compose call failed"
                        );
                        return Err(err);
                    }
                };
                let output =
                    envelope
                        .get("result")
                        .cloned()
                        .ok_or_else(|| WorkflowError::StepErrored {
                            step: name.clone(),
                            reason: "compose returned no result".into(),
                        })?;
                output_schema
                    .validate(&output)
                    .map_err(|e| WorkflowError::StepErrored {
                        step: name.clone(),
                        reason: e.to_string(),
                    })?;
                Ok(output)
            }
            WorkflowStepDef::Decide {
                name,
                state,
                questions,
                model,
                min_confidence,
                timeout_seconds,
                ..
            } => {
                self.execute_decide_step(
                    project_id,
                    workflow_id,
                    run_id,
                    name,
                    state,
                    questions,
                    model.as_deref(),
                    *min_confidence,
                    *timeout_seconds,
                    trigger_context,
                    step_outputs,
                    run_context,
                )
                .await
            }
            WorkflowStepDef::ToolStep {
                name,
                tool,
                params,
                timeout_seconds,
                ..
            } => {
                self.execute_tool_step(
                    project_id,
                    workflow_id,
                    run_id,
                    name,
                    tool,
                    params,
                    *timeout_seconds,
                    trigger_context,
                    step_outputs,
                    run_context,
                )
                .await
            }
            // Wait steps are handled in the main loop before reaching
            // execute_step; this arm should be unreachable.
            WorkflowStepDef::Wait { name, .. } => Err(WorkflowError::StepErrored {
                step: name.clone(),
                reason: "wait step reached execute_step unexpectedly".into(),
            }),
        }
    }

    /// A turn that closes on `max_tokens` without a tool call is
    /// continued (not treated as a finished reply) up to the session
    /// breaker's `consecutive_max_tokens` threshold — the breaker
    /// itself advances the chain to a fallback (or fails the turn)
    /// once that threshold is hit, so this loop only has to keep the
    /// conversation going long enough for that to happen. A turn that
    /// closes empty — a tool-less `Stop`, or an incomplete stream
    /// recorded as `Error` (D1/D2; a `Thinking`-only turn counts as
    /// empty too) — is continued the same way, up to the breaker's own
    /// `consecutive_empty_turns` *consecutive* empty turns on the
    /// session's own count (D6): a real tool call in between resets the
    /// streak, so a run that alternates empty turns with progress never
    /// exhausts this budget on that alone. `MAX_EMPTY_TURN_CONTINUATIONS`
    /// bounds the total cost regardless. Reaching that same
    /// `consecutive_empty_turns` threshold also trips the session
    /// breaker, which advances the model chain when a fallback exists
    /// (D7) — this loop resets its own counters on that and simply keeps
    /// going. Once the agent finishes a turn without
    /// calling `submit_output` for any OTHER reason (a plain text
    /// reply, or an empty turn past its budget), retry once with
    /// `tool_choice` forced to the synthetic tool. After a second miss
    /// the step fails.
    async fn run_agent_until_submit_output(
        &self,
        agent: &Agent,
        prompt: String,
        step_name: &str,
        timeout_seconds: Option<u64>,
    ) -> Result<serde_json::Value, WorkflowError> {
        const MAX_TOKENS_CONTINUATION: &str =
            "Your previous turn hit the output token limit before making a tool call. \
             Continue from where you were: make the next tool call now. Do not restate \
             your plan or summarise what you have read.";
        const EMPTY_STOP_CONTINUATION: &str =
            "Your previous turn ended without any text or tool call. Continue from where \
             you were: make the next tool call now.";
        // Bounds the total cost of empty-turn continuations across a
        // step regardless of how the streak resets, replacing #515's flat
        // `MAX_EMPTY_STOP_CONTINUATIONS` counter (D6).
        const MAX_EMPTY_TURN_CONTINUATIONS: usize = 6;

        let breaker_config = self.agents.breaker_config(agent.id).await?;
        let limit = breaker_config.consecutive_max_tokens.max(1);
        // Read, not hardcoded: this must be the same threshold the
        // session breaker trips on (D6), or a `consecutive_empty_turns`
        // configured above the executor's own ceiling would force-nudge
        // before the breaker ever gets a chance to advance the chain.
        let empty_limit = breaker_config.consecutive_empty_turns.max(1);
        let mut next_prompt = Some(prompt);
        let mut continuations = 0usize;
        let mut empty_continuations = 0usize;
        loop {
            if let Some(value) = self
                .stream_agent_response(agent, next_prompt.take(), None, step_name, timeout_seconds)
                .await?
            {
                return Ok(value);
            }
            // The breaker's own per-thread counter resets when it advances
            // the chain (a fresh thread starts). Mirror that here: a flat
            // `continuations` counter that never reset would let the
            // primary's max_tokens streak exhaust the fallback's budget
            // before the fallback gets a single turn. `empty_continuations`
            // is a separate budget (D3) but the same reasoning applies to
            // it — reset both together, or a fallback whose first turn is
            // an empty turn would inherit whatever the primary had already
            // spent, sometimes leaving it none at all.
            if self.agents.chain_just_advanced(agent.id).await? {
                continuations = 0;
                empty_continuations = 0;
            }
            match self.agents.last_response_status(agent.id).await? {
                Some(LastResponseStatus {
                    stop_reason: StopReason::Length,
                    ..
                }) if continuations < limit => {
                    continuations += 1;
                    tracing::warn!(
                        step = step_name,
                        agent_id = %agent.id,
                        continuations,
                        "workflow step: turn hit max_tokens without submit_output; continuing"
                    );
                    next_prompt = Some(MAX_TOKENS_CONTINUATION.to_string());
                }
                Some(LastResponseStatus {
                    stop_reason: StopReason::Stop | StopReason::Error,
                    is_empty: true,
                    trailing_empty,
                }) if trailing_empty <= empty_limit
                    && empty_continuations < MAX_EMPTY_TURN_CONTINUATIONS =>
                {
                    empty_continuations += 1;
                    tracing::warn!(
                        step = step_name,
                        agent_id = %agent.id,
                        empty_continuations,
                        trailing_empty,
                        "workflow step: turn ended empty without submit_output; continuing"
                    );
                    next_prompt = Some(EMPTY_STOP_CONTINUATION.to_string());
                }
                _ => break,
            }
        }

        // Forced retry: the agent ended its turn without calling
        // `submit_output`. Nudge it with a fresh user message and
        // `tool_choice: Tool { submit_output }` so the next assistant
        // turn is constrained to the synthetic tool.
        let nudge = "Investigation complete — call `submit_output` now to record the structured \
             result for this step.";
        if let Some(value) = self
            .stream_agent_response(
                agent,
                Some(nudge.to_string()),
                Some(llm::prompt::ToolChoice::Tool {
                    name: SUBMIT_OUTPUT_TOOL_NAME.to_string(),
                }),
                step_name,
                timeout_seconds,
            )
            .await?
        {
            return Ok(value);
        }

        Err(WorkflowError::StepErrored {
            step: step_name.to_string(),
            reason: "agent did not call submit_output after one forced retry".to_string(),
        })
    }

    /// Drives one send/resume turn to completion. Returns the
    /// structured output if the session reached `Done` via a
    /// `submit_output` call (read from the persisted session event).
    /// `None` means the turn closed without `submit_output` — the
    /// caller decides whether to retry.
    async fn stream_agent_response(
        &self,
        agent: &Agent,
        user_prompt: Option<String>,
        tool_choice: Option<llm::prompt::ToolChoice>,
        step_name: &str,
        timeout_seconds: Option<u64>,
    ) -> Result<Option<serde_json::Value>, WorkflowError> {
        let agent_subject = agent.auth_subject();
        // Resume an in-flight prompt if a prior attempt was killed between
        // `PromptSent` and `AssistantResponseReceived`. Otherwise emit the
        // step's prompt as a fresh user input. `pending_prompt` returns
        // `None` whenever the last response-related event is
        // `AssistantResponseReceived` (success or recorded error), so a
        // closed turn flows through to `send_message` as expected.
        let mut rx = match self
            .agents
            .resume_message(agent_subject.clone(), agent.id)
            .await?
        {
            Some(rx) => rx,
            None => match user_prompt {
                Some(prompt) => {
                    self.agents
                        .send_message_with_choice(agent_subject, agent.id, prompt, tool_choice)
                        .await?
                }
                None => return Ok(None),
            },
        };

        // Idle timeout: resets on every streamed event so a busy agent
        // can run indefinitely. Trips only when nothing arrives for the
        // configured window.
        let idle_timeout = timeout_seconds
            .map(Duration::from_secs)
            .unwrap_or_else(|| Duration::from_secs(300));

        loop {
            let event = match tokio::time::timeout(idle_timeout, rx.recv()).await {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(_) => {
                    return Err(WorkflowError::StepErrored {
                        step: step_name.to_string(),
                        reason: format!("idle for {}s", idle_timeout.as_secs()),
                    });
                }
            };
            match event {
                ChatOutputEvent::AssistantDone { .. } => break,
                ChatOutputEvent::Error { message } => {
                    return Err(WorkflowError::StepErrored {
                        step: step_name.to_string(),
                        reason: message,
                    });
                }
                _ => {}
            }
        }

        // The session is the source of truth: `add_tool_results`
        // pushed `OutputSubmitted` and returned `Done` when the agent
        // called `submit_output`, which broke the agent loop and
        // emitted `AssistantDone`. Read it back here.
        Ok(self.agents.submitted_output(agent.id).await?)
    }

    /// Dispatch a single top-level MCP tool with `${{ … }}`-substituted
    /// params. Mints an `AuthSubject::WorkflowExecutor` carrying the
    /// workflow's project authority. The called tool MUST declare
    /// `output_schema()` (Q9-c, memo `019e01a4`); the resulting
    /// `structured_content` is what flows into `StepResult.output`.
    /// Tool errors (`is_error: true` or absent structured content)
    /// fail the step.
    #[allow(clippy::too_many_arguments)]
    async fn execute_tool_step(
        &self,
        project_id: ProjectId,
        workflow_id: WorkflowDefinitionId,
        run_id: WorkflowRunId,
        step_name: &str,
        tool_name: &str,
        params: &serde_json::Value,
        timeout_seconds: Option<u64>,
        trigger_context: &serde_json::Value,
        step_outputs: &HashMap<String, serde_json::Value>,
        run_context: &serde_json::Value,
    ) -> Result<serde_json::Value, WorkflowError> {
        // Workflow contract is enforced by `find_for_workflow`
        // (registered + composable + declares output_schema). The
        // same check runs at workflow-create / update time in
        // `Workflows::validate_steps`, so this branch is defensive
        // — top-level tool registration is build-time only.
        self.toolsets
            .find_for_workflow(tool_name)
            .map_err(|e| WorkflowError::ToolNotFound(format!("tool_step '{step_name}': {e}")))?;

        let template_ctx = TemplateContext {
            trigger: trigger_context,
            steps: step_outputs,
            run: run_context,
        };
        let resolved_params = template_ctx
            .substitute(params)
            .map_err(|e| WorkflowError::InvalidTemplateRef(e.to_string()))?;
        // Walk the params/resolved trees once up front so the
        // happy path drops `resolved_params` cleanly into the
        // dispatch arguments below; the rejection paths share the
        // same `diagnostics` slice and only pay the formatting
        // cost when they fire.
        let diagnostics = template_diagnostics(params, &resolved_params);
        let diagnose = || format_template_diagnostics(&diagnostics);

        // Top-level tools accept `Option<JsonObject>`. Coerce non-objects
        // to an empty object — the tool's input schema rejects the
        // missing-field case with a clear error if it cared.
        let arguments = match resolved_params {
            serde_json::Value::Object(map) => Some(map),
            serde_json::Value::Null => None,
            other => {
                return Err(WorkflowError::InvalidStep(format!(
                    "tool_step '{step_name}': resolved params must be a JSON object, got {}",
                    type_label(&other)
                )));
            }
        };

        let subject = AuthSubject::workflow_executor(project_id, workflow_id, run_id);
        let timeout =
            Duration::from_secs(timeout_seconds.unwrap_or(DEFAULT_TOOL_STEP_TIMEOUT_SECS));

        let call = self
            .toolsets
            .call_top_level_tool(&subject, tool_name, arguments);
        dispatch_step(
            step_name,
            tool_name,
            Some(timeout),
            call,
            &diagnose(),
            false,
        )
        .await
    }

    /// Dispatches to the `decide` top-level tool and annotates the
    /// result with confidence gating (§2.2 of the handoff) for
    /// downstream `condition:` expressions. Shares `find_for_workflow` /
    /// `dispatch_step` with `execute_tool_step`; unlike a `tool_step`
    /// there's no `output_schema` to validate against — the shape is
    /// fixed by the tool.
    #[allow(clippy::too_many_arguments)]
    async fn execute_decide_step(
        &self,
        project_id: ProjectId,
        workflow_id: WorkflowDefinitionId,
        run_id: WorkflowRunId,
        step_name: &str,
        state: &serde_json::Value,
        questions: &std::collections::BTreeMap<String, decision_client::Question>,
        model: Option<&str>,
        min_confidence: Option<f64>,
        timeout_seconds: Option<u64>,
        trigger_context: &serde_json::Value,
        step_outputs: &HashMap<String, serde_json::Value>,
        run_context: &serde_json::Value,
    ) -> Result<serde_json::Value, WorkflowError> {
        // Defensive: `Workflows::validate_steps` already checked this at
        // create/update time.
        self.toolsets
            .find_for_workflow("decide")
            .map_err(|e| WorkflowError::ToolNotFound(format!("decide step '{step_name}': {e}")))?;

        let template_ctx = TemplateContext {
            trigger: trigger_context,
            steps: step_outputs,
            run: run_context,
        };
        let step_error = |e: super::template::TemplateError| WorkflowError::StepErrored {
            step: step_name.to_string(),
            reason: e.to_string(),
        };
        let state = template_ctx.substitute(state).map_err(step_error)?;
        let questions_value =
            serde_json::to_value(questions).map_err(|e| WorkflowError::StepErrored {
                step: step_name.to_string(),
                reason: format!("questions serialize: {e}"),
            })?;
        let questions_value = template_ctx
            .substitute(&questions_value)
            .map_err(step_error)?;

        let mut arguments = serde_json::Map::new();
        arguments.insert("state".to_string(), state);
        arguments.insert("questions".to_string(), questions_value);
        if let Some(model) = model {
            arguments.insert(
                "model".to_string(),
                serde_json::Value::String(model.to_string()),
            );
        }

        let subject = AuthSubject::workflow_executor(project_id, workflow_id, run_id);
        let timeout =
            Duration::from_secs(timeout_seconds.unwrap_or(DEFAULT_TOOL_STEP_TIMEOUT_SECS));
        let dispatch_started = Instant::now();

        let call = self
            .toolsets
            .call_top_level_tool(&subject, "decide", Some(arguments));
        let envelope =
            match dispatch_step(step_name, "decide", Some(timeout), call, "", false).await {
                Ok(envelope) => envelope,
                Err(err) => {
                    tracing::warn!(
                        %run_id,
                        step = %step_name,
                        question_count = questions.len(),
                        elapsed_ms = dispatch_started.elapsed().as_millis() as u64,
                        error = %err,
                        "decide_step: dispatch failed"
                    );
                    return Err(err);
                }
            };

        let mut output =
            envelope
                .get("result")
                .cloned()
                .ok_or_else(|| WorkflowError::StepErrored {
                    step: step_name.to_string(),
                    reason: "decide returned no result".into(),
                })?;

        annotate_confidence(&mut output, min_confidence.unwrap_or(0.0)).map_err(|reason| {
            WorkflowError::StepErrored {
                step: step_name.to_string(),
                reason,
            }
        })?;

        Ok(output)
    }

    async fn detach_step_sandbox(&self, sandbox_id: SandboxId, agent_id: AgentId) {
        let mut op = match self.sandboxes.begin_op().await {
            Ok(op) => op,
            Err(e) => {
                tracing::warn!(error = %e, "step cleanup: begin_op failed; sandbox left attached");
                return;
            }
        };
        if let Err(e) = self
            .sandboxes
            .detach_from_agent_in_op(&mut op, sandbox_id, agent_id)
            .await
        {
            tracing::warn!(error = %e, %sandbox_id, %agent_id, "step cleanup: detach failed");
            return;
        }
        if let Err(e) = op.commit().await {
            tracing::warn!(error = %e, "step cleanup: detach commit failed");
        }
    }
}

fn script_step_source(
    script: &str,
    entry: &str,
    args: &serde_json::Value,
    run: &serde_json::Value,
) -> String {
    fn literal(value: &impl serde::Serialize) -> String {
        serde_json::to_string(value)
            .expect("JSON literal serialization")
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029")
    }
    let script = literal(&script);
    let entry = literal(&entry);
    let args = literal(args);
    let run = literal(run);
    format!(
        r#"const __mod = await loadScript({script});
const __entry = {entry};
const __fn = __mod == null ? undefined : __mod[__entry];
if (typeof __fn !== "function") {{
    throw new Error(`script_step: ${{__entry}} is not an exported function of ${{{script}}}`);
}}
return await __fn({args}, {run});"#
    )
}

/// `timeout` is `None` for a script step: the compose engine already
/// wraps the whole script execution in its own `tokio::time::timeout`
/// (scoped by `ComposeTool::for_script`'s effective `timeout_ms`) plus
/// an interrupt handler, so a second, outer timeout here is redundant
/// belt-and-braces for a future that only ever resolves through the
/// engine. `tool_step` dispatch always passes `Some` and is unchanged.
async fn dispatch_step(
    step: &str,
    tool: &str,
    timeout: Option<Duration>,
    call: impl std::future::Future<
        Output = Result<rmcp::model::CallToolResult, crate::toolset::ToolSetsError>,
    >,
    diagnostics: &str,
    script: bool,
) -> Result<serde_json::Value, WorkflowError> {
    let error = |reason: String| WorkflowError::StepErrored {
        step: step.to_string(),
        reason: if script {
            format!("{reason}; side effects may have occurred")
        } else {
            reason
        },
    };
    let dispatch_result = match timeout {
        Some(timeout) => match tokio::time::timeout(timeout, call).await {
            Ok(outcome) => outcome,
            Err(_) => {
                return Err(error(format!(
                    "tool '{tool}' timed out after {}ms",
                    timeout.as_millis()
                )))
            }
        },
        None => call.await,
    };
    let result = match dispatch_result {
        Ok(result) => result,
        Err(e) if !script => {
            return Err(WorkflowError::ToolDispatch(format!(
                "tool '{tool}': {e}{diagnostics}"
            )))
        }
        Err(e) => return Err(error(format!("tool '{tool}': {e}{diagnostics}"))),
    };
    if result.is_error.unwrap_or(false) {
        let detail = first_text_content(&result)
            .unwrap_or_else(|| "tool returned is_error: true with no text content".into());
        return Err(error(format!(
            "tool '{tool}' failed: {detail}{diagnostics}"
        )));
    }
    result.structured_content.ok_or_else(|| {
        error(format!(
            "tool '{tool}' returned no structured_content; tool_step requires it"
        ))
    })
}

/// Pure confidence-gating pass over a `decide` step's output: decodes
/// `output["answers"]`, computes which keys fall below `min_confidence`
/// (`Answer::confidence_floor`), and writes `confident` / `low_confidence`
/// / `success: true` into `output` in place. Split out of
/// `execute_decide_step` so it's unit-testable without a dispatcher. A
/// low confidence never fails the step — the next step's `condition:`
/// decides what to do about it.
fn annotate_confidence(output: &mut serde_json::Value, min_confidence: f64) -> Result<(), String> {
    let answers_value = output
        .get("answers")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let answers: std::collections::BTreeMap<String, decision_client::Answer> =
        serde_json::from_value(answers_value)
            .map_err(|e| format!("decide step: unparseable answers: {e}"))?;

    // `BTreeMap` iterates in key order, so this is already sorted.
    let low_confidence: Vec<String> = answers
        .iter()
        .filter(|(_, answer)| answer.confidence_floor() < min_confidence)
        .map(|(key, _)| key.clone())
        .collect();

    let obj = output
        .as_object_mut()
        .ok_or_else(|| "decide step: result was not a JSON object".to_string())?;
    obj.insert(
        "confident".to_string(),
        serde_json::Value::Bool(low_confidence.is_empty()),
    );
    obj.insert(
        "low_confidence".to_string(),
        serde_json::to_value(&low_confidence).expect("Vec<String> serializes"),
    );
    obj.insert("success".to_string(), serde_json::Value::Bool(true));
    Ok(())
}

#[cfg(test)]
mod decide_step_tests {
    use super::*;

    fn output_with_answers(answers: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "model": "stub", "answers": answers, "usage": {} })
    }

    #[test]
    fn noul_below_threshold_is_not_confident() {
        let mut output = output_with_answers(serde_json::json!({
            "dup": { "type": "noul", "noul": 0.3 }
        }));
        annotate_confidence(&mut output, 0.8).unwrap();
        assert_eq!(output["confident"], false);
        assert_eq!(output["low_confidence"], serde_json::json!(["dup"]));
        assert_eq!(output["success"], true);
    }

    #[test]
    fn choice_at_threshold_is_confident() {
        let mut output = output_with_answers(serde_json::json!({
            "route": { "type": "choice", "choice": "a", "confidence": 0.84,
                       "probabilities": { "a": 0.84, "b": 0.16 } }
        }));
        annotate_confidence(&mut output, 0.8).unwrap();
        assert_eq!(output["confident"], true);
        assert_eq!(output["low_confidence"], serde_json::json!([]));
    }

    #[test]
    fn mixed_answers_list_exactly_the_failing_keys_sorted() {
        let mut output = output_with_answers(serde_json::json!({
            "z_low": { "type": "noul", "noul": 0.5 },
            "a_low": { "type": "choice", "choice": "a", "confidence": 0.1,
                       "probabilities": { "a": 0.1, "b": 0.9 } },
            "ok": { "type": "score", "score": 1.0, "confidence": 0.95,
                    "legend": {}, "probabilities": {} }
        }));
        annotate_confidence(&mut output, 0.8).unwrap();
        assert_eq!(output["confident"], false);
        assert_eq!(
            output["low_confidence"],
            serde_json::json!(["a_low", "z_low"])
        );
    }

    #[test]
    fn default_zero_threshold_is_always_confident() {
        let mut output = output_with_answers(serde_json::json!({
            "dup": { "type": "noul", "noul": 0.0 }
        }));
        annotate_confidence(&mut output, 0.0).unwrap();
        assert_eq!(output["confident"], true);
    }

    #[test]
    fn unparseable_answers_is_an_error() {
        let mut output = serde_json::json!({ "answers": "not a map" });
        assert!(annotate_confidence(&mut output, 0.0).is_err());
    }
}

#[cfg(test)]
mod script_step_tests {
    use super::*;

    struct NoTools;
    #[async_trait::async_trait]
    impl js_engine::ToolDispatcher for NoTools {
        async fn call_tool(
            &self,
            _: &str,
            _: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            panic!("injected code must never call a tool");
        }
    }
    struct Source;
    #[async_trait::async_trait]
    impl js_engine::ScriptSourceProvider for Source {
        async fn read(&self, _: &str) -> Result<Vec<u8>, String> {
            Ok(b"return {run: (args, run) => ({args, run})};".to_vec())
        }
    }

    #[tokio::test]
    async fn script_step_json_literals_preserve_typed_args_and_injection_payloads() {
        let hostile =
            "\" ` ${{ trigger.bad }} </script> \u{2028}\u{2029}\n); await tools.injected({}); //";
        let prior = serde_json::json!({"success":true,"plan":{"text": hostile,"count":3}});
        let outputs = HashMap::from([("plan".into(), prior.clone())]);
        let run = serde_json::json!({"id":"run-id","date":"2026-09-23","started_at":"2026-09-23T00:00:00Z","step":"inventory"});
        let trigger = serde_json::json!({"text": hostile});
        let args = TemplateContext { trigger: &trigger, steps: &outputs, run: &run }
            .substitute(&serde_json::json!({"plan":"${{ steps.plan.outputs }}","text":"${{ trigger.payload.text }}","step":"${{ run.step }}"})).unwrap();
        let source = script_step_source("space:docs/test.js", "run", &args, &run);
        assert!(!source.contains('\u{2028}'));
        assert!(!source.contains('\u{2029}'));
        let output = js_engine::JsEngine::new()
            .execute_with_sources(
                &source,
                Arc::new(NoTools),
                Duration::from_secs(2),
                Some(Arc::new(Source)),
                Arc::default(),
            )
            .await
            .unwrap();
        assert_eq!(output.value["args"]["plan"], prior);
        assert_eq!(output.value["args"]["text"], hostile);
        assert_eq!(output.value["args"]["step"], "inventory");
        assert_eq!(output.value["run"], run);
    }

    /// `dispatch_step`'s own `Some(timeout)` branch, used by `tool_step`
    /// dispatch (script steps pass `None` and rely on the compose
    /// engine's internal timeout instead — see `dispatch_step`'s doc
    /// comment).
    #[tokio::test]
    async fn dispatch_step_bounds_a_call_that_does_not_resolve() {
        let error = dispatch_step(
            "slow",
            "compose",
            Some(Duration::from_millis(1)),
            std::future::pending(),
            "",
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(error, WorkflowError::StepErrored { .. }));
        assert!(error.to_string().contains("timed out"));
        assert!(error.to_string().contains("side effects may have occurred"));
    }

    /// `None` skips the outer bound entirely — the future must resolve
    /// (or hang) on its own. Proves `dispatch_step` doesn't silently
    /// impose a default when no timeout is given.
    #[tokio::test]
    async fn dispatch_step_without_timeout_awaits_the_call_directly() {
        let result = dispatch_step(
            "no-timeout",
            "compose",
            None,
            async {
                let mut ctr = rmcp::model::CallToolResult::success(Vec::new());
                ctr.structured_content = Some(serde_json::json!({"success": true}));
                Ok(ctr)
            },
            "",
            true,
        )
        .await
        .unwrap();
        assert_eq!(result, serde_json::json!({"success": true}));
    }
}
