use job::{JobId, JobStatus, JobSvcConfig, Jobs};
use sqlx::{migrate::Migrator, PgPool};

static MIGRATIONS: Migrator = sqlx::migrate!("./migrations");
const BEFORE: i64 = 20260924010000;
const UPGRADE: i64 = 20261224000000;

async fn seed_old_job(pool: &PgPool) -> anyhow::Result<JobId> {
    MIGRATIONS.run_to(BEFORE, pool).await?;
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (id, job_type) VALUES (gen_random_uuid(), 'test.upgrade') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO job_events (id, sequence, event_type, event) VALUES
        ($1, 1, 'initialized', jsonb_build_object(
            'type', 'initialized', 'id', $1::uuid, 'job_type', 'test.upgrade',
            'config', '{"key":42}'::jsonb,
            'tracing_context', '{"trace_id":"4bf92f3577b34da6a3ce929d0e0e4736",
                "span_id":"00f067aa0ba902b7", "trace_flags":1,
                "traceparent":"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"}'::jsonb)),
        ($1, 2, 'execution_scheduled', jsonb_build_object(
            'type','execution_scheduled', 'attempt', 1, 'scheduled_at', now()))"#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    sqlx::raw_sql(
        r#"INSERT INTO job_executions (id, job_type, execute_at, alive_at, created_at)
           SELECT id, job_type, now(), now(), now() FROM jobs;
           INSERT INTO job_execution_states (id, execution_state_json)
           SELECT id, '{"progress":7}' FROM jobs;"#,
    )
    .execute(pool)
    .await?;
    Ok(id.into())
}

#[sqlx::test(migrations = false)]
async fn upgraded_job_keeps_schedule_state_and_trace(pool: PgPool) -> anyhow::Result<()> {
    let id = seed_old_job(&pool).await?;
    MIGRATIONS.run_to(UPGRADE, &pool).await?;
    let config = JobSvcConfig::builder().pool(pool.clone()).build()?;
    let jobs = Jobs::init(config).await?;
    let snapshot = jobs.handle(id).load().await?;
    assert!(matches!(
        snapshot.state(),
        JobStatus::Pending { attempt: 1, .. }
    ));
    assert_eq!(snapshot.config::<serde_json::Value>()?["key"], 42);
    assert_eq!(
        snapshot.execution_state::<serde_json::Value>()?,
        Some(serde_json::json!({"progress":7}))
    );
    let trace: serde_json::Value = sqlx::query_scalar(
        "SELECT event->'tracing_context' FROM job_events WHERE id = $1 AND sequence = 1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(trace["tracestate"], "");
    assert_eq!(
        trace["traceparent"],
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
    );
    jobs.shutdown().await?;
    Ok(())
}

async fn assert_refused(pool: &PgPool, reason: &str) -> anyhow::Result<()> {
    let err = MIGRATIONS.run_to(UPGRADE, pool).await.unwrap_err();
    assert!(err.to_string().contains(reason), "{err}");
    let old_schema: bool = sqlx::query_scalar(
        "SELECT to_regclass('job_waiters') IS NULL
            AND NOT EXISTS (SELECT FROM job_events WHERE (event->'tracing_context') ? 'tracestate')
            AND (SELECT max(version) FROM _sqlx_migrations) = $1",
    )
    .bind(BEFORE)
    .fetch_one(pool)
    .await?;
    assert!(old_schema);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn refuses_unclassified_legacy_failure(pool: PgPool) -> anyhow::Result<()> {
    let id = seed_old_job(&pool).await?;
    sqlx::query(
        r#"INSERT INTO job_events (id, sequence, event_type, event)
           VALUES ($1, 3, 'execution_errored', '{"type":"execution_errored","error":"old failure"}')"#,
    )
    .bind(id)
    .execute(&pool)
    .await?;
    assert_refused(&pool, "Legacy Job failures").await
}

#[sqlx::test(migrations = false)]
async fn refuses_persistent_events_without_commit_order(pool: PgPool) -> anyhow::Result<()> {
    seed_old_job(&pool).await?;
    let inactive_id = seed_inactive_errored_job(&pool).await?;
    sqlx::query("INSERT INTO persistent_outbox_events (payload) VALUES ('{}')")
        .execute(&pool)
        .await?;
    assert_refused(&pool, "Cannot infer commit order").await?;
    let still_present: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM jobs WHERE id = $1)")
            .bind(inactive_id)
            .fetch_one(&pool)
            .await?;
    assert!(still_present);
    Ok(())
}

async fn seed_inactive_errored_job(pool: &PgPool) -> anyhow::Result<uuid::Uuid> {
    let id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (id, job_type) VALUES (gen_random_uuid(), 'workflow.execute-run') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO job_events (id, sequence, event_type, event) VALUES
        ($1, 1, 'initialized', jsonb_build_object(
            'type', 'initialized', 'id', $1::uuid, 'job_type', 'workflow.execute-run',
            'config', '{}'::jsonb, 'tracing_context', null)),
        ($1, 2, 'execution_errored', '{"type":"execution_errored","error":"old failure"}'::jsonb),
        ($1, 3, 'job_completed', '{"type":"job_completed"}'::jsonb)"#,
    )
    .bind(id)
    .execute(pool)
    .await?;
    sqlx::query(
        "INSERT INTO job_execution_states (id, execution_state_json) VALUES ($1, '{\"stale\":true}')",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(id)
}

#[sqlx::test(migrations = false)]
async fn prunes_inactive_legacy_failures_while_keeping_active_and_resident_jobs(
    pool: PgPool,
) -> anyhow::Result<()> {
    let active_id = seed_old_job(&pool).await?;
    let inactive_id = seed_inactive_errored_job(&pool).await?;
    let resident_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (id, job_type, resident) VALUES (gen_random_uuid(), 'library.sync', true) RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO job_events (id, sequence, event_type, event) VALUES
        ($1, 1, 'initialized', jsonb_build_object(
            'type', 'initialized', 'id', $1::uuid, 'job_type', 'library.sync',
            'config', '{}'::jsonb, 'tracing_context', null))"#,
    )
    .bind(resident_id)
    .execute(&pool)
    .await?;

    MIGRATIONS.run_to(UPGRADE, &pool).await?;

    let inactive_left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM jobs WHERE id = $1)
              + (SELECT count(*) FROM job_events WHERE id = $1)
              + (SELECT count(*) FROM job_execution_states WHERE id = $1)",
    )
    .bind(inactive_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(inactive_left, 0);

    let resident_events: i64 = sqlx::query_scalar("SELECT count(*) FROM job_events WHERE id = $1")
        .bind(resident_id)
        .fetch_one(&pool)
        .await?;
    assert_eq!(resident_events, 1);

    let config = JobSvcConfig::builder().pool(pool.clone()).build()?;
    let jobs = Jobs::init(config).await?;
    let snapshot = jobs.handle(active_id).load().await?;
    assert!(matches!(
        snapshot.state(),
        JobStatus::Pending { attempt: 1, .. }
    ));
    assert_eq!(
        snapshot.execution_state::<serde_json::Value>()?,
        Some(serde_json::json!({"progress":7}))
    );
    jobs.shutdown().await?;
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn refuses_resident_job_with_legacy_failure(pool: PgPool) -> anyhow::Result<()> {
    seed_old_job(&pool).await?;
    let inactive_id = seed_inactive_errored_job(&pool).await?;
    let resident_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (id, job_type, resident) VALUES (gen_random_uuid(), 'library.sync', true) RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO job_events (id, sequence, event_type, event) VALUES
        ($1, 1, 'initialized', jsonb_build_object(
            'type', 'initialized', 'id', $1::uuid, 'job_type', 'library.sync',
            'config', '{}'::jsonb, 'tracing_context', null)),
        ($1, 2, 'execution_errored', '{"type":"execution_errored","error":"resident failure"}'::jsonb)"#,
    )
    .bind(resident_id)
    .execute(&pool)
    .await?;

    assert_refused(&pool, "Legacy Job failures").await?;
    let inactive_still_present: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM jobs WHERE id = $1)")
            .bind(inactive_id)
            .fetch_one(&pool)
            .await?;
    assert!(inactive_still_present);
    Ok(())
}

