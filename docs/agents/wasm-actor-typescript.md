# Recipe: write an actor in TypeScript (WASM) and deploy it

**Goal:** a TypeScript counter actor, bundled and compiled to a WASM component, deployed to a node and called over REST.

**Prerequisites:** Node.js and npm; a node you started ([deploy-an-app.md](deploy-an-app.md)). Read [rules.md](rules.md).

**Copied from:** `examples/typescript/apps/chat_agent` (`chat_agent_actor.ts`, `build.sh`, `build-bundle.mjs`, `package.json`, `tsconfig.json`, `app-config.toml`, `test.sh`) and `examples/typescript/apps/bank_account/verify.mjs` (in-process check). SDK source: `sdks/typescript/src`.

## Steps

1. Copy the build files and rename them.

```bash
cd examples/typescript/apps && mkdir my_counter
cp chat_agent/{build.sh,build-bundle.mjs,package.json,tsconfig.json} my_counter/
cp bank_account/undeploy.sh my_counter/
cd my_counter
perl -pi -e 's/chat_agent/counter/g; s/ChatAgent/Counter/g; s/ts-chat-agent/ts-counter/g' build.sh build-bundle.mjs package.json tsconfig.json
perl -pi -e 's/bank-test-ts/my-counter-app/g' undeploy.sh
```

Now the source file is `counter_actor.ts` and the output is `counter_actor.wasm` in this directory.

2. Write `counter_actor.ts`. A method named `on` + the capitalized op handles that op: `"increment"` goes to `onIncrement`, `"get_history"` to `onGet_history`. State lives in `this.state` and is saved by the runtime.

```ts
// SPDX-License-Identifier: AGPL-3.0-or-later
import { PlexSpacesActor, host } from "@plexspaces/sdk";

interface CounterState {
  [key: string]: unknown;
  actor_id: string;
  count: number;
}

class Counter extends PlexSpacesActor<CounterState> {
  getDefaultState(): CounterState {
    return { actor_id: "", count: 0 };
  }

  protected override onInit(config: Record<string, unknown>): void {
    this.state.actor_id = String(config.actor_id ?? "");
  }

  onIncrement(payload: Record<string, unknown>): Record<string, unknown> {
    const amount = Number(payload.amount ?? 1);
    if (amount <= 0) return { error: "invalid_amount" };
    this.state.count += amount;
    host.kv.put("last_count", String(this.state.count)); // host KV store
    return { count: this.state.count };
  }

  onGet(_payload: Record<string, unknown>): Record<string, unknown> {
    return { count: this.state.count };
  }
}

const _actor = new Counter();

// The runtime calls these four functions.
export const actor = {
  init: (c: string | Uint8Array | ArrayBuffer | ArrayBufferView) => _actor.init(c),
  handle: (from: string, msgType: string, p: string | Uint8Array | ArrayBuffer | ArrayBufferView) =>
    _actor.handle(from, msgType, p),
  getState: () => _actor.getState(),
  setState: (s: string | Uint8Array | ArrayBuffer | ArrayBufferView) => _actor.setState(s),
};
```

3. Write `app-config.toml` (`actor_type` equals the class name):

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

4. Build. The script runs `npm install`, `tsc`, an esbuild bundle (`build-bundle.mjs`), then `jco componentize ... --wit wit/plexspaces-actor -n actor-world`.

```bash
./build.sh        # writes counter_actor.wasm
```

5. Deploy and call ([deploy-an-app.md](deploy-an-app.md)): `POST /api/v1/actors/my-counter-app/c1:Counter/ask?timeout=20` with body `{"op":"increment","amount":5}`. `c1` is any instance name you choose: the `virtual_actor` facet in `app-config.toml` creates it on the first message.

## Host calls for state (TypeScript)

`host.kv.put(key, value)`, `host.kv.get(key)` (null if missing), `host.kv.delete(key)`, `host.kv.list(prefix)`, `host.kv.putJson` / `getJson`; `host.nowMs()`; `host.info("msg")`; `host.alarm.set(ts)` (needs the `reminder` facet); `host.httpClient("link-name").post(path, body)` for a declared service link.

## Verify it worked

```bash
ls counter_actor.wasm        # exists after ./build.sh
```

Then deploy and ask. The reply is `{"actor_id":"...","payload":{"count":5}}`. For a no-node check, copy `bank_account/verify.mjs`, point it at `counter_actor.js`, and run `node verify.mjs` (see [test-an-actor.md](test-an-actor.md)).

## Common errors

| Error | Cause | Fix |
|---|---|---|
| `Unknown operation` in the node log | No method `on<Op>` for the op | Name it `on` + capitalized op (`onIncrement`) |
| `jco: command not found` | Dependencies not installed | `npm install`; the script also tries to install it |
| State resets | Data kept in a plain field | Keep data in `this.state` |
| `Actor not found` | Wrong id order or type | Use `name:Type`, `Type` = `actor_type` |
| `host.kv` fails | `keyvalue` facet missing | Add it to `facets` |
| Slow first call (about 0.7 s) | First load compiles the module | Expected; later calls are fast |
