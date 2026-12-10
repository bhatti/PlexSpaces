// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! DynamoDB-based scheduling state store implementation.
//!
//! ## Purpose
//! Provides a scalable DynamoDB backend for scheduling request storage
//! with proper tenant isolation, efficient status queries, and comprehensive observability.
//!
//! ## Design
//! - **Composite Partition Key**: `{tenant_id}#{namespace}#{request_id}` for tenant isolation
//! - **GSI for status queries**: `status_created_index` for efficient PENDING queries
//! - **Auto-table creation**: Creates table with proper schema on initialization
//! - **Extensible schema**: Uses JSON for metadata, schema_version for future compatibility
//! - **Production-grade**: Full observability (metrics, tracing, structured logging)
//!
//! ## Table Schema
//! ```text
//! Partition Key (pk): "{tenant_id}#{namespace}#{request_id}"
//! Sort Key (sk): "REQUEST" (for future extensibility)
//! Attributes:
//!   - request_id: String
//!   - status: String (PENDING, CLAIMED, SCHEDULED, FAILED)
//!   - claimed_by: String (scheduler holding the claim; only while CLAIMED)
//!   - claim_expires_at_ms: Number (epoch milliseconds; the claim lapses after it)
//!   - requirements_proto_b64: String (base64-encoded proto)
//!   - namespace: String
//!   - tenant_id: String
//!   - selected_node_id: String
//!   - actor_id: String
//!   - error_message: String
//!   - created_at: Number (UNIX timestamp in seconds)
//!   - scheduled_at: Number (UNIX timestamp in seconds)
//!   - completed_at: Number (UNIX timestamp in seconds)
//!   - updated_at: Number (UNIX timestamp in seconds)
//!   - schema_version: Number (for extensibility, default: 1)
//! ```
//!
//! ## GSI (Global Secondary Index)
//! - **GSI-1**: `status_created_index`
//!   - Partition Key (status): `status`
//!   - Sort Key (created_at): `created_at`
//!   - Purpose: Efficient queries by status (PENDING, and CLAIMED with a lapsed claim)
//!
//! ## Claim
//! `claim_request` is one conditional `UpdateItem` (PENDING, or CLAIMED with a lapsed claim, to
//! CLAIMED); a failed condition is `Ok(false)`. The expiry comes from the injected clock.
//!
//! ## Performance Optimizations
//! - Batch operations where possible
//! - Conditional writes for optimistic locking
//! - Connection pooling via AWS SDK
//! - Efficient key design for hot partition avoidance
//!
//! ## Observability
//! - Metrics: Operation latency, error rates, throughput
//! - Tracing: Distributed tracing with tenant context
//! - Logging: Structured logging with request context

use crate::state_store::{backend_error as backend, SchedulingStateStore, SchedulingStoreError};
use async_trait::async_trait;
use aws_sdk_dynamodb::{
    types::{
        AttributeDefinition, AttributeValue, BillingMode, GlobalSecondaryIndex, KeySchemaElement,
        KeyType, Projection, ProjectionType, ScalarAttributeType,
    },
    Client as DynamoDbClient,
};
use base64::{engine::general_purpose, Engine as _};
use chrono::Utc;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_common::Clock;
use plexspaces_proto::scheduling::v1::{SchedulingRequest, SchedulingStatus};
use prost::Message;
use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, error, instrument, warn};

/// Claim write: PENDING, or CLAIMED with a lapsed claim, becomes CLAIMED (`status` is a
/// DynamoDB reserved word, hence the name placeholder).
const CLAIM_UPDATE_EXPRESSION: &str =
    "SET #status = :claimed, claimed_by = :claimant, claim_expires_at_ms = :expires_ms, \
     updated_at = :now_secs ADD attempts :one";

/// The claim only succeeds on an existing, claimable item; a failed check means it is taken,
/// finished or missing, and the caller tells those apart with a read.
const CLAIM_CONDITION_EXPRESSION: &str = "attribute_exists(pk) AND (#status = :pending OR \
     (#status = :claimed AND claim_expires_at_ms < :now_ms))";

/// The expression values of one claim at `now_ms`.
fn claim_values(claimant: &str, now_ms: i64, lease: Duration) -> HashMap<String, AttributeValue> {
    let lease_ms = i64::try_from(lease.as_millis()).unwrap_or(i64::MAX);
    HashMap::from([
        (":pending".to_string(), AttributeValue::S("PENDING".to_string())),
        (":claimed".to_string(), AttributeValue::S("CLAIMED".to_string())),
        (":claimant".to_string(), AttributeValue::S(claimant.to_string())),
        (
            ":expires_ms".to_string(),
            AttributeValue::N(now_ms.saturating_add(lease_ms).to_string()),
        ),
        (":now_ms".to_string(), AttributeValue::N(now_ms.to_string())),
        (":now_secs".to_string(), AttributeValue::N((now_ms / 1000).to_string())),
        (":one".to_string(), AttributeValue::N("1".to_string())),
    ])
}

/// The filter of a status query on the status index: the caller's scope (none for the system
/// scope, which reads every tenant), and for CLAIMED the lapsed-claim condition.
fn status_filter(
    all_tenants: bool,
    skip_namespace: bool,
    lapsed_claims_only: bool,
) -> Option<String> {
    let mut conditions = Vec::new();
    if !all_tenants {
        conditions.push("tenant_id = :tenant_id");
        if !skip_namespace {
            conditions.push("namespace = :namespace");
        }
    }
    if lapsed_claims_only {
        conditions.push("claim_expires_at_ms < :now_ms");
    }
    (!conditions.is_empty()).then(|| conditions.join(" AND "))
}

