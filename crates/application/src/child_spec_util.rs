// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Helpers for `application.v1.ChildSpec` identity (`ActorIdentity`).

use std::sync::Arc;

use crate::ApplicationError;
use plexspaces_actor::ActorId;
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_proto::supervision::v1::{ChildSpec, SupervisorSpec};

/// The facet type that makes an actor virtual (activated on demand, passivated when idle).
pub(crate) const VIRTUAL_ACTOR_FACET: &str = "virtual_actor";

/// The child's `virtual_actor` facet, when it declares one.
pub(crate) fn virtual_actor_facet(
    child: &ChildSpec,
) -> Option<&plexspaces_proto::common::v1::Facet> {
    child
        .facets
        .iter()
        .find(|facet| facet.r#type == VIRTUAL_ACTOR_FACET)
}

/// Returns `actor_identity` when present and valid (same rules as [`ActorId`] / proto
/// `ActorIdentity`).
pub fn require_child_identity(spec: &ChildSpec) -> Result<&ActorIdentity, ApplicationError> {
    let Some(ref id) = spec.actor_identity else {
        return Err(ApplicationError::ConfigError(
            "ChildSpec missing actor_identity (name + actor_type)".to_string(),
        ));
    };
    ActorId::validate_proto_actor_identity(id).map_err(|e| {
        ApplicationError::ConfigError(format!("ChildSpec.actor_identity invalid: {e}"))
    })?;
    Ok(id)
}

/// Bound of the supervisor nesting when the release config sets none.
const DEFAULT_MAX_TREE_DEPTH: u32 = 8;

/// Bound of the children of one tree when the release config sets none.
const DEFAULT_MAX_TREE_CHILDREN: u32 = 10_000;

/// How deep and wide a deployed supervision tree may be (`node.supervision_limits`).
///
/// A tenant writes the spec, so its size is untrusted: the bounds apply before anything is
/// built, or a deep or wide tree exhausts the stack or memory ahead of the tenant actor cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeLimits {
    /// Deepest nesting of supervisors below the root supervisor.
    pub max_depth: u32,
    /// Most children (workers and nested supervisors) in the whole tree.
    pub max_children: u32,
}

impl Default for TreeLimits {
    fn default() -> Self {
        Self {
            max_depth: DEFAULT_MAX_TREE_DEPTH,
            max_children: DEFAULT_MAX_TREE_CHILDREN,
        }
    }
}

impl TreeLimits {
    /// The limits of a node: a missing config or a zero value keeps the built-in default.
    pub fn from_config(config: Option<&plexspaces_proto::node::v1::SupervisionLimits>) -> Self {
        let default = Self::default();
        let Some(config) = config else { return default };
        let pick = |value: u32, fallback: u32| if value == 0 { fallback } else { value };
        Self {
            max_depth: pick(config.max_tree_depth, default.max_depth),
            max_children: pick(config.max_tree_children, default.max_children),
        }
    }
}

/// Checks the shape of the tree before anything starts: nesting depth, total children and
/// unique `(name, actor_type)` identities across the whole tree (nested supervisors share the
/// application's namespace, so a repeated identity would be one actor id).
///
/// Walks an explicit stack, never the call stack, so an adversarial nesting cannot overflow it.
pub(crate) fn validate_tree_shape(
    app_name: &str,
    root: &SupervisorSpec,
    limits: &TreeLimits,
) -> Result<(), ApplicationError> {
    let mut identities = std::collections::HashSet::new();
    let mut children = 0u64;
    let mut pending = vec![(root, 0u32)];
    while let Some((spec, depth)) = pending.pop() {
        for child in &spec.children {
            children += 1;
            if children > u64::from(limits.max_children) {
                return Err(ApplicationError::ConfigError(format!(
                    "application '{app_name}' declares more than {} children in its \
                     supervision tree",
                    limits.max_children
                )));
            }
            // A missing or invalid identity is reported, with its position, by the per-child
            // validation that runs next; here only repeats are looked for.
            if let Some(identity) = &child.actor_identity {
                if !identities.insert((identity.name.as_str(), identity.actor_type.as_str())) {
                    return Err(ApplicationError::ConfigError(format!(
                        "application '{app_name}' declares child '{}' of class '{}' twice",
                        identity.name, identity.actor_type
                    )));
                }
            }
            if let Some(nested) = &child.supervisor {
                if depth + 1 > limits.max_depth {
                    return Err(ApplicationError::ConfigError(format!(
                        "application '{app_name}' nests supervisors deeper than {}",
                        limits.max_depth
                    )));
                }
                pending.push((nested, depth + 1));
            }
        }
    }
    Ok(())
}

