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

//! PlexSpaces Protocol Buffers
//!
//! Generated protobuf definitions for PlexSpaces

// Allow clippy warnings that fire on generated code
#![allow(clippy::doc_lazy_continuation)]
// Why: generated doc comments carry the .proto indentation.
#![allow(clippy::doc_overindented_list_items)]
// Why: prost generates oneof enums whose variant sizes we do not control.
#![allow(clippy::large_enum_variant)]
// Why: prost emits empty doc attributes for undocumented proto elements.
#![allow(clippy::empty_docs)]

// Re-export prost_types for test usage
pub use prost_types;

/// The serialized `google.protobuf.FileDescriptorSet` of every proto file (no source info).
///
/// # Purpose
/// Lets code and tests read the proto schema at run time: guard tests walk the request messages
/// of the gRPC methods to check which carry a namespace, tenant or actor-id field.
///
/// # Architecture Context
/// Written by `buf build` in the `proto-buf` Makefile target next to the generated Rust, so it
/// always describes the protos the Rust types were generated from. Decode with
/// `prost_types::FileDescriptorSet::decode`.
pub const FILE_DESCRIPTOR_SET: &[u8] = include_bytes!("generated/descriptor.bin");

pub mod json_value;
pub mod jwt_serde;

// Include generated modules - these match the buf generated file names
pub mod common {
    pub mod v1 {
        include!("generated/plexspaces/common/v1/plexspaces.common.v1.rs");
    }
}

pub mod actor {
    pub mod v1 {
        // The generated file includes `plexspaces.actor.v1.tonic.rs` itself, behind `grpc`.
        include!("generated/plexspaces/actor/v1/plexspaces.actor.v1.rs");
    }
}

pub mod behaviors {
    pub mod v1 {
        include!("generated/plexspaces/behaviors/v1/plexspaces.behaviors.v1.rs");
    }
}

pub mod facets {
    pub mod v1 {
        include!("generated/plexspaces/facets/v1/plexspaces.facets.v1.rs");
    }
}

pub mod tuplespace {
    pub mod v1 {
        include!("generated/plexspaces/tuplespace/v1/plexspaces.tuplespace.v1.rs");
    }
}

pub mod processgroups {
    pub mod v1 {
        include!("generated/plexspaces/processgroups/v1/plexspaces.processgroups.v1.rs");
    }
}

pub mod node {
    pub mod v1 {
        include!("generated/plexspaces/node/v1/plexspaces.node.v1.rs");
    }
}

pub mod supervision {
    pub mod v1 {
        include!("generated/plexspaces/supervision/v1/plexspaces.supervision.v1.rs");
    }
}

pub mod metrics {
    pub mod v1 {
        include!("generated/plexspaces/metrics/v1/plexspaces.metrics.v1.rs");
    }
}

pub mod system {
    pub mod v1 {
        include!("generated/plexspaces/system/v1/plexspaces.system.v1.rs");
    }
}

pub mod admin {
    pub mod v1 {
        include!("generated/plexspaces/admin/v1/plexspaces.admin.v1.rs");
    }
}

pub mod storage {
    pub mod v1 {
        include!("generated/plexspaces/storage/v1/plexspaces.storage.v1.rs");
    }
}

pub mod journaling {
    pub mod v1 {
        include!("generated/plexspaces/journaling/v1/plexspaces.journaling.v1.rs");
    }
}

pub mod timer {
    pub mod v1 {
        include!("generated/plexspaces/timer/v1/plexspaces.timer.v1.rs");
    }
}

pub mod application {
    pub mod v1 {
        include!("generated/plexspaces/application/v1/plexspaces.application.v1.rs");
    }
}

pub mod channel {
    pub mod v1 {
        include!("generated/plexspaces/channel/v1/plexspaces.channel.v1.rs");
    }
}

pub mod outbox {
    pub mod v1 {
        include!("generated/plexspaces/outbox/v1/plexspaces.outbox.v1.rs");
    }
}

pub mod dashboard {
    pub mod v1 {
        include!("generated/plexspaces/dashboard/v1/plexspaces.dashboard.v1.rs");
    }
}

pub mod pool {
    pub mod v1 {
        include!("generated/plexspaces/pool/v1/plexspaces.pool.v1.rs");
    }
}

pub mod events {
    pub mod v1 {
        include!("generated/plexspaces/events/v1/plexspaces.events.v1.rs");
    }
}

pub mod tasks {
    pub mod v1 {
        include!("generated/plexspaces/tasks/v1/plexspaces.tasks.v1.rs");
    }
}

pub mod workflow {
    pub mod v1 {
        include!("generated/plexspaces/workflow/v1/plexspaces.workflow.v1.rs");
    }
}

pub mod mailbox {
    pub mod v1 {
        include!("generated/plexspaces/mailbox/v1/plexspaces.mailbox.v1.rs");
    }
}

pub mod wasm {
    pub mod v1 {
        include!("generated/plexspaces/wasm/v1/plexspaces.wasm.v1.rs");
        // The generated file includes `plexspaces.wasm.v1.tonic.rs` itself, behind `grpc`.
    }
}