/// DynamoDB scheduling state store with scalable observability.
///
/// ## Example
/// ```rust,no_run
/// use plexspaces_scheduler::state_store::ddb::DynamoDBSchedulingStateStore;
/// use plexspaces_proto::scheduling::v1::SchedulingRequest;
/// use plexspaces_actor::{RequestContext, RequestContextExt};
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
/// let store = DynamoDBSchedulingStateStore::new(
///     "us-east-1".to_string(),
///     "plexspaces-scheduler".to_string(),
///     Some("http://localhost:8000".to_string()), // For local testing
///     std::sync::Arc::new(plexspaces_common::SystemClock),
/// ).await?;
///
/// let ctx = RequestContext::new_without_auth("tenant1".to_string(), "ns1".to_string());
/// let request = SchedulingRequest {
///     request_id: "req-1".to_string(),
///     namespace: "ns1".to_string(),
///     tenant_id: "tenant1".to_string(),
///     status: 0,
///     selected_node_id: String::new(),
///     actor_id: String::new(),
///     error_message: String::new(),
///     requirements: None,
///     ..Default::default()
/// };
/// use plexspaces_scheduler::state_store::SchedulingStateStore;
/// SchedulingStateStore::store_request(&store, &ctx, request).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct DynamoDBSchedulingStateStore {
    /// DynamoDB client
    client: DynamoDbClient,
    /// Table name
    table_name: String,
    /// Schema version (for extensibility)
    schema_version: u32,
    /// Times claim expiry (never DynamoDB's own clock, so tests can move it).
    clock: Arc<dyn Clock>,
}

impl DynamoDBSchedulingStateStore {
    /// Create a new DynamoDB scheduling state store.
    ///
    /// ## Arguments
    /// * `region` - AWS region (e.g., "us-east-1")
    /// * `table_name` - DynamoDB table name
    /// * `endpoint_url` - Optional endpoint URL (for DynamoDB Local testing)
    /// * `clock` - time source of claim expiry
    ///
    /// ## Behavior
    /// - Creates table if it doesn't exist (idempotent)
    /// - Creates GSI for efficient status queries
    ///
    /// ## Returns
    /// DynamoDBSchedulingStateStore or error if table creation fails
    #[instrument(skip(region, table_name, endpoint_url, clock), fields(region = %region, table_name = %table_name))]
    pub async fn new(
        region: String,
        table_name: String,
        endpoint_url: Option<String>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let start_time = std::time::Instant::now();

        // Build AWS config
        let mut config_builder = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new(region.clone()));

        // Set endpoint URL if provided (for local testing)
        if let Some(endpoint) = endpoint_url {
            config_builder = config_builder.endpoint_url(endpoint);
        }

        let config = config_builder.load().await;
        let client = DynamoDbClient::new(&config);

        // Create table if it doesn't exist (idempotent)
        Self::ensure_table_exists(&client, &table_name).await?;

