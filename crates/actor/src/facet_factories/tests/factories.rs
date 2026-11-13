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

use super::common::{lock_factory, process_group_factory, registry_factory};
use crate::facet_factories::{
    EventEmitterFacetFactory, HttpClientFacetFactory, KeyValueFacetFactory, LoggingFacetFactory,
    MetricsFacetFactory,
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
    let factory = HttpClientFacetFactory;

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
    let factory = EventEmitterFacetFactory;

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
