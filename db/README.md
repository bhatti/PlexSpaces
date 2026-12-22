# plexspaces-db

The one place that owns the database schema and how SQLite/PostgreSQL pools are opened. Run the
migrations once per database at node start; every store (key-value, locks, journal, channel, blob,
tuple space, object registry, workflow, scheduler, users) then connects to the same schema.

```mermaid
flowchart LR
    N[node start] -->|run_migrations| M[db/migrations/sqlite or postgres]
    S[stores] -->|SqlPool / open_sqlite_pool| D[(database)]
    M --> D
```

## Usage

```rust
use plexspaces_db::run_migrations;

run_migrations("postgres://user:pass@localhost/plexspaces").await?; // PostgreSQL
run_migrations("/path/to/db.sqlite").await?;                        // anything else is SQLite
```

- `postgres://` / `postgresql://` URLs run `migrations/postgres/`; everything else runs
  `migrations/sqlite/`. Both sets have the same numbering and table shapes. Where dialects differ the shape is kept: lock times are epoch seconds, blob timestamps epoch milliseconds.
- The service locator calls this at startup. For `:memory:` it is skipped: such a database lives
  on one connection, so stores that open their own call `migrate_sqlite(&pool)` themselves.
- `migrate_sqlite` is safe when several nodes or tests migrate one file at once. sqlx takes no
  SQLite lock, so a loser of the race retries (at most once per migration, short backoff).

## Pool helpers

Every SQLite pool in the workspace is opened here, so the production settings exist once: WAL,
`synchronous=NORMAL`, a 10 s busy timeout, cache/mmap/journal-size limits and
`wal_autocheckpoint=1000` (never 0, or the WAL grows until restart). They are connect options, so
they hold for every connection a pool opens. Opening retries while the file is busy.

| Function | Connections | Schema |
|---|---|---|
| `connect_sqlite_pool(options, n)` | up to `n` | none, for stores that own their schema |
| `open_sqlite_pool_with(options, n)` / `SqlPool::open_sqlite_with` | up to `n` | unified migrations |
| `open_sqlite_pool(options)` / `SqlPool::open_sqlite` | 1 | unified migrations |

A `:memory:` database always gets exactly one connection that is never recycled, because each
in-memory connection is its own database.

`SqlPool` is the SQLite/PostgreSQL pool shared by key-value, locks, channel and tuple space. It
provides `on_pool!` (one body, either database), `sql()` (rewrites `?` to `$1, $2, ...` for
PostgreSQL) and the fragments that differ: `ms_in`/`ms_out` (timestamps), `json_in`, `bool_lit`,
`skip_locked`.

## Changing the schema

PlexSpaces is pre-release, so there is no upgrade path. Edit the migration that creates the table
(in both `sqlite/` and `postgres/`), keep numbering gap-free, and never add a migration that alters
or recreates a table. sqlx checksums applied migrations, so an existing database must be
recreated after an edit. Example: [workflow tables](../crates/workflow/README.md#database-support).

## Tests

PostgreSQL migration tests need `PLEXSPACES_TEST_POSTGRES_URL`; SQLite tests run anywhere.
`build.rs` only tells cargo to rebuild when `migrations/` changes (sqlx embeds them at compile time).

See also: [Architecture](../docs/architecture.md), [Services](../docs/services.md).
