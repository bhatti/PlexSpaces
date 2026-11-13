// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! [`NodeShutdown`]: the one thing a service may ask of the node about shutdown.
//!
//! Design decision: `SystemService.Shutdown` reaches the node through this narrow trait.
//! `plexspaces-services` sits below `plexspaces-node` in the dependency graph, so it cannot name
//! `Node`; both depend on this crate, which keeps the dependency pointing downwards (dependency
//! inversion) and gives the service exactly one capability instead of the whole node.
//! Rejected alternatives: an injected `Arc<dyn Fn()>` (same wiring, but nothing documents or
//! names the capability and a test cannot tell which call it got), a `ServiceLocator` accessor
//! (every locator implementation and mock would have to grow it), and a method on
//! `ApplicationNode` (ties application lifecycle to node shutdown and touches every mock of it).

/// Starts the node's shutdown without waiting for it.
///
/// # Architecture Context
/// Implemented by `Node` in `plexspaces-node`; consumed by the system service. The node's
/// shutdown is single-flight, so any number of callers may start it.
pub trait NodeShutdown: Send + Sync {
    /// Starts the node's full shutdown sequence with the limits of its release configuration
    /// and returns at once; the sequence continues in a task the node owns.
    ///
    /// Returns `true` when this call started the sequence and `false` when one was already
    /// running or finished (nothing is started then). Must be called inside a Tokio runtime.
    /// Takes no lock and allocates nothing when the sequence already runs.
    fn shutdown_in_background(&self) -> bool;
}