#[sqlx::test(migrations = false)]
async fn reset_changeset_pr_poll_prunes_its_history_and_keeps_other_jobs(
    pool: PgPool,
) -> anyhow::Result<()> {
    const RESET_POLL: i64 = 20261228000000;
    let active_id = seed_old_job(&pool).await?;
    MIGRATIONS.run_to(UPGRADE, &pool).await?;

    let poll_id: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO jobs (id, job_type, resident) VALUES (gen_random_uuid(), 'changeset.pr_poll', true) RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO job_events (id, sequence, event_type, event) VALUES
        ($1, 1, 'initialized', jsonb_build_object(
            'type', 'initialized', 'id', $1::uuid, 'job_type', 'changeset.pr_poll',
            'config', '{"interval_secs":60}'::jsonb, 'tracing_context', null)),
        ($1, 2, 'execution_scheduled', jsonb_build_object(
            'type', 'execution_scheduled', 'attempt', 1, 'scheduled_at', now())),
        ($1, 3, 'execution_completed', '{"type":"execution_completed"}'::jsonb)"#,
    )
    .bind(poll_id)
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO job_executions (id, job_type, execute_at, alive_at, created_at)
         VALUES ($1, 'changeset.pr_poll', now(), now(), now())",
    )
    .bind(poll_id)
    .execute(&pool)
    .await?;

    MIGRATIONS.run_to(RESET_POLL, &pool).await?;

    let poll_left: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM jobs WHERE job_type = 'changeset.pr_poll')
              + (SELECT count(*) FROM job_events WHERE id = $1)
              + (SELECT count(*) FROM job_executions WHERE job_type = 'changeset.pr_poll')",
    )
    .bind(poll_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!(poll_left, 0);

    let config = JobSvcConfig::builder().pool(pool.clone()).build()?;
    let jobs = Jobs::init(config).await?;
    let snapshot = jobs.handle(active_id).load().await?;
    assert!(matches!(
        snapshot.state(),
        JobStatus::Pending { attempt: 1, .. }
    ));
    assert_eq!(
        snapshot.execution_state::<serde_json::Value>()?,
        Some(serde_json::json!({"progress":7}))
    );
    jobs.shutdown().await?;
    Ok(())
}
