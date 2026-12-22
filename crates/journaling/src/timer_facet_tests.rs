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

//! Unit tests for `TimerFacet` and `TimerFacetFactory`; delivery tests run on paused tokio
//! time and wait on a channel, so nothing sleeps for real.

use super::*;
use crate::channel_actor_service::ChannelActorService;
use crate::test_mocks::MockActorService;
use plexspaces_common::RequestContextExt;

fn registration(
    timer_name: &str,
    interval_secs: i64,
    due_time_secs: i64,
    periodic: bool,
) -> TimerRegistration {
    TimerRegistration {
        actor_id: "test-actor".to_string(),
        timer_name: timer_name.to_string(),
        interval: Some(prost_types::Duration {
            seconds: interval_secs,
            nanos: 0,
        }),
        due_time: Some(prost_types::Duration {
            seconds: due_time_secs,
            nanos: 0,
        }),
        callback_data: vec![],
        periodic,
    }
}

async fn attached_facet() -> TimerFacet {
    let mut facet = TimerFacet::new(serde_json::json!({}), 75, Arc::new(MockActorService));
    facet
        .on_attach(
            "actor-1",
            serde_json::json!({"_tenant_id": "t1", "_namespace": "ns1"}),
        )
        .await
        .unwrap();
    facet
}

async fn attached_facet_with_channel() -> (
    TimerFacet,
    tokio::sync::mpsc::UnboundedReceiver<(RequestContext, String, Message)>,
) {
    let (service, received) = ChannelActorService::new();
    let mut facet = TimerFacet::new(serde_json::json!({}), 50, Arc::new(service));
    facet
        .on_attach(
            "actor-1",
            serde_json::json!({"_tenant_id": "tenant-a", "_namespace": "ns-a"}),
        )
        .await
        .unwrap();
    (facet, received)
}

#[tokio::test]
async fn creation_reports_type_and_priority() {
    let facet = TimerFacet::new(serde_json::json!({}), 75, Arc::new(MockActorService));
    assert_eq!(facet.facet_type(), "timer");
    assert_eq!(facet.get_priority(), 75);
}

#[tokio::test]
async fn attach_records_actor_id_and_detach_clears_it() {
    let mut facet = attached_facet().await;
    assert_eq!(facet.actor_id.as_deref(), Some("actor-1"));

    facet
        .register_timer(registration("t", 1, 0, false))
        .await
        .unwrap();
    facet.on_detach("actor-1").await.unwrap();

    assert!(facet.actor_id.is_none());
    assert!(facet.list_timers().await.is_empty());
}

#[tokio::test]
async fn register_before_attach_fails() {
    let facet = TimerFacet::new(serde_json::json!({}), 75, Arc::new(MockActorService));
    let result = facet.register_timer(registration("t", 1, 0, false)).await;
    assert!(matches!(result, Err(TimerError::NotAttached)));
    let result = facet.register_once("t", Duration::from_secs(1)).await;
    assert!(matches!(result, Err(TimerError::NotAttached)));
    let result = facet.register_periodic("t", Duration::from_secs(1)).await;
    assert!(matches!(result, Err(TimerError::NotAttached)));
}

#[tokio::test]
async fn register_lists_and_unregisters() {
    let facet = attached_facet().await;
    assert_eq!(
        facet
            .register_timer(registration("t1", 1, 0, false))
            .await
            .unwrap(),
        "t1"
    );
    let timers = facet.list_timers().await;
    assert_eq!(timers.len(), 1);
    assert_eq!(timers[0].timer_name, "t1");

    facet.unregister_timer("t1").await.unwrap();
    assert!(facet.list_timers().await.is_empty());
}

#[tokio::test]
async fn duplicate_and_unknown_names_are_rejected() {
    let facet = attached_facet().await;
    facet
        .register_timer(registration("t", 1, 0, false))
        .await
        .unwrap();

    let duplicate = facet.register_timer(registration("t", 2, 0, false)).await;
    assert!(matches!(duplicate, Err(TimerError::TimerExists(name)) if name == "t"));

    let unknown = facet.unregister_timer("missing").await;
    assert!(matches!(unknown, Err(TimerError::TimerNotFound(name)) if name == "missing"));
}

#[tokio::test]
async fn invalid_registrations_are_rejected() {
    let facet = attached_facet().await;

    let periodic_zero = facet.register_timer(registration("t", 0, 0, true)).await;
    assert!(matches!(
        periodic_zero,
        Err(TimerError::InvalidRegistration(_))
    ));

    let empty_name = facet.register_timer(registration("", 1, 0, false)).await;
    assert!(matches!(
        empty_name,
        Err(TimerError::InvalidRegistration(_))
    ));

    let negative_due = facet.register_timer(registration("t", 1, -1, false)).await;
    assert!(matches!(
        negative_due,
        Err(TimerError::InvalidRegistration(_))
    ));

    let mut missing_interval = registration("t", 1, 0, false);
    missing_interval.interval = None;
    let result = facet.register_timer(missing_interval).await;
    assert!(matches!(result, Err(TimerError::InvalidRegistration(_))));

    assert!(facet.list_timers().await.is_empty());
}

