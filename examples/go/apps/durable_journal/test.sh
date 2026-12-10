#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Durable journal (Go WASM): charge once per order (replay-safe side effect), keep an audit
# trail in the actor's own event log, read it back and compact it.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
WASM_FILE="$REPO_ROOT/target/examples/go/durable_journal/ledger_actor.wasm"
CONFIG_FILE="$SCRIPT_DIR/app-config.toml"
HTTP_PORT="${1:-${HTTP_PORT:-8091}}"

APP_ID="durable-journal-go"
LEDGER="ledger:durable_journal_wasm"

GREEN='\033[0;32m'
RED='\033[0;31m'
NC='\033[0m'

# Auto-generate JWT if not provided
if [ -z "${PLEXSPACES_TEST_TOKEN:-}" ] && [ -f "$REPO_ROOT/scripts/gen-test-jwt.sh" ]; then
  source ~/venv/bin/activate 2>/dev/null || true
  echo "Generating JWT token..."
  JWT_OUTPUT="$(PLEXSPACES_JWT_PRIVATE_KEY_FILE="$REPO_ROOT/certs/jwt-es256.pem" "$REPO_ROOT/scripts/gen-test-jwt.sh")" || { echo "ERROR: gen-test-jwt.sh failed"; exit 1; }
  eval "$JWT_OUTPUT"
  if [ -z "${PLEXSPACES_TEST_TOKEN:-}" ]; then
    echo "ERROR: gen-test-jwt.sh failed to set PLEXSPACES_TEST_TOKEN"
    echo "Output was: $JWT_OUTPUT"
    exit 1
  fi
fi
export AUTH_HEADER=""
if [ -n "${PLEXSPACES_TEST_TOKEN:-}" ]; then
  AUTH_HEADER="Authorization: Bearer $PLEXSPACES_TEST_TOKEN"
fi

send_actor() {
  local actor="$1" payload="$2" timeout="${3:-20}"
  curl -s --max-time "$timeout" -X POST \
    "http://localhost:$HTTP_PORT/api/v1/actors/$APP_ID/$actor/ask?timeout=$timeout" \
    -H "Content-Type: application/json" \
    ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
    -d "$payload" 2>/dev/null || echo '{"error":"timeout"}'
}

extract_payload_json() {
  local raw="$1"
  RAW_RESPONSE="$raw" python3 - <<'PY'
import json, os
raw = os.environ["RAW_RESPONSE"]
data = json.loads(raw)
payload = data.get("payload", data)
if isinstance(payload, str):
    try:
        payload = json.loads(payload)
    except Exception:
        payload = {"value": payload}
print(json.dumps(payload))
PY
}

assert_actor_ok() {
  local step_name="$1"
  local json_raw="$2"
  if ! ASSERT_STEP="$step_name" ASSERT_JSON="$json_raw" python3 - <<'PY'
import json, os, sys
raw = os.environ.get("ASSERT_JSON", "")
step = os.environ.get("ASSERT_STEP", "?")
try:
    d = json.loads(raw)
except json.JSONDecodeError as e:
    print(f"FAIL [{step}]: invalid JSON: {e}", file=sys.stderr)
    sys.exit(1)
def deep_err(obj):
    if isinstance(obj, dict):
        if obj.get("success") is False:
            if obj.get("error"):
                return str(obj["error"])
            if obj.get("error_message"):
                return str(obj["error_message"])
            payload = obj.get("payload")
            if isinstance(payload, dict) and payload.get("error"):
                return str(payload["error"])
            return "request failed"
        if obj.get("status") == "error":
            return str(obj.get("error") or obj.get("error_message") or "error status")
        if obj.get("error"):
            return str(obj["error"])
        for v in obj.values():
            e = deep_err(v)
            if e:
                return e
    elif isinstance(obj, list):
        for item in obj:
            e = deep_err(item)
            if e:
                return e
    return None
err = deep_err(d)
if err:
    print(f"FAIL [{step}]: {err}", file=sys.stderr)
    sys.exit(1)
PY
  then
    echo -e "${RED}Assertion failed: $step_name${NC}"
    echo "  Raw: $(echo "$json_raw" | head -c 400)"
    exit 1
  fi
}

# Asserts that the payload field `field` (dotted path) of `json_raw` equals `expected`.
assert_field() {
  local step_name="$1" json_raw="$2" field="$3" expected="$4" parsed actual
  parsed="$(extract_payload_json "$json_raw")"
  actual="$(PARSED="$parsed" FIELD="$field" python3 - <<'PY'
import json, os
value = json.loads(os.environ["PARSED"])
for part in os.environ["FIELD"].split("."):
    if isinstance(value, dict):
        value = value.get(part)
    elif isinstance(value, list) and part.isdigit() and int(part) < len(value):
        value = value[int(part)]
    else:
        value = None
        break
if isinstance(value, bool):
    print(str(value).lower())
elif value is None:
    print("")
else:
    print(value)
PY
)"
  if [ "$actual" != "$expected" ]; then
    echo -e "${RED}FAIL [$step_name]: $field = '$actual', expected '$expected'${NC}"
    echo "  Raw: $(echo "$json_raw" | head -c 400)"
    exit 1
  fi
}

