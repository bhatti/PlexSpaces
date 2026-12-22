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

//! Default timeouts of the typed references.

use std::time::Duration;

/// Default timeout for GenServer call operations (30 seconds).
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for FSM operations (30 seconds).
pub const DEFAULT_FSM_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for workflow queries and signals that wait (30 seconds). The workflow itself
/// can live much longer; only each call is time-limited.
pub const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Default timeout for `WorkflowRef::run` (5 minutes). Use `run_with_timeout` for longer runs.
pub const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(300);
