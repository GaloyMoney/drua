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