#[tokio::test]
async fn multiple_timers_are_independent() {
    let facet = attached_facet().await;
    for i in 0..3 {
        facet
            .register_timer(registration(&format!("t{i}"), 1, 0, false))
            .await
            .unwrap();
    }
    assert_eq!(facet.list_timers().await.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn one_shot_timer_delivers_timer_fired_in_attached_tenant() {
    let (facet, mut received) = attached_facet_with_channel().await;
    let mut reg = registration("fire-once", 0, 5, false);
    reg.callback_data = b"payload".to_vec();
    facet.register_timer(reg).await.unwrap();

    let (ctx, actor_id, message) = received.recv().await.unwrap();

    assert_eq!(actor_id, "actor-1");
    assert_eq!(ctx.tenant_id(), "tenant-a");
    assert_eq!(ctx.namespace(), "ns-a");
    assert_eq!(message.message_type, "TimerFired");
    assert_eq!(message.receiver_id, "actor-1");
    assert_eq!(message.headers.get("timer_name").unwrap(), "fire-once");
    let fired: TimerFired = prost::Message::decode(message.payload.as_slice()).unwrap();
    assert_eq!(fired.timer_name, "fire-once");
    assert_eq!(fired.callback_data, b"payload");
    assert!(fired.fired_at.is_some());
}

#[tokio::test(start_paused = true)]
async fn periodic_timer_fires_repeatedly_until_unregistered() {
    let (facet, mut received) = attached_facet_with_channel().await;
    facet
        .register_periodic("tick", Duration::from_secs(2))
        .await
        .unwrap();

    for _ in 0..3 {
        let (_, _, message) = received.recv().await.unwrap();
        assert_eq!(message.headers.get("timer_name").unwrap(), "tick");
    }

    facet.unregister_timer("tick").await.unwrap();
    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(
        received.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "unregistered timer must not fire"
    );
}

#[tokio::test(start_paused = true)]
async fn register_once_waits_for_the_delay_then_fires_exactly_once() {
    let (facet, mut received) = attached_facet_with_channel().await;
    facet
        .register_once("once", Duration::from_secs(10))
        .await
        .unwrap();
    // Let the task start its sleep before the clock moves.
    tokio::task::yield_now().await;

    tokio::time::advance(Duration::from_secs(9)).await;
    assert_eq!(
        received.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "must not fire before the delay"
    );

    tokio::time::advance(Duration::from_secs(1)).await;
    received.recv().await.unwrap();

    tokio::time::advance(Duration::from_secs(600)).await;
    assert_eq!(
        received.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "one-shot fires once"
    );
}

#[tokio::test(start_paused = true)]
async fn register_periodic_first_fires_after_one_interval() {
    let (facet, mut received) = attached_facet_with_channel().await;
    facet
        .register_periodic("tick", Duration::from_secs(5))
        .await
        .unwrap();
    tokio::task::yield_now().await;

    tokio::time::advance(Duration::from_secs(4)).await;
    assert_eq!(
        received.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "must not fire at registration"
    );

    tokio::time::advance(Duration::from_secs(1)).await;
    received.recv().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn fired_one_shot_is_removed_and_name_can_be_registered_again() {
    let (facet, mut received) = attached_facet_with_channel().await;
    facet
        .register_once("retry", Duration::from_secs(1))
        .await
        .unwrap();

    received.recv().await.unwrap();
    assert!(facet.list_timers().await.is_empty());

    facet
        .register_once("retry", Duration::from_secs(1))
        .await
        .unwrap();
    received.recv().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn periodic_timer_stays_registered_while_firing() {
    let (facet, mut received) = attached_facet_with_channel().await;
    facet
        .register_periodic("tick", Duration::from_secs(1))
        .await
        .unwrap();

    received.recv().await.unwrap();
    assert_eq!(facet.list_timers().await.len(), 1);
}

#[tokio::test(start_paused = true)]
async fn detach_and_exit_cancel_pending_timers() {
    let (mut facet, mut received) = attached_facet_with_channel().await;
    facet
        .register_once("a", Duration::from_secs(30))
        .await
        .unwrap();
    facet
        .register_once("b", Duration::from_secs(30))
        .await
        .unwrap();

    facet
        .on_exit("actor-1", "peer", &ExitReason::Normal)
        .await
        .unwrap();
    assert!(facet.list_timers().await.is_empty());

    facet
        .register_once("c", Duration::from_secs(30))
        .await
        .unwrap();
    facet.on_detach("actor-1").await.unwrap();

    tokio::time::advance(Duration::from_secs(120)).await;
    assert_eq!(
        received.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "cancelled timers must not fire"
    );
}

#[tokio::test]
async fn down_notification_leaves_timers_running() {
    let mut facet = attached_facet().await;
    facet
        .register_once("t", Duration::from_secs(30))
        .await
        .unwrap();

    facet
        .on_down("actor-1", "peer", &ExitReason::Normal)
        .await
        .unwrap();

    assert_eq!(facet.list_timers().await.len(), 1);
}

#[tokio::test]
async fn factory_applies_config_priority_and_default() {
    let factory = TimerFacetFactory::new(Arc::new(MockActorService));

    let facet = factory
        .create(serde_json::json!({"priority": 75}))
        .await
        .unwrap();
    assert_eq!(facet.facet_type(), "timer");
    assert_eq!(facet.get_priority(), 75);

    let facet = factory.create(serde_json::json!({})).await.unwrap();
    assert_eq!(facet.get_priority(), TIMER_FACET_DEFAULT_PRIORITY);

    let metadata = factory.metadata();
    assert_eq!(metadata.facet_type, "timer");
    assert_eq!(metadata.priority, TIMER_FACET_DEFAULT_PRIORITY);
}

#[tokio::test]
async fn factory_rejects_out_of_range_priority() {
    let factory = TimerFacetFactory::new(Arc::new(MockActorService));
    let result = factory
        .create(serde_json::json!({"priority": 4294967296i64}))
        .await;
    assert!(matches!(result, Err(FacetError::InvalidConfig(_))));
}
