-- Reset the resident changeset.pr_poll job so its accumulated RescheduleIn
-- event history is reclaimed. App::init immediately respawns a fresh resident
-- row; the runner now loops in-process instead of appending events per tick.
LOCK TABLE jobs, job_events, job_executions, job_execution_states IN ACCESS EXCLUSIVE MODE;
DO $$
BEGIN
  IF EXISTS (SELECT 1 FROM jobs WHERE job_type = 'changeset.pr_poll') THEN
    CREATE TEMP TABLE _kept_job_events ON COMMIT DROP AS
    SELECT je.id, je.sequence, je.event_type, je.event, je.context, je.recorded_at
    FROM job_events je
    JOIN jobs j ON j.id = je.id
    WHERE j.job_type <> 'changeset.pr_poll';

    TRUNCATE TABLE job_events;

    DELETE FROM job_execution_states
    WHERE id IN (SELECT id FROM jobs WHERE job_type = 'changeset.pr_poll');

    DELETE FROM job_executions
    WHERE job_type = 'changeset.pr_poll';

    DELETE FROM jobs
    WHERE job_type = 'changeset.pr_poll';

    INSERT INTO job_events (id, sequence, event_type, event, context, recorded_at)
    SELECT id, sequence, event_type, event, context, recorded_at
    FROM _kept_job_events;
  END IF;
END $$;