        let duration = start_time.elapsed();
        metrics::histogram!(
            "plexspaces_scheduler_ddb_init_duration_seconds",
            "backend" => "dynamodb"
        )
        .record(duration.as_secs_f64());

        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                table_name = %table_name,
                region = %region,
                duration_ms = duration.as_millis(),
                "DynamoDB scheduling state store initialized"
            );
        }

        Ok(Self {
            client,
            table_name,
            schema_version: 1,
            clock,
        })
    }

    /// Ensure table exists, create if it doesn't.
    ///
    /// ## Schema
    /// - Partition Key: `pk` (String) - Composite: `{tenant_id}#{namespace}#{request_id}`
    /// - Sort Key: `sk` (String) - Always "REQUEST" for now (extensibility)
    /// - GSI: `status_created_index` for efficient status queries
    #[instrument(skip(client), fields(table_name = %table_name))]
    async fn ensure_table_exists(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        // Check if table exists
        match client.describe_table().table_name(table_name).send().await {
            Ok(_) => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(table_name = %table_name, "DynamoDB table already exists");
                }
                return Ok(());
            }
            Err(e) => {
                // Table doesn't exist, create it
                if !e
                    .as_service_error()
                    .is_some_and(|service| service.is_resource_not_found_exception())
                {
                    return Err(format!("Failed to check table existence: {}", e).into());
                }
            }
        }

        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(table_name = %table_name, "Creating DynamoDB table");
        }

        // Create table with composite key for tenant isolation
        let pk_key_schema = KeySchemaElement::builder()
            .attribute_name("pk")
            .key_type(KeyType::Hash)
            .build()
            .map_err(|e| format!("Failed to build key schema: {}", e))?;

        let sk_key_schema = KeySchemaElement::builder()
            .attribute_name("sk")
            .key_type(KeyType::Range)
            .build()
            .map_err(|e| format!("Failed to build key schema: {}", e))?;

        let pk_attr = AttributeDefinition::builder()
            .attribute_name("pk")
            .attribute_type(ScalarAttributeType::S)
            .build()
            .map_err(|e| format!("Failed to build attribute definition: {}", e))?;

        let sk_attr = AttributeDefinition::builder()
            .attribute_name("sk")
            .attribute_type(ScalarAttributeType::S)
            .build()
            .map_err(|e| format!("Failed to build attribute definition: {}", e))?;

        let status_attr = AttributeDefinition::builder()
            .attribute_name("status")
            .attribute_type(ScalarAttributeType::S)
            .build()
            .map_err(|e| format!("Failed to build attribute definition: {}", e))?;

        let created_at_attr = AttributeDefinition::builder()
            .attribute_name("created_at")
            .attribute_type(ScalarAttributeType::N)
            .build()
            .map_err(|e| format!("Failed to build attribute definition: {}", e))?;

        let gsi_pk_schema = KeySchemaElement::builder()
            .attribute_name("status")
            .key_type(KeyType::Hash)
            .build()
            .map_err(|e| format!("Failed to build GSI key schema: {}", e))?;

        let gsi_sk_schema = KeySchemaElement::builder()
            .attribute_name("created_at")
            .key_type(KeyType::Range)
            .build()
            .map_err(|e| format!("Failed to build GSI key schema: {}", e))?;

        let gsi_projection = Projection::builder()
            .projection_type(ProjectionType::All)
            .build();

        let gsi = GlobalSecondaryIndex::builder()
            .index_name("status_created_index")
            .key_schema(gsi_pk_schema)
            .key_schema(gsi_sk_schema)
            .projection(gsi_projection)
            .build()
            .map_err(|e| format!("Failed to build GSI: {}", e))?;

        let create_table_result = client
            .create_table()
            .table_name(table_name)
            .billing_mode(BillingMode::PayPerRequest) // On-demand for scalability
            .key_schema(pk_key_schema)
            .key_schema(sk_key_schema)
            .attribute_definitions(pk_attr)
            .attribute_definitions(sk_attr)
            .attribute_definitions(status_attr)
            .attribute_definitions(created_at_attr)
            .global_secondary_indexes(gsi)
            .send()
            .await;

        match create_table_result {
            Ok(_) => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(table_name = %table_name, "DynamoDB table created successfully");
                }
                // Wait for table to be active
                Self::wait_for_table_active(client, table_name).await?;
                Ok(())
            }
            Err(e) => {
                // Check if table was created concurrently
                if e.as_service_error()
                    .is_some_and(|service| service.is_resource_in_use_exception())
                {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        debug!(table_name = %table_name, "Table created concurrently, waiting for active");
                    }
                    Self::wait_for_table_active(client, table_name).await?;
                    Ok(())
                } else {
                    Err(format!("Failed to create DynamoDB table: {}", e).into())
                }
            }
        }
    }

    /// Wait for table to become active.
    #[instrument(skip(client), fields(table_name = %table_name))]
    async fn wait_for_table_active(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        use aws_sdk_dynamodb::types::TableStatus;

        let mut attempts = 0;
        let max_attempts = 30; // 30 seconds max wait

        loop {
            let describe_result = client
                .describe_table()
                .table_name(table_name)
                .send()
                .await
                .map_err(|e| format!("Failed to describe table: {}", e))?;

            if let Some(status) = describe_result.table().and_then(|t| t.table_status()) {
                match status {
                    TableStatus::Active => {
                        if tracing::enabled!(tracing::Level::DEBUG) {
                            debug!(table_name = %table_name, "Table is now active");
                        }
                        return Ok(());
                    }
                    TableStatus::Creating => {
                        attempts += 1;
                        if attempts >= max_attempts {
                            return Err(format!(
                                "Table creation timeout after {} attempts",
                                max_attempts
                            )
                            .into());
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                    _ => {
                        return Err(format!("Table in unexpected status: {:?}", status).into());
                    }
                }
            } else {
                return Err("Table status not available".into());
            }
        }
    }

    /// Create composite partition key from tenant_id, namespace, and request_id.
    /// Format: "{tenant_id}#{namespace}#{request_id}" (the namespace may be empty; scheduling requests of the background scheduler carry no tenant).
    fn composite_key(tenant_id: &str, namespace: &str, request_id: &str) -> String {
        format!("{}#{}#{}", tenant_id, namespace, request_id)
    }

    /// Convert DynamoDB item to SchedulingRequest.
    fn item_to_request(
        item: &HashMap<String, AttributeValue>,
    ) -> Result<SchedulingRequest, SchedulingStoreError> {
        let request_id = item
            .get("request_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| backend("Missing request_id attribute"))?
            .to_string();

        let status_str = item
            .get("status")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| backend("Missing status attribute"))?
            .to_string();

        let status = match status_str.as_str() {
            "PENDING" => SchedulingStatus::SchedulingStatusPending as i32,
            "SCHEDULED" => SchedulingStatus::SchedulingStatusScheduled as i32,
            "FAILED" => SchedulingStatus::SchedulingStatusFailed as i32,
            "CLAIMED" => SchedulingStatus::SchedulingStatusClaimed as i32,
            _ => SchedulingStatus::SchedulingStatusUnspecified as i32,
        };

        let requirements_proto_b64 = item
            .get("requirements_proto_b64")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| backend("Missing requirements_proto_b64 attribute"))?
            .to_string();

        // Decode requirements from base64
        let requirements_bytes =
            general_purpose::STANDARD.decode(&requirements_proto_b64).map_err(backend)?;
        let requirements = plexspaces_proto::v1::actor::ActorResourceRequirements::decode(
            requirements_bytes.as_slice(),
        )
        .map_err(backend)?;

        let namespace = item
            .get("namespace")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| backend("Missing namespace attribute"))?
            .to_string();

        let tenant_id = item
            .get("tenant_id")
            .and_then(|v| v.as_s().ok())
            .ok_or_else(|| backend("Missing tenant_id attribute"))?
            .to_string();

        let claimed_by = item
            .get("claimed_by")
            .and_then(|v| v.as_s().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();

        let claim_expires_at = item
            .get("claim_expires_at_ms")
            .and_then(|v| v.as_n().ok())
            .and_then(|s| s.parse::<i64>().ok())
            .map(|ms| plexspaces_proto::prost_types::Timestamp {
                seconds: ms.div_euclid(1000),
                nanos: (ms.rem_euclid(1000) * 1_000_000) as i32,
            });

        let selected_node_id = item
            .get("selected_node_id")
            .and_then(|v| v.as_s().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();

        let actor_id = item
            .get("actor_id")
            .and_then(|v| v.as_s().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();

        let error_message = item
            .get("error_message")
            .and_then(|v| v.as_s().ok())
            .map(|s| s.to_string())
            .unwrap_or_default();

        let created_at_secs = item
            .get("created_at")
            .and_then(|v| v.as_n().ok())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or_else(|| Utc::now().timestamp());

        let scheduled_at_secs = item
            .get("scheduled_at")
            .and_then(|v| v.as_n().ok())
            .and_then(|s| s.parse::<i64>().ok());

        let completed_at_secs = item
            .get("completed_at")
            .and_then(|v| v.as_n().ok())
            .and_then(|s| s.parse::<i64>().ok());

        Ok(SchedulingRequest {
            request_id,
            requirements: Some(requirements),
            namespace,
            tenant_id,
            status,
            selected_node_id,
            actor_id,
            error_message,
            created_at: Some(plexspaces_proto::prost_types::Timestamp {
                seconds: created_at_secs,
                nanos: 0,
            }),
            scheduled_at: scheduled_at_secs.map(|secs| plexspaces_proto::prost_types::Timestamp {
                seconds: secs,
                nanos: 0,
            }),
            completed_at: completed_at_secs.map(|secs| plexspaces_proto::prost_types::Timestamp {
                seconds: secs,
                nanos: 0,
            }),
            claimed_by,
            claim_expires_at,
            attempts: item
                .get("attempts")
                .and_then(|v| v.as_n().ok())
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0),
        })
    }

    /// Convert SchedulingRequest to DynamoDB item.
    /// Uses request tenant_id/namespace as-is; the background scheduler's requests carry no tenant.
    fn request_to_item(
        &self,
        request: &SchedulingRequest,
    ) -> Result<HashMap<String, AttributeValue>, SchedulingStoreError> {
        let pk = Self::composite_key(&request.tenant_id, &request.namespace, &request.request_id);

        // Encode requirements to base64
        let requirements_proto_b64 = if let Some(ref req) = request.requirements {
            let mut buf = Vec::new();
            req.encode(&mut buf).map_err(backend)?;
            general_purpose::STANDARD.encode(&buf)
        } else {
            return Err(SchedulingStoreError::InvalidRequest(
                "requirements field is required".to_string(),
            ));
        };

        let status_str = match SchedulingStatus::try_from(request.status) {
            Ok(SchedulingStatus::SchedulingStatusPending) => "PENDING",
            Ok(SchedulingStatus::SchedulingStatusScheduled) => "SCHEDULED",
            Ok(SchedulingStatus::SchedulingStatusFailed) => "FAILED",
            Ok(SchedulingStatus::SchedulingStatusClaimed) => "CLAIMED",
            _ => "UNSPECIFIED",
        };

        let created_at_secs = request
            .created_at
            .as_ref()
            .map(|t| t.seconds)
            .unwrap_or_else(|| Utc::now().timestamp());

        let scheduled_at_secs = request.scheduled_at.as_ref().map(|t| t.seconds);
        let completed_at_secs = request.completed_at.as_ref().map(|t| t.seconds);
        let updated_at_secs = Utc::now().timestamp();

        let mut item = HashMap::new();
        item.insert("pk".to_string(), AttributeValue::S(pk));
        item.insert("sk".to_string(), AttributeValue::S("REQUEST".to_string()));
        item.insert(
            "request_id".to_string(),
            AttributeValue::S(request.request_id.clone()),
        );
        item.insert(
            "status".to_string(),
            AttributeValue::S(status_str.to_string()),
        );
        item.insert(
            "requirements_proto_b64".to_string(),
            AttributeValue::S(requirements_proto_b64),
        );
        item.insert(
            "namespace".to_string(),
            AttributeValue::S(request.namespace.clone()),
        );
        item.insert(
            "tenant_id".to_string(),
            AttributeValue::S(request.tenant_id.clone()),
        );
        item.insert(
            "selected_node_id".to_string(),
            AttributeValue::S(request.selected_node_id.clone()),
        );
        item.insert(
            "actor_id".to_string(),
            AttributeValue::S(request.actor_id.clone()),
        );
        item.insert(
            "error_message".to_string(),
            AttributeValue::S(request.error_message.clone()),
        );
        item.insert(
            "created_at".to_string(),
            AttributeValue::N(created_at_secs.to_string()),
        );
        if let Some(secs) = scheduled_at_secs {
            item.insert(
                "scheduled_at".to_string(),
                AttributeValue::N(secs.to_string()),
            );
        }
        if let Some(secs) = completed_at_secs {
            item.insert(
                "completed_at".to_string(),
                AttributeValue::N(secs.to_string()),
            );
        }
        item.insert(
            "updated_at".to_string(),
            AttributeValue::N(updated_at_secs.to_string()),
        );
        item.insert(
            "schema_version".to_string(),
            AttributeValue::N(self.schema_version.to_string()),
        );
        if !request.claimed_by.is_empty() {
            item.insert(
                "claimed_by".to_string(),
                AttributeValue::S(request.claimed_by.clone()),
            );
        }
        if let Some(ts) = request.claim_expires_at.as_ref() {
            let expires_ms = ts.seconds * 1000 + i64::from(ts.nanos) / 1_000_000;
            item.insert(
                "claim_expires_at_ms".to_string(),
                AttributeValue::N(expires_ms.to_string()),
            );
        }
        item.insert("attempts".to_string(), AttributeValue::N(request.attempts.to_string()));

        Ok(item)
    }
}

#[async_trait]
impl SchedulingStateStore for DynamoDBSchedulingStateStore {
    #[instrument(
        skip(self, ctx, request),
        fields(
            request_id = %request.request_id,
            tenant_id = %ctx.tenant_id(),
            namespace = %ctx.namespace()
        )
    )]
    async fn store_request(
        &self,
        ctx: &RequestContext,
        request: SchedulingRequest,
    ) -> Result<(), SchedulingStoreError> {
        // Validate tenant/namespace match
        if request.tenant_id != ctx.tenant_id() || request.namespace != ctx.namespace() {
            return Err(SchedulingStoreError::scope_mismatch(&request, ctx));
        }
        let start_time = std::time::Instant::now();

        let item = self.request_to_item(&request)?;

        // Conditional put: only if request doesn't exist
        match self
            .client
            .put_item()
            .table_name(&self.table_name)
            .set_item(Some(item))
            .condition_expression("attribute_not_exists(pk)")
            .send()
            .await
        {
            Ok(_) => {
                let duration = start_time.elapsed();
                metrics::histogram!(
                    "plexspaces_scheduler_ddb_store_duration_seconds",
                    "backend" => "dynamodb"
                )
                .record(duration.as_secs_f64());
                metrics::counter!(
                    "plexspaces_scheduler_ddb_store_total",
                    "backend" => "dynamodb",
                    "result" => "success"
                )
                .increment(1);

                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(
                        request_id = %request.request_id,
                        duration_ms = duration.as_millis(),
                        "Scheduling request stored successfully"
                    );
                }
                Ok(())
            }
            Err(e) => {
                if e.as_service_error()
                    .is_some_and(|service| service.is_conditional_check_failed_exception())
                {
                    // Request was created concurrently
                    metrics::counter!(
                        "plexspaces_scheduler_ddb_store_errors_total",
                        "backend" => "dynamodb",
                        "error_type" => "concurrent_creation"
                    )
                    .increment(1);
                    Err(SchedulingStoreError::already_exists(&request.request_id))
                } else {
                    error!(
                        error = %e,
                        request_id = %request.request_id,
                        "Failed to store scheduling request in DynamoDB"
                    );
                    metrics::counter!(
                        "plexspaces_scheduler_ddb_store_errors_total",
                        "backend" => "dynamodb",
                        "error_type" => "put_item_failed"
                    )
                    .increment(1);
                    Err(backend(format!("DynamoDB put_item failed: {}", e)))
                }
            }
        }
    }

    #[instrument(
        skip(self, ctx),
        fields(
            request_id = %request_id,
            tenant_id = %ctx.tenant_id(),
            namespace = %ctx.namespace()
        )
    )]
    async fn get_request(
        &self,
        ctx: &RequestContext,
        request_id: &str,
    ) -> Result<Option<SchedulingRequest>, SchedulingStoreError> {
        let start_time = std::time::Instant::now();
        let pk = Self::composite_key(ctx.tenant_id(), ctx.namespace(), request_id);

        // Use composite key for direct lookup (secure and efficient)
        match self
            .client
            .get_item()
            .table_name(&self.table_name)
            .key("pk", AttributeValue::S(pk))
            .key("sk", AttributeValue::S("REQUEST".to_string()))
            .send()
            .await
        {
            Ok(result) => {
                let duration = start_time.elapsed();
                metrics::histogram!(
                    "plexspaces_scheduler_ddb_get_duration_seconds",
                    "backend" => "dynamodb"
                )
                .record(duration.as_secs_f64());

                if let Some(item) = result.item().cloned() {
                    let request = Self::item_to_request(&item)?;
                    // Double-check tenant/namespace match (defense in depth)
                    if request.tenant_id == ctx.tenant_id() && request.namespace == ctx.namespace()
                    {
                        metrics::counter!(
                            "plexspaces_scheduler_ddb_get_total",
                            "backend" => "dynamodb",
                            "result" => "found"
                        )
                        .increment(1);
                        Ok(Some(request))
                    } else {
                        // This should never happen if composite key is correct, but log for security
                        warn!(
                            request_id = %request_id,
                            "Request tenant/namespace mismatch - possible security issue"
                        );
                        metrics::counter!(
                            "plexspaces_scheduler_ddb_get_total",
                            "backend" => "dynamodb",
                            "result" => "not_found"
                        )
                        .increment(1);
                        Ok(None)
                    }
                } else {
                    metrics::counter!(
                        "plexspaces_scheduler_ddb_get_total",
                        "backend" => "dynamodb",
                        "result" => "not_found"
                    )
                    .increment(1);
                    Ok(None)
                }
            }
            Err(e) => {
                error!(
                    error = %e,
                    request_id = %request_id,
                    "Failed to get scheduling request from DynamoDB"
                );
                metrics::counter!(
                    "plexspaces_scheduler_ddb_get_errors_total",
                    "backend" => "dynamodb",
                    "error_type" => "get_item_failed"
                )
                .increment(1);
                Err(backend(format!("DynamoDB get_item failed: {}", e)))
            }
        }
    }

    #[instrument(
        skip(self, ctx, request),
        fields(
            request_id = %request.request_id,
            tenant_id = %ctx.tenant_id(),
            namespace = %ctx.namespace()
        )
    )]
    async fn update_request(
        &self,
        ctx: &RequestContext,
        request: SchedulingRequest,
    ) -> Result<(), SchedulingStoreError> {
        // Validate tenant/namespace match
        if request.tenant_id != ctx.tenant_id() || request.namespace != ctx.namespace() {
            return Err(SchedulingStoreError::scope_mismatch(&request, ctx));
        }
        let start_time = std::time::Instant::now();

        let item = self.request_to_item(&request)?;

        // Only an existing request is updated: a missing one is `NotFound`, never created.
        match self
            .client
            .put_item()
            .table_name(&self.table_name)
            .set_item(Some(item))
            .condition_expression("attribute_exists(pk)")
            .send()
            .await
        {
            Ok(_) => {
                let duration = start_time.elapsed();
                metrics::histogram!(
                    "plexspaces_scheduler_ddb_update_duration_seconds",
                    "backend" => "dynamodb"
                )
                .record(duration.as_secs_f64());
                metrics::counter!(
                    "plexspaces_scheduler_ddb_update_total",
                    "backend" => "dynamodb",
                    "result" => "success"
                )
                .increment(1);

                if tracing::enabled!(tracing::Level::DEBUG) {
                    debug!(
                        request_id = %request.request_id,
                        duration_ms = duration.as_millis(),
                        "Scheduling request updated successfully"
                    );
                }
                Ok(())
            }
            Err(e) => {
                if e.as_service_error()
                    .is_some_and(|service| service.is_conditional_check_failed_exception())
                {
                    return Err(SchedulingStoreError::NotFound(format!(
                        "Request {} not found",
                        request.request_id
                    )));
                }
                error!(
                    error = %e,
                    request_id = %request.request_id,
                    "Failed to update scheduling request in DynamoDB"
                );
                metrics::counter!(
                    "plexspaces_scheduler_ddb_update_errors_total",
                    "backend" => "dynamodb",
                    "error_type" => "put_item_failed"
                )
                .increment(1);
                Err(backend(format!("DynamoDB put_item failed: {}", e)))
            }
        }
    }

    #[instrument(
        skip(self, ctx),
        fields(
            tenant_id = %ctx.tenant_id(),
            namespace = %ctx.namespace()
        )
    )]
    async fn query_pending_requests(
        &self,
        ctx: &RequestContext,
        limit: u32,
    ) -> Result<Vec<SchedulingRequest>, SchedulingStoreError> {
        let start_time = std::time::Instant::now();
        let limit = limit as usize;

        // The status index holds one partition per status: PENDING requests, and CLAIMED ones
        // whose claim has lapsed, are two bounded queries merged oldest first.
        let mut requests = self.query_status(ctx, "PENDING", false, limit).await?;
        requests.extend(self.query_status(ctx, "CLAIMED", true, limit).await?);
        requests.sort_by(|a, b| {
            let age = |r: &SchedulingRequest| r.created_at.as_ref().map(|t| t.seconds);
            age(a).cmp(&age(b)).then_with(|| a.request_id.cmp(&b.request_id))
        });
        requests.truncate(limit);

        metrics::histogram!(
            "plexspaces_scheduler_ddb_query_pending_duration_seconds",
            "backend" => "dynamodb"
        )
        .record(start_time.elapsed().as_secs_f64());
        metrics::counter!(
            "plexspaces_scheduler_ddb_query_pending_total",
            "backend" => "dynamodb",
            "result" => "success"
        )
        .increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                count = requests.len(),
                duration_ms = start_time.elapsed().as_millis(),
                "Queried pending scheduling requests"
            );
        }

        Ok(requests)
    }

    #[instrument(
        skip(self, ctx),
        fields(
            request_id = %request_id,
            tenant_id = %ctx.tenant_id(),
            namespace = %ctx.namespace()
        )
    )]
    async fn claim_request(
        &self,
        ctx: &RequestContext,
        request_id: &str,
        claimant: &str,
        lease: Duration,
    ) -> Result<bool, SchedulingStoreError> {
        let pk = Self::composite_key(ctx.tenant_id(), ctx.namespace(), request_id);
        let mut update = self
            .client
            .update_item()
            .table_name(&self.table_name)
            .key("pk", AttributeValue::S(pk))
            .key("sk", AttributeValue::S("REQUEST".to_string()))
            .update_expression(CLAIM_UPDATE_EXPRESSION)
            .condition_expression(CLAIM_CONDITION_EXPRESSION)
            .expression_attribute_names("#status", "status");
        for (name, value) in claim_values(claimant, self.clock.now_ms(), lease) {
            update = update.expression_attribute_values(name, value);
        }

        match update.send().await {
            Ok(_) => Ok(true),
            Err(e)
                if e.as_service_error()
                    .is_some_and(|service| service.is_conditional_check_failed_exception()) =>
            {
                // Not claimed: it is not claimable any more, or it is not in this scope.
                match self.get_request(ctx, request_id).await? {
                    Some(_) => Ok(false),
                    None => Err(SchedulingStoreError::NotFound(format!(
                        "Request {} not found",
                        request_id
                    ))),
                }
            }
            Err(e) => {
                error!(error = %e, request_id = %request_id, "Failed to claim scheduling request");
                Err(backend(format!("DynamoDB update_item failed: {}", e)))
            }
        }
    }

    #[instrument(
        skip(self, ctx, request),
        fields(
            request_id = %request.request_id,
            tenant_id = %ctx.tenant_id(),
            namespace = %ctx.namespace()
        )
    )]
    async fn finish_request(
        &self,
        ctx: &RequestContext,
        request: &SchedulingRequest,
        claimant: &str,
    ) -> Result<bool, SchedulingStoreError> {
        if request.tenant_id != ctx.tenant_id() || request.namespace != ctx.namespace() {
            return Err(SchedulingStoreError::scope_mismatch(request, ctx));
        }
        super::check_outcome_status(request.status)?;
        // The outcome replaces the claim: the stored item carries no claim fields.
        let mut item = self.request_to_item(request)?;
        item.remove("claimed_by");
        item.remove("claim_expires_at_ms");

        match self
            .client
            .put_item()
            .table_name(&self.table_name)
            .set_item(Some(item))
            .condition_expression("#status = :claimed AND claimed_by = :claimant")
            .expression_attribute_names("#status", "status")
            .expression_attribute_values(":claimed", AttributeValue::S("CLAIMED".to_string()))
            .expression_attribute_values(":claimant", AttributeValue::S(claimant.to_string()))
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(e)
                if e.as_service_error()
                    .is_some_and(|service| service.is_conditional_check_failed_exception()) =>
            {
                // Nothing written: the claim was lost, or the request is not in this scope.
                match self.get_request(ctx, &request.request_id).await? {
                    Some(_) => Ok(false),
                    None => Err(SchedulingStoreError::NotFound(format!(
                        "Request {} not found",
                        request.request_id
                    ))),
                }
            }
            Err(e) => {
                error!(error = %e, request_id = %request.request_id, "Failed to finish request");
                Err(backend(format!("DynamoDB put_item failed: {}", e)))
            }
        }
    }
}

