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

//! Namespace authorization of the application RPCs, through the real service entry points:
//! `application_id` is a namespace, so deploy, status and undeploy authorize it and a list
//! filters to the applications the caller's grant reaches.

use super::{ApplicationDeployServiceImpl, ApplicationServiceImpl};
use crate::ServiceLocatorImpl;
use async_trait::async_trait;
use plexspaces_actor::namespace_test_callers::{
    assert_outcome, denied_message, request, request_in, Case, CALLERS, OTHER, OWN, TENANT,
};
use plexspaces_application::{
    Application, ApplicationError, ApplicationManagerImpl, ApplicationNode,
};
use plexspaces_proto::application::v1::application_deploy_service_server::ApplicationDeployService;
use plexspaces_proto::application::v1::application_service_server::ApplicationService;
use plexspaces_proto::application::v1::{
    DeployApplicationRequest, GetApplicationStatusRequest, ListApplicationsRequest,
    UndeployApplicationRequest,
};
use plexspaces_proto::node::v1::RuntimeConfig;
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;
use tonic::Code;

struct NoopNode;
impl ApplicationNode for NoopNode {
    fn id(&self) -> &str {
        "test-node"
    }
    fn listen_addr(&self) -> &str {
        "127.0.0.1:0"
    }
}

/// An application that starts and stops without doing anything.
struct Plain(&'static str, Vec<String>);

#[async_trait]
impl Application for Plain {
    fn name(&self) -> &str {
        self.0
    }
    fn settings(&self) -> plexspaces_application::ApplicationSettings<'_> {
        plexspaces_application::ApplicationSettings {
            dependencies: &self.1,
            ..Default::default()
        }
    }
    fn version(&self) -> &str {
        "1.0.0"
    }
    async fn start(&mut self, _node: Arc<dyn ApplicationNode>) -> Result<(), ApplicationError> {
        Ok(())
    }
    async fn stop(&mut self, _limit: std::time::Duration) -> Result<(), ApplicationError> {
        Ok(())
    }
}

struct Fixture {
    service: ApplicationServiceImpl,
    manager: Arc<ApplicationManagerImpl>,
    apps: TempDir,
}

fn tenant_ctx(namespace: &str) -> plexspaces_actor::RequestContext {
    use plexspaces_actor::RequestContextExt;
    plexspaces_actor::RequestContext::new_without_auth(TENANT.to_string(), namespace.to_string())
}

