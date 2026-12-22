# PlexSpaces Python SDK

Write a WASM actor as a plain Python class with decorators, then compile it with `plexspaces-py` (componentize-py). Python 3.11+. Step by step: [recipe](../../docs/agents/wasm-actor-python.md). Overview: [docs/sdk.md](../../docs/sdk.md); WASM model: [polyglot](../../docs/polyglot.md).

## Install

```bash
source ~/venv/bin/activate
pip install -e "sdks/python[dev]"      # from the repo root
```

## First actor

```python
from plexspaces import actor, state, handler

@actor
class BankAccount:
    balance: int = state(default=0)

    @handler("deposit")
    def deposit(self, amount: int) -> dict:
        self.balance += amount
        return {"balance": self.balance}

    @handler("balance", "get")
    def get_balance(self) -> dict:
        return {"balance": self.balance}
```

Fields made with `state(...)` are saved and restored by the runtime. Build: `plexspaces-py build bank_account.py -o bank_account_actor.wasm`. Deploy a zip of the `.wasm` plus optional `app-config.toml`: [deploy-an-app](../../docs/agents/deploy-an-app.md).

## Decorators

| Decorator | Behavior |
|---|---|
| `@actor`, `@gen_server_actor` | GenServer; handlers default to request-reply (`call`) |
| `@event_actor` | GenEvent; fire-and-forget (`cast`) |
| `@fsm_actor`, `@fsm_actor(states=[...], initial="...")` | GenStateMachine |
| `@workflow_actor` with `@run_handler`, `@signal_handler("n")`, `@query_handler("n")` | Durable workflow |
| `@handler(*msg_types)` | Route those message types to the method |
| `@init_handler` | Runs once at start |
| `@actor(facets=["durability"])` | Declares facets; also add them in `app-config.toml` |

WASM durability here is checkpoint based (get/set state, `WasmConfig.durability_enabled`), not the Rust `DurabilityFacet`. Ask is HTTP GET and tell is POST; see [message-routing](../../docs/message-routing.md).

## Host functions (`from plexspaces import host`)

| Area | Calls |
|---|---|
| Messaging | `host.send(to, msg_type, payload)`, `host.ask(to, msg_type, payload, timeout_ms=5000)`, `host.self_id()` |
| Lifecycle | `host.spawn(module_ref, actor_name="", role="", args=None)`, `host.stop(id)`, `host.link/unlink/monitor/demonitor` |
| Timers, time, log | `host.send_after(delay_ms, msg_type, payload)`, `host.now_ms()`, `host.info/debug/warn/error(msg)` |
| Storage | `host.kv` (`get`, `put`, `delete`, `list`, `put_with_ttl`, `cas`, `increment`), `host.kv_get_json` / `host.kv_put_json`, `host.blob` (`upload`, `download`, `delete`, `list`) |
| Coordination | `host.ts` (tuple space: `write`, `read`, `take`, `read_all`), `host.lock_acquire/lock_release/lock_renew` (or `host.locks`), `host.process_groups` (`join`, `leave`, `members`, `first`, `broadcast`) |
| Durability | `host.durability` (own event log and replay-safe side effects), `host.tasks` (background tasks) |
| Shards and metrics | `host.create_shard_group`, `scatter_gather`, `map_shard_group`, `barrier_shard_group`, `incr_counter(s)`, `application_get_status` |
| Registry | `host.registry` (`register`, `lookup`, `discover`, `discover_all`, `heartbeat`) |

A shard-group `scatter_gather` broadcasts one query to every shard; it does not split a payload. Argument shapes, return values and replay rules: [docs/sdk.md](../../docs/sdk.md#cross-sdk-consistency-tier-1-ergonomics-helpers).

## Typed models and tests

`make proto` or `make proto-python` generates betterproto classes under `plexspaces/generated/`; `plexspaces.workflow.RetryConfig` is proto-shaped. Tests: `cd sdks/python && pytest` (run by `make test`). Also in this package: `ws_thin_client.py`, a WebSocket thin-node client (no WASM hosting).

License: AGPL-3.0-or-later.
