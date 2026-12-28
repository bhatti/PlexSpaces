# Rules and pitfalls (checklist)

Read this before writing code. Each line is a rule the framework or its owner enforces. Depth: [actor-system.md](../actor-system.md) section 10, [security.md](../security.md), `PROJECT_CONTEXT.md` section 23.

## Identity and security

- [ ] Every runtime call gets a tenant context: `RequestContext::new_without_auth("my-tenant".into(), "my-ns".into())` (import `RequestContext` and `RequestContextExt` from `plexspaces_sdk`).
- [ ] Never use `RequestContext::system_admin()` in actor or app code. It is the system scope with no tenant, only for node start-up code. Use `RequestContext::new_without_auth(tenant, namespace)`.
- [ ] Make ids with `ulid::Ulid::new().to_string()`, never UUID. Build actor ids with `ActorId::new(...)` or `ActorId::from_canonical(...)`, never `format!`.
- [ ] Say who may call what in the definition, not in handler code: a gRPC method declares `option (plexspaces.security.v1.access)` in its proto; an actor that only some roles may message uses `roles = [..]` (Rust) or the `rbac` facet in `app-config.toml` ([security](../security.md#actor-roles-the-rbac-facet)).
- [ ] `ActorRef::tell(&ctx, msg)` and `ask(&ctx, msg, timeout)` take the context first.

## How to write code

- [ ] Proto first: any new data type or gRPC message goes in a `.proto` file under `proto/plexspaces/`, then regenerate. Rust holds traits and logic only.
- [ ] Use SDK annotations (`#[gen_server_actor]`, `#[event_actor]`, `#[fsm_actor]`, `#[workflow_actor]` with `#[plexspaces_handlers]`). Do not implement the `Actor` trait by hand.
- [ ] Spawn with `spawn`, `spawn_with_facets` or `spawn_with_storage`. Never call `ActorFactory`.
- [ ] Build messages with `call_message(json!(..))` (for `ask`) and `cast_message(json!(..))` (for `tell`). Never write a `Message { .. }` by hand.
- [ ] An actor that declares the `durability` facet must be spawned with `spawn_with_storage`.
- [ ] Never `ask` from an actor to itself. It is refused.
- [ ] Message types starting with `__` are reserved. Do not send them.
- [ ] Do not use `Arc<dyn Any>`, global statics or `lazy_static!` for state. Pass services in.
- [ ] Use separate actor types for separate jobs. Avoid `role` unless one class truly plays two roles.

## HTTP and deployment

- [ ] An actor id in an HTTP path is `name:Type`, for example `agent-1:ChatAgentActor`. The reverse order returns "Actor not found".
- [ ] Ask route: `POST /api/v1/actors/{app_id}/{name:Type}/ask?timeout=20` with a JSON body such as `{"op":"deposit","amount":5}`.
- [ ] Replies are wrapped: `{"actor_id": "...", "payload": {...}}`. Unwrap `payload` before you check fields. An error reply can be `{"code":5,"message":"Actor not found"}` with no `error` key, so check `code` too.
- [ ] `seed_nodes` entries are `host:port` (no `http://`). The node refuses anything else with 403.
- [ ] Multi-node: when an app places shards over the registry (`from_registry`), deploy the same zip to every node, the entry node last (see [deploy-an-app.md](deploy-an-app.md)).
- [ ] Several app-config children that share one `actor_type` are told apart by `role`. A call that omits the role fails with "No spec for behavior class ... matches role".
- [ ] `app-config.toml` is strict. An unknown key, or a `tenant_id` key, fails the deploy. The tenant comes from the JWT.

## WASM guests (Go, Python, TypeScript)

- [ ] Limits per call: 64 MB memory per instance and a fuel budget (default 10 billion) for each message. A trap says `all fuel consumed`. Work in chunks; do not hold 100k items.
- [ ] A guest instance is replaced after each message. Keep state in struct fields that are saved (Go: run `plexspaces-statefile`; Python: `state()`; TypeScript: `this.state`), or in `host.kv`.
- [ ] `ScatterGather` sends the same query to every shard. It does not split data. Send a tiny query (`start_idx`, `count`, `seed`) and let each worker generate or own its share.
- [ ] A call to `host.kv` needs the `keyvalue` facet in the child's `facets` (see the Go weather example).
- [ ] Outbound HTTP only reaches links declared in `[[required_service_links]]`.

## Process (repo owner's rules)

- [ ] Do not ask the owner questions in free text. If a design fork blocks you, stop and report it.
- [ ] Structural changes (new field or method on a shared struct or trait, new trait, new crate dependency, moving a type between crates) need the owner's approval before code. Define each type once; never duplicate a struct or trait across crates.
- [ ] No git commands. One cargo job at a time (`CARGO_BUILD_JOBS=3`). No `make build`, `make test` or `make test-examples` unless asked.
- [ ] Do not delete files, tests or dependencies without approval.
- [ ] Pre-release: no new database migrations (edit the original schema) and no `reserved` or backward-compat fields in protos.
- [ ] Use a scratch port (such as 8095, 8096) for your own nodes; never 8091 or 8094.

## Tests

- [ ] No `sleep` in tests. Wait on a reply, a channel, `plexspaces_test_utils::wait::wait_until`, or a paused clock (`#[tokio::test(start_paused = true)]`, then `tokio::time::advance`).
- [ ] No tight `timeout(Duration::from_millis(N))`. Parallel test load makes it flaky.
- [ ] Run only what you changed: `cargo test -p <crate> --lib`.
- [ ] Never start, stop or deploy to a node on a port that is not yours. Use a scratch port (for example 8095).

## Code and comment style

- [ ] Do not reformat code you did not change. No `cargo fmt` on the whole tree without approval.
- [ ] Comments are short and explain why, not what. Plain words a beginner can follow.
- [ ] Put the SPDX header on new files: `// SPDX-License-Identifier: AGPL-3.0-or-later`.
- [ ] No debug `eprintln!` left in code. No dead code or backward-compat shims.
- [ ] If you change behavior, update the matching doc in `docs/` and the crate README.

## Verify it worked

You can answer yes to every box above that applies, and `cargo check -p <crate>` plus `cargo test -p <crate> --lib` pass for the crates you touched.