impl DynamoDBSchedulingStateStore {
    /// The requests of one status in the caller's scope; for CLAIMED only those whose claim
    /// has lapsed.
    async fn query_status(
        &self,
        ctx: &RequestContext,
        status: &str,
        lapsed_claims_only: bool,
        limit: usize,
    ) -> Result<Vec<SchedulingRequest>, SchedulingStoreError> {
        // Only the system scope reads across tenants; every other context sees its own scope.
        let all_tenants = ctx.is_system_admin();
        let skip_namespace = ctx.should_skip_namespace_filter();
        let mut query = self
            .client
            .query()
            .table_name(&self.table_name)
            .index_name("status_created_index")
            .key_condition_expression("status = :status")
            .expression_attribute_values(":status", AttributeValue::S(status.to_string()))
            .scan_index_forward(true); // Sort by created_at ascending
        if !all_tenants {
            query = query.expression_attribute_values(
                ":tenant_id",
                AttributeValue::S(ctx.tenant_id().to_string()),
            );
            if !skip_namespace {
                query = query.expression_attribute_values(
                    ":namespace",
                    AttributeValue::S(ctx.namespace().to_string()),
                );
            }
        }
        if lapsed_claims_only {
            query = query.expression_attribute_values(
                ":now_ms",
                AttributeValue::N(self.clock.now_ms().to_string()),
            );
        }
        if let Some(filter) = status_filter(all_tenants, skip_namespace, lapsed_claims_only) {
            query = query.filter_expression(filter);
        }

        // A query returns at most 1 MB before the filter applies, so one page can hold no
        // in-scope row at all: read pages until `limit` rows or the end of the partition.
        collect_pages(limit, |start| {
            let query = query.clone().set_exclusive_start_key(start);
            async move {
                let result = query.send().await.map_err(|e| {
                    error!(error = %e, "Failed to query pending scheduling requests from DynamoDB");
                    metrics::counter!(
                        "plexspaces_scheduler_ddb_query_pending_errors_total",
                        "backend" => "dynamodb",
                        "error_type" => "query_failed"
                    )
                    .increment(1);
                    backend(format!("DynamoDB query failed: {}", e))
                })?;
                let mut requests = Vec::new();
                for item in result.items() {
                    match Self::item_to_request(item) {
                        Ok(request) => {
                            let in_scope = all_tenants
                                || (request.tenant_id == ctx.tenant_id()
                                    && (skip_namespace || request.namespace == ctx.namespace()));
                            if in_scope {
                                requests.push(request);
                            } else {
                                warn!("Request outside the caller's scope - skipping");
                            }
                        }
                        Err(e) => {
                            warn!(error = %e, "Unparseable scheduling item, skipping");
                        }
                    }
                }
                Ok(Page { requests, next: result.last_evaluated_key().cloned() })
            }
        })
        .await
    }
}

