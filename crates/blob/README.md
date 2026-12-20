# PlexSpaces Blob Storage Service

## Overview

S3-compatible blob storage with metadata management for PlexSpaces. Binary data lives in an
object store (embedded `rustfs`, AWS S3, GCP Cloud Storage, Azure Blob Storage or the local
filesystem); metadata lives in a SQL (SQLite/PostgreSQL) or DynamoDB repository.

See the [architecture](../../docs/architecture.md) and
[detailed design](../../docs/detailed-design.md) docs for how blob storage fits into the node.

## Proto-First Design

Data types come from `proto/plexspaces/v1/storage/blob.proto` and are used directly
(`plexspaces_proto::storage::v1::{BlobConfig, BlobMetadata}`).

## Architecture

- **Blob Storage**: binary data in an S3-compatible backend (via the `object_store` crate).
- **Metadata Storage**: `BlobMetadata` in SQL (`SqlBlobRepository`) or DynamoDB
  (`DynamoDBBlobRepository`).
- **Scoping**: every operation, in the service and in both repositories, is scoped to exactly one
  `(tenant_id, namespace)` taken from the `RequestContext`. An **empty namespace is an ordinary
  scope of its own**, not a tenant-wide wildcard; admin and internal contexts do not widen it.
  An **empty tenant is refused** (`BlobError::Unauthenticated`) by every service call.
- **Path structure**: `{prefix}/{tenant}/{namespace}/{blob_id}`, each segment encoded with
  `plexspaces_common::key_segment` so a tenant or namespace containing `/` or `#` can never alias
  another scope. An empty namespace contributes no segment. The prefix defaults to
  `$HOME/plexspaces/blob` (`/tmp/plexspaces/blob` when `HOME` is unset).
- **Names**: a blob is addressed by name within its scope, and a name is **unique per
  `(tenant, namespace)`**. Uploading an existing name replaces that blob with the new content and
  attributes (kind, group, content type, tags, metadata, expiry), even when the bytes are
  identical; the replacement gets a new `blob_id` (by design: a client must use the new id, the
  earlier one is gone). The new object is stored first, then
  `BlobRepository::save` swaps the metadata row and returns the replaced rows, whose objects are
  then removed, so a failed upload never loses the old version. Empty content is a valid blob;
  a name must be 1..=512 bytes.
  - SQL: uniqueness is enforced by the unique index `idx_blob_metadata_scope_name` (created with
    the table in migration `009_blob_metadata`). `save` replaces the row in
    one transaction and retries when a concurrent upload of the same name wins the race, so
    concurrent uploads always leave exactly one live blob. A unique violation is recognised by
    its database code (PostgreSQL `23505`, SQLite `2067`/`1555`).
  - SQL timestamps (`created_at`, `updated_at`, `expires_at`) are epoch milliseconds in integer
    columns on both databases (`009_blob_metadata` declares them as `BIGINT` on PostgreSQL). Integer columns are read back as text and parsed because the sqlx Any
    driver decodes SQLite integers as 32 bits.
  - DynamoDB: a GSI cannot enforce uniqueness. `save` writes the new item, then deletes every
    other blob of the name except the newest (greatest `(created_at_ms, blob_id)`, exact to the
    millisecond). Two concurrent uploads that both miss each other (the GSI is eventually
    consistent) leave both blobs until the next upload of that name removes all but the newest;
    reads pick the newest meanwhile.
  - If removing a replaced object fails it is logged and the object stays unreferenced in the
    object store.
- **Listing**: newest first (`created_at` then `blob_id`, descending), windowed by
  `limit`/`offset` with an exact total. Filters: exact `name`, case-sensitive literal
  `name_prefix` (`%` and `_` are not wildcards), `blob_group`, `kind`, `sha256`. `limit` must be
  positive and `offset` non-negative.
