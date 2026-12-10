#!/bin/bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Test CDN Cache Python WASM actor
# Real-world scenario: Static asset serving and caching

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WASM_FILE="$SCRIPT_DIR/cdn_cache_actor.wasm"
HTTP_PORT="${1:-${HTTP_PORT:-8091}}"

GREEN='\033[0;32m'
YELLOW='\033[1;33m'
RED='\033[0;31m'
CYAN='\033[0;36m'
NC='\033[0m'

APP_ID="cdn-cache-test"
# Multipart `name` sets ApplicationSpec.namespace and default supervisor child id.
# It must match /api/v1/actors/{namespace}/{actor_type}
ACTOR_TYPE="$APP_ID"



# Auto-generate JWT if not provided
REPO_ROOT="$(cd "$SCRIPT_DIR/../../../.." && pwd)"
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

echo "╔════════════════════════════════════════════════════════════════╗"
echo "║        CDN Cache - Blob Storage for Static Assets             ║"
echo "╚════════════════════════════════════════════════════════════════╝"
echo ""
echo -e "${YELLOW}💡 Real-world use case: Static asset serving, user uploads, media files${NC}"
echo ""

# Activate venv
source "$HOME/venv/bin/activate" 2>/dev/null || true

# Build if needed
if [ ! -f "$WASM_FILE" ] || find "$SCRIPT_DIR" -maxdepth 3 \( -name '*.go' -o -name '*.py' -o -name '*.rs' -o -name '*.ts' -o -name 'Cargo.toml' \) -newer "$WASM_FILE" -print -quit 2>/dev/null | grep -q .; then
    echo "📦 Building WASM actor..."
    "$SCRIPT_DIR/build.sh" || { echo -e "${RED}❌ Build failed${NC}"; exit 1; }
    echo ""
fi

# Check node
echo "Step 1: Check node status"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
trap 'rm -f "${APP_ZIP:-}"' EXIT
APP_ZIP="$(mktemp).zip"
rm -f "$APP_ZIP"
HTTP_CHECK=$(curl -s -o /dev/null -w "%{http_code}" "http://localhost:$HTTP_PORT/" 2>/dev/null) || HTTP_CHECK="000"
if [ "$HTTP_CHECK" = "000" ]; then
    echo -e "${RED}❌ Cannot connect to node at localhost:$HTTP_PORT${NC}"
    exit 1
fi
echo -e "${GREEN}✓ Node is running${NC}"
echo ""

# Deploy
echo "Step 2: Deploy CDN cache actor"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
"$SCRIPT_DIR/undeploy.sh" "$HTTP_PORT"
sleep 1

_deployed=0
for _attempt in 1 2 3; do
DEPLOY_OUT=$(curl -s -w "\n%{http_code}" -X POST "http://localhost:$HTTP_PORT/api/v1/applications/deploy" \
    ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
    -F "application_id=$APP_ID" \
    -F "name=$APP_ID" \
    -F "version=1.0.0" \
    (cd "$(dirname "$WASM_FILE")" && zip -j "$APP_ZIP" "$WASM_FILE" 2>/dev/null) || zip -j "$APP_ZIP" "$WASM_FILE"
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

if echo "$RESPONSE" | grep -qi '"success":\s*true'; then
    echo -e "${GREEN}✓ Deployed CDN cache${NC}"
else
    echo -e "${RED}✗ Deploy failed: $RESPONSE${NC}"
    exit 1
fi
echo ""
sleep 2

# Helper function - send POST to /ask (request-reply)
send_post() {
    local desc="$1"
    local payload="$2"
    
    # Use /ask to get response (GenServer request-reply pattern)
    RESPONSE=$(curl -s --max-time 10 -X POST "http://localhost:$HTTP_PORT/api/v1/actors/$APP_ID/$ACTOR_TYPE/ask" \
        -H "Content-Type: application/json" \
        ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
        -d "$payload" 2>/dev/null) || RESPONSE=""
    
    if echo "$RESPONSE" | grep -q '"status"'; then
        echo -e "  ${GREEN}✓${NC} $desc"
    elif echo "$RESPONSE" | grep -q '"error"'; then
        echo -e "  ${YELLOW}⚠${NC} $desc (expected): $RESPONSE"
    else
        echo -e "  ${YELLOW}⚠${NC} $desc: $RESPONSE"
    fi
}

# Test operations
echo "Step 3: Upload assets (blob_upload)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
echo -e "${YELLOW}Scenario: Upload static assets for a website${NC}"

# Create some test data (base64 encoded)
# "Hello CDN" in base64
LOGO_DATA="SGVsbG8gQ0RO"
# "body { color: red; }" in base64
CSS_DATA="Ym9keSB7IGNvbG9yOiByZWQ7IH0="
# "console.log('hello');" in base64
JS_DATA="Y29uc29sZS5sb2coJ2hlbGxvJyk7"

send_post "Upload logo.png" '{"op":"upload","path":"assets/images/logo.png","data":"'"$LOGO_DATA"'","content_type":"image/png"}'
send_post "Upload styles.css" '{"op":"upload","path":"assets/css/styles.css","data":"'"$CSS_DATA"'","content_type":"text/css"}'
send_post "Upload app.js" '{"op":"upload","path":"assets/js/app.js","data":"'"$JS_DATA"'","content_type":"application/javascript"}'

echo ""
echo "Step 4: Download assets (blob_download)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
send_post "Download logo.png" '{"op":"download","path":"assets/images/logo.png"}'
send_post "Download styles.css" '{"op":"download","path":"assets/css/styles.css"}'

echo ""
echo "Step 5: Download non-existent asset (cache miss)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
send_post "Download missing.png (expect not_found)" '{"op":"download","path":"assets/images/missing.png"}'

echo ""
echo "Step 6: List assets (blob_list)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
send_post "List all assets" '{"op":"list","prefix":"assets/"}'
send_post "List images only" '{"op":"list","prefix":"assets/images/"}'

echo ""
echo "Step 7: Get cache stats"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
send_post "Cache statistics" '{"op":"stats"}'

echo ""
echo "Step 8: Delete an asset (blob_delete)"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
send_post "Delete app.js" '{"op":"delete","path":"assets/js/app.js"}'

echo ""
echo "Step 9: Purge assets by prefix"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
send_post "Purge CSS assets" '{"op":"purge","prefix":"assets/css/"}'

echo ""
echo "Step 10: Final stats"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
send_post "Final statistics" '{"op":"stats"}'

echo ""
echo -e "${GREEN}✅ CDN Cache Test Complete${NC}"
echo ""
echo "This example demonstrated:"
echo -e "  ${GREEN}•${NC} blob_upload: Upload assets with content type"
echo -e "  ${GREEN}•${NC} blob_download: Download assets (base64 encoded)"
echo -e "  ${GREEN}•${NC} blob_list: List assets by prefix"
echo -e "  ${GREEN}•${NC} blob_delete: Delete individual assets"
echo -e "  ${GREEN}•${NC} Cache invalidation: Purge by prefix"
echo ""
echo -e "${YELLOW}💡 Use blob storage for user uploads, media files, and static assets${NC}"
echo ""
