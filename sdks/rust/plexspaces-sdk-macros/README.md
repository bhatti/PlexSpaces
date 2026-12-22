# plexspaces-sdk-macros

The annotations behind the Rust SDK (`#[gen_server_actor]`, `#[handler]` and friends). Do not depend on this crate directly: `plexspaces-sdk` re-exports every macro, so `use plexspaces_sdk::{gen_server_actor, plexspaces_handlers, handler}` is all an app needs. Guide: [docs/sdk.md](../../../docs/sdk.md#annotations).

## What each macro does

| Macro | Behavior | Generates |
|---|---|---|
| `#[actor]` | Custom | `FACETS` const; pair with `#[plexspaces_handlers(custom)]` |
| `#[gen_server_actor]` | GenServer | `Actor` + `GenServer`; handlers default to `call` |
| `#[event_actor]` | GenEvent | `Actor`; handlers are `cast` |
| `#[fsm_actor]` | GenStateMachine | `Actor`; `states = [...]`, `initial = "..."` add `FSM_STATES` and `FSM_INITIAL` |
| `#[workflow_actor]` | Workflow | `Actor`; run, signal and query handlers |
| `#[plexspaces_handlers(kind)]` | on the `impl` block | dispatch from the marked methods; `kind` is `gen_server` (default), `event`, `custom`, `fsm`, `workflow` or `wasm` |
| `#[handler("op")]`, `("op", call)`, `("op", cast)` | on a method | route operation `op`; `"*"` is a catch-all |
| `#[init_handler]` | on a method | runs once at start; an error fails activation |
| `#[run_handler]`, `#[signal_handler("n")]`, `#[query_handler("n")]` | on a method | workflow body, signal, read-only query |

```mermaid
flowchart LR
    S["#[gen_server_actor] struct"] --> A["impl Actor + GenServer"]
    I["#[plexspaces_handlers] impl"] --> D["generated dispatch by operation name"]
    H["#[handler]"] -.marks.-> I
```

## Facets

`facets = ["timer", "durability"]` only records the names in a `FACETS` const (and `DeclaredFacets`). The spawn helpers in `plexspaces-sdk` decide what is attached:

| Helper | Attaches |
|---|---|
| `spawn` | `timer`, `virtual_actor` |
| `spawn_with_storage` | those plus `durability`, `reminder` |
| `spawn_with_facets` | exactly the facets you build |

Any other name is silently ignored there, so a typo in `facets` does not fail. Names the node registry knows (for `app-config.toml`) include `keyvalue`, `locks`, `registry`, `process_group`, `http_client`, `logging`, `metrics`, `event_emitter`.

## Notes

- The macros emit `plexspaces_actor::...` paths, so an app using them must also depend on `plexspaces-actor`.
- Dispatch takes the operation from `payload.action`, `op` or `msg_type` (first present). If none is present, `message_type` is the operation, unless it is `call` or `cast`, in which case no named handler matches. FSM actors look at `payload.event` first.
- Options on every actor annotation: `facets = [...]`, `name = "x"` (custom type name for HTTP routing), `wasm` (deployable WASM actor; pair with `#[plexspaces_handlers(wasm)]`).
- This is a proc-macro crate: it has no runtime code. Behavior lives in `plexspaces-actor`.

Dependents: `plexspaces-sdk`. See also [Architecture](../../../docs/architecture.md).