/// A DynamoDB key as returned in `last_evaluated_key`.
type PageKey = HashMap<String, AttributeValue>;

/// One page of a status query and the key to continue from, `None` at the end.
struct Page {
    requests: Vec<SchedulingRequest>,
    next: Option<PageKey>,
}

/// Collects up to `limit` requests by fetching pages until enough or the partition ends.
async fn collect_pages<F, Fut>(
    limit: usize,
    mut fetch: F,
) -> Result<Vec<SchedulingRequest>, SchedulingStoreError>
where
    F: FnMut(Option<PageKey>) -> Fut,
    Fut: std::future::Future<Output = Result<Page, SchedulingStoreError>>,
{
    let mut collected = Vec::new();
    let mut start = None;
    loop {
        let page = fetch(start.take()).await?;
        collected.extend(page.requests);
        if collected.len() >= limit {
            collected.truncate(limit);
            return Ok(collected);
        }
        match page.next {
            Some(key) => start = Some(key),
            None => return Ok(collected),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_values_expire_one_lease_after_now() {
        let values = claim_values("node-a", 10_000, Duration::from_secs(30));

        assert_eq!(values[":expires_ms"], AttributeValue::N("40000".to_string()));
        assert_eq!(values[":now_ms"], AttributeValue::N("10000".to_string()));
        assert_eq!(values[":now_secs"], AttributeValue::N("10".to_string()));
        assert_eq!(values[":claimant"], AttributeValue::S("node-a".to_string()));
    }

    #[test]
    fn every_claim_placeholder_has_a_value_or_a_name() {
        let values = claim_values("node-a", 0, Duration::ZERO);
        for expression in [CLAIM_UPDATE_EXPRESSION, CLAIM_CONDITION_EXPRESSION] {
            let word = |c: char| c == ':' || c == '_' || c.is_alphanumeric();
            for placeholder in expression.split(|c: char| !word(c)) {
                if placeholder.starts_with(':') {
                    assert!(values.contains_key(placeholder), "{placeholder}");
                }
            }
        }
    }

    fn request_named(id: &str) -> SchedulingRequest {
        SchedulingRequest { request_id: id.to_string(), ..Default::default() }
    }

    fn page(ids: &[&str], next: Option<&str>) -> Page {
        Page {
            requests: ids.iter().map(|id| request_named(id)).collect(),
            next: next.map(|key| {
                HashMap::from([("pk".to_string(), AttributeValue::S(key.to_string()))])
            }),
        }
    }

    /// Serves `pages` in order and records the key each fetch continued from.
    async fn collect(limit: usize, pages: Vec<Page>) -> (Vec<String>, Vec<Option<String>>) {
        let pages = std::sync::Mutex::new(pages.into_iter());
        let starts = std::sync::Mutex::new(Vec::new());
        let found = collect_pages(limit, |start| {
            starts.lock().unwrap().push(
                start.map(|key| key["pk"].as_s().unwrap().to_string()),
            );
            let next = pages.lock().unwrap().next().expect("fetched past the last page");
            async move { Ok(next) }
        })
        .await
        .unwrap();
        let ids = found.into_iter().map(|r| r.request_id).collect();
        (ids, starts.into_inner().unwrap())
    }

    #[tokio::test]
    async fn a_lapsed_claim_on_the_second_page_is_found() {
        let (ids, starts) =
            collect(10, vec![page(&[], Some("k1")), page(&["lapsed"], None)]).await;
        assert_eq!(ids, ["lapsed"]);
        assert_eq!(starts, [None, Some("k1".to_string())]);
    }

    #[tokio::test]
    async fn paging_stops_at_the_limit_without_fetching_more() {
        let (ids, starts) =
            collect(2, vec![page(&["a", "b", "c"], Some("k1"))]).await;
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(starts.len(), 1);
    }

    #[tokio::test]
    async fn paging_ends_with_the_partition() {
        let (ids, _) = collect(10, vec![page(&["a"], Some("k1")), page(&["b"], None)]).await;
        assert_eq!(ids, ["a", "b"]);
    }

    #[test]
    fn the_status_filter_follows_the_scope() {
        assert_eq!(status_filter(true, true, false), None);
        assert_eq!(
            status_filter(true, true, true).as_deref(),
            Some("claim_expires_at_ms < :now_ms")
        );
        assert_eq!(
            status_filter(false, false, false).as_deref(),
            Some("tenant_id = :tenant_id AND namespace = :namespace")
        );
        assert_eq!(
            status_filter(false, true, true).as_deref(),
            Some("tenant_id = :tenant_id AND claim_expires_at_ms < :now_ms")
        );
    }

    fn item_with_requirements(requirements: Option<AttributeValue>) -> HashMap<String, AttributeValue> {
        let mut item = HashMap::from([
            ("request_id".to_string(), AttributeValue::S("r1".to_string())),
            ("status".to_string(), AttributeValue::S("PENDING".to_string())),
            ("namespace".to_string(), AttributeValue::S("ns".to_string())),
            ("tenant_id".to_string(), AttributeValue::S("t1".to_string())),
        ]);
        if let Some(value) = requirements {
            item.insert("requirements_proto_b64".to_string(), value);
        }
        item
    }

    #[test]
    fn an_item_without_requirements_names_the_missing_attribute() {
        let item = item_with_requirements(None);

        let error = DynamoDBSchedulingStateStore::item_to_request(&item).unwrap_err();

        assert!(
            matches!(&error, SchedulingStoreError::Backend(m) if m.contains("requirements_proto_b64")),
            "{error}"
        );
    }

    #[test]
    fn requirements_that_are_not_base64_are_a_backend_error() {
        let item = item_with_requirements(Some(AttributeValue::S("***".to_string())));

        let error = DynamoDBSchedulingStateStore::item_to_request(&item).unwrap_err();

        assert!(matches!(error, SchedulingStoreError::Backend(_)), "{error}");
    }

    #[test]
    fn a_claimed_item_reads_back_with_its_claim() {
        let requirements = plexspaces_proto::v1::actor::ActorResourceRequirements::default();
        let item = HashMap::from([
            ("request_id".to_string(), AttributeValue::S("r1".to_string())),
            ("status".to_string(), AttributeValue::S("CLAIMED".to_string())),
            (
                "requirements_proto_b64".to_string(),
                AttributeValue::S(general_purpose::STANDARD.encode(requirements.encode_to_vec())),
            ),
            ("namespace".to_string(), AttributeValue::S("ns".to_string())),
            ("tenant_id".to_string(), AttributeValue::S("t1".to_string())),
            ("claimed_by".to_string(), AttributeValue::S("node-a".to_string())),
            ("claim_expires_at_ms".to_string(), AttributeValue::N("40250".to_string())),
        ]);

        let request = DynamoDBSchedulingStateStore::item_to_request(&item).unwrap();

        assert_eq!(request.status, SchedulingStatus::SchedulingStatusClaimed as i32);
        assert_eq!(request.claimed_by, "node-a");
        let expires = request.claim_expires_at.unwrap();
        assert_eq!((expires.seconds, expires.nanos), (40, 250_000_000));
    }
}
