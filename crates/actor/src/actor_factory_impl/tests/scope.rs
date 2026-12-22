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

//! Tests of tenant and namespace scoping.

use plexspaces_proto::actor::v1::ActorSpawnSpec;

use crate::actor_factory_impl::ActorFactoryImpl;
use crate::{ActorId, RequestContext, RequestContextExt};

fn spec(tenant: &str) -> ActorSpawnSpec {
    ActorSpawnSpec {
        tenant_id: tenant.to_string(),
        ..Default::default()
    }
}

fn scope_of(caller: &str, requested: &str) -> Result<(String, String), String> {
    let ctx = RequestContext::new_without_auth(caller.to_string(), "caller-ns".to_string());
    ActorFactoryImpl::spawn_scope(&ctx, &spec(requested), "actor-ns")
        .map(|s| (s.tenant_id().to_string(), s.namespace().to_string()))
        .map_err(|e| e.to_string())
}

#[test]
fn a_spec_without_a_tenant_inherits_the_callers_and_uses_the_resolved_namespace() {
    assert_eq!(scope_of("acme", ""), Ok(("acme".into(), "actor-ns".into())));
}

#[test]
fn a_spec_naming_the_callers_own_tenant_is_accepted() {
    assert_eq!(
        scope_of("acme", "acme"),
        Ok(("acme".into(), "actor-ns".into()))
    );
}

#[test]
fn a_caller_without_a_tenant_cannot_spawn_even_when_the_spec_names_one() {
    let error = scope_of("", "acme").unwrap_err();
    assert!(error.contains("requires a caller tenant"), "{error}");
    let error = scope_of("", "").unwrap_err();
    assert!(error.contains("requires a caller tenant"), "{error}");
}

#[test]
fn a_caller_without_a_tenant_has_no_access_to_any_actor() {
    let actor_id = ActorId::new("a", "gen_server", "ns", "node").unwrap();
    let no_tenant = RequestContext::new_without_auth(String::new(), String::new());
    let error =
        ActorFactoryImpl::validate_actor_scope(&no_tenant, &actor_id, "acme", "ns").unwrap_err();
    assert!(error.to_string().contains("without a tenant"), "{error}");
    // The system scope names no tenant either: `stop_actor` first resolves the actor's tenant
    // and then validates in that tenant's scope.
    let admin_without_tenant = no_tenant.clone().with_admin(true);
    let error =
        ActorFactoryImpl::validate_actor_scope(&admin_without_tenant, &actor_id, "acme", "ns")
            .unwrap_err();
    assert!(error.to_string().contains("without a tenant"), "{error}");
    let foreign_admin =
        RequestContext::new_without_auth("globex".to_string(), String::new()).with_admin(true);
    let error = ActorFactoryImpl::validate_actor_scope(&foreign_admin, &actor_id, "acme", "ns")
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("caller tenant 'globex' cannot access actor"),
        "{error}"
    );

    let error = ActorFactoryImpl::validate_actor_scope(&foreign_admin, &actor_id, "acme", "ns")
        .unwrap_err()
        .to_string();
    assert!(
        !error.contains("acme"),
        "the owner tenant must not be named: {error}"
    );

    let owner = RequestContext::new_without_auth("acme".to_string(), String::new());
    assert!(ActorFactoryImpl::validate_actor_scope(&owner, &actor_id, "acme", "ns").is_ok());
}

#[test]
fn a_spec_naming_another_tenant_cannot_split_the_mailbox_from_its_channel() {
    let error = scope_of("acme", "globex").unwrap_err();
    assert!(error.contains("Tenant isolation violation"), "{error}");
    assert!(error.contains("acme"), "{error}");
    assert!(
        !error.contains("globex"),
        "the other tenant must not be named: {error}"
    );
}
