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

//! Tests of strategy and policy serialization.

use crate::supervisor::{RestartPolicy, SupervisionStrategy};

#[test]
fn test_supervision_strategy_serialization() {
    // Test OneForOne
    let strategy = SupervisionStrategy::OneForOne {
        max_restarts: 3,
        within_seconds: 60,
    };
    let json = serde_json::to_string(&strategy).unwrap();
    let deserialized: SupervisionStrategy = serde_json::from_str(&json).unwrap();
    match deserialized {
        SupervisionStrategy::OneForOne {
            max_restarts,
            within_seconds,
        } => {
            assert_eq!(max_restarts, 3);
            assert_eq!(within_seconds, 60);
        }
        _ => panic!("Wrong strategy type"),
    }

    // Test OneForAll
    let strategy = SupervisionStrategy::OneForAll {
        max_restarts: 5,
        within_seconds: 30,
    };
    let json = serde_json::to_string(&strategy).unwrap();
    let _: SupervisionStrategy = serde_json::from_str(&json).unwrap();

    // Test RestForOne
    let strategy = SupervisionStrategy::RestForOne {
        max_restarts: 2,
        within_seconds: 120,
    };
    let json = serde_json::to_string(&strategy).unwrap();
    let _: SupervisionStrategy = serde_json::from_str(&json).unwrap();
}

#[test]
fn test_restart_policy_serialization() {
    // Test all restart policy variants
    let policies = vec![
        RestartPolicy::Permanent,
        RestartPolicy::Transient,
        RestartPolicy::Temporary,
        RestartPolicy::ExponentialBackoff {
            initial_delay_ms: 100,
            max_delay_ms: 10000,
            factor: 2.0,
        },
    ];

    for policy in policies {
        let json = serde_json::to_string(&policy).unwrap();
        let _: RestartPolicy = serde_json::from_str(&json).unwrap();
    }
}
