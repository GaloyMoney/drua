#!/usr/bin/env bats

load helpers
load library-helpers

setup_file() {
  reset_library_tables
  configure_isolated_library runtime/projects
  cat >> "$DRUA_CONFIG" <<EOF
sandbox:
  backend:
    provider: k8s
    namespace: test
    template_name: test
    storage_class: standard
    mount_path: /workspace
EOF
  cd "$BATS_FILE_TMPDIR"
  local sandbox_id
  sandbox_id="$(uuidgen | tr '[:upper:]' '[:lower:]')"
  echo "$sandbox_id" > sandbox-id
  python3 "$REPO_ROOT/bats/fixtures/workflow_cleanup_api.py" "$sandbox_id" >api.log 2>&1 &
  echo "$!" > api.pid
  wait_for test -s port
  export KUBECONFIG="$BATS_FILE_TMPDIR/kubeconfig"
  cat > "$KUBECONFIG" <<EOF
apiVersion: v1
kind: Config
clusters:
- name: test
  cluster: {server: 'http://127.0.0.1:$(cat port)'}
contexts:
- name: test
  context: {cluster: test, user: test}
current-context: test
users:
- name: test
  user: {}
EOF
  cd "$REPO_ROOT"
  start_server
}

teardown_file() {
  stop_server
  if [ -f "$BATS_FILE_TMPDIR/api.pid" ]; then
    kill "$(cat "$BATS_FILE_TMPDIR/api.pid")" 2>/dev/null || true
  fi
}

wait_for() {
  for _ in {1..100}; do
    if "$@"; then return 0; fi
    sleep 0.2
  done
  return 1
}

