use job::{CurrentJob, JobCompletion, JobRunner};

type RunResult = Result<JobCompletion, Box<dyn std::error::Error + Send + Sync>>;

/// Keep Job 0.13's ordinary-job limit. Resident workers have no attempt limit.
pub fn bounded_runner(runner: impl JobRunner) -> Box<dyn JobRunner> {
    Box::new(BoundedRunner(runner))
}

struct BoundedRunner<R>(R);

#[async_trait::async_trait]
impl<R: JobRunner> JobRunner for BoundedRunner<R> {
    async fn run(&self, job: CurrentJob) -> RunResult {
        let attempt = job.attempt();
        apply_retry_limit(attempt, self.0.run(job).await)
    }
}

fn apply_retry_limit(attempt: u32, result: RunResult) -> RunResult {
    const MAX_ATTEMPTS: u32 = 30;
    match result {
        Err(error) if attempt >= MAX_ATTEMPTS => Ok(JobCompletion::Fail(error)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_failure_is_terminal() {
        assert!(apply_retry_limit(29, Err("retry".into())).is_err());
        for attempt in [30, 31] {
            assert!(matches!(
                apply_retry_limit(attempt, Err("failed".into())),
                Ok(JobCompletion::Fail(reason)) if reason.to_string() == "failed"
            ));
        }
    }

    #[test]
    fn explicit_reschedules_and_success_still_work_at_the_limit() {
        assert!(matches!(
            apply_retry_limit(30, Ok(JobCompletion::RescheduleNow)),
            Ok(JobCompletion::RescheduleNow)
        ));
        assert!(matches!(
            apply_retry_limit(30, Ok(JobCompletion::Complete)),
            Ok(JobCompletion::Complete)
        ));
    }
}
