-- Stop all old workers before upgrading. Job 0.13 recorded only the error message.
-- Job 0.22 needs a failure lane and uses a different terminal event. Refuse to
-- guess a lane or turn an exhausted job into a success on replay.
LOCK TABLE job_events IN SHARE MODE;
DO $$
BEGIN
  IF EXISTS (
    SELECT 1 FROM job_events
    WHERE event->>'type' = 'execution_errored'
      AND COALESCE(event->>'lane', '') NOT IN ('transient', 'fatal')
  ) THEN
    RAISE EXCEPTION 'Legacy Job failures require an explicit history migration before upgrading to Job 0.22';
  END IF;
END $$;

-- Obix checks all default mailbox queries against the database during SQLx preparation,
-- including persistent delivery. Drua only publishes ephemeral events. A nonempty
-- persistent outbox needs a separate plan to reconstruct the original commit order.
LOCK TABLE persistent_outbox_events IN ACCESS EXCLUSIVE MODE;
DO $$
BEGIN
  IF EXISTS (SELECT 1 FROM persistent_outbox_events) THEN
    RAISE EXCEPTION 'Cannot infer commit order for historical persistent outbox events';
  END IF;
END $$;

-- Old tracing contexts have no W3C tracestate. The new reader requires
-- a string and uses the empty string for absence. Preserve the original
-- traceparent, flags, IDs and any vendor state already present.
UPDATE job_events
SET event = jsonb_set(event, '{tracing_context,tracestate}', '""'::jsonb)
WHERE event->>'type' = 'initialized'
  AND jsonb_typeof(event->'tracing_context') = 'object'
  AND NOT (event->'tracing_context' ? 'tracestate');

-- Upgrade the existing Job schema in place. Drua owns migrations for the shared database.
ALTER TABLE job_executions ADD COLUMN woken_at TIMESTAMPTZ;
DROP INDEX idx_job_executions_pending_execute_at;
CREATE INDEX idx_job_executions_pending_execute_at
  ON job_executions(job_type, execute_at, id)
  WHERE state = 'pending';

CREATE TABLE job_waiters (
  job_id UUID NOT NULL,
  waiter_job_id UUID NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  PRIMARY KEY (job_id, waiter_job_id)
);

CREATE INDEX idx_job_waiters_waiter ON job_waiters (waiter_job_id);

CREATE TYPE JobRetryClock AS ENUM ('app', 'wall');

ALTER TABLE job_executions
  ADD COLUMN retry_clock JobRetryClock NOT NULL DEFAULT 'app';

-- es-entity compares and increments this version on each write to a session or its threads.
-- All existing sessions start at the same initial revision as a newly created session.
ALTER TABLE agent_sessions ADD COLUMN version INTEGER NOT NULL DEFAULT 1;

-- Obix 0.22 default mailbox schema.
ALTER TABLE persistent_outbox_events
  ADD COLUMN event_context JSONB,
  ADD COLUMN commit_xid BIGINT NOT NULL DEFAULT pg_current_xact_id()::text::bigint;

CREATE INDEX idx_persistent_outbox_events_commit_xid
  ON persistent_outbox_events (commit_xid);

CREATE TABLE persistent_outbox_commit_checkpoints (
  sequence    BIGINT PRIMARY KEY,
  commit_seq  BIGINT NOT NULL UNIQUE,
  open_groups JSONB  NOT NULL,
  recorded_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE subscriptions (
  subscriber_type  VARCHAR NOT NULL,
  key              VARCHAR NOT NULL,
  wake_keys        VARCHAR[] NOT NULL CHECK (cardinality(wake_keys) > 0),
  instance_config  JSONB NOT NULL,
  start_after      BIGINT NOT NULL,
  checkpoint       BIGINT NOT NULL,
  dormant          BOOLEAN NOT NULL DEFAULT FALSE,
  created_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  PRIMARY KEY (subscriber_type, key)
);
CREATE INDEX idx_subscriptions_checkpoint ON subscriptions (checkpoint);
CREATE INDEX idx_subscriptions_wake_keys ON subscriptions USING GIN (wake_keys);

CREATE TABLE retired_subscriptions (
  subscriber_type  VARCHAR NOT NULL,
  key              VARCHAR NOT NULL,
  retired_at       TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  PRIMARY KEY (subscriber_type, key)
);

CREATE TABLE joinable_tips (
  subscriber_type  VARCHAR PRIMARY KEY,
  checkpoint       BIGINT,
  updated_at       TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE joinable_catch_ups (
  subscriber_type     VARCHAR NOT NULL,
  key                 VARCHAR NOT NULL,
  instance_config     JSONB NOT NULL,
  joined_at_sequence  BIGINT,
  ended_at            TIMESTAMPTZ NOT NULL DEFAULT NOW(),
  PRIMARY KEY (subscriber_type, key)
);