/// Checks that the facet registry has a factory for every facet type the tree declares, before
/// any child starts, so a typo or a facet the node lacks fails the deploy instead of a child.
pub(crate) async fn validate_declared_facets(
    service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
    root: &SupervisorSpec,
) -> Result<(), ApplicationError> {
    let mut declaring: Vec<&ChildSpec> = Vec::new();
    let mut pending = vec![root];
    while let Some(spec) = pending.pop() {
        for child in &spec.children {
            if !child.facets.is_empty() {
                declaring.push(child);
            }
            if let Some(nested) = &child.supervisor {
                pending.push(nested);
            }
        }
    }
    if declaring.is_empty() {
        return Ok(());
    }
    let registry = service_locator
        .get_facet_registry()
        .await
        .ok_or_else(|| {
            ApplicationError::ConfigError(
                "the tree declares facets but the node has no facet registry".to_string(),
            )
        })?
        .inner_clone();
    for child in declaring {
        plexspaces_actor::validate_facet_types(&child.facets, &registry).map_err(|e| {
            ApplicationError::ConfigError(format!(
                "child '{}' declares facet '{}' which this node does not provide",
                child
                    .actor_identity
                    .as_ref()
                    .map_or("?", |id| id.name.as_str()),
                e.facet_type
            ))
        })?;
    }
    Ok(())
}

/// Appends every `ChildSpec` of the tree (nested supervisors included) to `acc`.
pub(crate) fn collect_child_specs<'a>(spec: &'a SupervisorSpec, acc: &mut Vec<&'a ChildSpec>) {
    for child in &spec.children {
        acc.push(child);
        if let Some(nested_supervisor) = &child.supervisor {
            collect_child_specs(nested_supervisor, acc);
        }
    }
}

/// The `ActorSpawnSpec` the instance and init payload of a supervised child are built from.
/// One definition for WASM and native trees, so the two cannot drift.
pub(crate) fn child_build_spec(
    child_spec: &ChildSpec,
    namespace: &str,
    tenant_id: &str,
) -> ActorSpawnSpec {
    ActorSpawnSpec {
        identity: child_spec.actor_identity.clone(),
        role: child_spec.role.clone(),
        namespace: namespace.to_string(),
        tenant_id: tenant_id.to_string(),
        // The factory applies its own default to an unspecified visibility.
        visibility: plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityUnspecified as i32,
        behavior_kind: child_spec.behavior_kind.clone().unwrap_or_default(),
        args: child_spec.args.clone(),
        facets: child_spec.facets.clone(),
        labels: std::collections::HashMap::new(),
        config: None,
        ..Default::default()
    }
}

/// The self-contained spawn spec of a child, or `None` when it has no behavior class.
pub(crate) fn child_spawn_spec(
    child_spec: &ChildSpec,
    namespace: &str,
    tenant_id: &str,
) -> Option<ActorSpawnSpec> {
    let identity = child_spec.actor_identity.as_ref()?;
    if identity.actor_type.is_empty() {
        return None;
    }
    Some(child_build_spec(child_spec, namespace, tenant_id))
}

/// Registers the declarations of ALL children with the virtual actor manager at deploy time
/// (a node without a manager registers nothing), so a name resolves to its behavior class
/// before the child is built. A refused definition fails the deploy: a child that cannot be
/// re-activated by name is not a deployment the caller can rely on.
pub(crate) async fn register_virtual_definitions(
    service_locator: &Arc<dyn plexspaces_actor::ServiceLocator>,
    child_specs: &[&ChildSpec],
    namespace: &str,
    tenant_id: &str,
) -> Result<(), crate::ApplicationError> {
    let Some(manager) = service_locator.virtual_actor_manager().await else {
        return Ok(());
    };
    for child_spec in child_specs {
        let Some(spawn_spec) = child_spawn_spec(child_spec, namespace, tenant_id) else {
            continue;
        };
        plexspaces_actor::register_virtual_actor_definition(&manager, spawn_spec)
            .await
            .map_err(|e| {
                crate::ApplicationError::ConfigError(format!(
                    "registering the definition of child '{}': {e}",
                    child_spec
                        .actor_identity
                        .as_ref()
                        .map_or("", |id| id.name.as_str())
                ))
            })?;
    }
    Ok(())
}

/// Whether a failed actor stop says the actor is already gone (typed, not by message text).
pub(crate) fn is_actor_not_found(e: &plexspaces_actor::ActorFactoryError) -> bool {
    matches!(e, plexspaces_actor::ActorFactoryError::NotFound(_))
}

#[cfg(test)]
mod shape_tests {
    use super::*;

    fn worker(name: &str, class: &str) -> ChildSpec {
        ChildSpec {
            actor_identity: Some(ActorIdentity {
                name: name.to_string(),
                actor_type: class.to_string(),
            }),
            role: "worker".to_string(),
            ..Default::default()
        }
    }

    fn supervisor(name: &str, children: Vec<ChildSpec>) -> ChildSpec {
        ChildSpec {
            role: "supervisor".to_string(),
            supervisor: Some(SupervisorSpec {
                children,
                ..Default::default()
            }),
            ..worker(name, "sup")
        }
    }

