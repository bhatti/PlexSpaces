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

//! What a deployed application is allowed to reach beyond itself.
//!
//! ## Purpose
//! One typed value that carries an application's declared grant from its spec to the host that
//! runs its guest code, instead of one positional argument per kind of grant.
//!
//! ## Architecture Context
//! Built from `ApplicationSpec` (`required_service_links`, `allowed_namespaces`) by the
//! application crate and consumed by the wasm-runtime hosts, which turn it into the guest's
//! `RequestContext` (see `RequestContextExt::deployed_code`). It lives in this crate because
//! both of those crates depend on it and on nothing else in common.
//!
//! ## Examples
//! ```rust
//! use plexspaces_common::AppGrant;
//!
//! let grant = AppGrant {
//!     allowed_service_links: ["billing".to_string()].into(),
//!     allowed_namespaces: vec!["shared".to_string()],
//! };
//! assert!(grant.allowed_service_links.contains("billing"));
//! ```

use std::collections::HashSet;

/// The grant of one deployed application: the service links it declared and the namespaces,
/// besides its own, its guest code may address.
///
/// Decision: one value instead of a positional argument per grant kind, so the next grant kind
/// is a field here and not a signature change in every host. Rejected alternative: a second
/// positional `allowed_namespaces` argument (a swapped pair of collections compiles).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppGrant {
    /// Names of the service links the application declared (`required_service_links`).
    pub allowed_service_links: HashSet<String>,
    /// Explicit extra namespaces of the application's own tenant; the application's own
    /// namespace is always covered and never listed here.
    pub allowed_namespaces: Vec<String>,
}