pub mod transport {
    pub mod ws {
        pub mod v1 {
            include!("generated/plexspaces/transport/ws/v1/plexspaces.transport.ws.v1.rs");
        }
    }
}

pub mod firecracker {
    pub mod v1 {
        include!("generated/plexspaces/firecracker/v1/plexspaces.firecracker.v1.rs");
    }
}

pub mod circuitbreaker {
    pub mod prv {
        include!("generated/plexspaces/circuitbreaker/prv/plexspaces.circuitbreaker.prv.rs");
    }
}

pub mod scheduling {
    pub mod v1 {
        include!("generated/plexspaces/scheduling/v1/plexspaces.scheduling.v1.rs");
    }
}

pub mod keyvalue {
    pub mod v1 {
        include!("generated/plexspaces/keyvalue/v1/plexspaces.keyvalue.v1.rs");
    }
}

pub mod locks {
    pub mod prv {
        include!("generated/plexspaces/locks/prv/plexspaces.locks.prv.rs");
    }
}

pub mod services {
    pub mod prv {
        include!("generated/plexspaces/services/prv/plexspaces.services.prv.rs");
    }
}

pub mod security {
    pub mod v1 {
        include!("generated/plexspaces/security/v1/plexspaces.security.v1.rs");
    }
}

pub mod object_registry {
    pub mod v1 {
        include!("generated/plexspaces/object_registry/v1/plexspaces.object_registry.v1.rs");
    }
}

pub mod config {
    pub mod v1 {
        include!("generated/plexspaces/config/v1/plexspaces.config.v1.rs");
    }
}

// The `plexspaces.v1` package itself (execution traces and the facet configs of
// `execution_trace.proto`), with the sub-packages re-exported next to it.
pub mod v1 {
    include!("generated/plexspaces/v1/plexspaces.v1.rs");

    // Re-export sub-modules
    pub use super::actor::v1 as actor;
    pub use super::application::v1 as application;
    pub use super::channel::v1 as channel;
    pub use super::circuitbreaker::prv as circuitbreaker;
    pub use super::common::v1 as common;
    pub use super::events::v1 as events;
    pub use super::facets::v1 as facets;
    pub use super::journaling::v1 as journaling;
    pub use super::keyvalue::v1 as keyvalue;
    pub use super::mailbox::v1 as mailbox;
    pub use super::node::v1 as node;
    pub use super::pool::v1 as pool;
    pub use super::processgroups::v1 as processgroups;
    pub use super::scheduling::v1 as scheduling;
    pub use super::security::v1 as security;
    pub use super::storage::v1 as storage;
    pub use super::supervision::v1 as supervision;
    pub use super::tasks::v1 as tasks;
    pub use super::timer::v1 as timer;
    pub use super::tuplespace::v1 as tuplespace;
    pub use super::wasm::v1 as wasm;
    pub use super::workflow::v1 as workflow;
}

// Re-export v1 actor service for convenience
#[cfg(feature = "grpc")]
pub use v1::actor::{
    actor_lifecycle_event,
    actor_service_client::ActorServiceClient,
    actor_service_server::ActorService,
    actor_service_server::ActorServiceServer,
    ActorActivated,
    ActorCreated,
    ActorDeactivated,
    ActorDeactivating,
    ActorDownNotification,
    ActorFailed,
    // Lifecycle events
    ActorLifecycleEvent,
    ActorMigrating,
    ActorStarting,
    ActorTerminated,
    DemonitorActorRequest,
    MonitorActorRequest,
    MonitorActorResponse,
};
#[cfg(not(feature = "grpc"))]
pub use v1::actor::{
    actor_lifecycle_event, ActorActivated, ActorCreated, ActorDeactivated, ActorDeactivating,
    ActorDownNotification, ActorFailed, ActorLifecycleEvent, ActorMigrating, ActorStarting,
    ActorTerminated, DemonitorActorRequest, MonitorActorRequest, MonitorActorResponse,
};

// Re-export v1 tuplespace service for convenience
#[cfg(feature = "grpc")]
pub use v1::tuplespace::{
    tuple_space_service_client::TupleSpaceServiceClient,
    tuple_space_service_server::TupleSpaceService,
    tuple_space_service_server::TupleSpaceServiceServer,
};

// Re-export v1 process groups types and service for convenience
#[cfg(feature = "grpc")]
pub use v1::processgroups::{
    process_group_service_client::ProcessGroupServiceClient,
    process_group_service_server::ProcessGroupService as ProcessGroupServiceTrait,
    process_group_service_server::ProcessGroupServiceServer, GroupMembership, ProcessGroup,
};
#[cfg(not(feature = "grpc"))]
pub use v1::processgroups::{GroupMembership, ProcessGroup};

// Re-export v1 channel service for convenience
#[cfg(feature = "grpc")]
pub use v1::channel::{
    channel_service_client::ChannelServiceClient,
    channel_service_server::ChannelService as ChannelServiceTrait,
    channel_service_server::ChannelServiceServer,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_proto_modules_exist() {
        // Simple test to ensure modules are accessible
        // The actual types are tested in integration tests
        use v1::common::Message;

        // Verify basic types exist
        let _ = Message::default();
    }
}
