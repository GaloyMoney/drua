#!/usr/bin/env bats

load helpers

setup_file() {
  start_server
}

teardown_file() {
  stop_server
}

@test "mcp: unauthenticated tool call returns auth error" {
  run mcp_call_no_auth "tools/call" '{"name":"whoami","arguments":{}}'
  echo "$output"
  [[ "$output" == *"Authentication required"* ]]
}

@test "mcp: authenticated tool call succeeds" {
  create_test_agent

  run mcp_call "$AGENT_TOKEN" "tools/call" '{"name":"whoami","arguments":{}}'
  echo "$output"
  [[ "$output" == *"exported_agent"* ]]
}

@test "mcp: invalid token returns auth error" {
  run mcp_call "invalid-token-value" "tools/call" '{"name":"whoami","arguments":{}}'
  echo "$output"
  [[ "$output" == *"Authentication required"* ]]
}

@test "mcp: clients can initialize and list tools without a session" {
  create_test_agent

  local headers="$BATS_TEST_TMPDIR/initialize.headers"
  run curl -fsS -D "$headers" http://localhost:4200/mcp \
    -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' \
    -H "Authorization: Bearer $AGENT_TOKEN" \
    -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"drua-test","version":"1"}}}'
  [ "$status" -eq 0 ]
  jq -e '.result.capabilities.tools != null' <<< "$output"
  run grep -qi '^mcp-session-id:' "$headers"
  [ "$status" -eq 1 ]

  run mcp_call "$AGENT_TOKEN" "tools/list" '{}'
  [ "$status" -eq 0 ]
  jq -e 'any(.result.tools[]; .name == "whoami")' <<< "$output"
}
