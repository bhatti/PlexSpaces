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

//! Resource profile, contract, usage and health tests.

use super::common::*;
use crate::resource::{ResourceContract, ResourceProfile};

#[tokio::test]
async fn test_with_resource_profile() {
    let behavior = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        "test-actor".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();

    let profile = ResourceProfile::ResourceProfileCpuIntensive;

    let actor = ActorInstance::new(
        runtime_actor_id("test-actor"),
        behavior,
        mailbox_pair,
        crate::ActorContext::new(
            "unassigned".to_string(),
            String::new(),
            "test-namespace".to_string(),
            std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
            None,
        ),
    )
    .with_resource_profile(profile);

    // Verify profile was set
    assert_eq!(
        actor.resource_profile,
        ResourceProfile::ResourceProfileCpuIntensive
    );
}

#[tokio::test]
async fn test_with_resource_contract() {
    let behavior = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        "test-actor".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();

    let contract = ResourceContract {
        max_memory_bytes: 1024 * 1024 * 50u64, // 50 MB
        max_cpu_percent: 80.0,
        max_io_ops_per_sec: Some(1000),
        guaranteed_bandwidth_mbps: Some(10),
        max_execution_time: None,
    };

    let actor = ActorInstance::new(
        runtime_actor_id("test-actor"),
        behavior,
        mailbox_pair,
        crate::ActorContext::new(
            "unassigned".to_string(),
            String::new(),
            "test-namespace".to_string(),
            std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
            None,
        ),
    )
    .with_resource_contract(contract.clone());

    // Verify contract was set
    assert!(actor.resource_contract.is_some());
    let stored_contract = actor.resource_contract.unwrap();
    assert_eq!(stored_contract.max_memory_bytes, 1024 * 1024 * 50u64);
    assert_eq!(stored_contract.max_cpu_percent, 80.0);
    assert_eq!(stored_contract.max_io_ops_per_sec, Some(1000));
}

#[tokio::test]
async fn test_resource_usage() {
    let behavior = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        "test-actor".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();

    let actor = ActorInstance::new(
        runtime_actor_id("test-actor"),
        behavior,
        mailbox_pair,
        crate::ActorContext::new(
            "unassigned".to_string(),
            String::new(),
            "test-namespace".to_string(),
            std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
            None,
        ),
    );

    // Get initial resource usage
    let usage = actor.resource_usage().await;

    // Should have zero initial usage
    assert_eq!(usage.memory_bytes, 0);
    assert_eq!(usage.cpu_percent, 0.0);
    assert_eq!(usage.io_ops_per_sec, 0);
    assert_eq!(usage.network_mbps, 0);
}

#[tokio::test]
async fn test_health_check() {
    let behavior = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        "test-actor".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();

    let actor = ActorInstance::new(
        runtime_actor_id("test-actor"),
        behavior,
        mailbox_pair,
        crate::ActorContext::new(
            "unassigned".to_string(),
            String::new(),
            "test-namespace".to_string(),
            std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
            None,
        ),
    );

    // Check health (should be Healthy initially)
    let health = actor.health().await;

    // Actor just created, should be healthy
    assert!(health.is_healthy());
}

#[tokio::test]
async fn test_validate_resources_without_contract() {
    let behavior = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        "test-actor".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();

    let actor = ActorInstance::new(
        runtime_actor_id("test-actor"),
        behavior,
        mailbox_pair,
        crate::ActorContext::new(
            "unassigned".to_string(),
            String::new(),
            "test-namespace".to_string(),
            std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
            None,
        ),
    );

    // Validate resources (should pass without contract)
    let result = actor.validate_resources().await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_validate_resources_with_contract() {
    let behavior = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        "test-actor".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();

    let contract = ResourceContract {
        max_memory_bytes: 1024 * 1024 * 1000u64, // 1000 MB (high limit)
        max_cpu_percent: 100.0,
        max_io_ops_per_sec: Some(10000),
        guaranteed_bandwidth_mbps: None,
        max_execution_time: None,
    };

    let actor = ActorInstance::new(
        runtime_actor_id("test-actor"),
        behavior,
        mailbox_pair,
        crate::ActorContext::new(
            "unassigned".to_string(),
            String::new(),
            "test-namespace".to_string(),
            std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
            None,
        ),
    )
    .with_resource_contract(contract);

    // Validate resources (should pass with reasonable contract)
    let result = actor.validate_resources().await;
    assert!(result.is_ok());
}
