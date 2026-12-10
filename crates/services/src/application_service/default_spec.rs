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

//! The default single-worker `ApplicationSpec` shared by the HTTP and gRPC deploy paths.

use plexspaces_actor::wasm_worker_actor_type_from_application_name;
use plexspaces_proto::application::v1::{ApplicationSpec, ApplicationType};
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_proto::supervision::v1::{
    ChildSpec, RestartPolicy, SupervisionStrategy, SupervisorSpec,
};

/// Create a default ApplicationSpec with a single worker actor supervisor tree.
///
/// This ensures consistent behavior between HTTP and gRPC deployment paths.
/// When no ApplicationSpec is provided, we create a minimal spec with:
/// - Application type: ACTIVE
/// - One-for-one supervision strategy
/// - Single worker actor with the application name as ID
///
/// ## Arguments
/// * `name` - Application/actor name
/// * `version` - Application version
/// * `behavior_kind` - Optional OTP-style behavior for logging (e.g. "GenEvent" for event-handler actors)
///
/// ## Returns
/// ApplicationSpec with default supervisor tree
pub fn create_default_application_spec(
    name: &str,
    version: &str,
    behavior_kind: Option<&str>,
) -> ApplicationSpec {
    let default_supervisor = SupervisorSpec {
        strategy: SupervisionStrategy::SupervisionStrategyOneForOne.into(),
        max_restarts: 5,
        max_restart_window: None,
        children: vec![ChildSpec {
            actor_identity: Some(ActorIdentity {
                name: name.to_string(),
                actor_type: wasm_worker_actor_type_from_application_name(name),
            }),
            role: "worker".to_string(),
            restart: RestartPolicy::RestartPolicyPermanent.into(),
            behavior_kind: behavior_kind.map(String::from),
            ..Default::default()
        }],
        ..Default::default()
    };

    ApplicationSpec {
        name: name.to_string(),
        tenant_id: String::new(), // Resolved by the deploy path, never defaulted here
        version: version.to_string(),
        description: format!("WASM application: {}", name),
        r#type: ApplicationType::ApplicationTypeActive.into(),
        dependencies: vec![],
        env: std::collections::HashMap::new(),
        supervisor: Some(default_supervisor),
        // Deployment configuration
        enabled: true,
        auto_start: true,
        shutdown_timeout: Some(prost_types::Duration {
            seconds: 60,
            nanos: 0,
        }),
        metadata: None,
        seed_nodes: vec![],
        required_service_links: vec![],
        allowed_namespaces: vec![],
        static_mount: String::new(),
        start_timeout: None,
        restart_policy: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_default_application_spec_uses_app_name() {
        let spec = create_default_application_spec("heat-diffusion-rust", "1.0.0", None);
        assert_eq!(spec.name, "heat-diffusion-rust");
    }
}
