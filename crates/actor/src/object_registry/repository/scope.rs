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

//! Tenant visibility rules shared by the storage backends.

use plexspaces_common::{RequestContext, RequestContextExt};

/// Tenants visible to a caller other than the system scope when authentication is enabled.
///
/// Returns `Some` with the caller's own tenant (nothing when it is empty) so a backend never
/// reads cross-tenant state on their behalf; `None` means the backend may list tenants from
/// storage. A tenant admin is not the system scope and sees its own tenant only.
pub(super) fn own_tenant_only(ctx: &RequestContext) -> Option<Vec<String>> {
    (ctx.auth_enabled && !ctx.is_system_admin()).then(|| {
        (!ctx.tenant_id().is_empty())
            .then(|| ctx.tenant_id().to_string())
            .into_iter()
            .collect()
    })
}