fn write_app_dir(apps_dir: &Path, application_id: &str) {
    let dir = apps_dir.join(TENANT).join(application_id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.wasm"), b"\0asm\x01\0\0\0").unwrap();
}

/// Authentication on (frozen as the node does), applications `OWN` and `OTHER` running in tenant
/// `TENANT` with an on-disk directory each.
async fn fixture() -> Fixture {
    let apps = TempDir::new().unwrap();
    let locator = Arc::new(ServiceLocatorImpl::new());
    locator.freeze_auth_disabled(false).unwrap();
    locator
        .register_security_config(plexspaces_proto::node::v1::SecurityConfig {
            disable_auth: false,
            ..Default::default()
        })
        .await.expect("valid security config");
    locator
        .register_runtime_config(RuntimeConfig {
            wasm_apps_directory: apps.path().to_string_lossy().into_owned(),
            ..Default::default()
        })
        .await;
    let manager = Arc::new(ApplicationManagerImpl::new());
    manager.set_node_context(Arc::new(NoopNode)).await;
    locator.register_application_manager(manager.clone()).await;
    for name in [OWN, OTHER] {
        manager
            .register(&tenant_ctx(name), Box::new(Plain(name, Vec::new())))
            .await
            .unwrap();
        manager.start(&tenant_ctx(name), name).await.unwrap();
        write_app_dir(apps.path(), name);
    }
    Fixture {
        service: ApplicationServiceImpl::new(
            locator,
            None,
            std::time::Duration::from_secs(25),
            std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
        )
        .with_application_manager(manager.clone()),
        manager,
        apps,
    }
}

/// The application ids of the status tests with the shared table case each one stands for. The
/// id names the namespace, so the caller's header (empty throughout these tests) does not
/// matter; an id that is not deployed is outside the restricted grant, like `OTHER`.
const STATUS_IDS: [(&str, Case); 3] = [
    (OWN, Case::Own),
    (OTHER, Case::Other),
    ("ns-missing", Case::Other),
];

async fn is_registered(fx: &Fixture, id: &str) -> bool {
    plexspaces_actor::ApplicationManager::get_state(fx.manager.as_ref(), &tenant_ctx(id), id)
        .await
        .is_some()
}

#[tokio::test]
async fn status_authorizes_the_application_id_as_a_namespace() {
    let fx = fixture().await;
    for caller in CALLERS.iter() {
        for (id, case) in STATUS_IDS {
            let message = GetApplicationStatusRequest {
                application_id: id.to_string(),
                ..Default::default()
            };
            let result = fx
                .service
                .get_application_status(request(caller, Case::Empty, message))
                .await;
            assert_outcome(
                &format!("{} / {id}", caller.name),
                result,
                caller.is_denied(case),
                &[Code::Ok],
            );
        }
    }
}

#[tokio::test]
async fn the_header_namespace_is_authorized_as_well_as_the_application_id() {
    let fx = fixture().await;
    for caller in CALLERS.iter() {
        for header_case in [Case::Own, Case::Other] {
            for id_case in [Case::Own, Case::Other] {
                let (header, id) = (header_case.body(), id_case.body());
                let message = GetApplicationStatusRequest {
                    application_id: id.to_string(),
                    ..Default::default()
                };
                let result = fx
                    .service
                    .get_application_status(request_in(caller, header, message))
                    .await;
                // Either name outside the grant refuses the call.
                let denied = caller.is_denied(id_case) || caller.is_denied(header_case);
                assert_outcome(
                    &format!("{} / header {header} / {id}", caller.name),
                    result,
                    denied,
                    &[Code::Ok],
                );
            }
        }
    }
}

#[tokio::test]
async fn a_refused_status_answers_the_same_for_an_existing_and_a_missing_application() {
    let fx = fixture().await;
    let restricted = &CALLERS[0];
    let mut answers = Vec::new();
    for id in [OTHER, "ns-missing-too"] {
        let message = GetApplicationStatusRequest {
            application_id: id.to_string(),
            ..Default::default()
        };
        let status = fx
            .service
            .get_application_status(request(restricted, Case::Empty, message))
            .await
            .unwrap_err();
        answers.push((status.code(), status.message().to_string()));
    }
    // "ns-missing-too" is outside the grant like OTHER: the refusal cannot tell them apart.
    assert_eq!(answers[0], answers[1]);
    assert_eq!(answers[0], (Code::PermissionDenied, denied_message()));
}

#[tokio::test]
async fn list_shows_only_the_applications_the_grant_reaches() {
    let fx = fixture().await;
    for caller in CALLERS.iter() {
        let response = fx
            .service
            .list_applications(request(
                caller,
                Case::Empty,
                ListApplicationsRequest::default(),
            ))
            .await
            .unwrap()
            .into_inner();
        let listed: Vec<_> = response
            .applications
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(listed, caller.visible(&[OWN, OTHER]), "{}", caller.name);
    }
}

#[tokio::test]
async fn a_refused_undeploy_touches_nothing() {
    let fx = fixture().await;
    let restricted = &CALLERS[0];
    let message = UndeployApplicationRequest {
        application_id: OTHER.to_string(),
        ..Default::default()
    };

    let result = fx
        .service
        .undeploy_application(request(restricted, Case::Empty, message))
        .await;

    assert_outcome("undeploy other", result, true, &[]);
    assert!(
        is_registered(&fx, OTHER).await,
        "the application keeps running"
    );
    assert!(fx
        .apps
        .path()
        .join(TENANT)
        .join(OTHER)
        .join("app.wasm")
        .exists());
}

#[tokio::test]
async fn undeploy_refuses_the_whole_cascade_when_a_running_dependent_is_outside_the_grant() {
    let fx = fixture().await;
    let restricted = &CALLERS[0];
    // `ns-dependent` (outside the restricted grant) runs on top of OWN, which the caller holds.
    let dependent = "ns-dependent";
    fx.manager
        .register(
            &tenant_ctx(dependent),
            Box::new(Plain(dependent, vec![OWN.to_string()])),
        )
        .await
        .unwrap();
    fx.manager
        .start(&tenant_ctx(dependent), dependent)
        .await
        .unwrap();
    let message = UndeployApplicationRequest {
        application_id: OWN.to_string(),
        ..Default::default()
    };

    let result = fx
        .service
        .undeploy_application(request(restricted, Case::Empty, message))
        .await;

    assert_outcome("undeploy with foreign dependent", result, true, &[]);
    assert!(is_registered(&fx, OWN).await);
    assert!(is_registered(&fx, dependent).await);
    let state = |id: &'static str| {
        let manager = fx.manager.clone();
        async move {
            plexspaces_actor::ApplicationManager::get_state(manager.as_ref(), &tenant_ctx(id), id)
                .await
        }
    };
    assert_eq!(
        state(dependent).await,
        Some(plexspaces_proto::v1::application::ApplicationState::ApplicationStateRunning),
        "nothing was stopped"
    );
    assert!(fx
        .apps
        .path()
        .join(TENANT)
        .join(OWN)
        .join("app.wasm")
        .exists());
}

#[tokio::test]
async fn a_permitted_undeploy_removes_only_its_own_namespace() {
    let fx = fixture().await;
    let restricted = &CALLERS[0];
    let message = UndeployApplicationRequest {
        application_id: OWN.to_string(),
        ..Default::default()
    };

    let result = fx
        .service
        .undeploy_application(request(restricted, Case::Empty, message))
        .await;

    assert!(result.unwrap().into_inner().success);
    assert!(!is_registered(&fx, OWN).await);
    assert!(!fx.apps.path().join(TENANT).join(OWN).exists());
    assert!(is_registered(&fx, OTHER).await);
    assert!(fx
        .apps
        .path()
        .join(TENANT)
        .join(OTHER)
        .join("app.wasm")
        .exists());
}

#[tokio::test]
async fn deploy_authorizes_the_application_id_before_anything_is_registered() {
    let fx = fixture().await;
    for caller in CALLERS.iter() {
        for case in [Case::Own, Case::Other] {
            let id = case.body();
            // The request has no config, so a permitted call ends in the validation error that
            // follows authorization.
            let message = DeployApplicationRequest {
                application_id: id.to_string(),
                version: "1.0.0".to_string(),
                ..Default::default()
            };
            let result = ApplicationDeployServiceImpl::new(fx.service.clone())
                .deploy_application(request(caller, Case::Empty, message))
                .await;
            assert_outcome(
                &format!("{} / {id}", caller.name),
                result,
                caller.is_denied(case),
                &[Code::InvalidArgument],
            );
        }
    }
}
