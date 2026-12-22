# embed_with_own_api

A Rust service with its own HTTP API (axum) and its own SQLite database that embeds a PlexSpaces node as a library.

## What it shows

- `NodeBuilder::with_embedded_db(..).try_build()`: the node has its own database file, returns an error instead of exiting, and opens no network listener.
- `spawn_with_options` with a per-actor mailbox (`SpawnOptions::with_mailbox`).
- Requests go to an actor with `ask`; the application stores each result in its own database.

## Run

```bash
bash test.sh
```

The script builds into the shared workspace `target/`, runs the service, which calls its own API three times, and checks the output.

## Learn more

[Embedding guide](../../../../docs/embedding.md), [SDK](../../../../docs/sdk.md), [Getting started](../../../../docs/getting-started.md).