@test "a failed Git deletion survives restart and only delays imports at the same path" {
  cd "$BATS_FILE_TMPDIR"
  local pid wid sid project path work
  pid="$(uuidgen)"
  wid="$(uuidgen)"
  sid="$(cat sandbox-id)"
  project="cleanup-$sid"
  work="$BATS_FILE_TMPDIR/upstream-working"
  path="runtime/projects/$project/workflows/cleanup.yml"

  psql "$PG_CON" -v ON_ERROR_STOP=1 <<SQL
INSERT INTO projects (id, name, created_at) VALUES ('$pid', '$project', now());
INSERT INTO project_events (id, sequence, event_type, event, recorded_at)
VALUES ('$pid', 1, 'initialized',
  '{"type":"initialized","id":"$pid","lead_agent_id":"$(uuidgen)","name":"$project"}', now());
SQL
  write_workflow() {
    local file="$1" id="$2" name="$3" trigger="${4:-type: manual}"
    mkdir -p "$(dirname "$file")"
    cat > "$file" <<EOF
id: $id
name: $name
trigger: {$trigger}
steps: []
EOF
  }
  write_workflow "$work/$path" "$wid" cleanup
  git -C "$work" add "$path"
  git -C "$work" commit -qm "add workflow"
  git -C "$work" push -q origin main

  # Importing the row also queues a Git write of the canonical workflow YAML.
  # Delete from that commit so the two writers cannot race on main.
  workflow_projected() {
    local projection
    projection="$(git -C upstream.git log -1 --format='%(trailers:key=Drua-Projection,valueonly)' main -- "$1")"
    [ "$projection" = true ]
  }
  wait_for workflow_projected "$path"

  # Suspension can record this state even when the Sandbox delete failed.
  psql "$PG_CON" -v ON_ERROR_STOP=1 <<SQL
BEGIN;
INSERT INTO sandboxes (id, project_id, workflow_id, name, created_at)
VALUES ('$sid', '$pid', '$wid', 'test', now());
INSERT INTO sandbox_events (id, sequence, event_type, event, recorded_at) VALUES
('$sid', 1, 'initialized', '{"type":"initialized","id":"$sid","project_id":"$pid","workflow_id":"$wid","name":"test","specs":{"cpu":"100m","memory":"128Mi","disk_size":"1Gi"},"mode":{"mode":"scratch"},"mount_path":"/workspace"}', now()),
('$sid', 2, 'state_changed', '{"type":"state_changed","state":"suspended"}', now());
COMMIT;
SQL
  git -C "$work" pull -q --ff-only origin main
  git -C "$work" rm -q "$path"
  git -C "$work" commit -qm "remove workflow"
  git -C "$work" push -q origin main

  deleted_flags() {
    psql "$PG_CON" -Atc "SELECT w.deleted, s.deleted FROM workflow_definitions w JOIN sandboxes s ON s.workflow_id=w.id WHERE s.id='$sid'"
  }
  wait_for grep -q 'DELETE .*sandboxes/sb-.* 503 ' api.log
  [ "$(deleted_flags)" = 'f|f' ]
  [ "$(grep -c persistentvolumeclaims api.log)" -eq 0 ]

  local independent replacement other_path invalid_blob
  independent="$(uuidgen)"
  replacement="$(uuidgen)"
  other_path="$(dirname "$path")/independent.yml"
  write_workflow "$work/$path" "$replacement" cleanup 'type: cron, schedule: invalid'
  git -C "$work" add "$path"
  git -C "$work" commit -qm "recreate cleanup with an invalid schedule"
  invalid_blob="$(git -C "$work" rev-parse "HEAD:$path")"

  write_workflow "$work/$path" "$replacement" cleanup
  write_workflow "$work/$other_path" "$independent" independent
  git -C "$work" add "$path" "$other_path"
  git -C "$work" commit -qm "correct the trigger and add an independent workflow"
  git -C "$work" push -q origin main

  workflow_count() {
    psql "$PG_CON" -Atc "SELECT count(*) FROM workflow_definitions WHERE id='$1' AND NOT deleted"
  }
  wait_for workflow_projected "$other_path"
  local head
  head="$(git -C upstream.git rev-parse main)"
  checkpoint_current() {
    [ "$(psql "$PG_CON" -Atc "SELECT execution_state_json->>'last_processed_head'
        FROM job_execution_states JOIN jobs USING (id) WHERE job_type='library.sync'")" = "$head" ]
  }
  wait_for checkpoint_current
  queued_blobs() {
    psql "$PG_CON" -Atc "SELECT delta->>'file_hash'
      FROM job_execution_states JOIN jobs USING (id),
           jsonb_array_elements(execution_state_json->'pending') AS delta
      WHERE job_type='library.sync'"
  }
  queued_blobs | grep -Fx "$invalid_blob"
  [ "$(workflow_count "$independent")" = 1 ]
  [ "$(workflow_count "$replacement")" = 0 ]
  [ "$(deleted_flags)" = 'f|f' ]

  # Restart with the same database and no more Git edits. Both the deletion and
  # the replacement must still be pending when Kubernetes recovers.
  SKIP_COMPOSE=1 stop_server
  server_stopped() { ! curl -fs -o /dev/null http://127.0.0.1:4200/; }
  wait_for server_stopped
  (cd "$REPO_ROOT" && SKIP_COMPOSE=1 start_server)
  local failures
  failures="$(grep -c 'DELETE .*sandboxes/sb-.* 503 ' api.log)"
  retry_observed() { [ "$(grep -c 'DELETE .*sandboxes/sb-.* 503 ' api.log)" -gt "$failures" ]; }
  wait_for retry_observed
  [ "$(git -C upstream.git rev-parse main)" = "$head" ]
  [ "$(workflow_count "$replacement")" = 0 ]
  touch recovered
  cleanup_committed() { [ "$(deleted_flags)" = 't|t' ]; }
  wait_for cleanup_committed
  replacement_imported() { [ "$(workflow_count "$replacement")" = 1 ]; }
  wait_for replacement_imported
  run queued_blobs
  [ "$status" -eq 0 ]
  [ -z "$output" ]
  grep -q 'DELETE .*sandboxes/sb-.* 404 ' api.log
  [ -f claim-deleted ]
}
