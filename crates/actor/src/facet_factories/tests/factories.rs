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

//! Tests of each factory creating its facet.

use plexspaces_facet::FacetFactory;

use super::common::{http_client_factory, lock_factory, process_group_factory, registry_factory};
use crate::facet_factories::{
    EventEmitterFacetFactory, KeyValueFacetFactory, LoggingFacetFactory, MetricsFacetFactory,
};

#[tokio::test]
async fn test_lock_facet_factory() {
    let factory = lock_factory();

    let facet = factory
        .create(serde_json::json!({ "priority": 30 }))
        .await
        .unwrap();
    assert_eq!(facet.facet_type(), "locks");
    assert_eq!(factory.metadata().facet_type, "locks");
}

#[tokio::test]
async fn test_registry_facet_factory() {
    let factory = registry_factory().await;

    let facet = factory
        .create(serde_json::json!({ "priority": 30 }))
        .await
        .unwrap();
    assert_eq!(facet.facet_type(), "registry");
    assert_eq!(factory.metadata().facet_type, "registry");
}

#[tokio::test]
async fn test_process_group_facet_factory() {
    let factory = process_group_factory();

    let facet = factory
        .create(serde_json::json!({ "priority": 30 }))
        .await
        .unwrap();
    assert_eq!(facet.facet_type(), "process_group");
    assert_eq!(factory.metadata().facet_type, "process_group");
}

#[tokio::test]
async fn test_keyvalue_facet_factory() {
    let factory = KeyValueFacetFactory;

    let facet = factory
        .create(serde_json::json!({ "priority": 30 }))
        .await
        .unwrap();
    assert_eq!(facet.facet_type(), "keyvalue");
    assert_eq!(factory.metadata().facet_type, "keyvalue");
}

#[tokio::test]
async fn test_http_client_facet_factory() {
    let factory = http_client_factory();

    let config = serde_json::json!({
        "priority": 20
    });

    let facet = factory.create(config).await;
    assert!(facet.is_ok());
    let facet = facet.unwrap();
    assert_eq!(facet.facet_type(), "http_client");

    let metadata = factory.metadata();
    assert_eq!(metadata.facet_type, "http_client");
}

#[tokio::test]
async fn test_event_emitter_facet_factory() {
    let factory =
        EventEmitterFacetFactory::new(std::sync::Arc::new(crate::TestServiceLocatorStub::new()));

    let config = serde_json::json!({
        "priority": 10
    });

    let facet = factory.create(config).await;
    assert!(facet.is_ok());
    let facet = facet.unwrap();
    assert_eq!(facet.facet_type(), "event_emitter");

    let metadata = factory.metadata();
    assert_eq!(metadata.facet_type, "event_emitter");
}

#[tokio::test]
async fn test_logging_facet_factory() {
    let factory = LoggingFacetFactory;

    let config = serde_json::json!({
        "priority": 900,
        "level": "info"
    });

    let facet = factory.create(config).await;
    assert!(facet.is_ok());
    let facet = facet.unwrap();
    assert_eq!(facet.facet_type(), "logging");

    let metadata = factory.metadata();
    assert_eq!(metadata.facet_type, "logging");
}

#[tokio::test]
async fn test_metrics_facet_factory() {
    let factory = MetricsFacetFactory;

    let config = serde_json::json!({
        "priority": 800
    });

    let facet = factory.create(config).await;
    assert!(facet.is_ok());
    let facet = facet.unwrap();
    assert_eq!(facet.facet_type(), "metrics");

    let metadata = factory.metadata();
    assert_eq!(metadata.facet_type, "metrics");
}

#[tokio::test]
async fn the_registry_builds_a_tenant_scoped_http_client_facet_and_refuses_roadmap_types() {
    use plexspaces_facet::capabilities::http_client::{HttpClientFacet, HttpClientFacetError};
    use plexspaces_facet::{FacetError, FacetRegistry};

    let mut registry = FacetRegistry::new();
    registry.register(
        "http_client".into(),
        std::sync::Arc::new(http_client_factory()),
    );

    let mut facet = registry
        .create_facet("http_client", serde_json::json!({}))
        .await
        .unwrap();
    facet
        .on_attach(
            "a@n",
            serde_json::json!({"_tenant_id": "acme", "_namespace": "ns"}),
        )
        .await
        .unwrap();
    let http = facet.as_any().downcast_ref::<HttpClientFacet>().unwrap();
    // The locator has no client, so every link is unknown: fail closed.
    let error = http
        .request("billing", Default::default())
        .await
        .unwrap_err();
    assert!(
        matches!(error, HttpClientFacetError::LinkNotAllowed { .. }),
        "{error:?}"
    );

    let error = registry
        .create_facet("mobility", serde_json::json!({}))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, FacetError::NotImplemented(name) if name == "mobility"));
}

#[tokio::test]
async fn the_blob_storage_factory_needs_a_blob_service_on_the_node() {
    use plexspaces_facet::FacetError;

    let factory = crate::facet_factories::BlobStorageFacetFactory::new(std::sync::Arc::new(
        crate::TestServiceLocatorStub::new(),
    ));
    // The stub's locator has no blob service: creating a facet is a typed configuration error.
    let error = factory.create(serde_json::json!({})).await.err().unwrap();
    assert!(
        matches!(&error, FacetError::ConfigurationError(m) if m.contains("blob storage")),
        "{error:?}"
    );
    assert_eq!(factory.metadata().facet_type, "blob_storage");
}

#[tokio::test]
async fn the_secrets_factory_needs_a_secrets_provider_on_the_node() {
    use plexspaces_facet::FacetError;

    let factory = crate::facet_factories::SecretsFacetFactory::new(std::sync::Arc::new(
        crate::TestServiceLocatorStub::new(),
    ));
    // The stub's locator has no provider: creating a facet is a typed configuration error.
    let error = factory.create(serde_json::json!({})).await.err().unwrap();
    assert!(
        matches!(&error, FacetError::ConfigurationError(m) if m.contains("secrets")),
        "{error:?}"
    );
    assert_eq!(factory.metadata().facet_type, "secrets");
}

#[tokio::test]
async fn the_transaction_and_streaming_factories_need_their_node_service() {
    use plexspaces_facet::FacetError;

    let locator = || std::sync::Arc::new(crate::TestServiceLocatorStub::new());
    let transaction = crate::facet_factories::TransactionFacetFactory::new(locator());
    let streaming = crate::facet_factories::StreamingFacetFactory::new(locator());
    let error = transaction
        .create(serde_json::json!({}))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, FacetError::ConfigurationError(m) if m.contains("key-value")),
        "{error:?}"
    );
    let error = streaming.create(serde_json::json!({})).await.err().unwrap();
    assert!(
        matches!(&error, FacetError::ConfigurationError(m) if m.contains("channel")),
        "{error:?}"
    );
    assert_eq!(transaction.metadata().facet_type, "transaction");
    assert_eq!(streaming.metadata().facet_type, "streaming");
}

#[tokio::test]
async fn the_stateless_worker_factory_needs_the_pool_service() {
    use plexspaces_facet::FacetError;

    let factory = crate::facet_factories::StatelessWorkerFacetFactory::new(std::sync::Arc::new(
        crate::TestServiceLocatorStub::new(),
    ));
    let error = factory.create(serde_json::json!({})).await.err().unwrap();
    assert!(
        matches!(&error, FacetError::ConfigurationError(m) if m.contains("pools")),
        "{error:?}"
    );
    assert_eq!(factory.metadata().facet_type, "stateless_worker");
}
