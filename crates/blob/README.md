# plexspaces-blob

S3-compatible blob storage with queryable metadata. Binary data lives in an object store
(embedded `rustfs`, AWS S3, GCP, Azure or the local filesystem); metadata lives in SQL
(SQLite/PostgreSQL) or DynamoDB. Part of the [architecture](../../docs/architecture.md); service
overview in [services](../../docs/services.md).

```mermaid
flowchart LR
  C[Client / actor] --> API[gRPC + REST servers]
  API --> S[BlobService]
  S --> O[(Object store<br/>data)]
  S --> R[(BlobRepository<br/>SQL or DynamoDB<br/>metadata)]
```

## Rules to know

- **Scope.** Every call is scoped to exactly one `(tenant_id, namespace)` from the
  `RequestContext`. An empty namespace is its own scope, not a wildcard; an empty tenant is
  refused (`Unauthenticated`). Requests carry no tenant fields, the scope is the verified caller.
- **Storage key.** `{prefix}/{tenant}/{namespace}/{blob_id}`, each segment encoded with
  `plexspaces_common::key_segment` so `/` or `#` cannot alias another scope. The prefix defaults
  to `$HOME/plexspaces/blob`.
- **Names are unique per scope.** Uploading an existing name replaces that blob and gives the
  replacement a new `blob_id`. The new object is stored first, then the metadata row is swapped,
  so a failed upload never loses the old version. A failed removal of the old object is logged
  and leaves it unreferenced. Names are 1..=512 bytes; empty content is valid.
  - SQL enforces uniqueness with an index and retries when a concurrent upload wins.
  - DynamoDB cannot (a GSI is eventually consistent): `save` keeps the newest blob per name, and
    two racing uploads can briefly leave both until the next upload of that name.
- **Listing** is newest first with an exact total; `limit` must be positive, `offset`
  non-negative. Filters: `name`, literal `name_prefix`, `blob_group`, `kind`, `sha256`.
- **Expiry.** `expires_after` sets `expires_at`. Expired blobs read as absent immediately; the
  node's reaper (`BlobService::reap_expired`, default every 3600 s with 10% jitter, batches of
  500) removes object then row, so a crash or a second sweeping node only repeats a harmless
  removal. DynamoDB TTL is not used because it would delete the row but not the object.
  Client durations that are negative, overflow or pass year 9999 are `INVALID_ARGUMENT`.
- **Presigned URLs** (`GET`/`PUT`, 1 s to 7 days) only on the `s3` and `embedded` backends with
  the `s3-backend` feature; otherwise `generate_presigned_url` returns `Ok(None)`.

## Usage

```rust
let repository = Arc::new(SqlBlobRepository::new(pool).await?);
let config = BlobConfig { backend: "local".into(), prefix: "/var/lib/plexspaces/blob".into(), ..Default::default() };
let blobs = BlobService::new(config, repository).await?;
let ctx = RequestContext::new_without_auth("tenant-1".into(), "namespace-1".into());

let meta = blobs.upload_blob(&ctx, UploadBlobParams {
    name: "my-file.txt".into(), data: b"contents".to_vec().into(), ..Default::default()
}).await?;
let data = blobs.download_blob(&ctx, &meta.blob_id).await?;
let (blobs_page, total) = blobs.list_blobs(&ctx, &ListFilters::default(), 50, 0).await?;
```

## Features and configuration

| Feature | Enables |
|---------|---------|
| `sql-backend` | `SqlBlobRepository` |
| `ddb-backend` | `DynamoDBBlobRepository` |
| `s3-backend` | bucket auto-creation and presigned URLs |
| `server` | gRPC (`BlobServiceImpl`) and REST (`create_blob_router`) servers |

Config comes from `runtime.blob` in the release spec or `BLOB_*` env vars
(`blob_config_from_env`): `BLOB_BACKEND` (default `embedded`; `s3`, `gcp`, `azure`, `local`),
`BLOB_BUCKET`, `BLOB_ENDPOINT`, `BLOB_PREFIX`, `BLOB_ACCESS_KEY_ID` / `BLOB_SECRET_ACCESS_KEY`
(or `AWS_*`). With `embedded` the node starts `rustfs` (override with
`EMBEDDED_OBJECT_STORE_BIN`; it receives the data dir positionally and generated credentials in `RUSTFS_ACCESS_KEY`/`RUSTFS_SECRET_KEY`). Sweep tuning keys: `expiry_sweep_interval_seconds`,
`expiry_sweep_batch_size`, `expiry_sweep_jitter_percent`.

## Servers and security

The servers do **not authenticate**: they trust `x-tenant-id` / `x-user-id` and take the
namespace from `x-namespace`, so they must run behind a layer that strips client copies of those
headers and sets them from verified credentials. The node does this: `node::grpc_auth` for gRPC
and `blob_http_router::blob_router` for REST (the session cookie authenticates only safe
methods; uploads need the bearer header, which closes CSRF). Never mount `create_blob_router`
on a public listener without that layer. A namespace outside the caller's grant is
`PERMISSION_DENIED` / 403, checked at `server::context::authorized_blob_context`. See
[Security](../../docs/security.md).

| REST route | Purpose |
|------------|---------|
| `POST /api/v1/blobs/upload` | multipart; the `file` field's filename becomes the blob name |
| `GET /api/v1/blobs/{blob_id}/download/raw` | stream the blob |

Uploads are buffered in memory up to `max_upload_bytes` (the node uses the 100 MiB default
`DEFAULT_MAX_UPLOAD_BYTES`; 413 above); gRPC messages are capped at 5 MiB. With the default `embedded` backend the REST server is not started (`rustfs` uses that
port). `BlobError::transport` maps errors to gRPC/HTTP in one table; every backend failure is
`Internal` (500) and only a generic message reaches the caller.

Layering: depends on `plexspaces-common`, `plexspaces-service-traits` (`BlobServiceTrait`) and
`plexspaces-keyvalue` (`build_object_store`), not on the actor layer. node wiring lives in
`crates/node/src/blob_startup.rs`.

## Testing

`cargo test -p plexspaces-blob --all-features`. S3 integration tests need `BLOB_ENDPOINT` or
`rustfs` on `PATH`, and DynamoDB tests need DynamoDB Local; both skip when absent. PostgreSQL
scenarios are ignored tests that use `PLEXSPACES_TEST_POSTGRES_URL` (a scratch database, they
truncate `blob_metadata`).