- **Expiry**: `expires_after` is recorded in `BlobMetadata.expires_at`. An expired blob does not
  exist for get, download, list or presign (the repository hides it, so correctness never waits
  for a sweep). The node's reaper (`BlobService::reap_expired`, every
  `expiry_sweep_interval_seconds`, default 3600, each delay spread by
  `expiry_sweep_jitter_percent`, default 10, so a cluster does not sweep in lockstep) then removes the object and the row, in batches of
  `expiry_sweep_batch_size` (default 500). It finds due rows across scopes with the one
  cross-scope read `BlobRepository::list_expired` (SQL: partial index on `expires_at`; DynamoDB:
  sparse `expiry_index` over 16 shards) and removes each blob in its own scope, object first, so a
  crash or a second node sweeping at once only repeats an idempotent removal. DynamoDB TTL is
  not used: it would delete a row but not its object. Client-supplied durations (expiry and
  presigned-URL validity) are validated: negative, overflowing or beyond year 9999 is
  `INVALID_ARGUMENT`, never a panic.
- **Requests carry no scope**: the gRPC requests have no `tenant_id` / `namespace` fields; the
  scope is always the verified caller (`x-tenant-id`, `x-namespace`). The dashboard, REST and gRPC
  APIs resolve it identically.

## Layering

- Depends on `plexspaces-common` (`RequestContext`, `key_segment`), `plexspaces-service-traits`
  (`BlobServiceTrait`) and `plexspaces-keyvalue` (the shared `build_object_store`). It does
  **not** depend on the actor layer.
- Node wiring (default config from `BLOB_*` variables, SQL repository, embedded store,
  service-locator registration) lives in `crates/node/src/blob_startup.rs`; the authenticated REST
  server lives in `crates/node/src/blob_http_router.rs`.

## Features

| Feature | Enables |
|---------|---------|
| `sql-backend` | `SqlBlobRepository` |
| `ddb-backend` | `DynamoDBBlobRepository` |
| `s3-backend` | automatic bucket creation and presigned URLs for the `s3` and `embedded` backends |
| `server` | gRPC (`BlobServiceImpl`) and REST (`create_blob_router`) servers |
| `all-backends` | `sql-backend` + `ddb-backend` + `s3-backend` |

## Security: authentication of the servers

Both servers take the caller's identity from the `x-tenant-id` / `x-user-id` headers (and the
namespace from `x-namespace`) and **perform no authentication themselves**. A missing or empty
`x-tenant-id` is rejected (gRPC `UNAUTHENTICATED`, HTTP 401). They must only be served behind a
layer that deletes client-supplied copies of those headers and sets them from verified
credentials:

- **gRPC**: the node's gRPC auth layer (`node::grpc_auth`) strips and re-sets the headers from the verified JWT.
- **REST**: the node serves `create_blob_router` through `blob_http_router::blob_router`, which
  runs the same JWT verification as the node's HTTP auth middleware (bearer header or session
  cookie, API-token revocation) and **replaces** `x-tenant-id` / `x-user-id` with the verified
  claims. An invalid credential gets 401 (503 if no JWT key is configured) before any blob handler
  runs. Because browsers send the session cookie automatically, the cookie authenticates only the
  safe methods (`GET`, `HEAD`, `OPTIONS`); uploads and any other state-changing request must carry
  the `Authorization: Bearer` header (401 otherwise), which closes CSRF. With
  `SecurityConfig.disable_auth` set, the client's headers are used as on gRPC (local
  testing only).

Never mount `create_blob_router` on a public listener without such a layer.

**Namespace authorization.** Besides the identity headers, both servers read the layer's
`AuthLayerApplied` request extension (defined in `plexspaces_common`) and the trusted
`x-allowed-namespaces` grant, and authorize the request's namespace at one chokepoint
(`server::context::authorized_blob_context`) with the shared
`RequestContextExt::authorize_namespace` rule. A request without the marker is `UNAUTHENTICATED` /
401; a namespace outside the grant is `PERMISSION_DENIED` / 403; the empty namespace (no
`x-namespace`) is a scope of its own that only a wildcard grant or an admin may name; with
authentication off (the marker says so) the context is unrestricted. A downloaded file's
`Content-Disposition` comes from `plexspaces_common::attachment_content_disposition` (RFC 6266). See
[Security](../../docs/security.md).

