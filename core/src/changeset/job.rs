use std::sync::Arc;
use std::time::Duration;

use job::{
    CurrentJob, Job, JobType, ResidentJobCompletion, ResidentJobInitializer, ResidentJobRunner,
};
use serde::{Deserialize, Serialize};

use crate::github_app::GitHubAppTokenProvider;

use super::Changesets;

pub(crate) const CHANGESET_PR_POLL_JOB: &str = "changeset.pr_poll";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ChangesetPrPollConfig {
    pub interval_secs: u64,
}

impl Default for ChangesetPrPollConfig {
    fn default() -> Self {
        Self { interval_secs: 60 }
    }
}

pub(crate) struct ChangesetPrPollJobInitializer {
    changesets: Arc<Changesets>,
    github: Option<Arc<GitHubAppTokenProvider>>,
    repo_coord: Option<(String, String)>,
}

impl ChangesetPrPollJobInitializer {
    pub fn new(
        changesets: Arc<Changesets>,
        github: Option<Arc<GitHubAppTokenProvider>>,
        repo_coord: Option<(String, String)>,
    ) -> Self {
        Self {
            changesets,
            github,
            repo_coord,
        }
    }
}

impl ResidentJobInitializer for ChangesetPrPollJobInitializer {
    type Config = ChangesetPrPollConfig;

    fn job_type(&self) -> JobType {
        JobType::new(CHANGESET_PR_POLL_JOB)
    }

    fn init(
        &self,
        job: &Job,
    ) -> Result<Box<dyn ResidentJobRunner>, Box<dyn std::error::Error + Send + Sync>> {
        let config: ChangesetPrPollConfig = job.config()?;
        Ok(Box::new(ChangesetPrPollRunner {
            changesets: Arc::clone(&self.changesets),
            github: self.github.clone(),
            repo_coord: self.repo_coord.clone(),
            interval: Duration::from_secs(config.interval_secs.max(1)),
        }))
    }
}

struct ChangesetPrPollRunner {
    changesets: Arc<Changesets>,
    github: Option<Arc<GitHubAppTokenProvider>>,
    repo_coord: Option<(String, String)>,
    interval: Duration,
}

#[async_trait::async_trait]
impl ResidentJobRunner for ChangesetPrPollRunner {
    async fn run(
        &self,
        mut current_job: CurrentJob,
    ) -> Result<ResidentJobCompletion, Box<dyn std::error::Error + Send + Sync>> {
        run_poll_loop(self.interval, current_job.shutdown_requested(), || {
            self.poll_once()
        })
        .await;
        Ok(ResidentJobCompletion::RescheduleNow)
    }
}

async fn run_poll_loop<S, F, Fut>(interval: Duration, shutdown: S, mut poll_once: F)
where
    S: std::future::Future,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>,
{
    tokio::pin!(shutdown);
    loop {
        if let Err(e) = poll_once().await {
            tracing::warn!(error = %e, "changeset.pr_poll: tick failed");
        }
        tokio::select! {
            biased;
            _ = &mut shutdown => {
                tracing::debug!("changeset.pr_poll: shutdown requested");
                return;
            }
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

impl ChangesetPrPollRunner {
    #[tracing::instrument(name = "changeset.pr_poll.tick", parent = None, skip_all)]
    async fn poll_once(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if let (Some(github), Some((owner, repo))) = (&self.github, &self.repo_coord) {
            self.reconcile_submitted(github, owner, repo).await?;
        }
        // Runs regardless of a GitHub App: it's the backstop for the
        // best-effort `delete_ref` in `mark_merged_in_op`,
        // `mark_rejected_in_op`, `discard` and `apply`, none of which
        // need GitHub.
        if let Err(e) = self.changesets.sweep_finished_refs().await {
            tracing::warn!(error = %e, "changeset.pr_poll: sweep_finished_refs failed; will retry next tick");
        }
        Ok(())
    }

    async fn reconcile_submitted(
        &self,
        github: &GitHubAppTokenProvider,
        owner: &str,
        repo: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let due = self.changesets.list_submitted_with_pr().await?;
        tracing::debug!(
            count = due.len(),
            "changeset.pr_poll: reconciling submitted changesets"
        );
        for cs in due {
            let Some(pr_number) = cs.pr_number else {
                continue;
            };
            let pr = match github.get_pull(owner, repo, pr_number).await {
                Ok(pr) => pr,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        changeset_id = %cs.id,
                        pr_number,
                        "changeset.pr_poll: get_pull failed; will retry next tick"
                    );
                    continue;
                }
            };
            if let Err(e) = self.changesets.reconcile_pr_state(cs.id, &pr).await {
                tracing::warn!(
                    error = %e,
                    changeset_id = %cs.id,
                    pr_number,
                    "changeset.pr_poll: reconcile failed; will retry next tick"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    use super::*;

    #[tokio::test]
    async fn poll_loop_retries_after_error_and_exits_on_shutdown() {
        let ticks = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(Notify::new());

        let ticks_for_poll = Arc::clone(&ticks);
        let shutdown_for_poll = Arc::clone(&shutdown);
        run_poll_loop(Duration::from_millis(5), shutdown.notified(), move || {
            let n = ticks_for_poll.fetch_add(1, Ordering::SeqCst) + 1;
            let shutdown = Arc::clone(&shutdown_for_poll);
            async move {
                if n == 2 {
                    return Err("transient tick error".into());
                }
                if n == 3 {
                    shutdown.notify_one();
                }
                Ok(())
            }
        })
        .await;

        assert_eq!(ticks.load(Ordering::SeqCst), 3);
    }
}
