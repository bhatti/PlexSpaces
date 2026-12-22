# Recipe: an actor whose state survives crashes (durability)

**Goal:** a bank account whose balance and history are journaled, so a restarted actor replays them and carries on.

**Prerequisites:** [write-a-genserver.md](write-a-genserver.md). Background: [durability.md](../durability.md) and [actor-system.md](../actor-system.md) section 7.

**Copied from:** `examples/rust/embedded/bank_account/src/main.rs` and its `Cargo.toml`.

## How it works (short)

The `durability` facet writes each message to a **journal** before the handler runs, and every N messages saves a **checkpoint** (a snapshot of state). After a crash it loads the last checkpoint and replays the later journal entries. A message that was in flight at the crash is delivered again, so write handlers that are safe to repeat.

## Steps

1. Start from the skeleton of [write-a-genserver.md](write-a-genserver.md). In `Cargo.toml` keep the `plexspaces-journaling` dependency (the bank_account file has it, plus `chrono` and `ulid`).

2. Declare the facet on the actor. The state struct must derive `Serialize`/`Deserialize` so it can be snapshotted.

```rust
use plexspaces_journaling::SqliteJournalStorage;
use plexspaces_sdk::{
    gen_server_actor, json, plexspaces_handlers, spawn_with_storage, ActorContext,
    BehaviorError, GenServerRef, JournalStorage, Message, NodeBuilder, RequestContext,
    RequestContextExt, Value,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct AccountState { account_id: String, balance: f64 }

#[gen_server_actor(facets = ["durability"])]
struct BankAccount { state: AccountState }

#[plexspaces_handlers(gen_server)]
impl BankAccount {
    #[handler("deposit")]
    async fn deposit(&mut self, _ctx: &ActorContext, msg: &Message)
        -> Result<Value, BehaviorError> {
        #[derive(Deserialize)]
        struct Req { amount: f64 }
        let req: Req = serde_json::from_slice(&msg.payload)
            .map_err(|e| BehaviorError::ProcessingError(format!("bad request: {e}")))?;
        if req.amount <= 0.0 {
            return Err(BehaviorError::ProcessingError("amount must be positive".into()));
        }
        self.state.balance += req.amount;
        Ok(json!({ "balance": self.state.balance }))
    }

    #[handler("get_balance")]
    async fn get_balance(&mut self, _ctx: &ActorContext, _msg: &Message)
        -> Result<Value, BehaviorError> {
        Ok(json!({ "balance": self.state.balance }))
    }
}
```

3. In `main`, create storage and spawn with `spawn_with_storage` (not `spawn`):

```rust
let node = NodeBuilder::new("bank-node").with_clustering_enabled(false).build_started().await;
let ctx = RequestContext::new_without_auth("banking-tenant".into(), "accounts".into());

// ":memory:" is for demos. Production: a file path (SQLite) or PostgreSQL.
let storage: Arc<dyn JournalStorage> = Arc::new(SqliteJournalStorage::new(":memory:").await?);
let account_ref = spawn_with_storage(
    &ctx, node.service_locator(), "account-123", "accounts",
    BankAccount { state: AccountState { account_id: "account-123".into(), balance: 0.0 } },
    storage.clone(),
).await?;
let account = GenServerRef::new(account_ref);
let r: Value = account.call(&ctx, "deposit", &json!({ "amount": 100.0 })).await?;
assert_eq!(r["balance"], 100.0);
```

4. For a deployed (WASM) application, declare the facet in `app-config.toml` instead, inside the child's `[[supervisor.children]]` table (next to `name` and `actor_type`):

```toml
facets = [
  { type = "durability", priority = 90, config = { checkpoint_interval = 100 } }
]
```

`checkpoint_interval` is the number of journal entries between snapshots. Smaller means faster recovery and more writes.

## Verify it worked

```bash
cd examples/rust/embedded/bank_account && cargo run
```

Expect `Initial deposit: $10000.00` and `Journal contains 1001 transactions`. Note: that example reads the history back to show it was journaled. It does not kill and restart the actor, so treat it as proof of journaling, not of recovery. To prove recovery in your own code, stop the actor, spawn again with the same `storage` and name, and call `get_balance`; the balance must come back from the journal.

## Common errors

| Error | Cause | Fix |
|---|---|---|
| State is lost after restart | Used `spawn` for a durable actor, or a new `:memory:` storage each time | Use `spawn_with_storage` with the same storage |
| Balance doubles after a crash | Handler is not safe to repeat | Make the handler idempotent (use a request id) |
| Compile error: `JournalStorage` not found | Missing import or dependency | `use plexspaces_sdk::JournalStorage;` and keep `plexspaces-journaling` |
| Side effects run twice on replay | Direct I/O inside a handler | Do side effects through the journaled `ctx.run(...)` (see durability.md) |
| WASM actor ignores durability | Facet missing from `app-config.toml` | Add the `durability` facet to the child |
