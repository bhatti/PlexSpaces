# PlexSpaces TypeScript SDK (`@plexspaces/sdk`)

Write a WASM actor by extending `PlexSpacesActor` (or with decorators), bundle it, and componentize it with `jco`. Also contains `WsThinClient`, a browser/Node.js client with no WASM. Step by step: [recipe](../../docs/agents/wasm-actor-typescript.md). Overview: [docs/sdk.md](../../docs/sdk.md); WASM model: [polyglot](../../docs/polyglot.md).

## Install

```bash
cd sdks/typescript && npm install && npm run build
```

In an app: `"@plexspaces/sdk": "file:../../../../sdks/typescript"`.

## First actor

```ts
import { PlexSpacesActor } from "@plexspaces/sdk";

export class CounterActor extends PlexSpacesActor<{ count: number }> {
  getDefaultState() { return { count: 0 }; }
  onIncrement(payload: Record<string, unknown>) {
    this.state.count += Number(payload.amount ?? 1);
    return { count: this.state.count };
  }
}
const instance = new CounterActor();
export const actor = {
  init: (c: string) => instance.init(c),
  handle: (from: string, msg: string, payload: string) => instance.handle(from, msg, payload),
  getState: () => instance.getState(),
  setState: (s: string) => instance.setState(s),
};
```

Handlers are `on<Op>(payload)` methods (or marked `@handler("op")`). The operation is `payload.message_type`, else `payload.op`, else `payload.msg_type`, else the message type. Return JSON-serializable values; a throw becomes `"ERROR:..."`. `this.state` is saved and restored by the runtime.

Decorators: `@actor`, `@gen_server_actor`, `@event_actor`, `@fsm_actor({ states, initial })`, `@workflow_actor`, `@run_handler`, `@signal_handler("n")`, `@query_handler("n")`, `@handler`.

## Build

`tsc`, bundle to one ESM file exporting `actor` (esbuild), then `jco componentize bundle.mjs --wit wit/plexspaces-actor -n actor-world --disable all` (`--disable all` is required: the node provides no WASI imports). Full example: `examples/typescript/apps/bank_account`; build script: `chat_agent/build.sh`.

## Host helpers (`import { host } from "@plexspaces/sdk"`)

| Area | Calls |
|---|---|
| Messaging, time, log | `send`, `ask(to, msgType, payload, timeoutMs)`, `nowMs`, `log` |
| Storage | `host.kv` (`getJson`, `putJson`, ...) |
| Coordination | `host.ts` (`write`, `take`, `readAll`; `null` is a wildcard), `host.processGroups` (`first`, `broadcast`), `host.poolCheckout/poolCheckin` |
| Durability | `host.durability` (`append`, `read`, `compact`, `runSideEffect(name, fn)` runs at most once across replays) |
| Tasks, registry | `host.tasks.submit/get/cancel`, `host.registry` (`register`, `lookup`, `discover`, `discoverAll`, `heartbeat`) |
| Metrics, logs | `host.incrCounter(s)`, `EventLog` (embed in actor state) |

Outside WASM (plain Node) host functions are undefined and logging becomes a no-op, so you can unit-test handlers directly. Reference: [docs/sdk.md](../../docs/sdk.md#cross-sdk-consistency-tier-1-ergonomics-helpers).

## WsThinClient

A thin node joins a node over one WebSocket: it can tell and ask, and receives tells addressed to it, but hosts no actors and is not probed for health.

```ts
import { WsThinClient, ActorID } from "@plexspaces/sdk";
const client = new WsThinClient({ wsUrl: "ws://localhost:8000/ws", jwtToken, namespace: "my-app" });
await client.connect();                                   // handshake; starts a 25 s heartbeat
const room = new ActorID("lobby", "ChatRoomActor", "my-app", leaderNodeId).toString();
await client.tell(room, "send", { text: "hello" });
const reply = await client.ask(room, "status", {});       // default 5 s timeout
client.onMessage((actorId, msgType, payload) => { /* incoming tells */ });
await client.disconnect();
```

Wire format: binary protobuf `WsFrame` ([websocket.proto](../../proto/plexspaces/v1/transport/websocket.proto), encoder in `src/wire/ws-frame-wire.ts`). More: [websocket](../../docs/websocket.md); examples `ws_chat_room`, `mersenne_prime`.

## Tests

`cd sdks/typescript && npm test` (builds, then `node --test`; run by `make test`).

License: AGPL-3.0-or-later.