    /// The text of a `ConfigError`; any other variant fails the test.
    fn config_text(error: ApplicationError) -> String {
        match error {
            ApplicationError::ConfigError(text) => text,
            other => panic!("expected ConfigError, got {other:?}"),
        }
    }

    fn tree(children: Vec<ChildSpec>) -> SupervisorSpec {
        SupervisorSpec {
            children,
            ..Default::default()
        }
    }

    fn limits(max_depth: u32, max_children: u32) -> TreeLimits {
        TreeLimits {
            max_depth,
            max_children,
        }
    }

    #[test]
    fn nesting_up_to_the_depth_limit_is_accepted_and_one_more_is_refused() {
        let nested = tree(vec![supervisor(
            "a",
            vec![supervisor("b", vec![worker("w", "w")])],
        )]);

        assert!(validate_tree_shape("app", &nested, &limits(2, 100)).is_ok());
        let refused = validate_tree_shape("app", &nested, &limits(1, 100)).unwrap_err();
        let text = config_text(refused);
        assert!(text.contains("deeper than 1"), "{text}");
    }

    #[test]
    fn children_are_counted_over_the_whole_tree() {
        let spec = tree(vec![
            worker("w1", "w"),
            supervisor("s", vec![worker("w2", "w"), worker("w3", "w")]),
        ]);

        assert!(validate_tree_shape("app", &spec, &limits(4, 4)).is_ok());
        let refused = validate_tree_shape("app", &spec, &limits(4, 3)).unwrap_err();
        let text = config_text(refused);
        assert!(text.contains("more than 3 children"), "{text}");
    }

    #[test]
    fn a_repeated_identity_is_refused_even_across_supervisors() {
        let twice = tree(vec![
            worker("w", "class"),
            supervisor("s", vec![worker("w", "class")]),
        ]);
        let distinct = tree(vec![
            worker("w", "one"),
            supervisor("s", vec![worker("w", "two")]),
        ]);

        let refused = validate_tree_shape("app", &twice, &limits(4, 100)).unwrap_err();
        let text = config_text(refused);
        assert!(text.contains("child 'w' of class 'class' twice"), "{text}");
        assert!(validate_tree_shape("app", &distinct, &limits(4, 100)).is_ok());
    }

    #[test]
    fn a_hostile_nesting_is_refused_without_recursing() {
        let mut spec = tree(vec![worker("leaf", "w")]);
        for level in 0..5_000 {
            spec = tree(vec![supervisor(&format!("s{level}"), spec.children)]);
        }

        let refused = validate_tree_shape("app", &spec, &TreeLimits::default()).unwrap_err();
        let text = config_text(refused);
        assert!(text.contains("deeper than 8"), "{text}");
    }

    #[test]
    fn zero_or_missing_config_keeps_the_defaults() {
        use plexspaces_proto::node::v1::SupervisionLimits;
        assert_eq!(TreeLimits::from_config(None), TreeLimits::default());
        let zero = SupervisionLimits {
            max_tree_depth: 0,
            max_tree_children: 0,
        };
        assert_eq!(TreeLimits::from_config(Some(&zero)), TreeLimits::default());
        let set = SupervisionLimits {
            max_tree_depth: 3,
            max_tree_children: 7,
        };
        assert_eq!(TreeLimits::from_config(Some(&set)), limits(3, 7));
    }

    fn facet_child(name: &str, facet_type: &str) -> ChildSpec {
        ChildSpec {
            facets: vec![plexspaces_proto::common::v1::Facet {
                r#type: facet_type.to_string(),
                ..Default::default()
            }],
            ..worker(name, "w")
        }
    }

    #[tokio::test]
    async fn a_tree_declaring_facets_needs_a_node_with_a_facet_registry() {
        let bare: Arc<dyn plexspaces_actor::ServiceLocator> =
            Arc::new(plexspaces_services::ServiceLocatorImpl::new());

        let refused = validate_declared_facets(&bare, &tree(vec![facet_child("w", "timer")]))
            .await
            .unwrap_err();
        let text = config_text(refused);
        assert!(text.contains("no facet registry"), "{text}");
        // Without a declared facet the registry is never consulted.
        assert!(
            validate_declared_facets(&bare, &tree(vec![worker("w", "w")]))
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn an_unknown_facet_type_is_found_in_a_nested_supervisor_and_names_the_child() {
        let node =
            plexspaces_node::create_default_service_locator(Some("n".to_string()), None).await.expect("default service locator");
        let locator: Arc<dyn plexspaces_actor::ServiceLocator> = node;
        let nested = tree(vec![supervisor(
            "s",
            vec![facet_child("deep", "no_such_facet")],
        )]);

        let refused = validate_declared_facets(&locator, &nested)
            .await
            .unwrap_err();

        let text = refused.to_string();
        assert!(
            text.contains("child 'deep' declares facet 'no_such_facet'"),
            "{text}"
        );
    }
}