## REST API

| Method | Path | Description |
|--------|------|-------------|
| `POST` | `/api/v1/blobs/upload` | `multipart/form-data`; the `file` field must carry a filename (it becomes the blob name); optional `content_type`, `blob_group`, `kind` fields |
| `GET` | `/api/v1/blobs/{blob_id}/download/raw` | streams the blob; `Content-Disposition` carries a sanitized `filename` and an RFC 6266 `filename*` |

With the `server` feature, `BLOB_HTTP_ROUTES` declares these two routes as
`plexspaces_common::RouteDecl` rows (both need a token); a test compares it with the registrations
in `create_blob_router`, and the node tests serve every row through the real authentication layer.
See [Security: Route tables](../../docs/security.md#route-tables).

Uploads are buffered in memory and limited to the `max_upload_bytes` given to
`create_blob_router` (413 above it); the node uses `DEFAULT_MAX_UPLOAD_BYTES` (100 MB). The gRPC
limit is 5 MB per message.

The REST server is started on `blob_http_port` (default: gRPC port + 100) for the `s3`, `gcp`,
`azure` and `local` backends. **With the default `embedded` backend it is not started**: the
embedded object store (`rustfs`) serves its own S3 API on that port.

Errors: `BlobError::code()` returns the proto `BlobErrorCode`, and ONE table in this crate
(`BlobError::transport`) maps each code to its gRPC and HTTP status for both surfaces:
`NotFound` -> 404 / `NOT_FOUND`, `InvalidInput` -> 400 / `INVALID_ARGUMENT`,
`Unauthenticated` -> 401 / `UNAUTHENTICATED`, `PermissionDenied` -> 403 / `PERMISSION_DENIED`
(a namespace outside the caller's grant; its text is the one fixed refusal), `PayloadTooLarge` ->
413 / `RESOURCE_EXHAUSTED`, every backend failure (configuration, storage, repository, SQL,
object store, IO, serialization) -> `Internal` -> 500 / `INTERNAL`. The details of an internal
error are logged at error level and the caller only sees a generic "Internal error".

The table is local, not the shared gateway table of `http_status_of_code`, because that one maps
`RESOURCE_EXHAUSTED` to 429 while an oversized payload is a 413. The backend failures share one
code, so a caller cannot tell which backend failed. See
[Error codes](../../docs/detailed-design.md#error-codes).

## Usage

```rust
use std::sync::Arc;
use chrono::Duration;
use plexspaces_blob::repository::sql::SqlBlobRepository;
use plexspaces_blob::{BlobConfig, BlobService, UploadBlobParams};
use plexspaces_common::{RequestContext, RequestContextExt};

// SQLite pool for metadata (max_connections(1) for in-memory databases)
sqlx::any::install_default_drivers();
let pool = sqlx::any::AnyPoolOptions::new().connect("sqlite::memory:").await?;
let repository = Arc::new(SqlBlobRepository::new(pool).await?);

let config = BlobConfig {
    backend: "local".to_string(),
    prefix: "/var/lib/plexspaces/blob".to_string(),
    ..Default::default()
};
let blob_service = BlobService::new(config, repository).await?;

// Every call is scoped to the context's tenant and namespace.
let ctx = RequestContext::new_without_auth("tenant-1".into(), "namespace-1".into());

let metadata = blob_service
    .upload_blob(
        &ctx,
        UploadBlobParams {
            name: "my-file.txt".to_string(),
            data: b"file contents".to_vec().into(),
            content_type: Some("text/plain".to_string()),
            ..Default::default()
        },
    )
    .await?;

let data = blob_service.download_blob(&ctx, &metadata.blob_id).await?;
let by_name = blob_service.download_blob_by_name(&ctx, "my-file.txt").await?;

// Streaming read without buffering the whole object
let (metadata, object) = blob_service.open_blob(&ctx, &metadata.blob_id).await?;
let chunks = object.into_stream();

// Newest first; limit and offset are used directly
let (blobs, total) = blob_service
    .list_blobs(&ctx, &plexspaces_blob::ListFilters::default(), 50, 0)
    .await?;

blob_service.delete_blob(&ctx, &metadata.blob_id).await?;
```

## Presigned URLs

Presigned URLs let clients read or write an object directly on the storage backend. Only the
`s3` and `embedded` backends support them (and only when built with `s3-backend`, which
`plexspaces-node` enables); for every other backend `generate_presigned_url` returns `Ok(None)`
and the gRPC RPC answers `FAILED_PRECONDITION`.

```rust
// `Some(url)` on s3/embedded, `None` on backends without presigning.
let download_url = blob_service
    .generate_presigned_url(&ctx, &blob_id, "GET", Duration::hours(1))
    .await?;
let upload_url = blob_service
    .generate_presigned_url(&ctx, &blob_id, "PUT", Duration::minutes(30))
    .await?;
```

Operations are `GET` and `PUT`; the expiry must be between 1 second and 7 days. The gRPC entry
point is `BlobService.GeneratePresignedUrl`. Credentials come from the config or the
`BLOB_ACCESS_KEY_ID` / `BLOB_SECRET_ACCESS_KEY` (or `AWS_*`) variables; the embedded store
needs an endpoint (set by the node when it starts the store).

## Configuration

Configuration comes from the node's release spec (`runtime.blob`) or from environment variables
(`plexspaces_blob::blob_config_from_env`):

- `BLOB_BACKEND` (default `embedded`; `s3`, `gcp`, `azure` or `local`)
- `BLOB_BUCKET` (default `plexspaces`)
- `BLOB_ENDPOINT` (optional; for `embedded` the node auto-starts `rustfs`, override the binary
  with `EMBEDDED_OBJECT_STORE_BIN`)
- `BLOB_ACCESS_KEY_ID` or `AWS_ACCESS_KEY_ID`, `BLOB_SECRET_ACCESS_KEY` or `AWS_SECRET_ACCESS_KEY`
- `BLOB_PREFIX` (default `$HOME/plexspaces/blob`, `/tmp/plexspaces/blob` without `HOME`)

The release spec also takes `expiry_sweep_interval_seconds`, `expiry_sweep_batch_size` and
`expiry_sweep_jitter_percent` under `runtime.blob` (0 selects the defaults above for the first two;
for the jitter, unset is 10 and 0 turns the spread off). DynamoDB tables created before the expiry index
must be recreated; there is no migration.

## Testing

```bash
cargo test -p plexspaces-blob --all-features
```

The `integration_tests` module needs an S3-compatible endpoint (`BLOB_ENDPOINT`, or `rustfs` on
the `PATH` so the test starts the embedded store); it prints a warning and skips when neither is
available. The DynamoDB tests likewise skip without DynamoDB Local.

The SQL repository and `BlobService` scenarios (`tests/suite/repository_scenarios.rs`,
`service_scenarios.rs`) run on SQLite by default and on PostgreSQL through ignored tests that
apply the unified migrations to the database named by `PLEXSPACES_TEST_POSTGRES_URL`. They use a
shared database (and truncate `blob_metadata`), so point them at a scratch database:

```bash
docker run -d --name blob-pg -e POSTGRES_PASSWORD=pw -p 55434:5432 postgres:16
PLEXSPACES_TEST_POSTGRES_URL=postgres://postgres:pw@localhost:55434/postgres \
  cargo test -p plexspaces-blob --all-features -- --include-ignored postgres
```

This includes 16 concurrent uploads of one name over a multi-connection pool, which exercises the
unique-violation retry in `SqlBlobRepository::save`.
