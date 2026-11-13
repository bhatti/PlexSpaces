// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// Tests for facet_helpers::create_facets_from_config
// Verifies the keyed multi-facet format; a flat (legacy) object is no longer a format

use plexspaces_facet::facet_helpers::create_facets_from_config;
use plexspaces_node::NodeBuilder;
use serde_json::{json, Value};

#[derive(Clone, Copy)]
enum FacetHelpersCase {
    MultiFacet,
    MultiFacetWithProcessGroup,
    SingleVirtualActor,
    LegacyFlatObject,
    EmptyObject,
    NonObject,
    UnknownFacetSkipped,
}

fn case_config(case: FacetHelpersCase) -> Value {
    match case {
        FacetHelpersCase::MultiFacet => json!({
            "virtual_actor": {
                "idle_timeout": "5m",
                "activation_strategy": "lazy"
            },
            "durability": {
                "journal_storage": "memory"
            }
        }),
        FacetHelpersCase::MultiFacetWithProcessGroup => json!({
            "virtual_actor": {
                "idle_timeout": "5m",
                "activation_strategy": "lazy"
            },
            "process_group": {
                "group": "abstractions-group"
            }
        }),
        FacetHelpersCase::SingleVirtualActor => json!({
            "virtual_actor": {
                "idle_timeout": "10m",
                "activation_strategy": "eager"
            }
        }),
        FacetHelpersCase::LegacyFlatObject => json!({
            "idle_timeout": "5m",
            "activation_strategy": "lazy"
        }),
        FacetHelpersCase::EmptyObject => json!({}),
        FacetHelpersCase::NonObject => json!(null),
        FacetHelpersCase::UnknownFacetSkipped => json!({
            "virtual_actor": {
                "idle_timeout": "5m"
            },
            "unknown_facet_type": {
                "some_config": "value"
            }
        }),
    }
}

fn assert_facets(case: FacetHelpersCase, facets: &[Box<dyn plexspaces_facet::Facet>]) {
    match case {
        FacetHelpersCase::MultiFacet => {
            assert_eq!(facets.len(), 2, "multi_facet");
            let types: Vec<String> = facets.iter().map(|f| f.facet_type().to_string()).collect();
            assert!(types.contains(&"virtual_actor".to_string()), "{types:?}");
            assert!(types.contains(&"durability".to_string()), "{types:?}");
        }
        FacetHelpersCase::MultiFacetWithProcessGroup => {
            assert_eq!(facets.len(), 2, "multi_facet_with_process_group");
            let types: Vec<String> = facets.iter().map(|f| f.facet_type().to_string()).collect();
            assert!(types.contains(&"virtual_actor".to_string()), "{types:?}");
            assert!(types.contains(&"process_group".to_string()), "{types:?}");
        }
        FacetHelpersCase::SingleVirtualActor => {
            assert_eq!(facets.len(), 1, "single virtual_actor");
            assert_eq!(facets[0].facet_type(), "virtual_actor");
        }
        FacetHelpersCase::LegacyFlatObject => {
            assert_eq!(facets.len(), 0, "flat objects are not a supported format");
        }
        FacetHelpersCase::EmptyObject => {
            assert_eq!(facets.len(), 0, "empty");
        }
        FacetHelpersCase::NonObject => {
            assert_eq!(facets.len(), 0, "non-object");
        }
        FacetHelpersCase::UnknownFacetSkipped => {
            assert_eq!(facets.len(), 1, "unknown skipped");
            assert_eq!(facets[0].facet_type(), "virtual_actor");
        }
    }
}

/// One node build and one `initialize_services` for all cases.
#[tokio::test]
async fn create_facets_from_config_table() {
    let node = NodeBuilder::new("test-node-facet-helpers")
        .with_in_memory_backends()
        .build()
        .await;
    node.initialize_services()
        .await
        .expect("Failed to initialize services");

    let service_locator = node.service_locator();
    let facet_registry = service_locator
        .facet_registry()
        .await
        .expect("FacetRegistry should be registered");

    for case in [
        FacetHelpersCase::MultiFacet,
        FacetHelpersCase::MultiFacetWithProcessGroup,
        FacetHelpersCase::SingleVirtualActor,
        FacetHelpersCase::LegacyFlatObject,
        FacetHelpersCase::EmptyObject,
        FacetHelpersCase::NonObject,
        FacetHelpersCase::UnknownFacetSkipped,
    ] {
        let config = case_config(case);
        let facets = create_facets_from_config(&config, &facet_registry).await;
        assert_facets(case, &facets);
    }
}