echo "Step 1: Build WASM"
"$SCRIPT_DIR/build.sh"
if [ ! -f "$WASM_FILE" ]; then
  echo -e "${RED}Build did not produce $WASM_FILE${NC}"
  exit 1
fi

trap 'rm -f "${APP_ZIP:-}"' EXIT
APP_ZIP="$(mktemp).zip"
rm -f "$APP_ZIP"
zip -j "$APP_ZIP" "$WASM_FILE" "$CONFIG_FILE" >/dev/null
HTTP_CHECK=$(curl -s -o /dev/null -w "%{http_code}" "http://localhost:$HTTP_PORT/" 2>/dev/null) || HTTP_CHECK="000"
if [ "$HTTP_CHECK" = "000" ]; then
  echo -e "${RED}Start a PlexSpaces node and re-run: ./scripts/server.sh $HTTP_PORT${NC}"
  exit 1
fi

echo "Step 2: Deploy application"
"$SCRIPT_DIR/undeploy.sh" "$HTTP_PORT"
_deployed=0
for _attempt in 1 2 3; do
  DEPLOY_OUT=$(curl -s -w "\n%{http_code}" -X POST "http://localhost:$HTTP_PORT/api/v1/applications/deploy" \
    ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
    -F "application_id=$APP_ID" \
    -F "name=durable-journal-go" \
    -F "version=1.0.0" \
    -F "app_file=@$APP_ZIP" 2>&1) || true
  HTTP_CODE=$(echo "$DEPLOY_OUT" | tail -n1)
  RESPONSE=$(echo "$DEPLOY_OUT" | sed '$d')
  if [ "$HTTP_CODE" = "200" ] && echo "$RESPONSE" | grep -qE '"success"[[:space:]]*:[[:space:]]*true'; then
    _deployed=1
    break
  fi
  echo "  Deploy attempt $_attempt failed, retrying in 3s..."
  sleep 3
done
if [ "$_deployed" -eq 0 ]; then
  echo -e "${RED}Deploy failed: $RESPONSE${NC}"
  exit 1
fi

echo "Step 3: Charge two orders (side effect + audit event each)"
for n in 1 2; do
  R="$(send_actor "$LEDGER" "{\"op\":\"charge\",\"order_id\":\"order-$n\",\"cents\":500}" 20)"
  assert_actor_ok "charge order-$n" "$R"
  assert_field "charge order-$n" "$R" "ok" "true"
  assert_field "charge order-$n" "$R" "sequence" "$n"
  assert_field "charge order-$n" "$R" "receipt.charge_id" "ch-order-$n"
  echo "  ✓ order-$n charged, event $n journaled"
done

echo "Step 4: Read the audit trail back"
R="$(send_actor "$LEDGER" '{"op":"history","from":0}' 20)"
assert_actor_ok "history" "$R"
assert_field "history" "$R" "events.0.event_type" "charged"
assert_field "history" "$R" "events.1.sequence" "2"
assert_field "history" "$R" "next_sequence" "0"
echo "  ✓ two events in order"

echo "Step 5: Status (newest sequence, not replaying)"
R="$(send_actor "$LEDGER" '{"op":"status"}' 20)"
assert_actor_ok "status" "$R"
assert_field "status" "$R" "last_sequence" "2"
assert_field "status" "$R" "is_replaying" "false"
echo "  ✓ last_sequence 2"

echo "Step 6: Compact through sequence 1 (the newest event always stays)"
R="$(send_actor "$LEDGER" '{"op":"compact","through":1}' 20)"
assert_actor_ok "compact" "$R"
assert_field "compact" "$R" "deleted" "1"
R="$(send_actor "$LEDGER" '{"op":"compact","through":2}' 20)"
if ! echo "$R" | grep -q 'invalid-argument'; then
  echo -e "${RED}FAIL [compact newest]: expected invalid-argument, got: $(echo "$R" | head -c 300)${NC}"
  exit 1
fi
R="$(send_actor "$LEDGER" '{"op":"history","from":0}' 20)"
assert_actor_ok "history after compact" "$R"
assert_field "history after compact" "$R" "events.0.sequence" "2"
echo "  ✓ compaction deleted one event and kept the newest"

echo "Step 7: Node metrics"
M_CODE=$(curl -s -o /tmp/durable_journal_metrics.$$ -w "%{http_code}" --max-time 10 \
  ${AUTH_HEADER:+-H "$AUTH_HEADER"} "http://localhost:$HTTP_PORT/api/v1/metrics" 2>/dev/null) || M_CODE="000"
if [ "$M_CODE" != "200" ]; then
  echo -e "${RED}FAIL [metrics]: /api/v1/metrics answered HTTP $M_CODE${NC}"
  rm -f /tmp/durable_journal_metrics.$$
  exit 1
fi
rm -f /tmp/durable_journal_metrics.$$
echo "  ✓ metrics endpoint OK"

echo ""
echo -e "${GREEN}Go durable journal example passed${NC}"
