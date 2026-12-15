#!/usr/bin/env bats

load helpers
load library-helpers
load workflow-cleanup-helpers

@test "a partial direct delete keeps the workflow and its sandbox unavailable until retry" {
  cd "$BATS_FILE_TMPDIR"
  create_test_agent
  local sid wid pid project
  sid="$(cat sandbox-id)"
  wid="$(uuidgen | tr '[:upper:]' '[:lower:]')"
  project="delete-$sid"
  pid="$(graphql_query "mutation { projectCreate(input: {name: \"$project\"}) { project { id } } }" "$AGENT_TOKEN" | jq -er '.data.projectCreate.project.id')"

  # A workflow-owned runtime that has already completed provisioning.
  psql "$PG_CON" -v ON_ERROR_STOP=1 <<SQL
BEGIN;
INSERT INTO workflow_definitions (id, project_id, name, created_at) VALUES ('$wid', '$pid', 'cleanup', now());
INSERT INTO workflow_definition_events (id, sequence, event_type, event, recorded_at)
VALUES ('$wid', 1, 'initialized', '{"type":"initialized","id":"$wid","project_id":"$pid","project_name":"$project","name":"cleanup","trigger":{"type":"manual"},"steps":[],"sandboxes":[{"type":"provisioned","name":"workspace","mode":"scratch"}]}', now());
INSERT INTO sandboxes (id, project_id, workflow_id, name, created_at)
VALUES ('$sid', '$pid', '$wid', 'workspace-wf-${wid:0:8}', now());
INSERT INTO sandbox_events (id, sequence, event_type, event, recorded_at) VALUES
('$sid', 1, 'initialized', '{"type":"initialized","id":"$sid","project_id":"$pid","workflow_id":"$wid","name":"workspace-wf-${wid:0:8}","specs":{"cpu":"100m","memory":"128Mi","disk_size":"1Gi"},"mode":{"mode":"scratch"},"mount_path":"/workspace"}', now()),
('$sid', 2, 'state_changed', '{"type":"state_changed","state":"ready"}', now());
COMMIT;
SQL
  delete_workflow() {
    graphql_query "mutation { workflowDelete(input: {id: \"$wid\"}) { deletedId } }" "$AGENT_TOKEN"
  }
  sandbox_state() {
    graphql_query "{ sandbox(id: \"$sid\") { state } }" "$AGENT_TOKEN" | jq -er '.data.sandbox.state'
  }
  [ "$(sandbox_state)" = READY ]
  # The mock removes the Sandbox, then returns 503 on the first PVC list.
  touch recovered
  delete_workflow | jq -e '.errors[0].message | contains("503")'
  [ -f sandbox-deleted ]
  [ ! -f claim-deleted ]
  [ "$(sandbox_state)" = DELETING ]
  graphql_query "mutation { sandboxRestart(input: {id: \"$sid\"}) { sandbox { state } } }" "$AGENT_TOKEN" |
    jq -e '.errors[0].message | contains("deleting")'

  graphql_query "mutation { workflowTrigger(input: {definitionId: \"$wid\"}) { run { id } } }" "$AGENT_TOKEN" |
    jq -e '.errors[0].message | contains("being deleted")'
  [ "$(psql "$PG_CON" -Atc "SELECT deletion_pending FROM workflow_definitions WHERE id='$wid'")" = t ]
  [ "$(psql "$PG_CON" -Atc "SELECT event_type FROM workflow_definition_events WHERE id='$wid' ORDER BY sequence DESC LIMIT 1")" = deletion_requested ]
  [ "$(psql "$PG_CON" -Atc "SELECT count(*) FROM workflow_runs WHERE definition_id='$wid'")" = 0 ]
  delete_workflow | jq -e --arg id "$wid" '.data.workflowDelete.deletedId == $id'
  [ -f claim-deleted ]
  [ "$(psql "$PG_CON" -Atc "SELECT w.deleted AND s.deleted FROM workflow_definitions w JOIN sandboxes s ON s.workflow_id=w.id WHERE s.id='$sid'")" = t ]
}
