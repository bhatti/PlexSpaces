# Recipe: test an actor

**Goal:** know which test to write for an actor, copy a working one, and run only that test.

**Prerequisites:** [rules.md](rules.md) (no sleeps, scratch ports). Background: [testing.md](../testing.md).

## Pick the test

| You want to check | Write | Needs a node? |
|---|---|---|
| One handler's logic (Rust) | Handler test with `TestServiceLocatorStub` (A) | No |
| Spawn, ask, replies (Rust) | Embedded node test (B) | In-process only |
| Timers, idle timeouts | Paused clock (C) | No |
| A Go, Python or TypeScript actor's logic | Language unit test (D) | No |
| The deployed app over REST, with auth | `test.sh` (E) | Yes, your scratch node |

## A. Handler test, no node

Copied from `sdks/rust/plexspaces-sdk/tests/abstractions_contract_tests.rs`. Dev-dependencies: `plexspaces-actor` with feature `test-support` (as in `sdks/rust/plexspaces-sdk/Cargo.toml`), `plexspaces-sdk` and `tokio` (features `full`). The actor under test:

```rust
#[event_actor]
struct AbstractionsChannel { received: Vec<String> }

#[plexspaces_handlers(event)]
impl AbstractionsChannel {
    #[handler("publish", cast)]
    async fn publish(&mut self, _ctx: &ActorContext, msg: &Message) -> Result<(), BehaviorError> {
        // store "channel:body" from the JSON payload (see the real file for the body)
        Ok(())
    }
}
```

```rust
use plexspaces_actor::{ServiceLocator, TestServiceLocatorStub};
use plexspaces_sdk::{new_message, json, Actor, ActorContext};
use std::sync::Arc;

#[tokio::test]
async fn channel_handles_publish() {
    let mut channel = AbstractionsChannel { received: vec![] };
    let locator: Arc<dyn ServiceLocator> = Arc::new(TestServiceLocatorStub::new());
    let ctx = ActorContext::new("test-node".to_string(), String::new(),
                                "default".to_string(), locator, None);
    let msg = new_message("cast", json!({ "op": "publish", "channel": "alerts", "body": "hello" }));
    channel.handle_message(&ctx, msg).await.expect("publish");
    assert_eq!(channel.received, vec!["alerts:hello".to_string()]);
}
```

## B. Embedded node test

Copied from `sdks/rust/plexspaces-sdk/tests/virtual_actor_registration_tests.rs`. `Counter` is the actor from [write-a-genserver.md](write-a-genserver.md). Tests use `with_in_memory_backends()`; apps use `build_started()`.

```rust
use plexspaces_node::NodeBuilder;
use plexspaces_sdk::{json, spawn, GenServerRef, RequestContext, RequestContextExt, Value};
use std::sync::Arc;

#[tokio::test]
async fn counter_increments() {
    let node = Arc::new(NodeBuilder::new("test-node").with_in_memory_backends().build().await);
    let ctx = RequestContext::new_without_auth("test-tenant".into(), "test-ns".into());
    let r = spawn(&ctx, node.service_locator(), "c1", "test-ns", Counter { count: 0 })
        .await.expect("spawn");
    let counter = GenServerRef::new(r);
    let v: Value = counter.call(&ctx, "increment", &json!({ "amount": 2 })).await.unwrap();
    assert_eq!(v["count"], 2);
}
```

Use a fresh tenant and namespace per test, so tests do not share actors. Put integration tests in `crates/<name>/tests/`; unit tests at the bottom of the source file in `#[cfg(test)] mod tests`.

## C. Time without sleeping

```rust
#[tokio::test(start_paused = true)]
async fn expires() {
    // ... start work that expires after 200 ms ...
    tokio::time::advance(std::time::Duration::from_millis(200)).await;   // instant
    // ... assert it expired ...
}
```

To wait for state changed by another task, use `plexspaces_test_utils::wait::wait_until(HANG_GUARD, || async { cond }).await` (crate `crates/test-utils`; add it under `[dev-dependencies]`). Never `sleep`.

## D. Other languages

```bash
cd examples/go/apps/weather_actor && go test ./... -count=1     # Go: plexspaces.ResetStubs(), then actor.Handle(...)
source ~/venv/bin/activate && python3 -m pytest sdks/python/tests -q   # Python: dispatch_message(actor, "caller", "call", {"op": "get"})
cd examples/typescript/apps/bank_account && node verify.mjs      # TypeScript: actor.handle("", "call", '{"op":"balance"}')
```

Go pattern (from `weather_actor_test.go`): `plexspaces.ResetStubs(); a := newWeatherActor(); a.Init(`{"actor_id":"x","args":{}}`); out := a.Handle("caller","get_weather",`{"city":"Paris"}`)`; unmarshal `out` and assert.

## E. End-to-end `test.sh`

Copy `examples/go/apps/chat_room/test.sh` (or `examples/python/apps/chat_agent/test.sh`). Its skeleton:

1. Make a JWT: `JWT_OUTPUT="$(PLEXSPACES_JWT_PRIVATE_KEY_FILE="$REPO_ROOT/certs/jwt-es256.pem" "$REPO_ROOT/scripts/gen-test-jwt.sh")"; eval "$JWT_OUTPUT"`, then `AUTH_HEADER="Authorization: Bearer $PLEXSPACES_TEST_TOKEN"`. Fail (`exit 1`) if the token is empty.
2. `source examples/test-common.sh`; build; zip the `.wasm` and `app-config.toml`; `deploy_app_to_nodes "$APP_ID" "$APP_ID" "$ZIP" "localhost:$HTTP_PORT" || exit 1`.
3. Ask with `curl -X POST .../api/v1/actors/$APP_ID/$actor/ask?timeout=20 -d '{"op":"..."}'`, unwrap `payload`, and fail on any `error` or `code` key.
4. Call `assert_node_metrics localhost "$HTTP_PORT"` (GET `/metrics`, needs the token).
5. Undeploy at the end.

Run it on your own port: `bash test.sh 8095`. Default ports in some scripts (8091, 8094) belong to the owner; never use them. Multi-node scripts take several ports: `bash test.sh 8095 8096`.

## Verify it worked

```bash
cargo test -p plexspaces-sdk --test virtual_actor_registration_tests    # example of B
cargo test -p plexspaces-sdk --test abstractions_contract_tests         # example of A
```

Both end with `test result: ok`. For your own crate: `cargo test -p <crate> --lib`.

## Common errors

| Error | Cause | Fix |
|---|---|---|
| Flaky test, passes alone, fails in a full run | Sleep or tight timeout | Wait on a signal, or use a paused clock |
| `cannot find ... TestServiceLocatorStub` | `test-support` feature off | Enable it in the dev-dependency |
| Tenant or namespace error in a test | Spawn namespace differs from the context | Use one namespace string |
| `Actor not found` in `test.sh` | App not deployed to this node, or id is `Type:name` | `deploy_app_to_nodes`; use `name:Type` |
| Error JSON counted as success | Check looks only for an `error` key | Also reject `code` |
