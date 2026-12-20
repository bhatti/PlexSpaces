#!/usr/bin/env bash
# Shared helpers for every examples/<lang>/apps/*/test.sh (deploy, registry wait, application metrics).
# shellcheck shell=bash
#
# Source from a per-app test script:
#   SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
#   _EXAMPLES_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
#   # shellcheck source=/dev/null
#   source "${_EXAMPLES_ROOT}/test-common.sh"
#
# Application list: use gRPC ApplicationService.ListApplications (see application.proto).
# scripts/server.sh: gRPC and HTTP share a single port — grpc_port equals http_port.

# Fetch JSON shaped like ListApplicationsResponse: { "applications": [ ... ApplicationInfo ... ] }.
# Uses the PlexSpaces CLI (`plexspaces list --json`), which calls gRPC ListApplications — not HTTP.
#
# Arg: base URL with no trailing slash, e.g. http://localhost:8091 (gRPC and HTTP share this port).
# Optional: set PLEXSPACES to the CLI binary path (default: repo target/debug/plexspaces).
fetch_applications_list_json() {
  local base="${1:?base URL required}"
  local host port grpc_port repo_root cli
  if [[ "$base" =~ ^https?://([^:/]+):([0-9]+) ]]; then
    host="${BASH_REMATCH[1]}"
    port="${BASH_REMATCH[2]}"
    grpc_port=$port
  else
    echo '{"applications":[]}'
    return 0
  fi
  repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
  cli="${PLEXSPACES:-$repo_root/target/debug/plexspaces}"
  if [ ! -f "$cli" ]; then
    echo "fetch_applications_list_json: CLI not found at $cli (set PLEXSPACES or cargo build -p plexspaces-cli)" >&2
    echo '{"applications":[]}'
    return 0
  fi
  "$cli" list --node "${host}:${grpc_port}" --json 2>/dev/null || echo '{"applications":[]}'
}

# Count active (status=2) nodes visible from a given node's registry.
# Args: host port [auth_header]
# Prints: integer count
list_registered_node_count() {
  local host="$1" port="$2"
  local raw
  raw="$(curl -s --connect-timeout 5 --max-time 15 "http://${host}:${port}/api/v1/nodes?page_size=100" \
    ${AUTH_HEADER:+-H "$AUTH_HEADER"} 2>/dev/null || true)"
  # With authentication on, GET /api/v1/nodes is system-only (cluster topology) and answers
  # every user token 403, so the peers cannot be counted from a test token. Count the nodes of
  # NODE_LIST that answer an authenticated request instead; the peer connection itself is made
  # by the deploy (seed_nodes) and exercised by the test's cross-node steps.
  if [[ "$raw" == *"not available to user tokens"* ]]; then
    local reachable=0 n
    for n in "${NODE_LIST[@]}"; do
      if [[ "$(curl -s -o /dev/null -w '%{http_code}' --connect-timeout 5 --max-time 15 \
        ${AUTH_HEADER:+-H "$AUTH_HEADER"} "http://${n}/api/v1/dashboard/summary")" == "200" ]]; then
        reachable=$((reachable + 1))
      fi
    done
    echo "$reachable"
    return 0
  fi
  RAW_RESPONSE="$raw" python3 - <<'PY'
import json, os
raw = os.environ.get("RAW_RESPONSE", "").strip()
if not raw:
    print(0)
    raise SystemExit(0)
try:
    payload = json.loads(raw)
except Exception:
    print(0)
    raise SystemExit(0)
nodes = payload.get("nodes", [])
if not isinstance(nodes, list):
    print(0)
    raise SystemExit(0)
active = [n for n in nodes if n.get("status") == 2]
print(len(active))
PY
}

# Poll all nodes in NODE_LIST until each sees at least $expected active peers.
# Exits non-zero with diagnostic dump if convergence doesn't happen in time.
# Args: expected_count [max_attempts=5] [sleep_seconds=2]
# Requires: NODE_LIST array, AUTH_HEADER (optional), YELLOW/RED/GREEN/NC color vars.
wait_for_registry_membership() {
  local expected="$1"
  local attempts="${2:-5}"
  local sleep_s="${3:-2}"

  for attempt in $(seq 1 "$attempts"); do
    local ready=true
    for node in "${NODE_LIST[@]}"; do
      local host="${node%%:*}"
      local port="${node##*:}"
      local count
      count="$(list_registered_node_count "$host" "$port")"
      if [[ "$count" -lt "$expected" ]]; then
        ready=false
        echo -e "  ${YELLOW:-}Registry on ${host}:${port} sees ${count}/${expected} nodes (attempt ${attempt}/${attempts})...${NC:-}"
        break
      fi
    done
    if [[ "$ready" == "true" ]]; then
      return 0
    fi
    sleep "$sleep_s"
  done

  echo -e "${RED:-}Node registry did not converge to ${expected} nodes${NC:-}"
  for node in "${NODE_LIST[@]}"; do
    local host="${node%%:*}"
    local port="${node##*:}"
    echo "  Registered nodes from http://${host}:${port}/api/v1/nodes"
    curl -s --connect-timeout 5 --max-time 30 "http://${host}:${port}/api/v1/nodes?page_size=100" \
      ${AUTH_HEADER:+-H "$AUTH_HEADER"} | python3 -m json.tool 2>/dev/null | sed 's/^/    /' || echo "    (request failed)"
  done
  return 1
}

# Checks the node's Prometheus exposition (`GET /metrics`, needs the caller's token): HTTP 200
# and at least one `plexspaces_` series. (There is no `/api/v1/metrics` route.)
# Args: host port
# Requires: AUTH_HEADER (optional), RED/NC color vars.
assert_node_metrics() {
  local host="$1" port="$2" body code
  body="$(mktemp)"
  code="$(curl -s -o "$body" -w "%{http_code}" --max-time 10 \
    ${AUTH_HEADER:+-H "$AUTH_HEADER"} "http://${host}:${port}/metrics" 2>/dev/null)" || code="000"
  if [ "$code" != "200" ]; then
    echo -e "${RED:-}FAIL [metrics]: /metrics answered HTTP $code${NC:-}"
    rm -f "$body"
    return 1
  fi
  if ! grep -q '^plexspaces_' "$body"; then
    echo -e "${RED:-}FAIL [metrics]: /metrics has no plexspaces_ series${NC:-}"
    rm -f "$body"
    return 1
  fi
  echo "  ✓ metrics: $(grep -c '^plexspaces_' "$body") plexspaces_ series"
  rm -f "$body"
}

# Deploys an application zip to every node, the first (entry) node last, so a shard group that
# the entry node spreads over the registry finds the application on each node it places a
# shard on. An older deployment is removed first. Retries a deploy up to three times.
# Args: app_id app_name zip node...   (nodes as host:port)
# Requires: AUTH_HEADER (optional), RED/GREEN/NC color vars.
# Returns: 1 (after printing the failure) when a node refuses the deploy.
deploy_app_to_nodes() {
  local app_id="$1" app_name="$2" zip="$3"
  shift 3
  local entry="$1" node attempt out code
  local others=()
  for node in "$@"; do
    curl -s -X DELETE "http://${node}/api/v1/applications/${app_id}" \
      ${AUTH_HEADER:+-H "$AUTH_HEADER"} >/dev/null 2>&1 || true
    if [ "$node" != "$entry" ]; then others+=("$node"); fi
  done
  for node in ${others[@]+"${others[@]}"} "$entry"; do
    code=000
    for attempt in 1 2 3; do
      out="$(curl -s --connect-timeout 10 --max-time 180 -w "\n%{http_code}" -X POST \
        "http://${node}/api/v1/applications/deploy" ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
        -F "application_id=$app_id" -F "name=$app_name" -F "version=1.0.0" \
        -F "app_file=@$zip" 2>&1)" || true
      code="$(echo "$out" | tail -n1)"
      if [ "$code" = "200" ] && echo "$out" | grep -qE '"success"[[:space:]]*:[[:space:]]*true'; then
        break
      fi
      code=000
      sleep 3
    done
    if [ "$code" != "200" ]; then
      echo -e "${RED:-}Deploy to ${node} failed: $(echo "$out" | sed '$d')${NC:-}"
      return 1
    fi
    echo -e "  ${GREEN:-}Deployed ${app_id} to ${node}${NC:-}"
  done
}

# Writes `dst` as a copy of the app config `src` whose `seed_nodes` are exactly the given nodes,
# so the application connects to those nodes on deploy and to no others (the node refuses seeds
# that are not in its own `cluster_seed_nodes`). Adds the key after `version` (else before the first table) when absent.
# Args: src dst node...   (nodes as host:port)
render_app_config() {
  local src="$1" dst="$2" list="" sep="" node
  shift 2
  for node in "$@"; do
    list="${list}${sep}\"${node}\""
    sep=", "
  done
  python3 - "$src" "$dst" "$list" <<'PY'
import pathlib, re, sys
src, dst, seeds = sys.argv[1:4]
line = f"seed_nodes = [{seeds}]"
lines = pathlib.Path(src).read_text().splitlines()
# Only the top level (before the first table) is the app's own settings.
top = next((i for i, t in enumerate(lines) if t.lstrip().startswith("[")), len(lines))
found = next((i for i in range(top) if re.match(r"\s*seed_nodes\s*=", lines[i])), None)
if found is not None:
    lines[found] = line
else:
    at = next((i + 1 for i in range(top) if re.match(r"\s*version\s*=", lines[i])), top)
    lines.insert(at, line)
pathlib.Path(dst).write_text("\n".join(lines) + "\n")
PY
}
