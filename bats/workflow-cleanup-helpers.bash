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
