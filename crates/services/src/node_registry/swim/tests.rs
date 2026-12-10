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

//! Tests of the SWIM building blocks (backoff, member state, updates, config, stats) and of
//! the protocol state machine.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;

    // ============================================================
    // ExponentialBackoff Tests
    // ============================================================

    #[test]
    fn test_backoff_initial_delay() {
        let mut backoff = ExponentialBackoff::new();
        let delay = backoff.next_backoff().unwrap();

        // Should be between base and base*3 due to jitter
        assert!(delay >= Duration::from_millis(100));
        assert!(delay <= Duration::from_millis(300));
    }

    #[test]
    fn test_backoff_increases() {
        let mut backoff = ExponentialBackoff::with_params(
            Duration::from_millis(100),
            Duration::from_secs(10),
            20,
        );

        let mut delays = Vec::new();
        for _ in 0..5 {
            delays.push(backoff.next_backoff().unwrap());
        }

        // Delays should be capped
        assert!(delays.iter().all(|d| *d <= Duration::from_secs(10)));
    }

    #[test]
    fn test_backoff_respects_cap() {
        let mut backoff = ExponentialBackoff::with_params(
            Duration::from_millis(100),
            Duration::from_millis(500),
            100,
        );

        for _ in 0..50 {
            let delay = backoff.next_backoff().unwrap();
            assert!(delay <= Duration::from_millis(500));
        }
    }

    #[test]
    fn test_backoff_max_attempts() {
        let mut backoff = ExponentialBackoff::with_params(
            Duration::from_millis(10),
            Duration::from_millis(100),
            3,
        );

        assert!(backoff.next_backoff().is_some());
        assert_eq!(backoff.attempts(), 1);
        assert!(backoff.next_backoff().is_some());
        assert_eq!(backoff.attempts(), 2);
        assert!(backoff.next_backoff().is_some());
        assert_eq!(backoff.attempts(), 3);
        assert!(backoff.next_backoff().is_none());
        assert!(backoff.is_exhausted());
    }

    #[test]
    fn test_backoff_reset() {
        let mut backoff =
            ExponentialBackoff::with_params(Duration::from_millis(100), Duration::from_secs(1), 5);

        backoff.next_backoff();
        backoff.next_backoff();
        backoff.next_backoff();

        assert_eq!(backoff.attempts(), 3);

        backoff.reset();
        assert_eq!(backoff.attempts(), 0);
        assert!(!backoff.is_exhausted());
    }

    #[test]
    fn test_backoff_jitter_variance() {
        let mut backoff = ExponentialBackoff::with_params(
            Duration::from_millis(100),
            Duration::from_secs(10),
            1000,
        );

        let mut delays = Vec::new();
        for _ in 0..10 {
            backoff.reset();
            delays.push(backoff.next_backoff().unwrap());
        }

        let first = delays[0];
        let has_variance = delays.iter().any(|d| *d != first);
        assert!(has_variance, "Jitter should provide variance in delays");
    }

    #[test]
    fn test_backoff_unlimited_attempts() {
        let mut backoff = ExponentialBackoff::with_params(
            Duration::from_millis(10),
            Duration::from_millis(100),
            0, // unlimited
        );

        for _ in 0..100 {
            assert!(backoff.next_backoff().is_some());
        }
        assert!(!backoff.is_exhausted());
    }

    // ============================================================
    // NodeState Tests
    // ============================================================

    #[test]
    fn test_node_state_is_active() {
        assert!(NodeState::Alive.is_active());
        assert!(NodeState::Suspect.is_active());
        assert!(!NodeState::Dead.is_active());
        assert!(!NodeState::Left.is_active());
    }

    #[test]
    fn test_node_state_as_str() {
        assert_eq!(NodeState::Alive.as_str(), "alive");
        assert_eq!(NodeState::Suspect.as_str(), "suspect");
        assert_eq!(NodeState::Dead.as_str(), "dead");
        assert_eq!(NodeState::Left.as_str(), "left");
    }

    #[test]
    fn test_node_state_priority() {
        assert!(NodeState::Alive.priority() < NodeState::Suspect.priority());
        assert!(NodeState::Suspect.priority() < NodeState::Dead.priority());
        assert!(NodeState::Dead.priority() < NodeState::Left.priority());
    }

    #[test]
    fn test_node_state_display() {
        assert_eq!(format!("{}", NodeState::Alive), "alive");
        assert_eq!(format!("{}", NodeState::Dead), "dead");
    }

    // ============================================================
    // SwimMember Tests
    // ============================================================

    #[test]
    fn test_member_creation() {
        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());

        assert_eq!(member.node_id, "node-1");
        assert_eq!(member.address, "localhost:8001");
        assert_eq!(member.state, NodeState::Alive);
        assert_eq!(member.incarnation, 0);
        assert_eq!(member.failed_probes, 0);
    }

    #[test]
    fn test_member_with_metadata() {
        let mut metadata = HashMap::new();
        metadata.insert("cluster".to_string(), "test-cluster".to_string());

        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string())
            .with_metadata(metadata);

        assert_eq!(
            member.metadata.get("cluster"),
            Some(&"test-cluster".to_string())
        );
    }

    #[test]
    fn test_member_state_update_higher_incarnation() {
        let mut member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        member.incarnation = 5;
        member.state = NodeState::Alive;

        let updated = member.update_state(NodeState::Suspect, 10);
        assert!(updated);
        assert_eq!(member.state, NodeState::Suspect);
        assert_eq!(member.incarnation, 10);
    }

    #[test]
    fn test_member_state_update_lower_incarnation_rejected() {
        let mut member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        member.incarnation = 10;
        member.state = NodeState::Alive;

        let updated = member.update_state(NodeState::Dead, 5);
        assert!(!updated);
        assert_eq!(member.state, NodeState::Alive);
        assert_eq!(member.incarnation, 10);
    }

    #[test]
    fn test_member_state_update_same_incarnation_priority() {
        let mut member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        member.incarnation = 5;
        member.state = NodeState::Suspect;

        // Same incarnation - Dead beats Suspect
        let updated = member.update_state(NodeState::Dead, 5);
        assert!(updated);
        assert_eq!(member.state, NodeState::Dead);

        // Same incarnation - Alive cannot override Dead (lower priority)
        let updated = member.update_state(NodeState::Alive, 5);
        assert!(!updated);
        assert_eq!(member.state, NodeState::Dead);
    }

    #[test]
    fn test_member_refute() {
        let mut member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        member.incarnation = 5;
        member.state = NodeState::Suspect;
        member.failed_probes = 3;

        member.refute();

        assert_eq!(member.state, NodeState::Alive);
        assert_eq!(member.incarnation, 6);
        assert_eq!(member.failed_probes, 0);
    }

    #[test]
    fn test_member_should_reap() {
        let mut member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());

        // Alive member should not be reaped
        assert!(!member.should_reap(Duration::from_secs(1)));

        // Dead member that just died should not be reaped yet
        member.state = NodeState::Dead;
        member.state_changed_at = Instant::now();
        assert!(!member.should_reap(Duration::from_secs(300)));
    }

    #[test]
    fn test_member_probe_success_clears_suspect() {
        let mut member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        member.state = NodeState::Suspect;
        member.failed_probes = 5;

        member.record_probe_success();

        assert_eq!(member.state, NodeState::Alive);
        assert_eq!(member.failed_probes, 0);
        assert!(member.last_probe_success.is_some());
    }

    #[test]
    fn test_member_probe_failure_count() {
        let mut member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());

        for _ in 0..5 {
            member.record_probe_failure();
        }

        assert_eq!(member.failed_probes, 5);
    }

    #[test]
    fn test_member_probe_failure_saturates() {
        let mut member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        member.failed_probes = u32::MAX;
        member.record_probe_failure();
        assert_eq!(member.failed_probes, u32::MAX);
    }

    #[test]
    fn test_member_time_since_last_success() {
        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        let elapsed = member.time_since_last_success();
        assert!(elapsed.is_some());
        assert!(elapsed.unwrap() < Duration::from_secs(1));
    }

    // ============================================================
    // QueuedMembershipUpdate Tests
    // ============================================================

    #[test]
    fn test_membership_update_creation() {
        let update = QueuedMembershipUpdate::new("node-1".to_string(), NodeState::Alive, 5);

        assert_eq!(update.node_id, "node-1");
        assert_eq!(update.state, NodeState::Alive);
        assert_eq!(update.incarnation, 5);
        assert!(update.address.is_none());
        assert_eq!(update.broadcast_count, 0);
    }

    #[test]
    fn test_membership_update_with_address() {
        let update = QueuedMembershipUpdate::new("node-1".to_string(), NodeState::Alive, 5)
            .with_address("localhost:8001".to_string());

        assert_eq!(update.address, Some("localhost:8001".to_string()));
    }

    #[test]
    fn test_membership_update_should_drop() {
        let mut update = QueuedMembershipUpdate::new("node-1".to_string(), NodeState::Alive, 0);

        assert!(!update.should_drop(5));

        update.broadcast_count = 5;
        assert!(update.should_drop(5));

        update.broadcast_count = 4;
        assert!(!update.should_drop(5));
    }

    #[test]
    fn test_membership_update_age() {
        let update = QueuedMembershipUpdate::new("node-1".to_string(), NodeState::Alive, 0);
        let age = update.age();
        assert!(age < Duration::from_secs(1));
    }

    // ============================================================
    // SwimRuntimeConfig Tests
    // ============================================================

    #[test]
    fn test_config_suspicion_timeout_scales_with_cluster() {
        let config = SwimRuntimeConfig::default();

        let timeout_10 = config.suspicion_timeout(10);
        let timeout_100 = config.suspicion_timeout(100);
        let timeout_1000 = config.suspicion_timeout(1000);

        // Larger clusters should have longer suspicion timeouts
        assert!(timeout_100 > timeout_10);
        assert!(timeout_1000 > timeout_100);
    }

    #[test]
    fn test_config_suspicion_timeout_bounded() {
        let config = SwimRuntimeConfig {
            suspicion_min: Duration::from_secs(1),
            suspicion_max: Duration::from_secs(10),
            ..Default::default()
        };

        // Very small cluster
        let timeout_small = config.suspicion_timeout(1);
        assert!(timeout_small >= Duration::from_secs(1));

        // Very large cluster
        let timeout_large = config.suspicion_timeout(1_000_000);
        assert!(timeout_large <= Duration::from_secs(10));
    }

    #[test]
    fn test_config_effective_broadcast_limit() {
        let config = SwimRuntimeConfig::default();

        let limit_10 = config.effective_broadcast_limit(10);
        let limit_100 = config.effective_broadcast_limit(100);

        // Larger clusters should have higher broadcast limits
        assert!(limit_100 > limit_10);
    }

    #[test]
    fn test_config_default_values() {
        let config = SwimRuntimeConfig::default();

        assert_eq!(config.protocol_period, Duration::from_secs(1));
        assert_eq!(config.probe_timeout, Duration::from_millis(500));
        assert_eq!(config.indirect_ping_nodes, 3);
        assert_eq!(config.suspicion_mult, 4);
    }

    // ============================================================
    // SwimStats Tests
    // ============================================================

    #[test]
    fn test_stats_creation() {
        let stats = SwimStats::new();
        assert_eq!(stats.direct_pings.load(Ordering::Relaxed), 0);
        assert_eq!(stats.joins.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_stats_snapshot() {
        let stats = SwimStats::new();
        stats.direct_pings.store(100, Ordering::Relaxed);
        stats.joins.store(10, Ordering::Relaxed);

        let snapshot = stats.snapshot();
        assert_eq!(snapshot.direct_pings, 100);
        assert_eq!(snapshot.joins, 10);
    }

    #[test]
    fn test_stats_atomic_increments() {
        let stats = SwimStats::new();

        for _ in 0..100 {
            stats.direct_pings.fetch_add(1, Ordering::Relaxed);
        }

        assert_eq!(stats.direct_pings.load(Ordering::Relaxed), 100);
    }

    // ============================================================
    // SwimProtocol Tests
    // ============================================================

    #[tokio::test]
    async fn test_protocol_creation() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        assert_eq!(protocol.local_node_id(), "local-node");
        assert_eq!(protocol.local_address(), "localhost:8000");
        assert_eq!(protocol.local_incarnation(), 0);
        assert_eq!(protocol.cluster_size().await, 1);
        assert!(!protocol.is_running());
    }

    #[tokio::test]
    async fn membership_changes_wake_subscribers() {
        let protocol = SwimProtocol::new("local".into(), "localhost:1".into(), SwimRuntimeConfig::default());
        protocol.process_alive("peer", 0, "localhost:2").await;
        let mut changes = protocol.subscribe_changes();

        protocol.declare_dead("peer").await;
        changes.changed().await.expect("declare_dead must wake the subscriber");

        protocol.remove_member_silently("peer").await;
        changes.changed().await.expect("removal must wake the subscriber");
    }

    #[tokio::test]
    async fn test_protocol_start_stop() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        assert!(!protocol.is_running());
        protocol.start();
        assert!(protocol.is_running());
        protocol.stop();
        assert!(!protocol.is_running());
    }

    #[tokio::test]
    async fn test_protocol_upsert_member() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member).await;

        let retrieved = protocol.get_member("node-1").await;
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().node_id, "node-1");
    }

    #[tokio::test]
    async fn test_protocol_upsert_member_updates_incarnation() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let mut member1 = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        member1.incarnation = 5;
        protocol.upsert_member(member1).await;

        let mut member2 = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        member2.incarnation = 10;
        protocol.upsert_member(member2).await;

        let retrieved = protocol.get_member("node-1").await.unwrap();
        assert_eq!(retrieved.incarnation, 10);
    }

    #[tokio::test]
    async fn test_protocol_alive_members() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member1 = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member1).await;

        let mut member2 = SwimMember::new("node-2".to_string(), "localhost:8002".to_string());
        member2.state = NodeState::Suspect;
        protocol.upsert_member(member2).await;

        let mut member3 = SwimMember::new("node-3".to_string(), "localhost:8003".to_string());
        member3.state = NodeState::Dead;
        protocol.upsert_member(member3).await;

        let alive = protocol.alive_members().await;
        assert_eq!(alive.len(), 1);
        assert_eq!(alive[0].node_id, "node-1");

        let active = protocol.active_members().await;
        assert_eq!(active.len(), 2);
    }

    #[tokio::test]
    async fn test_protocol_member_counts() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member1 = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member1).await;

        let mut member2 = SwimMember::new("node-2".to_string(), "localhost:8002".to_string());
        member2.state = NodeState::Suspect;
        protocol.upsert_member(member2).await;

        let counts = protocol.member_counts().await;
        assert_eq!(*counts.get(&NodeState::Alive).unwrap(), 1);
        assert_eq!(*counts.get(&NodeState::Suspect).unwrap(), 1);
        assert_eq!(*counts.get(&NodeState::Dead).unwrap(), 0);
    }

    #[tokio::test]
    async fn test_protocol_suspect_member() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member).await;

        protocol.suspect_member("node-1").await;

        let retrieved = protocol.get_member("node-1").await.unwrap();
        assert_eq!(retrieved.state, NodeState::Suspect);
    }

    #[tokio::test]
    async fn test_protocol_declare_dead() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member).await;

        protocol.declare_dead("node-1").await;

        let retrieved = protocol.get_member("node-1").await.unwrap();
        assert_eq!(retrieved.state, NodeState::Dead);
    }

    #[tokio::test]
    async fn test_protocol_remove_member_silently() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member = SwimMember::new("_unknown_seed".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member).await;

        protocol.remove_member_silently("_unknown_seed").await;

        assert!(protocol.get_member("_unknown_seed").await.is_none());
    }

    #[tokio::test]
    async fn test_protocol_refute_self_suspicion() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let initial_incarnation = protocol.local_incarnation();

        protocol.process_suspect("local-node", 0).await;

        let new_incarnation = protocol.local_incarnation();
        assert!(new_incarnation > initial_incarnation);
    }

    #[tokio::test]
    async fn test_protocol_process_alive() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        protocol.process_alive("node-1", 5, "localhost:8001").await;

        let member = protocol.get_member("node-1").await.unwrap();
        assert_eq!(member.state, NodeState::Alive);
        assert_eq!(member.incarnation, 5);
    }

    #[tokio::test]
    async fn a_remote_member_with_a_thin_id_is_refused_by_gossip() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );
        let thin_id = plexspaces_common::thin_node_id("acme", "c1");

        protocol.process_alive(&thin_id, 1, "evil.example:9").await;

        assert!(protocol.get_member(&thin_id).await.is_none());
    }

    #[test]
    fn every_refused_thin_gossip_entry_is_counted_and_a_regular_id_is_not() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let thin_id = plexspaces_common::thin_node_id("acme", "c1");

        let refused = metrics::with_local_recorder(&recorder, || {
            [
                SwimProtocol::refuse_gossiped_thin(&thin_id),
                SwimProtocol::refuse_gossiped_thin(&thin_id),
                SwimProtocol::refuse_gossiped_thin("node-1"),
            ]
        });

        assert_eq!(refused, [true, true, false]);
        let counted = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(key, ..)| key.key().name() == metric_keys::METRIC_GOSSIPED_THIN_REFUSED)
            .map(|(_, _, _, value)| value);
        assert_eq!(counted, Some(DebugValue::Counter(2)));
    }

    #[tokio::test]
    async fn gossip_never_rewrites_or_removes_an_existing_thin_member() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );
        let thin_id = plexspaces_common::thin_node_id("acme", "c1");
        let local = SwimMember::new(thin_id.clone(), "ws://local".to_string());
        protocol.upsert_member(local).await;

        protocol.process_alive(&thin_id, 9, "evil.example:9").await;
        protocol.process_suspect(&thin_id, 9).await;

        let kept = protocol.get_member(&thin_id).await.unwrap();
        assert_eq!(kept.address, "ws://local");
        assert_eq!(kept.state, NodeState::Alive);
        assert_eq!(kept.incarnation, 0);
    }

    #[tokio::test]
    async fn test_protocol_select_probe_target() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        // No members - should return None
        assert!(protocol.select_probe_target().await.is_none());

        // Add a member
        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member).await;

        // Should return the member
        let target = protocol.select_probe_target().await;
        assert!(target.is_some());
        assert_eq!(target.unwrap().node_id, "node-1");
    }

    #[tokio::test]
    async fn test_protocol_select_indirect_targets() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        // Add multiple members
        for i in 1..=5 {
            let member = SwimMember::new(format!("node-{}", i), format!("localhost:800{}", i));
            protocol.upsert_member(member).await;
        }

        // Select indirect targets excluding node-1
        let targets = protocol.select_indirect_targets("node-1").await;

        // Should get up to indirect_ping_nodes (default 3)
        assert!(targets.len() <= 3);
        // Should not include node-1 or local-node
        assert!(targets.iter().all(|t| t.node_id != "node-1"));
        assert!(targets.iter().all(|t| t.node_id != "local-node"));
    }

    #[tokio::test]
    async fn test_protocol_piggyback_updates() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member).await;

        let updates = protocol.get_piggyback_updates().await;
        assert!(!updates.is_empty());
        assert_eq!(updates[0].node_id, "node-1");
    }

    #[tokio::test]
    async fn test_protocol_cluster_size() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        // Initially just self
        assert_eq!(protocol.cluster_size().await, 1);

        // Add alive member
        let member1 = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member1).await;
        assert_eq!(protocol.cluster_size().await, 2);

        // Add dead member (shouldn't count)
        let mut member2 = SwimMember::new("node-2".to_string(), "localhost:8002".to_string());
        member2.state = NodeState::Dead;
        protocol.upsert_member(member2).await;
        assert_eq!(protocol.cluster_size().await, 2);
    }

    #[tokio::test]
    async fn test_protocol_health_status() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member).await;

        let health = protocol.health_status().await;
        assert!(!health.is_running);
        assert_eq!(health.total_members, 1);
        assert_eq!(health.alive_members, 1);
    }

    #[tokio::test]
    async fn test_protocol_record_ping() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        protocol.record_direct_ping(true, Duration::from_millis(10));
        protocol.record_direct_ping(false, Duration::from_millis(500));

        let stats = protocol.stats().snapshot();
        assert_eq!(stats.direct_pings, 2);
        assert_eq!(stats.direct_ping_success, 1);
        assert_eq!(stats.direct_ping_failed, 1);
    }

    // ============================================================
    // Edge Case Tests
    // ============================================================

    #[tokio::test]
    async fn test_edge_case_empty_cluster() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        // Operations on empty cluster should not panic
        assert!(protocol.select_probe_target().await.is_none());
        assert!(protocol.select_indirect_targets("any").await.is_empty());
        protocol.check_suspect_timeouts().await;
        protocol.reap_dead_nodes().await;
    }

    #[tokio::test]
    async fn test_edge_case_single_node_cluster() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member).await;

        // With only one other node, indirect targets should be empty
        let targets = protocol.select_indirect_targets("node-1").await;
        assert!(targets.is_empty());
    }

    #[tokio::test]
    async fn test_edge_case_incarnation_overflow() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let mut member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        member.incarnation = u64::MAX - 1;
        protocol.upsert_member(member).await;

        protocol
            .process_alive("node-1", u64::MAX, "localhost:8001")
            .await;

        let updated = protocol.get_member("node-1").await.unwrap();
        assert_eq!(updated.incarnation, u64::MAX);
    }

    #[tokio::test]
    async fn test_edge_case_rapid_state_changes() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member).await;

        // Rapid state changes
        for i in 0..100 {
            if i % 2 == 0 {
                protocol.suspect_member("node-1").await;
            } else {
                protocol
                    .process_alive("node-1", i as u64, "localhost:8001")
                    .await;
            }
        }

        // Should end up alive with high incarnation
        let final_member = protocol.get_member("node-1").await.unwrap();
        assert!(final_member.incarnation > 0);
    }

    #[tokio::test]
    async fn test_edge_case_duplicate_updates() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member.clone()).await;
        protocol.upsert_member(member.clone()).await;
        protocol.upsert_member(member).await;

        let members = protocol.alive_members().await;
        assert_eq!(members.len(), 1);
    }

    #[tokio::test]
    async fn test_edge_case_self_operations() {
        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        );

        let self_member = SwimMember::new("local-node".to_string(), "localhost:8000".to_string());
        protocol.upsert_member(self_member).await;

        // Self should not appear in probe targets
        let target = protocol.select_probe_target().await;
        assert!(target.is_none() || target.as_ref().unwrap().node_id != "local-node");
    }

    #[tokio::test]
    async fn test_edge_case_concurrent_upserts() {
        let protocol = Arc::new(SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            SwimRuntimeConfig::default(),
        ));

        let mut handles = Vec::new();

        for i in 0..10 {
            let p = protocol.clone();
            handles.push(tokio::spawn(async move {
                for j in 0..100 {
                    let member = SwimMember::new(
                        format!("node-{}-{}", i, j),
                        format!("localhost:{}", 8000 + i * 100 + j),
                    );
                    p.upsert_member(member).await;
                }
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        let count = protocol.cluster_size().await;
        assert!(count > 1); // At least some members added
    }

    #[tokio::test]
    async fn test_reap_timing() {
        let config = SwimRuntimeConfig {
            dead_node_reap_timeout: Duration::from_secs(30),
            ..Default::default()
        };

        let protocol = SwimProtocol::new(
            "local-node".to_string(),
            "localhost:8000".to_string(),
            config,
        );

        let member = SwimMember::new("node-1".to_string(), "localhost:8001".to_string());
        protocol.upsert_member(member).await;
        protocol.declare_dead("node-1").await;

        // A node that has just died is not reaped
        protocol.reap_dead_nodes().await;
        assert!(protocol.get_member("node-1").await.is_some());

        // A node that has been dead for longer than the timeout is reaped; its death is dated
        // in the past instead of waiting for the timeout to pass.
        let mut long_dead = SwimMember::new("node-2".to_string(), "localhost:8002".to_string());
        long_dead.state = NodeState::Dead;
        long_dead.state_changed_at = Instant::now() - Duration::from_secs(60);
        protocol.upsert_member(long_dead).await;

        protocol.reap_dead_nodes().await;
        assert!(protocol.get_member("node-2").await.is_none());
        assert!(protocol.get_member("node-1").await.is_some());
    }

    #[tokio::test]
    async fn thin_nodes_excluded_from_indirect_targets() {
        let config = SwimRuntimeConfig {
            indirect_ping_nodes: 3,
            ..Default::default()
        };
        let protocol = SwimProtocol::new("local".to_string(), "localhost:8000".to_string(), config);

        // Add two full nodes and one thin node
        let full1 = SwimMember::new("full-1".to_string(), "localhost:8001".to_string());
        let full2 = SwimMember::new("full-2".to_string(), "localhost:8002".to_string());
        let mut thin = SwimMember::new("thin-1".to_string(), "localhost:8003".to_string());
        thin.metadata.insert(
            super::super::SWIM_NODE_TYPE_KEY.to_string(),
            super::super::SWIM_NODE_TYPE_THIN.to_string(),
        );

        protocol.upsert_member(full1).await;
        protocol.upsert_member(full2).await;
        protocol.upsert_member(thin).await;

        let targets = protocol.select_indirect_targets("other-node").await;

        // Thin node must not appear as an intermediary
        assert!(
            !targets.iter().any(|m| m.node_id == "thin-1"),
            "thin node should be excluded from indirect ping intermediaries"
        );
        // Full nodes must be available
        assert!(targets
            .iter()
            .any(|m| m.node_id == "full-1" || m.node_id == "full-2"));
    }

    #[tokio::test]
    async fn full_nodes_included_in_indirect_targets() {
        let config = SwimRuntimeConfig {
            indirect_ping_nodes: 5,
            ..Default::default()
        };
        let protocol = SwimProtocol::new("local".to_string(), "localhost:8000".to_string(), config);

        let full1 = SwimMember::new("full-1".to_string(), "localhost:8001".to_string());
        let full2 = SwimMember::new("full-2".to_string(), "localhost:8002".to_string());
        protocol.upsert_member(full1).await;
        protocol.upsert_member(full2).await;

        let targets = protocol.select_indirect_targets("full-1").await;

        // full-1 is excluded (it's the target), full-2 must be a candidate
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].node_id, "full-2");
    }
