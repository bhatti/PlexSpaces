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

//! Tests of the typed reference defaults and errors.

use std::time::Duration;

use super::errors::{EventError, FsmError, GenServerError, WorkflowRefError};
use super::timeouts::{
    DEFAULT_CALL_TIMEOUT, DEFAULT_FSM_TIMEOUT, DEFAULT_OPERATION_TIMEOUT, DEFAULT_RUN_TIMEOUT,
};

#[test]
fn test_default_timeouts() {
    assert_eq!(DEFAULT_CALL_TIMEOUT, Duration::from_secs(30));
    assert_eq!(DEFAULT_FSM_TIMEOUT, Duration::from_secs(30));
    assert_eq!(DEFAULT_OPERATION_TIMEOUT, Duration::from_secs(30));
    assert_eq!(DEFAULT_RUN_TIMEOUT, Duration::from_secs(300));
}

#[test]
fn test_error_display() {
    let gen_err = GenServerError::Call("test".to_string());
    assert!(gen_err.to_string().contains("call error"));

    let fsm_err = FsmError::Transition("test".to_string());
    assert!(fsm_err.to_string().contains("transition error"));

    let event_err = EventError::Emit("test".to_string());
    assert!(event_err.to_string().contains("emit error"));

    let workflow_err = WorkflowRefError::Execution("test".to_string());
    assert!(workflow_err.to_string().contains("execution error"));
}
