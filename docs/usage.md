# PlexSpaces Usage Guide

This guide provides practical examples and patterns for using PlexSpaces in production.

## Table of Contents

1. [Basic Usage](#basic-usage)
2. [Security and Tenant Isolation](#security-and-tenant-isolation)
3. [RequestContext Patterns](#requestcontext-patterns)
4. [Repository and Service Patterns](#repository-and-service-patterns)
5. [Configuration Management](#configuration-management)
6. [Best Practices](#best-practices)

## Basic Usage

### Creating a Node

```rust
use plexspaces_node::NodeBuilder;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // For embedded/server-like startup, use build_started() so release config,
    // unified migrations, service initialization, and the runtime all start together.
    let node = NodeBuilder::new("node1")
        .with_listen_addr("0.0.0.0:8000")
        .build_started()
        .await;

    // The node runs in the background and is ready to use.
    println!("Node started: {}", node.id());

    Ok(())
}
```

Use `build()` when you only need initialized services in-process. Use `build_started()` when an embedded app or example should follow the same startup path as the server, including release-config loading, unified migrations, service initialization, and the running node runtime.

### Creating and Using Actors (SDK)

```rust
use plexspaces_node::NodeBuilder;
use plexspaces_sdk::{
    gen_server_actor, plexspaces_handlers, handler,
    RequestContext, RequestContextExt, spawn_with_facets, call_message, json,
};
use std::time::Duration;

// Define actor with SDK annotations
#[gen_server_actor]
struct Counter {
    count: i32,
}

impl Counter {
    fn new() -> Self { Self { count: 0 } }
}

// Define handlers - GenServer defaults to "call" (request-reply)
#[plexspaces_handlers]
impl Counter {
    #[handler("increment")]
    async fn increment(
        &mut self,
        _ctx: &plexspaces_sdk::ActorContext,
        msg: &plexspaces_sdk::Message,
    ) -> Result<serde_json::Value, plexspaces_sdk::BehaviorError> {
        let payload: serde_json::Value = serde_json::from_slice(&msg.payload)?;
        self.count += payload["amount"].as_i64().unwrap_or(1) as i32;
        Ok(json!({ "count": self.count }))
    }
    
    #[handler("get")]
    async fn get(
        &mut self,
        _ctx: &plexspaces_sdk::ActorContext,
        _msg: &plexspaces_sdk::Message,
    ) -> Result<serde_json::Value, plexspaces_sdk::BehaviorError> {
        Ok(json!({ "count": self.count }))
    }
}

// Usage
let node = NodeBuilder::new("node1")
    .with_clustering_enabled(false)
    .build_started()
    .await;
let service_locator = node.service_locator();

// Create request context (tenant isolation required - NEVER use internal())
let ctx = RequestContext::new_without_auth("my-tenant".into(), "default".into());

// Spawn actor using SDK helper
let actor_ref = spawn_with_facets(
    &ctx, service_locator.clone(),
    "counter", "default",
    Counter::new(), vec![],
).await?;

// Send request-reply message using SDK helper
let request = call_message(json!({ "action": "get" }));
let reply = actor_ref.ask(&ctx, request, Duration::from_secs(5)).await?;
let result: serde_json::Value = serde_json::from_slice(&reply.payload)?;
println!("Count: {}", result["count"]);
```

## Security and Tenant Isolation

### RequestContext Usage

All operations in PlexSpaces require a `RequestContext` for tenant isolation:

```rust
use plexspaces_actor::{RequestContext, RequestContextExt};

// Create context from JWT claims (typically done in middleware)
let ctx = RequestContext::new("tenant-123".to_string(), "production".to_string(), true)?
    .with_user_id("user-456".to_string())
    .with_correlation_id("corr-789".to_string());

// Pass context to services/repositories
let result = blob_service.upload_blob(
    &ctx,
    UploadBlobParams {
        name: "my-file.txt".to_string(),
        data: data.into(),
        content_type: Some("text/plain".to_string()),
        ..Default::default()
    },
).await?;
```

### JWT Middleware Integration

The JWT middleware automatically extracts tenant_id from JWT claims:

```rust
// JWT token contains:
// {
//   "sub": "user-123",
//   "tenant_id": "tenant-456",
//   "roles": ["admin", "user"]
// }

// Middleware extracts tenant_id and creates RequestContext
// All subsequent operations are automatically scoped to tenant-456
```

### Repository Pattern with Tenant Isolation

All repository methods require RequestContext:

```rust
use plexspaces_blob::BlobRepository;
use plexspaces_actor::RequestContext;

// Get blob (automatically filtered by tenant_id)
let metadata = repository.get(&ctx, "blob-123").await?;

// List blobs (only returns blobs for tenant in context)
let (blobs, total) = repository.list(&ctx, &filters, 10, 0).await?;

// Save blob (validates tenant_id matches context)
repository.save(&ctx, &metadata).await?;
```

### Service Layer with Tenant Isolation

All service methods require RequestContext:

```rust
use plexspaces_blob::{BlobService, ListFilters, UploadBlobParams};
use plexspaces_actor::RequestContext;

// Upload blob (tenant_id from context)
let metadata = blob_service.upload_blob(
    &ctx,
    UploadBlobParams { name: "file.txt".to_string(), data: data.into(), ..Default::default() },
).await?;

// Download blob (only if belongs to tenant in context). A re-upload of an existing name in the
// same tenant and namespace replaces the earlier blob by design: use the new blob id.
let data = blob_service.download_blob(&ctx, &metadata.blob_id).await?;

// List blobs (only for tenant in context)
let (blobs, total) = blob_service.list_blobs(
    &ctx,
    &ListFilters::default(),
    10,  // limit
    0    // offset
).await?;
```

## RequestContext Patterns

### Creating RequestContext

```rust
use plexspaces_actor::{RequestContext, RequestContextExt};

// Basic context without authentication (tests, auth-off nodes)
let ctx = RequestContext::new_without_auth("tenant-123".to_string(), "production".to_string());

// Validated constructor (an empty tenant is refused when auth_enabled is true)
let ctx = RequestContext::new("tenant-123".to_string(), "production".to_string(), true)?;

// With user information
let ctx = RequestContext::new_without_auth("tenant-123".to_string(), "production".to_string())
    .with_user_id("user-456".to_string())
    .with_correlation_id("corr-789".to_string());

// With metadata
let ctx = RequestContext::new_without_auth("tenant-123".to_string(), "production".to_string())
    .with_metadata("source".to_string(), "api".to_string())
    .with_metadata("version".to_string(), "v1".to_string());
```

### Extracting from gRPC Metadata

The tenant, namespace and user come from the `x-tenant-id`, `x-namespace` and `x-user-id` metadata
that the auth middleware stamps from the verified JWT claims (a client cannot supply them when
auth is enabled). One shared function builds the context:

```rust
use tonic::Request;
use plexspaces_actor::{request_context_from_grpc_metadata, RequestContext};

fn extract_context_from_request<T>(
    request: &Request<T>,
    auth_enabled: bool,
) -> Result<RequestContext, plexspaces_actor::RequestContextError> {
    request_context_from_grpc_metadata(request.metadata(), &Default::default(), auth_enabled)
}
```

### Using with gRPC

`RequestContext` is the proto message (`plexspaces.common.v1.RequestContext`), so it goes into
gRPC requests as-is; no conversion step exists.

```rust
use plexspaces_common::RequestContext;

let ctx = RequestContext::new_without_auth("tenant".into(), "namespace".into());
let request = tonic::Request::new(SomeRequest { context: Some(ctx), ..Default::default() });
```

## Repository and Service Patterns

### Repository Pattern

All repositories follow the same pattern:

```rust
#[async_trait]
pub trait MyRepository: Send + Sync {
    async fn get(
        &self,
        ctx: &RequestContext,  // Required for tenant isolation
        id: &str,
    ) -> Result<Option<MyEntity>>;
    
    async fn save(
        &self,
        ctx: &RequestContext,  // Required for tenant isolation
        entity: &MyEntity,
    ) -> Result<()>;
    
    async fn list(
        &self,
        ctx: &RequestContext,  // Required for tenant isolation
        filters: &ListFilters,
        page_size: i64,
        offset: i64,
    ) -> Result<(Vec<MyEntity>, i64)>;
}
```

### SQL Query Pattern

All SQL queries must filter by tenant_id:

```rust
// ✅ Correct: Filters by tenant_id and namespace
sqlx::query("SELECT * FROM my_table WHERE id = $1 AND tenant_id = $2 AND namespace = $3")
    .bind(id)
    .bind(ctx.tenant_id())
    .bind(ctx.namespace())
    .fetch_optional(&*self.pool)
    .await

// ❌ Wrong: Missing tenant_id filter
sqlx::query("SELECT * FROM my_table WHERE id = $1")
    .bind(id)
    .fetch_optional(&*self.pool)
    .await
```

### Service Layer Pattern

All services follow the same pattern:

```rust
impl MyService {
    pub async fn create_entity(
        &self,
        ctx: &RequestContext,  // Required for tenant isolation
        name: &str,
        data: Vec<u8>,
    ) -> Result<MyEntity> {
        // Validate tenant_id
        // Create entity with tenant_id from context
        let entity = MyEntity {
            id: generate_id(),
            tenant_id: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            name: name.to_string(),
            data,
        };
        
        // Save via repository (validates tenant_id)
        self.repository.save(ctx, &entity).await?;
        
        Ok(entity)
    }
    
    pub async fn get_entity(
        &self,
        ctx: &RequestContext,  // Required for tenant isolation
        id: &str,
    ) -> Result<MyEntity> {
        // Repository automatically filters by tenant_id
        self.repository.get(ctx, id).await?
            .ok_or_else(|| MyError::NotFound(id.to_string()))
    }
}
```

## Configuration Management

### Loading Configuration

```rust
use plexspaces_node::config_loader::ConfigLoader;

// Load from YAML file with environment variable substitution
let loader = ConfigLoader::new();
let spec = loader.load_release_spec("config/release.yaml").await?;
```

The loader rejects unknown keys (the error names the key) and fails on `${VAR}` references to unset variables; see [Release YAML validation](installation.md#release-yaml-validation).

### Environment Variable Precedence

The `PLEXSPACES_*` overrides are applied afterwards by `plexspaces_common::config_manager::initialize(&mut spec)` (the CLI `start` command calls it), and win over file values:

```bash
# Set environment variables
export PLEXSPACES_NODE_ID=node1
export PLEXSPACES_GRPC_ADDRESS=0.0.0.0:8000
export PLEXSPACES_CLUSTER_NAME=my-cluster
export PLEXSPACES_JWT_PRIVATE_KEY_FILE=./certs/jwt-es256.pem
```

The JWT key variables are consulted only when neither `private_key_pem` nor `private_key_file` is set in the file ([Key Management](security.md#key-management)).

### Environment Variable Substitution

Use `${VAR_NAME}` or `${VAR_NAME:-default}` in YAML (the default must be non-empty and substitutions cannot be nested):

```yaml
node:
  id: "${PLEXSPACES_NODE_ID:-node1}"
  listen_address: "${PLEXSPACES_LISTEN_ADDR:-0.0.0.0:8000}"

runtime:
  security:
    jwt:
      private_key_file: "${JWT_KEY_FILE}"  # Required - no default
      issuer: "${JWT_ISSUER:-https://auth.example.com}"  # Not enforced on validation
```

### Security Validation

HS256 secrets are not supported: there is no `jwt.secret` key (a leftover one fails the config load), and with authentication enabled the node refuses to start if `PLEXSPACES_JWT_SECRET` is set, whether or not `enable_jwt` is true (an empty value counts as unset). With authentication on, the node also requires the ES256 key whatever `enable_jwt` says, because node-to-node tokens use it. Provide the key as a file (`private_key_file` / `PLEXSPACES_JWT_PRIVATE_KEY_FILE`) or inline PEM (`PLEXSPACES_JWT_PRIVATE_KEY`); keep the PEM out of version control. A key set in the release file wins over the environment variables ([Key Management](security.md#key-management)).

## Best Practices

### 1. Always Use RequestContext

**✅ Good:**
```rust
async fn my_function(ctx: &RequestContext, id: &str) -> Result<()> {
    let entity = repository.get(ctx, id).await?;
    // ...
}
```

**❌ Bad:**
```rust
async fn my_function(tenant_id: &str, id: &str) -> Result<()> {
    let entity = repository.get_by_tenant(tenant_id, id).await?;
    // ...
}
```

### 2. Validate Tenant ID at Service Boundaries

**✅ Good:**
```rust
async fn save(&self, ctx: &RequestContext, entity: &MyEntity) -> Result<()> {
    // Validate tenant_id matches context
    if entity.tenant_id != ctx.tenant_id() {
        return Err(MyError::InvalidTenant);
    }
    // ...
}
```

### 3. Always Filter Queries by Tenant ID

**✅ Good:**
```rust
sqlx::query("SELECT * FROM table WHERE id = $1 AND tenant_id = $2")
    .bind(id)
    .bind(ctx.tenant_id())
```

**❌ Bad:**
```rust
sqlx::query("SELECT * FROM table WHERE id = $1")
    .bind(id)
```

### 4. Use Environment Variables for Secrets

**✅ Good:**
```yaml
runtime:
  security:
    jwt:
      private_key_file: "${JWT_KEY_FILE}"  # From environment
```

**❌ Bad:**
```yaml
runtime:
  security:
    jwt:
      private_key_pem: "-----BEGIN PRIVATE KEY-----..."  # Never inline key material in config
```

### 5. Propagate RequestContext Through Call Chain

**✅ Good:**
```rust
async fn handler(ctx: &RequestContext, request: Request) -> Result<Response> {
    let result = service.process(ctx, request.data).await?;
    let entity = repository.save(ctx, &result).await?;
    Ok(Response::from(entity))
}
```

### 6. Log Tenant ID for Audit

**✅ Good:**
```rust
tracing::info!(
    tenant_id = %ctx.tenant_id(),
    namespace = %ctx.namespace(),
    user_id = ?ctx.user_id(),
    "Operation completed"
);
```

### 7. Handle Missing Middleware Tenant Context Gracefully

**✅ Good:**
```rust
// x-tenant-id must already have been set by auth middleware.
let tenant_id = metadata.get("x-tenant-id")
    .and_then(|v| v.to_str().ok())
    .ok_or_else(|| Error::MissingTenantId)?;
```

## Security Best Practices

### 1. Never Bypass Tenant Isolation

**❌ Never do this:**
```rust
// Bypassing tenant isolation
let all_data = sqlx::query("SELECT * FROM table").fetch_all(&*pool).await?;
```

### 2. Validate Tenant ID at Every Boundary

```rust
// At service boundary
if entity.tenant_id != ctx.tenant_id() {
    return Err(Error::Unauthorized);
}

// At repository boundary
if metadata.tenant_id != ctx.tenant_id() {
    return Err(Error::InvalidTenant);
}
```

### 3. Use Parameterized Queries

**✅ Good:**
```rust
sqlx::query("SELECT * FROM table WHERE id = $1 AND tenant_id = $2")
    .bind(id)
    .bind(ctx.tenant_id())
```

**❌ Bad:**
```rust
let query = format!("SELECT * FROM table WHERE id = '{}' AND tenant_id = '{}'", id, ctx.tenant_id());
sqlx::query(&query)  // SQL injection risk
```

### 4. Never Log Sensitive Data

**✅ Good:**
```rust
tracing::info!(
    tenant_id = %ctx.tenant_id(),
    blob_id = %blob_id,
    "Blob accessed"
);
```

**❌ Bad:**
```rust
tracing::info!("Blob data: {:?}", blob_data);  // Don't log sensitive data
```

## Error Handling

### Tenant Isolation Errors

```rust
use plexspaces_actor::RequestContext;

// Repository returns None if tenant doesn't match
let result = repository.get(&ctx, "blob-123").await?;
match result {
    Some(blob) => Ok(blob),
    None => Err(BlobError::NotFound("blob-123".to_string())),
}

// Service validates tenant_id
if metadata.tenant_id != ctx.tenant_id() {
    return Err(BlobError::InvalidInput(
        "Metadata tenant_id does not match context".to_string()
    ));
}
```

## Examples

### Complete Example: Blob Service with Tenant Isolation

```rust
use plexspaces_blob::{BlobMetadata, BlobResult, BlobService, ListFilters, UploadBlobParams};
use plexspaces_actor::RequestContext;

async fn upload_file(
    blob_service: &BlobService,
    ctx: &RequestContext,
    filename: &str,
    data: Vec<u8>,
) -> BlobResult<String> {
    // Upload blob (tenant_id from context)
    let metadata = blob_service.upload_blob(
        ctx,
        UploadBlobParams {
            name: filename.to_string(),
            data: data.into(),
            content_type: Some("application/octet-stream".to_string()),
            ..Default::default()
        },
    ).await?;
    
    Ok(metadata.blob_id)
}

async fn download_file(
    blob_service: &BlobService,
    ctx: &RequestContext,
    blob_id: &str,
) -> BlobResult<Vec<u8>> {
    // Download blob (automatically filtered by tenant_id)
    blob_service.download_blob(ctx, blob_id).await
}

async fn list_files(
    blob_service: &BlobService,
    ctx: &RequestContext,
    offset: i64,
) -> BlobResult<(Vec<BlobMetadata>, i64)> {
    // List blobs (only for tenant in context)
    blob_service.list_blobs(
        ctx,
        &ListFilters::default(),
        10,  // limit
        offset,
    ).await
}
```

## Related Documentation

- [Security Guide](security.md): Comprehensive security configuration and best practices
- [Installation Guide](installation.md): Setup and deployment instructions
- [Getting Started](getting-started.md): Quick start guide
- [Concepts Guide](concepts.md): Core concepts and architecture
