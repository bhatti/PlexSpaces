# Background Tasks (Rust, embedded)

Queue-backed background work that runs on an elastic pool of workers: submit a task, observe
it, cancel it before it starts, and wait for completion on the node event bus.

## What it demonstrates

- `runtime.pools` (a worker pool template) and `runtime.tasks` (a queue on that pool), set in the
  `ReleaseSpec` given to `NodeBuilder`.
- `TaskClient` (`plexspaces-sdk`): `submit`, `get`, `cancel`, `list`.
- Workers are ordinary annotated actors (`#[gen_server_actor]`, `#[handler("uppercase")]`); the
  task's `method` selects the handler and its `payload` is the request.
- At-least-once delivery with an `idempotency_key`, so a repeated submit returns the first task.
- Completion through `TaskCompletedEvent` on the framework topic of the event bus (no polling).
- A delayed task cancelled before it starts never runs.

## Run

```bash
cd examples/rust/embedded/background_tasks
bash test.sh        # builds, runs and checks every step
cargo run           # or run it directly
```

The example builds into the workspace `target/` directory (see `.cargo/config.toml`).

## More

- [Detailed design: Event Bus, Outbox and Background Tasks](../../../../docs/detailed-design.md#event-bus-outbox-and-background-tasks)
- [Installation: Background tasks](../../../../docs/installation.md)
- [Services: TaskService](../../../../docs/services.md)
- [Getting started](../../../../docs/getting-started.md)
