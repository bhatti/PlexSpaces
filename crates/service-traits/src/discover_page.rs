// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Mapping between a `DiscoverRequest` / `DiscoverResponse` and a registry keyset page.
//!
//! # Purpose
//! The gRPC object-registry service and the WASM `registry` host function answer the same
//! `Discover` contract. Both go through this module so they bound the page, read the same
//! filters and compute `has_more` / `next_page_token` identically.
//!
//! # Architecture Context
//! The request becomes [`DiscoverOptions`] with `limit = page_size + 1`; the extra row tells
//! whether another page exists without a count query. [`DiscoverPage`] trims it and derives the
//! continuation token from the last row kept. Scope checking of the token stays in the registry.
//!
//! # Examples
//! ```rust
//! use plexspaces_service_traits::{DiscoverPage, DiscoverQuery};
//! use plexspaces_proto::object_registry::v1::{DiscoverRequest, ObjectRegistration};
//!
//! let query = DiscoverQuery::from_request(&DiscoverRequest { page_size: 1, ..Default::default() }).unwrap();
//! assert_eq!(query.options.limit, 2);
//! let rows = vec![ObjectRegistration::default(), ObjectRegistration::default()];
//! assert!(DiscoverPage::new(rows, query.page_size).has_more);
//! ```

use crate::discover_cursor::{DiscoverCursor, ObjectKey};
use crate::object_registry::{DiscoverOptions, HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_common::paging::{self, Page};
use plexspaces_proto::object_registry::v1::{DiscoverRequest, DiscoverResponse};

/// A `DiscoverRequest` the registry cannot answer as asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidDiscoverRequest(pub String);

/// The registry query a `DiscoverRequest` asks for, and the page size it is capped to.
#[derive(Debug)]
pub struct DiscoverQuery {
    /// Query to hand to `ObjectRegistry::discover`; `limit` is `page_size + 1`.
    pub options: DiscoverOptions,
    /// Rows the caller gets back per page.
    pub page_size: usize,
}

impl DiscoverQuery {
    /// Reads the filters, page size and page token of `body`.
    ///
    /// Fails closed on what cannot be honoured: results are in registry-key order, so a
    /// requested order is rejected rather than silently ignored; the `node_id` and
    /// `max_heartbeat_age` filters are not implemented and are rejected rather than ignored
    /// (ignoring them would return rows the caller asked to exclude); an enum value this build
    /// does not know is rejected rather than dropped (dropping a filter widens the result);
    /// and a negative page size or malformed token is rejected rather than treated as the
    /// default or the first page. A page size of 0 means the default (100), and one above 1000
    /// is clamped to 1000.
    pub fn from_request(body: &DiscoverRequest) -> Result<Self, InvalidDiscoverRequest> {
        let unsupported = |what: &str| InvalidDiscoverRequest(format!("{what} is not supported"));
        if !body.sort_by.is_empty() || body.descending {
            return Err(InvalidDiscoverRequest(
                "sort_by and descending are not supported: results are ordered by registry key"
                    .into(),
            ));
        }
        if !body.node_id.is_empty() {
            return Err(unsupported("the node_id filter"));
        }
        if body.max_heartbeat_age.is_some() {
            return Err(unsupported("the max_heartbeat_age filter"));
        }
        let object_type = if body.object_type == 0 {
            None
        } else {
            Some(ObjectType::try_from(body.object_type).map_err(|_| {
                InvalidDiscoverRequest(format!("unknown object_type {}", body.object_type))
            })?)
        };
        let unknown_health =
            |status: i32| InvalidDiscoverRequest(format!("unknown health_status {status}"));
        let health_status = if body.health_status == 0 {
            None
        } else {
            Some(
                HealthStatus::try_from(body.health_status)
                    .map_err(|_| unknown_health(body.health_status))?,
            )
        };
        let health_statuses = body
            .health_statuses
            .iter()
            .filter(|status| **status != 0)
            .map(|status| HealthStatus::try_from(*status).map_err(|_| unknown_health(*status)))
            .collect::<Result<Vec<_>, _>>()?;
        let non_empty = |values: &Vec<String>| (!values.is_empty()).then(|| values.clone());
        let page_size = paging::clamp_page_size(body.page_size)
            .map_err(|e| InvalidDiscoverRequest(e.to_string()))?;
        // The token names the last key of the previous page, so a page never depends on rows
        // that changed since: results are in registry-key order, not creation order.
        let cursor = DiscoverCursor::from_token(&body.page_token)
            .map_err(|e| InvalidDiscoverRequest(e.to_string()))?;

        Ok(Self {
            options: DiscoverOptions {
                object_type,
                object_category: (!body.object_category.is_empty())
                    .then(|| body.object_category.clone()),
                capabilities: non_empty(&body.capabilities),
                labels: non_empty(&body.labels),
                health_status,
                health_statuses,
                cursor: Some(cursor),
                limit: page_size + 1,
                ..Default::default()
            },
            page_size,
        })
    }
}

/// One page of a discover, with whether another follows.
#[derive(Debug)]
pub struct DiscoverPage {
    /// At most `page_size` registrations, in registry-key order.
    pub registrations: Vec<ObjectRegistration>,
    /// Whether another page exists.
    pub has_more: bool,
    /// Token for the next page; empty when `has_more` is false.
    pub next_page_token: String,
}

impl DiscoverPage {
    /// Trims `fetched` (read with `limit = page_size + 1`) to `page_size` rows.
    pub fn new(fetched: Vec<ObjectRegistration>, page_size: usize) -> Self {
        let page =
            Page::from_overfetch(fetched, page_size, |last| ObjectKey::from(last).to_bytes());
        Self {
            registrations: page.items,
            has_more: page.next.is_some(),
            next_page_token: page.next.unwrap_or_default(),
        }
    }

    /// The wire response; `total_count` is the size of this page, not of the registry.
    pub fn into_response(self, request_id: String) -> DiscoverResponse {
        DiscoverResponse {
            request_id,
            total_count: self.registrations.len() as i64,
            registrations: self.registrations,
            has_more: self.has_more,
            next_page_token: self.next_page_token,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(n: usize) -> Vec<ObjectRegistration> {
        (0..n)
            .map(|i| ObjectRegistration {
                tenant_id: "t".into(),
                namespace: "ns".into(),
                object_type: 1,
                object_id: format!("a{i}"),
                ..Default::default()
            })
            .collect()
    }

    fn request(page_size: i32) -> DiscoverRequest {
        DiscoverRequest {
            page_size,
            ..Default::default()
        }
    }

    #[test]
    fn page_size_defaults_and_is_capped() {
        assert_eq!(
            DiscoverQuery::from_request(&request(0)).unwrap().page_size,
            100
        );
        assert_eq!(
            DiscoverQuery::from_request(&request(7))
                .unwrap()
                .options
                .limit,
            8
        );
        assert_eq!(
            DiscoverQuery::from_request(&request(5000))
                .unwrap()
                .page_size,
            1000
        );
    }

    #[test]
    fn filters_are_read_and_unspecified_values_dropped() {
        let body = DiscoverRequest {
            object_type: ObjectType::ObjectTypeActor as i32,
            object_category: "cat".into(),
            capabilities: vec!["c".into()],
            labels: vec!["l".into()],
            health_status: HealthStatus::HealthStatusHealthy as i32,
            health_statuses: vec![0, HealthStatus::HealthStatusDegraded as i32],
            ..Default::default()
        };
        let options = DiscoverQuery::from_request(&body).unwrap().options;
        assert_eq!(options.object_type, Some(ObjectType::ObjectTypeActor));
        assert_eq!(options.object_category.as_deref(), Some("cat"));
        assert_eq!(options.capabilities, Some(vec!["c".to_string()]));
        assert_eq!(options.labels, Some(vec!["l".to_string()]));
        assert_eq!(
            options.health_status,
            Some(HealthStatus::HealthStatusHealthy)
        );
        assert_eq!(
            options.health_statuses,
            vec![HealthStatus::HealthStatusDegraded]
        );
        let bare = DiscoverQuery::from_request(&request(1)).unwrap().options;
        assert!(bare.object_type.is_none() && bare.capabilities.is_none() && bare.labels.is_none());
        assert!(bare.object_category.is_none() && bare.health_status.is_none());
    }

    #[test]
    fn unknown_enum_values_are_rejected_instead_of_widening_the_result() {
        let bad_type = DiscoverRequest {
            object_type: 9_999,
            ..Default::default()
        };
        assert!(DiscoverQuery::from_request(&bad_type)
            .unwrap_err()
            .0
            .contains("object_type"));
        let bad_health = DiscoverRequest {
            health_status: 9_999,
            ..Default::default()
        };
        assert!(DiscoverQuery::from_request(&bad_health)
            .unwrap_err()
            .0
            .contains("health_status"));
        let bad_set = DiscoverRequest {
            health_statuses: vec![HealthStatus::HealthStatusHealthy as i32, 9_999],
            ..Default::default()
        };
        assert!(DiscoverQuery::from_request(&bad_set)
            .unwrap_err()
            .0
            .contains("health_status"));
    }

    #[test]
    fn filters_the_registry_cannot_apply_are_rejected() {
        let by_node = DiscoverRequest {
            node_id: "n1".into(),
            ..Default::default()
        };
        assert!(DiscoverQuery::from_request(&by_node)
            .unwrap_err()
            .0
            .contains("node_id"));
        let by_age = DiscoverRequest {
            max_heartbeat_age: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
            ..Default::default()
        };
        assert!(DiscoverQuery::from_request(&by_age)
            .unwrap_err()
            .0
            .contains("max_heartbeat_age"));
    }

    #[test]
    fn a_negative_page_size_is_rejected() {
        let error = DiscoverQuery::from_request(&request(-1)).unwrap_err();
        assert!(
            error.0.contains("page size must not be negative"),
            "{error}"
        );
        assert_eq!(
            DiscoverQuery::from_request(&request(i32::MIN))
                .unwrap_err()
                .0,
            "page size must not be negative (got -2147483648)"
        );
    }

    #[test]
    fn sort_options_and_malformed_tokens_are_rejected() {
        let sorted = DiscoverRequest {
            sort_by: "name".into(),
            ..Default::default()
        };
        let unsorted =
            "sort_by and descending are not supported: results are ordered by registry key";
        assert_eq!(
            DiscoverQuery::from_request(&sorted).unwrap_err().0,
            unsorted
        );
        let descending = DiscoverRequest {
            descending: true,
            ..Default::default()
        };
        assert_eq!(
            DiscoverQuery::from_request(&descending).unwrap_err().0,
            unsorted
        );
        let bad_token = DiscoverRequest {
            page_token: "garbage".into(),
            ..Default::default()
        };
        assert_eq!(
            DiscoverQuery::from_request(&bad_token).unwrap_err().0,
            "invalid page token: unknown version"
        );
    }

    #[test]
    fn token_in_request_becomes_the_cursor() {
        let token = DiscoverCursor::after(&rows(1)[0]).to_token();
        let body = DiscoverRequest {
            page_token: token,
            ..Default::default()
        };
        let options = DiscoverQuery::from_request(&body).unwrap().options;
        assert_eq!(options.cursor, Some(DiscoverCursor::after(&rows(1)[0])));
    }

    #[test]
    fn extra_row_sets_has_more_and_token_of_last_kept_row() {
        let page = DiscoverPage::new(rows(3), 2);
        assert!(page.has_more);
        assert_eq!(page.registrations.len(), 2);
        assert_eq!(
            page.next_page_token,
            DiscoverCursor::after(&page.registrations[1]).to_token()
        );
    }

    #[test]
    fn exact_fit_and_empty_pages_have_no_token() {
        for fetched in [rows(2), rows(1), rows(0)] {
            let page = DiscoverPage::new(fetched, 2);
            assert!(!page.has_more);
            assert!(page.next_page_token.is_empty());
        }
    }

    #[test]
    fn response_carries_page_counts() {
        let response = DiscoverPage::new(rows(3), 2).into_response("req".into());
        assert_eq!(response.request_id, "req");
        assert_eq!(response.total_count, 2);
        assert!(response.has_more);
    }
}
