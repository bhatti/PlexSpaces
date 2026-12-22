# Recipe: write an actor in Python (WASM) and deploy it

**Goal:** a Python counter actor with saved state, compiled to WASM, deployed to a node and called over REST.

**Prerequisites:** Python 3.11 or newer in a virtualenv; a node you started ([deploy-an-app.md](deploy-an-app.md)). Read [rules.md](rules.md).

**Copied from:** `examples/python/apps/bank_account/account_actor.py` (decorators, state), `examples/python/apps/chat_agent/` (`host.kv`, `app-config.toml`, ask via REST, `build.sh`). SDK source: `sdks/python/plexspaces`.

## Steps

1. Copy the skeleton.

```bash
cd examples/python/apps && mkdir my_counter
cp chat_agent/build.sh my_counter/ && cp bank_account/undeploy.sh my_counter/
cd my_counter
perl -pi -e 's/chat_agent/counter/g; s/ChatAgent/Counter/g' build.sh
perl -pi -e 's/bank-test/my-counter-app/g' undeploy.sh
```

`build.sh` now sets `ACTOR_NAME="counter"`: it compiles `counter.py` to `counter_actor.wasm`.

2. Write `counter.py`. Fields made with `state(...)` are saved and restored by the runtime. `@handler("op")` is the `"op"` a caller sends; arguments come from the JSON body.

```python
# SPDX-License-Identifier: AGPL-3.0-or-later
from plexspaces import actor, state, handler, init_handler, host


@actor
class Counter:
    actor_id: str = state(default="")
    count: int = state(default=0)

    @init_handler
    def on_init(self, config: dict):
        self.actor_id = config.get("actor_id", "")

    @handler("increment")
    def increment(self, amount: int = 1) -> dict:
        if amount <= 0:
            return {"error": "invalid_amount"}
        self.count += amount
        host.kv.put("last_count", str(self.count))   # host KV store
        return {"count": self.count}

    @handler("get")
    def get(self) -> dict:
        return {"count": self.count}
```

For durable state, use `@actor(facets=["durability"])` and add the facet in `app-config.toml` (below).

3. Write `app-config.toml`. `actor_type` must equal the class name.

```toml
version = "1.0.0"

[supervisor]
strategy = "one_for_one"
max_restarts = 5
max_restart_window_seconds = 60

[[supervisor.children]]
name = "Counter"
actor_type = "Counter"
restart = "permanent"
shutdown_timeout_seconds = 10
facets = [
  { type = "virtual_actor", priority = 100, config = { idle_timeout = "30m", activation_strategy = "lazy" } },
  { type = "keyvalue", priority = 80 }
]
```

4. Build:

```bash
python3 -m venv ~/venv && source ~/venv/bin/activate     # once
./build.sh      # installs the SDK (pip install -e sdks/python), then runs: plexspaces-py build counter.py -o counter_actor.wasm --wit-dir <repo>/wit/plexspaces-actor
```

5. Deploy and call ([deploy-an-app.md](deploy-an-app.md)): zip the `.wasm` with `app-config.toml`, then
`POST /api/v1/actors/my-counter-app/c1:Counter/ask?timeout=20` with body `{"op":"increment","amount":5}`.

`c1` is any instance name you choose: the `virtual_actor` facet in `app-config.toml` creates it on the first message. Without that facet the id is the child's own `name:actor_type`.


## Host calls for state (Python)

`host.kv.put(key, value)`, `host.kv.get(key)`, `host.kv.delete(key)`, `host.kv.list(prefix)` (returns a list), `host.kv.put_json(key, obj)`, `host.kv.get_json(key)`; `host.now_ms()`; `host.info("msg")`; `host.send(target, msg_type, payload)`; `host.ask(target, msg_type, payload, timeout_ms=5000)`; `host.alarm.set(ts_ms)` (needs the `reminder` facet).

## Verify it worked

Unit check without a node (see [test-an-actor.md](test-an-actor.md)):

```bash
source ~/venv/bin/activate && python3 -m pytest sdks/python/tests/test_abstractions_contract.py -q
```

After deploy the ask returns `{"actor_id":"...","payload":{"count":5}}`.

## Common errors

| Error | Cause | Fix |
|---|---|---|
| `ModuleNotFoundError: plexspaces` | SDK not installed | `pip install -e sdks/python --no-build-isolation` |
| `Actor not found` | Wrong id order | Use `name:Type`, `Type` = class name |
| State resets every call | Plain attribute instead of `state()` | Declare saved fields with `state(default=...)` |
| `host.kv` call fails | `keyvalue` facet missing | Add it to the child's `facets` |
| Handler gets wrong arguments | Argument name differs from the JSON key | Match names, give defaults |
| Deploy rejected, unknown key | `app-config.toml` is strict | See the keys table in [wasm-deployment.md](../wasm-deployment.md#app-configtoml-keys) |
