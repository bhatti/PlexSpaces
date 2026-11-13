# plexspaces-db

Unified database migrations for PlexSpaces. Run **once** per database (SQLite or PostgreSQL) at application startup.

## Layout

- `db/migrations/sqlite/` – SQLite migrations (001–018)
- `db/migrations/postgres/` – PostgreSQL migrations (001–018)

Same numbering and order in both: keyvalue, object_registrations, locks, journal (initial + actor_events + reminders), scheduling_requests, channel_messages, blob_metadata, workflow_*, tuples, users, tenants, api_tokens. Where the databases differ, the schema is the same shape: lock times are epoch seconds, blob timestamps are epoch milliseconds, and `channel_messages` has primary key `(tenant_id, namespace, channel_name, id)` with `visible_at` / `claim_token` for visibility-timeout claims (ack deletes the row, so there is no `acked` flag).

PlexSpaces is pre-release: there is no upgrade path. Schema changes are made in place in the migration that creates the table (never as a new migration that alters or recreates it), and numbering stays gap-free. A database created from an older schema must be recreated (sqlx checksums applied migrations, so an edited file fails on an existing database). The workflow tables (`010`/`011`: definitions keyed by tenant, namespace, id and version; no separate tenant index) are an example, see the [workflow crate README](../crates/workflow/README.md#recreating-existing-databases).

## Usage

Call **before** creating any store that uses the same database:

```rust
use plexspaces_db::run_migrations;

// Connection string: PostgreSQL URL or SQLite path/URL
run_migrations("postgres://user:pass@localhost/plexspaces").await?;
run_migrations("sqlite:///path/to/db.sqlite?mode=rwc").await?;
run_migrations("/path/to/db.sqlite").await?;  // normalized to sqlite URL
```

- **PostgreSQL**: URL must start with `postgres://` or `postgresql://`. Runs `db/migrations/postgres/`.
- **SQLite**: Any other string is treated as SQLite (path or `:memory:`). Runs `db/migrations/sqlite/`.

The service locator runs migrations once at startup for the configured database; individual crates (keyvalue and its locks module, journaling, object-registry, tuplespace, workflow, scheduler, channel, blob) then connect without running their own migrations for file/Postgres DBs. For `:memory:`, startup migrations are skipped; stores that open their own in-memory SQLite (for example `SqlLockManager::new_sqlite`) call `plexspaces_db::migrate_sqlite` themselves. `SqliteJournalStorage` opens its database with `plexspaces_db::open_sqlite_pool`, which applies the production PRAGMAs and these migrations, so the journal store needs no schema of its own.

`migrate_sqlite` is safe to run from several nodes or tasks at once against one file: sqlx takes no lock for SQLite, so a loser of the race (recognised by SQLite's primary-key/unique constraint codes, or an "already exists" error) re-runs the migrator, at most once per migration, with a short backoff.


Every SQLite pool in the workspace is opened by this crate, so the production settings exist once.
They are applied as connect options, which means they hold for every connection a pool opens,
including ones re-created after a close: WAL, `synchronous=NORMAL`, `busy_timeout` of
`SQLITE_BUSY_TIMEOUT` (10 s), `cache_size`, `mmap_size`, `journal_size_limit` and
`wal_autocheckpoint=1000` (never 0: it is what keeps the WAL bounded). Opening retries while the
file is busy, so stores starting at the same moment do not fail with `SQLITE_BUSY`.

| Function | Connections | Schema |
|---|---|---|
| `connect_sqlite_pool(options, n)` | up to `n` | none: for stores that own their schema (scheduler, object registry, workflow, idempotency store, user/tenant/token repositories) |
| `open_sqlite_pool_with(options, n)` / `SqlPool::open_sqlite_with` | up to `n` | unified migrations |
| `open_sqlite_pool(options)` / `SqlPool::open_sqlite` | 1 | unified migrations |

A `:memory:` database always gets exactly one connection, never recycled, because every in-memory
connection is its own database. Single-connection pools disable idle/lifetime recycling.
`run_sqlite_migrations` uses the same opener.

## `SqlPool`

`plexspaces_db::SqlPool` is the one SQLite/PostgreSQL connection pool shared by the key-value store,
the lock manager and the channel. It owns the `on_pool!` macro (run one body against the active
pool), placeholder numbering (`sql()` rewrites `?` as `$1, $2, ...` for PostgreSQL) and the column
fragments that differ between the databases (`ms_in`/`ms_out` for `TIMESTAMPTZ` vs epoch integers,
`json_in`, `bool_lit`, `skip_locked`). The tuple space also uses it.
