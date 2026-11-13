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

//! The type-erased entry of the generic service registry.

use std::any::Any;
use std::sync::Arc;

use plexspaces_actor::Service;

/// Type-erased entry of the generic service registry.
///
/// Stores an `Arc<T>` as `Arc<dyn Any>` together with its type name; retrieval verifies the
/// type name and then uses the safe `Arc::downcast`. There is no unsafe fallback: if the
/// `TypeId` differs for the same type name (different crate instances), extraction yields `None`.
///
/// The typed fields on `ServiceLocatorImpl` cover actor, channel, tuplespace, journal,
/// keyvalue, etc.; this registry serves what has no typed field (ActorRegistry,
/// VirtualActorManager, FacetManager, ProcessGroupRegistry, ActorFactoryImpl, the node and
/// health reporter) through `register_service` / `register_service_by_name` /
/// `get_service_by_name` on the `ServiceLocator` trait.
#[derive(Clone)]
pub struct ServiceStorage {
    inner: Arc<dyn Any + Send + Sync>,
    type_name: &'static str,
}

impl ServiceStorage {
    pub(super) fn new<T: Send + Sync + 'static>(inner: Arc<T>) -> Self {
        Self {
            inner: inner as Arc<dyn Any + Send + Sync>,
            type_name: std::any::type_name::<T>(),
        }
    }

    /// Returns the stored service as `Arc<T>` if the type name and `TypeId` both match.
    pub(super) fn try_extract<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        if self.type_name != std::any::type_name::<T>() {
            return None;
        }
        self.inner.clone().downcast::<T>().ok()
    }
}

impl Service for ServiceStorage {
    fn service_name(&self) -> String {
        self.type_name.to_string()
    }
}
