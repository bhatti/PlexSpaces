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

//! Tests of event propagation from child supervisors.

use plexspaces_proto::supervision::v1::{EventPropagation, SupervisorEventType};

use super::supervisor_children::should_forward;

fn event(event_type: SupervisorEventType) -> i32 {
    event_type as i32
}

#[test]
fn forward_all_forwards_every_event() {
    for event_type in [
        SupervisorEventType::SupervisorEventChildStarted,
        SupervisorEventType::SupervisorEventChildFailed,
    ] {
        assert!(should_forward(
            &EventPropagation::EventPropagationForwardAll,
            event(event_type)
        ));
    }
}

#[test]
fn filter_critical_forwards_only_failures_exhausted_budgets_and_failed_replacements() {
    let filter = EventPropagation::EventPropagationFilterCritical;
    assert!(should_forward(
        &filter,
        event(SupervisorEventType::SupervisorEventChildRestartFailed)
    ));
    assert!(should_forward(
        &filter,
        event(SupervisorEventType::SupervisorEventChildFailed)
    ));
    assert!(should_forward(
        &filter,
        event(SupervisorEventType::SupervisorEventMaxRestartsExceeded)
    ));
    assert!(!should_forward(
        &filter,
        event(SupervisorEventType::SupervisorEventChildStarted)
    ));
    assert!(!should_forward(
        &filter,
        event(SupervisorEventType::SupervisorEventChildRestarted)
    ));
}

#[test]
fn none_forwards_nothing() {
    assert!(!should_forward(
        &EventPropagation::EventPropagationNone,
        event(SupervisorEventType::SupervisorEventChildFailed)
    ));
}
