use std::collections::HashSet;
use std::sync::Arc;

use job::{
    CurrentJob, Job, JobId, JobSpawner, JobType, ResidentJobCompletion, ResidentJobInitializer,
    ResidentJobRunner,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{watch, RwLock};

use super::LibraryEmbedConfig;
use crate::git::{CommitDelta, DeltaKind, GitEngine};
use crate::importer::{LibraryImporter, UpsertError};
use crate::search::SearchStore;

pub(crate) const LIBRARY_SYNC_JOB: &str = "library.sync";

#[derive(Debug, Clone)]
pub(crate) struct CommitTick {
    pub head: Option<String>,
}

pub type HeadAdvancedHook = Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync,
>;

pub(crate) type HeadAdvancedHooks = Arc<RwLock<Vec<HeadAdvancedHook>>>;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct LibrarySyncConfig {}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LibrarySyncState {
    last_processed_head: Option<String>,
    // Store the original blobs (including the removed workflow's ID) with the
    // checkpoint. Entries for the same path are in Git order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending: Vec<CommitDelta>,
}

pub(crate) type ImporterRegistry = Arc<RwLock<Vec<Arc<dyn LibraryImporter>>>>;

pub(crate) struct LibrarySyncJobInitializer {
    rx: watch::Receiver<Option<CommitTick>>,
    git: Arc<GitEngine>,
    search: SearchStore,
    importers: ImporterRegistry,
    embed_spawner: JobSpawner<LibraryEmbedConfig>,
    head_advanced_hooks: HeadAdvancedHooks,
}

impl LibrarySyncJobInitializer {
    pub fn new(
        rx: watch::Receiver<Option<CommitTick>>,
        git: Arc<GitEngine>,
        search: SearchStore,
        importers: ImporterRegistry,
        embed_spawner: JobSpawner<LibraryEmbedConfig>,
        head_advanced_hooks: HeadAdvancedHooks,
    ) -> Self {
        Self {
            rx,
            git,
            search,
            importers,
            embed_spawner,
            head_advanced_hooks,
        }
    }
}

impl ResidentJobInitializer for LibrarySyncJobInitializer {
    type Config = LibrarySyncConfig;

    fn job_type(&self) -> JobType {
        JobType::new(LIBRARY_SYNC_JOB)
    }

    fn init(&self, _job: &Job) -> Result<Box<dyn ResidentJobRunner>, Box<dyn std::error::Error>> {
        Ok(Box::new(LibrarySyncRunner {
            rx: self.rx.clone(),
            git: Arc::clone(&self.git),
            search: self.search.clone(),
            importers: Arc::clone(&self.importers),
            embed_spawner: self.embed_spawner.clone(),
            head_advanced_hooks: Arc::clone(&self.head_advanced_hooks),
        }))
    }
}

struct LibrarySyncRunner {
    rx: watch::Receiver<Option<CommitTick>>,
    git: Arc<GitEngine>,
    search: SearchStore,
    importers: ImporterRegistry,
    embed_spawner: JobSpawner<LibraryEmbedConfig>,
    head_advanced_hooks: HeadAdvancedHooks,
}

#[async_trait::async_trait]
impl ResidentJobRunner for LibrarySyncRunner {
    #[tracing::instrument(name = "library.sync.run", skip_all)]
    async fn run(
        &self,
        mut current_job: CurrentJob,
    ) -> Result<ResidentJobCompletion, Box<dyn std::error::Error>> {
        let mut rx = self.rx.clone();
        let mut state: LibrarySyncState = current_job.execution_state()?.unwrap_or_default();
        // `borrow_and_update` marks the value seen, so a head published while
        // a tick is processing still trips the next `changed()`.
        let mut pending = rx.borrow_and_update().clone();
        loop {
            if let Some(tick) = pending.take() {
                self.handle_tick(&mut current_job, &mut state, tick).await?;
            }
            tokio::select! {
                _ = current_job.shutdown_requested() => {
                    tracing::debug!("library.sync: shutdown requested");
                    return Ok(ResidentJobCompletion::RescheduleNow);
                }
                changed = rx.changed() => {
                    if changed.is_err() {
                        tracing::debug!("library.sync: tick sender dropped, rescheduling");
                        return Ok(ResidentJobCompletion::RescheduleNow);
                    }
                    pending = rx.borrow_and_update().clone();
                }
            }
        }
    }
}

impl LibrarySyncRunner {
    async fn handle_tick(
        &self,
        current_job: &mut CurrentJob,
        state: &mut LibrarySyncState,
        tick: CommitTick,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.retry_pending(current_job, state).await?;
        let Some(head) = tick.head else {
            return Ok(());
        };
        if state.last_processed_head.as_deref() == Some(head.as_str()) {
            return Ok(());
        }
        let deltas = match self
            .git
            .external_changes_since(state.last_processed_head.as_deref(), &head)
            .await
        {
            Ok(deltas) => deltas,
            Err(e) => {
                tracing::warn!(error = %e, head = %head, "library.sync: could not read changes");
                return Ok(());
            }
        };

        let mut blocked: HashSet<_> = state.pending.iter().map(|d| d.path.clone()).collect();
        let importers = self.importers.read().await;
        for delta in deltas {
            if blocked.contains(&delta.path) {
                state.pending.push(delta);
                continue;
            }
            let Some(importer) = importers.iter().find(|i| i.matches(&delta.path)) else {
                continue;
            };
            let result = match self.dispatch(current_job, importer.as_ref(), &delta).await {
                Ok(op) => op.commit().await.map_err(Into::into),
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                tracing::warn!(error = %e, path = %delta.path, "library.sync: dispatch failed");
                if delta.kind == DeltaKind::Deleted && importer.retry_failed_deletes() {
                    blocked.insert(delta.path.clone());
                    state.pending.push(delta);
                }
            }
        }
        drop(importers);
        state.last_processed_head = Some(head.clone());
        current_job.update_execution_state(&*state).await?;
        for hook in self.head_advanced_hooks.read().await.iter() {
            hook(head.clone()).await;
        }
        Ok(())
    }

    async fn retry_pending(
        &self,
        current_job: &mut CurrentJob,
        state: &mut LibrarySyncState,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if state.pending.is_empty() {
            return Ok(());
        }
        let importers = self.importers.read().await;
        let mut blocked = HashSet::new();
        let mut index = 0;
        while index < state.pending.len() {
            let delta = &state.pending[index];
            if blocked.contains(&delta.path) {
                index += 1;
                continue;
            }
            let Some(importer) = importers.iter().find(|i| i.matches(&delta.path)) else {
                tracing::warn!(
                    path = %delta.path,
                    "library.sync: dropping pending delta with no matching importer"
                );
                let mut next_state = state.clone();
                next_state.pending.remove(index);
                current_job.update_execution_state(&next_state).await?;
                *state = next_state;
                continue;
            };
            match self.dispatch(current_job, importer.as_ref(), delta).await {
                Ok(mut op) => {
                    // A restart must see both the import and its acknowledgement.
                    let mut next_state = state.clone();
                    next_state.pending.remove(index);
                    current_job
                        .update_execution_state_in_op(&mut op, &next_state)
                        .await?;
                    op.commit().await?;
                    *state = next_state;
                    continue;
                }
                Err(e)
                    if delta.kind != DeltaKind::Deleted
                        && matches!(
                            e.downcast_ref::<UpsertError>(),
                            Some(UpsertError::Parse(_) | UpsertError::InvalidContent(_))
                        ) =>
                {
                    // Dispatch rolled back. Acknowledge just this immutable revision.
                    tracing::warn!(error = %e, path = %delta.path, blob = %delta.file_hash,
                        "library.sync: rejected invalid queued revision");
                    let mut next_state = state.clone();
                    next_state.pending.remove(index);
                    current_job.update_execution_state(&next_state).await?;
                    *state = next_state;
                    continue;
                }
                Err(e) => {
                    tracing::warn!(error = %e, path = %delta.path, "library.sync: retry failed");
                    blocked.insert(delta.path.clone());
                }
            }
            index += 1;
        }
        Ok(())
    }

    /// Return the open transaction so a queued import can be acknowledged atomically.
    async fn dispatch(
        &self,
        current_job: &CurrentJob,
        importer: &dyn LibraryImporter,
        delta: &CommitDelta,
    ) -> Result<es_entity::DbOp<'static>, Box<dyn std::error::Error + Send + Sync>> {
        if delta.kind == DeltaKind::Deleted {
            importer.prepare_delete(&delta.path, &delta.content).await?;
        }
        let mut op = current_job.begin_op().await?;
        match delta.kind {
            DeltaKind::Deleted => {
                if let Some(doc_id) = importer
                    .delete_in_op(&mut op, &delta.path, &delta.content)
                    .await?
                {
                    self.search
                        .delete_in_op(&mut op, doc_id, importer.doc_type())
                        .await?;
                }
            }
            DeltaKind::Added | DeltaKind::Modified => {
                let fields = importer
                    .upsert_in_op(
                        &mut op,
                        None,
                        delta.file_hash.clone(),
                        &delta.path,
                        &delta.content,
                    )
                    .await?;
                if let Some(fields) = fields {
                    let doc_id = fields.doc_id;
                    let doc_type = fields.doc_type.clone();
                    self.search.upsert_in_op(&mut op, &fields).await?;
                    // Embedding runs concurrently — no queue id.
                    self.embed_spawner
                        .spawn_in_op(
                            &mut op,
                            JobId::new(),
                            LibraryEmbedConfig { doc_id, doc_type },
                        )
                        .await?;
                }
            }
        }
        Ok(op)
    }
}
