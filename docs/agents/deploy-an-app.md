# Recipe: start a node, deploy an app, run it on several nodes, remove it

**Goal:** run a PlexSpaces node, deploy a WASM application (a `.wasm` plus `app-config.toml`), call an actor, deploy to two nodes, and undeploy.

**Prerequisites:** the node binary `target/debug/plexspaces` exists (the owner builds it; do not run `make build` unless asked). A built `.wasm` from [wasm-actor-go.md](wasm-actor-go.md), [wasm-actor-python.md](wasm-actor-python.md) or [wasm-actor-typescript.md](wasm-actor-typescript.md). Read [rules.md](rules.md).

**Copied from:** `scripts/server.sh`, `examples/test-common.sh` (`deploy_app_to_nodes`, `render_app_config`), `examples/go/apps/chat_room/test.sh` and `undeploy.sh`, and [cli.md](../cli.md). Use a scratch port (8095, 8096) for your own nodes. Never use a port someone else's node may be using (the example scripts default to 8091 and 8094; always pass your own ports).

## 1. Start a node (no auth, for local work)

```bash
AUTH_ENABLED=false ./scripts/server.sh 8095     # log: plexspaces-node-8095.log
```

`server.sh` ends with `tail -f` on the log, so it never returns. Run it in its own terminal, or in the background: `AUTH_ENABLED=false ./scripts/server.sh 8095 > /tmp/server-8095.out 2>&1 &`. It stops whatever listens on that port first, so pick a free one. It starts `plexspaces start --node-id test-node-8095 --listen-addr 0.0.0.0:8095 --release-config release.yaml`. gRPC and HTTP share this one port.

Wait until `curl -s -o /dev/null -w "%{http_code}\n" http://localhost:8095/` prints something other than `000`.

With auth on (the default of `server.sh`, config `release-auth.yaml`), every call needs a JWT. `server.sh` refuses to start unless `PLEXSPACES_OIDC_CLIENT_ID` and `PLEXSPACES_OIDC_CLIENT_SECRET` are set (any non-empty values do for local work). `release-auth.yaml` lists only ports 8091 to 8094 as seeds, so for scratch ports copy it with the ports replaced: `sed 's/8091/8095/g; s/8094/8096/g' release-auth.yaml > /tmp/release-auth-scratch.yaml`, then start with `RELEASE_CONFIG=/tmp/release-auth-scratch.yaml ./scripts/server.sh 8095`. For a first try, prefer `AUTH_ENABLED=false`. `gen-test-jwt.sh` needs the Python `cryptography` package.

```bash
eval "$(PLEXSPACES_JWT_PRIVATE_KEY_FILE=certs/jwt-es256.pem ./scripts/gen-test-jwt.sh)"   # sets PLEXSPACES_TEST_TOKEN
AUTH_HEADER="Authorization: Bearer $PLEXSPACES_TEST_TOKEN"
```

The tenant comes from the token. `gen-test-jwt.sh` makes an admin token (roles `admin,developer`); `PLEXSPACES_TEST_ADMIN=false` drops `admin`, and `PLEXSPACES_TEST_ROLES=operator` sets the roles (needed to call an actor or method that requires a role). Use `${AUTH_HEADER:+-H "$AUTH_HEADER"}` in curl so the header is skipped when empty.

## 2. Package and deploy

The app is a zip with one `.wasm` and `app-config.toml` (keys: [wasm-deployment.md](../wasm-deployment.md#app-configtoml-keys)).

```bash
APP_ID=my-counter-app; PORT=8095
# wasm: Go target/examples/go/my_counter/my_counter.wasm; Python/TypeScript examples/<lang>/apps/my_counter/counter_actor.wasm
# app-config.toml: the one from your language recipe
zip -j /tmp/$APP_ID.zip path/to/counter_actor.wasm app-config.toml
curl -s -X POST "http://localhost:$PORT/api/v1/applications/deploy" \
  ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
  -F "application_id=$APP_ID" -F "name=$APP_ID" -F "version=1.0.0" \
  -F "app_file=@/tmp/$APP_ID.zip"
```

Success: HTTP 200 and `"success": true`. `application_id` may use only `A-Za-z0-9._-` (128 bytes at most) and is also the namespace. CLI equivalent:

```bash
target/debug/plexspaces deploy --node localhost:$PORT --app-id $APP_ID --wasm counter_actor.wasm --config app-config.toml
target/debug/plexspaces list --node localhost:$PORT
```

(CLI with auth: `export PLEXSPACES_TOKEN=<jwt>`.)

## 3. Call an actor

```bash
curl -s -X POST "http://localhost:$PORT/api/v1/actors/$APP_ID/c1:Counter/ask?timeout=20" \
  -H "Content-Type: application/json" ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
  -d '{"op":"increment","amount":5}'
```

The id is `name:Type` (`Type` = `actor_type`). `c1` is any instance name you choose: the language recipes' `app-config.toml` has a `virtual_actor` facet that creates it on the first message; without that facet the id is the child's own `name:actor_type`. The reply is wrapped: `{"actor_id":"...","payload":{"count":5}}`. An error looks like `{"code":5,"message":"Actor not found"}`.

## 4. Several nodes

1. Start a second node on another scratch port (`AUTH_ENABLED=false ./scripts/server.sh 8096`).
2. Put every node in the app's `seed_nodes` as `host:port` (no `http://`). `render_app_config` writes the key for you.
3. Deploy the same zip to every node, the entry node last. Needed when the app places shards over the registry (`from_registry`).

```bash
source examples/test-common.sh           # helper functions; colors and AUTH_HEADER are optional
NODES=(localhost:8095 localhost:8096)
T=$(mktemp -d)
render_app_config app-config.toml "$T/app-config.toml" "${NODES[@]}"
zip -j /tmp/$APP_ID.zip counter_actor.wasm "$T/app-config.toml"
deploy_app_to_nodes "$APP_ID" "$APP_ID" /tmp/$APP_ID.zip "${NODES[@]}"
```

With auth on, API deploys may list only `seed_nodes` named in the release file's `application_seed_node_allowlist` (see [security.md](../security.md#application-seed-nodes)).

## 5. Undeploy

```bash
curl -s -o /dev/null -w "%{http_code}\n" -X DELETE ${AUTH_HEADER:+-H "$AUTH_HEADER"} \
  "http://localhost:$PORT/api/v1/applications/$APP_ID"        # 200, 204 or 404
# or: target/debug/plexspaces undeploy --node localhost:$PORT --app-id $APP_ID
```

Virtual actors stop at undeploy. Ctrl+C only stops the log tail, not the node. Stop your node with `lsof -ti:8095 | xargs kill` (your own port only) or `kill <PID printed by server.sh>`.

## Verify it worked

`plexspaces list --node localhost:8095` shows your app as running, and the ask in step 3 returns a `payload`.

## Common errors

| Error | Cause | Fix |
|---|---|---|
| `Cannot connect` / code `000` | Node not running or wrong port | Start it, check `plexspaces-node-<port>.log` |
| HTTP 401 | Auth on, no token | Set `AUTH_HEADER` (step 1) |
| HTTP 400, unknown key | `app-config.toml` is strict | Fix the key; no `tenant_id` key |
| HTTP 403 on deploy | `seed_nodes` not `host:port` or not allowed | Use `localhost:8096`; check the allowlist |
| HTTP 503 `Retry-After: 5` | 4 deploys already unpacking | Retry |
| `Actor not found` | Wrong `name:Type`, or app not deployed on this node | Fix the id; deploy to every node |
| `No spec for behavior class ... role` | Several children share one `actor_type` | Pass the role |
