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

//! Backend-agnostic conformance suite for the [`Channel`] trait.
//!
//! ## Purpose
//! One set of behavioural cases (send/receive, ordering, the claim/ack/nack/visibility-timeout
//! contract of [`Channel`], dead-lettering, scope isolation, close, stats, pub/sub, idempotent
//! overwrite) that every backend must pass.
//! A backend's tests implement [`Fixture`] and call [`run_all`]; the cases that apply are
//! chosen from [`capabilities`], so a backend is never tested for something it declares it
//! cannot do (and is tested that it refuses it with `NotSupported`).
//!
//! ## Design
//! - Cases identify messages by payload, never by id: Redis and Kafka assign their own ids.
//!   `ack`/`nack` always use the id of the *received* message.
//! - Cases never sleep. They block on the backend (`receive`) or poll a bounded number of
//!   rounds; every wait is wrapped in a generous deadlock guard, not a timing assertion.
//! - Visibility timeouts are exercised with the fixture's injected [`crate::clock::ManualClock`]
//!   (`Fixture::advance`). A backend that runs on server time (SQS) instead sets a one-second
//!   timeout and blocks on `receive` until the broker redelivers.
//! - Channel names are unique per case, so cases may share one external server.

use crate::{capabilities, Channel, ChannelCapabilities, ChannelError, ChannelScope};
use async_trait::async_trait;
use futures::StreamExt;
use plexspaces_proto::channel::v1::ChannelProvider;
use plexspaces_proto::common::v1::{ConflictResolutionPolicy, Message};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// Deadlock guard for any single wait; far above any legitimate latency.
const GUARD: Duration = Duration::from_secs(60);

/// Per-channel settings a case may request.
#[derive(Default, Clone)]
pub(crate) struct Options {
    /// Dead-letter queue name; `Some` enables dead-lettering.
    pub dead_letter_queue: Option<String>,
    /// Retry budget before `nack(requeue = true)` dead-letters.
    pub max_retries: Option<u32>,
    /// Visibility timeout; `None` keeps the default.
    pub visibility_timeout: Option<Duration>,
}

/// How one backend creates and inspects channels for the suite.
#[async_trait]
pub(crate) trait Fixture: Send + Sync {
    /// Provider under test.
    fn provider(&self) -> ChannelProvider;

    /// Opens channel `name` in `scope`. Opening the same scope and name twice must address the
    /// same queue (so two handles are two competing consumers).
    async fn open(&self, scope: &ChannelScope, name: &str, options: &Options) -> Arc<dyn Channel>;

    /// Number of messages dead-lettered by the channel `name` in `scope`.
    async fn dead_lettered(&self, scope: &ChannelScope, name: &str, channel: &dyn Channel)
        -> usize;

    /// Moves the fixture's injected clock forward by `by` and returns true, or returns false
    /// when the backend runs on real (server) time and cannot be driven.
    async fn advance(&self, _by: Duration) -> bool {
        false
    }

    /// True when sending with `ConflictResolutionPolicy::Overwrite` replaces a queued message.
    fn supports_overwrite(&self) -> bool {
        false
    }
}

async fn guarded<T>(what: &str, fut: impl Future<Output = T>) -> T {
    tokio::time::timeout(GUARD, fut)
        .await
        .unwrap_or_else(|_| panic!("{what} did not complete within {GUARD:?}"))
}

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", ulid::Ulid::new())
}

fn scope(tenant: &str, namespace: &str) -> ChannelScope {
    ChannelScope::new(tenant, namespace)
}

fn message(payload: &str) -> Message {
    Message {
        id: ulid::Ulid::new().to_string(),
        payload: payload.as_bytes().to_vec(),
        ..Default::default()
    }
}

fn payloads(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .map(|m| String::from_utf8_lossy(&m.payload).into_owned())
        .collect()
}

/// Receives until `count` messages arrived (acknowledging each on explicit-ack backends so a
/// peeking backend does not return it again) or a receive comes back empty.
async fn receive_up_to(
    channel: &dyn Channel,
    caps: ChannelCapabilities,
    count: usize,
) -> Vec<Message> {
    let mut collected = Vec::new();
    while collected.len() < count {
        let batch = guarded("receive", channel.receive((count - collected.len()) as u32))
            .await
            .expect("receive");
        if batch.is_empty() {
            break;
        }
        if caps.explicit_ack {
            for m in &batch {
                channel.ack(&m.id).await.expect("ack");
            }
        }
        collected.extend(batch);
    }
    collected
}

/// Runs every case that applies to the fixture's provider.
pub(crate) async fn run_all(fixture: &dyn Fixture) {
    let caps = capabilities(fixture.provider());
    closed_channel_rejects_send(fixture).await;
    if caps.queued {
        send_then_receive_round_trips_payload(fixture).await;
        send_then_receive_returns_the_whole_message(fixture).await;
        messages_arrive_in_send_order(fixture).await;
        stats_count_sent_and_received(fixture).await;
        scopes_do_not_see_each_other(fixture).await;
    } else {
        fan_out_preserves_publish_order(fixture).await;
        fan_out_does_not_cross_scopes(fixture).await;
    }
    if caps.explicit_ack {
        run_ack_cases(fixture, caps).await;
    } else {
        ack_without_acknowledgement_support(fixture).await;
    }
    if caps.durable {
        messages_survive_reopening(fixture).await;
    }
    if caps.publish_subscribe {
        publish_reaches_subscriber(fixture).await;
    } else {
        subscribe_is_not_supported(fixture).await;
    }
    if fixture.supports_overwrite() {
        overwrite_replaces_queued_message(fixture).await;
    }
}

/// Cases of the claim/ack/nack contract, chosen by what the provider declares.
async fn run_ack_cases(fixture: &dyn Fixture, caps: ChannelCapabilities) {
    ack_removes_message(fixture).await;
    claimed_message_is_invisible_to_other_handles(fixture).await;
    if caps.competing_consumers {
        concurrent_consumers_claim_disjoint_messages(fixture).await;
    }
    if caps.redelivery {
        nack_requeue_redelivers_with_a_higher_count(fixture).await;
    }
    if caps.delayed_redelivery {
        nack_with_delay_hides_message(fixture).await;
    }
    if caps.release {
        release_gives_the_claim_back_without_counting_an_attempt(fixture).await;
        release_with_delay_hides_the_message_and_keeps_its_place(fixture).await;
    } else {
        release_is_not_supported(fixture).await;
    }
    if caps.expedite {
        expedite_moves_deferred_unclaimed_messages(fixture).await;
        expedite_leaves_claimed_messages_alone(fixture).await;
    } else {
        expedite_is_not_supported(fixture).await;
    }
    if caps.claim_expiry {
        run_expiry_cases(fixture, caps).await;
    }
    if caps.dead_letter {
        nack_without_requeue_dead_letters(fixture).await;
        exhausted_retries_dead_letter(fixture).await;
    }
}

async fn run_expiry_cases(fixture: &dyn Fixture, caps: ChannelCapabilities) {
    if !fixture.advance(Duration::ZERO).await {
        unacked_claim_is_redelivered_by_the_broker(fixture).await;
        return;
    }
    unacked_claim_is_redelivered_after_the_visibility_timeout(fixture).await;
    expired_claim_cannot_be_settled(fixture).await;
    if caps.delayed_redelivery {
        delayed_nack_reappears_after_the_delay(fixture).await;
    }
    if caps.dead_letter {
        expired_claims_dead_letter_after_the_retry_budget(fixture).await;
    }
}

async fn send_then_receive_round_trips_payload(fixture: &dyn Fixture) {
    let caps = capabilities(fixture.provider());
    let channel = fixture
        .open(&scope("t", "ns"), &unique("roundtrip"), &Options::default())
        .await;
    channel.send(message("hello")).await.expect("send");
    let received = receive_up_to(channel.as_ref(), caps, 1).await;
    assert_eq!(payloads(&received), ["hello"]);
}

async fn messages_arrive_in_send_order(fixture: &dyn Fixture) {
    let caps = capabilities(fixture.provider());
    let channel = fixture
        .open(&scope("t", "ns"), &unique("order"), &Options::default())
        .await;
    let expected: Vec<String> = (0..5).map(|i| format!("m{i}")).collect();
    for payload in &expected {
        channel.send(message(payload)).await.expect("send");
    }
    let received = receive_up_to(channel.as_ref(), caps, expected.len()).await;
    assert_eq!(payloads(&received), expected);
}

async fn stats_count_sent_and_received(fixture: &dyn Fixture) {
    let caps = capabilities(fixture.provider());
    let channel = fixture
        .open(&scope("t", "ns"), &unique("stats"), &Options::default())
        .await;
    for payload in ["a", "b", "c"] {
        channel.send(message(payload)).await.expect("send");
    }
    receive_up_to(channel.as_ref(), caps, 2).await;
    let stats = channel.get_stats().await.expect("stats");
    assert_eq!((stats.messages_sent, stats.messages_received), (3, 2));
}

async fn closed_channel_rejects_send(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("closed"), &Options::default())
        .await;
    channel.close().await.expect("close");
    assert!(channel.is_closed());
    let err = channel
        .send(message("late"))
        .await
        .expect_err("send after close");
    assert!(matches!(err, ChannelError::ChannelClosed(_)), "{err:?}");
}

/// Scopes that would collide under naive `tenant:namespace:name` concatenation, plus a plain
/// tenant and a plain namespace difference, all with the same channel name and message id.
async fn scopes_do_not_see_each_other(fixture: &dyn Fixture) {
    let name = unique("isolated");
    let scopes = [
        scope("t", "n:x"),
        scope("t:n", "x"),
        scope("other", "n:x"),
        scope("t", "other"),
    ];
    let shared_id = ulid::Ulid::new().to_string();
    let mut channels = Vec::new();
    for (i, s) in scopes.iter().enumerate() {
        let channel = fixture.open(s, &name, &Options::default()).await;
        let mut m = message(&format!("scope-{i}"));
        m.id = shared_id.clone();
        channel
            .send(m)
            .await
            .expect("send with an id another scope also uses");
        channels.push(channel);
    }
    for (i, channel) in channels.iter().enumerate() {
        let got = guarded("try_receive", channel.try_receive(10))
            .await
            .expect("try_receive");
        assert_eq!(
            payloads(&got),
            [format!("scope-{i}")],
            "scope {i} saw another scope's data"
        );
    }
}

async fn ack_removes_message(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("ack"), &Options::default())
        .await;
    channel.send(message("once")).await.expect("send");
    let received = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    channel.ack(&received[0].id).await.expect("ack");
    assert!(channel
        .try_receive(10)
        .await
        .expect("try_receive")
        .is_empty());
    let again = channel.ack(&received[0].id).await.expect_err("second ack");
    assert!(
        matches!(again, ChannelError::MessageNotFound(_)),
        "{again:?}"
    );
    let unknown = channel
        .nack("never-delivered", true, None)
        .await
        .expect_err("unknown nack");
    assert!(
        matches!(unknown, ChannelError::MessageNotFound(_)),
        "{unknown:?}"
    );
}

/// A received message is claimed: neither this handle nor (where consumers compete) another
/// one sees it again.
async fn claimed_message_is_invisible_to_other_handles(fixture: &dyn Fixture) {
    let (s, name) = (scope("t", "ns"), unique("claimed"));
    let first = fixture.open(&s, &name, &Options::default()).await;
    first.send(message("mine")).await.expect("send");
    let claimed = guarded("receive", first.receive(1)).await.expect("receive");
    assert_eq!(payloads(&claimed), ["mine"]);
    assert!(first.try_receive(10).await.expect("try_receive").is_empty());
    if capabilities(fixture.provider()).competing_consumers {
        let second = fixture.open(&s, &name, &Options::default()).await;
        assert!(second
            .try_receive(10)
            .await
            .expect("try_receive")
            .is_empty());
    }
    first.ack(&claimed[0].id).await.expect("ack");
}

/// Two consumers reading one channel at the same time never get the same message, and between
/// them get all of them.
async fn concurrent_consumers_claim_disjoint_messages(fixture: &dyn Fixture) {
    let (s, name) = (scope("t", "ns"), unique("compete"));
    let a = fixture.open(&s, &name, &Options::default()).await;
    let b = fixture.open(&s, &name, &Options::default()).await;
    let expected: Vec<String> = (0..8).map(|i| format!("job{i}")).collect();
    for payload in &expected {
        a.send(message(payload)).await.expect("send");
    }
    let (from_a, from_b) = tokio::join!(a.try_receive(8), b.try_receive(8));
    let (mut from_a, mut from_b) = (from_a.expect("consumer a"), from_b.expect("consumer b"));
    // A short poll may return fewer than are queued (SQS samples servers): drain the rest.
    for _ in 0..10 {
        if from_a.len() + from_b.len() >= expected.len() {
            break;
        }
        from_a.extend(guarded("receive", a.receive(8)).await.expect("consumer a"));
        from_b.extend(guarded("receive", b.receive(8)).await.expect("consumer b"));
    }
    let mut seen: Vec<String> = payloads(&from_a)
        .into_iter()
        .chain(payloads(&from_b))
        .collect();
    seen.sort();
    assert_eq!(seen, expected, "each message must be claimed exactly once");
    for m in &from_a {
        a.ack(&m.id).await.expect("ack a");
    }
    for m in &from_b {
        b.ack(&m.id).await.expect("ack b");
    }
}

async fn ack_without_acknowledgement_support(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("noack"), &Options::default())
        .await;
    let ack = channel.ack("any").await;
    let nack = channel.nack("any", true, None).await;
    assert!(matches!(ack, Err(ChannelError::NotSupported(_))), "{ack:?}");
    assert!(
        matches!(nack, Err(ChannelError::NotSupported(_))),
        "{nack:?}"
    );
}

async fn nack_requeue_redelivers_with_a_higher_count(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("requeue"), &Options::default())
        .await;
    channel.send(message("retry-me")).await.expect("send");
    let first = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    assert_eq!(first[0].delivery_count, 0);
    channel.nack(&first[0].id, true, None).await.expect("nack");
    let second = guarded("receive", channel.receive(1))
        .await
        .expect("receive again");
    assert_eq!(payloads(&second), ["retry-me"]);
    assert_eq!(
        second[0].delivery_count, 1,
        "a requeue counts as a delivery"
    );
    channel.ack(&second[0].id).await.expect("ack");
}

async fn release_gives_the_claim_back_without_counting_an_attempt(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("release"), &Options::default())
        .await;
    channel.send(message("untried")).await.expect("send");
    let first = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    channel.release(&first[0].id, None).await.expect("release");
    let second = guarded("receive", channel.receive(1))
        .await
        .expect("receive again");
    assert_eq!(payloads(&second), ["untried"]);
    assert_eq!(second[0].delivery_count, 0, "a release is not an attempt");
    channel.ack(&second[0].id).await.expect("ack");
    let again = channel.release(&second[0].id, None).await;
    assert!(
        matches!(again, Err(ChannelError::MessageNotFound(_))),
        "an acked message has no claim to release: {again:?}"
    );
}

/// A released message waits out its delay, and the ones sent after it do not overtake it once
/// it is visible again.
async fn release_with_delay_hides_the_message_and_keeps_its_place(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("release-delay"), &Options::default())
        .await;
    channel.send(message("first")).await.expect("send");
    let claimed = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    channel.send(message("second")).await.expect("send");
    channel
        .release(&claimed[0].id, Some(Duration::from_secs(3600)))
        .await
        .expect("release");
    assert_eq!(
        payloads(&channel.try_receive(10).await.expect("try_receive")),
        ["second"],
        "the delayed message is hidden"
    );
    channel.expedite().await.expect("expedite");
    let back = channel.try_receive(10).await.expect("try_receive");
    assert_eq!(payloads(&back), ["first"]);
    assert_eq!(back[0].delivery_count, 0);
}

async fn release_is_not_supported(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("release-no"), &Options::default())
        .await;
    let result = channel.release("any", None).await;
    assert!(
        matches!(result, Err(ChannelError::NotSupported(_))),
        "{result:?}"
    );
}

async fn nack_with_delay_hides_message(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("delay"), &Options::default())
        .await;
    channel.send(message("later")).await.expect("send");
    let first = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    channel
        .nack(&first[0].id, true, Some(Duration::from_secs(3600)))
        .await
        .expect("nack");
    assert!(channel
        .try_receive(10)
        .await
        .expect("try_receive")
        .is_empty());
}

/// A deferred, unclaimed message becomes receivable at once, and the count says how many moved;
/// with nothing deferred the count is zero.
async fn expedite_moves_deferred_unclaimed_messages(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("expedite"), &Options::default())
        .await;
    assert_eq!(
        channel
            .expedite()
            .await
            .expect("expedite on an empty channel"),
        0
    );
    channel.send(message("deferred")).await.expect("send");
    let first = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    channel
        .nack(&first[0].id, true, Some(Duration::from_secs(3600)))
        .await
        .expect("nack");
    assert!(channel
        .try_receive(10)
        .await
        .expect("try_receive")
        .is_empty());

    assert_eq!(channel.expedite().await.expect("expedite"), 1);
    let again = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    assert_eq!(again[0].id, first[0].id);
    assert_eq!(
        channel.expedite().await.expect("second expedite"),
        0,
        "nothing is deferred now"
    );
}

/// A claimed (in-flight) message is not moved, so its delivery is not disturbed.
async fn expedite_leaves_claimed_messages_alone(fixture: &dyn Fixture) {
    let channel = fixture
        .open(
            &scope("t", "ns"),
            &unique("expedite-claimed"),
            &Options::default(),
        )
        .await;
    channel.send(message("in-flight")).await.expect("send");
    let claimed = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    assert_eq!(channel.expedite().await.expect("expedite"), 0);
    channel
        .ack(&claimed[0].id)
        .await
        .expect("the claim is still valid");
}

/// A backend with no deferral says so instead of reporting zero.
async fn expedite_is_not_supported(fixture: &dyn Fixture) {
    let channel = fixture
        .open(
            &scope("t", "ns"),
            &unique("expedite-none"),
            &Options::default(),
        )
        .await;
    assert!(matches!(
        channel.expedite().await,
        Err(ChannelError::NotSupported(_))
    ));
}

fn dead_letter_options(max_retries: Option<u32>) -> Options {
    Options {
        dead_letter_queue: Some(unique("dlq")),
        max_retries,
        ..Options::default()
    }
}

async fn nack_without_requeue_dead_letters(fixture: &dyn Fixture) {
    let (s, name) = (scope("t", "ns"), unique("reject"));
    let options = dead_letter_options(None);
    assert!(options.dead_letter_queue.is_some());
    let channel = fixture.open(&s, &name, &options).await;
    channel.send(message("poison")).await.expect("send");
    let received = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    channel
        .nack(&received[0].id, false, None)
        .await
        .expect("nack");
    assert!(channel
        .try_receive(10)
        .await
        .expect("try_receive")
        .is_empty());
    assert_eq!(fixture.dead_lettered(&s, &name, channel.as_ref()).await, 1);
}

/// With a budget of two retries a message is delivered three times, then dead-lettered.
async fn exhausted_retries_dead_letter(fixture: &dyn Fixture) {
    let (s, name) = (scope("t", "ns"), unique("budget"));
    let options = dead_letter_options(Some(2));
    assert_eq!(options.max_retries, Some(2));
    let channel = fixture.open(&s, &name, &options).await;
    channel.send(message("flaky")).await.expect("send");
    let mut deliveries = 0;
    loop {
        let batch = channel.try_receive(1).await.expect("try_receive");
        let Some(delivered) = batch.first() else {
            break;
        };
        deliveries += 1;
        assert!(
            deliveries <= 3,
            "message redelivered beyond its retry budget"
        );
        channel.nack(&delivered.id, true, None).await.expect("nack");
    }
    assert_eq!(deliveries, 3);
    assert_eq!(fixture.dead_lettered(&s, &name, channel.as_ref()).await, 1);
}

fn timeout_options(visibility: Duration) -> Options {
    Options {
        visibility_timeout: Some(visibility),
        ..Options::default()
    }
}

/// Beyond the visibility timeout (with a margin).
const TEN_SECONDS: Duration = Duration::from_secs(10);
const PAST_TIMEOUT: Duration = Duration::from_secs(11);

async fn unacked_claim_is_redelivered_after_the_visibility_timeout(fixture: &dyn Fixture) {
    let channel = fixture
        .open(
            &scope("t", "ns"),
            &unique("expiry"),
            &timeout_options(TEN_SECONDS),
        )
        .await;
    channel.send(message("slow-consumer")).await.expect("send");
    let first = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    assert!(fixture.advance(Duration::from_secs(5)).await);
    assert!(
        channel
            .try_receive(10)
            .await
            .expect("try_receive")
            .is_empty(),
        "claim still live"
    );
    assert!(fixture.advance(Duration::from_secs(6)).await);
    let second = channel.try_receive(10).await.expect("try_receive");
    assert_eq!(
        payloads(&second),
        ["slow-consumer"],
        "expired claim must be redelivered"
    );
    assert_eq!(second[0].delivery_count, first[0].delivery_count + 1);
    channel.ack(&second[0].id).await.expect("ack the new claim");
    assert!(fixture.advance(PAST_TIMEOUT).await);
    assert!(
        channel
            .try_receive(10)
            .await
            .expect("try_receive")
            .is_empty(),
        "ack deletes"
    );
}

/// Without a controllable clock the broker's own timer redelivers: `receive` blocks until the
/// one-second timeout passes.
async fn unacked_claim_is_redelivered_by_the_broker(fixture: &dyn Fixture) {
    let channel = fixture
        .open(
            &scope("t", "ns"),
            &unique("expiry-real"),
            &timeout_options(Duration::from_secs(1)),
        )
        .await;
    channel.send(message("slow-consumer")).await.expect("send");
    let first = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    let second = loop {
        let batch = guarded("redelivery", channel.receive(1))
            .await
            .expect("receive again");
        if !batch.is_empty() {
            break batch;
        }
    };
    assert_eq!(payloads(&second), ["slow-consumer"]);
    assert_eq!(second[0].delivery_count, first[0].delivery_count + 1);
    channel.ack(&second[0].id).await.expect("ack");
}

/// ack and nack fail once the claim expired, whether or not another consumer re-claimed.
async fn expired_claim_cannot_be_settled(fixture: &dyn Fixture) {
    let channel = fixture
        .open(
            &scope("t", "ns"),
            &unique("late"),
            &timeout_options(TEN_SECONDS),
        )
        .await;
    channel.send(message("late")).await.expect("send");
    let claimed = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    assert!(fixture.advance(PAST_TIMEOUT).await);
    let late_ack = channel
        .ack(&claimed[0].id)
        .await
        .expect_err("ack after expiry");
    assert!(
        matches!(late_ack, ChannelError::MessageNotFound(_)),
        "{late_ack:?}"
    );
    let late_nack = channel
        .nack(&claimed[0].id, true, None)
        .await
        .expect_err("nack after expiry");
    assert!(
        matches!(late_nack, ChannelError::MessageNotFound(_)),
        "{late_nack:?}"
    );
    let redelivered = channel.try_receive(10).await.expect("try_receive");
    assert_eq!(payloads(&redelivered), ["late"], "the message was not lost");
    channel.ack(&redelivered[0].id).await.expect("ack");
}

async fn delayed_nack_reappears_after_the_delay(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("delayed"), &Options::default())
        .await;
    channel.send(message("later")).await.expect("send");
    let first = guarded("receive", channel.receive(1))
        .await
        .expect("receive");
    channel
        .nack(&first[0].id, true, Some(Duration::from_secs(20)))
        .await
        .expect("nack");
    assert!(fixture.advance(TEN_SECONDS).await);
    assert!(channel
        .try_receive(10)
        .await
        .expect("try_receive")
        .is_empty());
    assert!(fixture.advance(TEN_SECONDS + Duration::from_secs(1)).await);
    assert_eq!(
        payloads(&channel.try_receive(10).await.expect("try_receive")),
        ["later"]
    );
}

/// With a budget of one retry and a ten second timeout, a message whose consumer never answers
/// is delivered twice and then dead-lettered by the second expiry.
async fn expired_claims_dead_letter_after_the_retry_budget(fixture: &dyn Fixture) {
    let (s, name) = (scope("t", "ns"), unique("crash-loop"));
    let options = Options {
        visibility_timeout: Some(TEN_SECONDS),
        ..dead_letter_options(Some(1))
    };
    let channel = fixture.open(&s, &name, &options).await;
    channel.send(message("poison")).await.expect("send");
    assert_eq!(
        channel.try_receive(1).await.expect("first delivery").len(),
        1
    );
    assert!(fixture.advance(PAST_TIMEOUT).await);
    let second = channel.try_receive(1).await.expect("second delivery");
    assert_eq!(second[0].delivery_count, 1);
    assert!(fixture.advance(PAST_TIMEOUT).await);
    assert!(channel
        .try_receive(1)
        .await
        .expect("after budget")
        .is_empty());
    assert_eq!(fixture.dead_lettered(&s, &name, channel.as_ref()).await, 1);
}

/// A queued message comes back exactly as it was sent (the broker sets only `delivery_count`
/// and `channel`), so routing fields such as `receiver_id` are never lost on the way through a
/// store. Comparing whole messages also covers fields added to `Message` later.
async fn send_then_receive_returns_the_whole_message(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("whole"), &Options::default())
        .await;
    let sent = Message {
        sender_id: "caller@node-a".to_string(),
        receiver_id: "receiver@node-b".to_string(),
        message_type: "order.created".to_string(),
        correlation_id: "corr-1".to_string(),
        idempotency_key: "key-1".to_string(),
        priority: 7,
        headers: [("k".to_string(), "v".to_string())].into(),
        timestamp: Some(prost_types::Timestamp {
            seconds: 1_700_000_000,
            nanos: 5_000_000,
        }),
        ..message("body")
    };
    channel.send(sent.clone()).await.expect("send");
    let caps = capabilities(fixture.provider());
    let mut received = receive_up_to(channel.as_ref(), caps, 1).await.remove(0);
    received.delivery_count = sent.delivery_count;
    received.channel = sent.channel.clone();
    assert_eq!(received, sent);
}

async fn messages_survive_reopening(fixture: &dyn Fixture) {
    let (s, name) = (scope("t", "ns"), unique("durable"));
    let first = fixture.open(&s, &name, &Options::default()).await;
    first.send(message("persisted")).await.expect("send");
    drop(first);
    let reopened = fixture.open(&s, &name, &Options::default()).await;
    let caps = capabilities(fixture.provider());
    let received = receive_up_to(reopened.as_ref(), caps, 1).await;
    assert_eq!(payloads(&received), ["persisted"]);
}

async fn publish_reaches_subscriber(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("pubsub"), &Options::default())
        .await;
    let mut stream = channel.subscribe(None).await.expect("subscribe");
    channel.publish(message("event")).await.expect("publish");
    let event = guarded("subscription", stream.next())
        .await
        .expect("stream ended");
    assert_eq!(event.payload, b"event");
}

/// Subscribes first (a live fan-out channel retains nothing), then publishes in order.
async fn fan_out_preserves_publish_order(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("fanout"), &Options::default())
        .await;
    let mut stream = channel.subscribe(None).await.expect("subscribe");
    let expected: Vec<String> = (0..5).map(|i| format!("e{i}")).collect();
    for payload in &expected {
        channel.publish(message(payload)).await.expect("publish");
    }
    let mut seen = Vec::new();
    while seen.len() < expected.len() {
        seen.push(
            guarded("subscription", stream.next())
                .await
                .expect("stream ended"),
        );
    }
    assert_eq!(payloads(&seen), expected);
}

/// Publishes a leak probe into scope A, then a marker into scope B, both on the same channel
/// name. Delivery is ordered, so B's first event is its own marker unless A's probe leaked.
async fn fan_out_does_not_cross_scopes(fixture: &dyn Fixture) {
    let name = unique("fanout-scope");
    let a = fixture
        .open(&scope("t", "n:x"), &name, &Options::default())
        .await;
    let b = fixture
        .open(&scope("t:n", "x"), &name, &Options::default())
        .await;
    let mut stream_b = b.subscribe(None).await.expect("subscribe");
    a.publish(message("from-a")).await.expect("publish");
    b.publish(message("from-b")).await.expect("publish");
    let first = guarded("subscription", stream_b.next())
        .await
        .expect("stream ended");
    assert_eq!(first.payload, b"from-b", "scope B received scope A's event");
}

async fn subscribe_is_not_supported(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("nosub"), &Options::default())
        .await;
    let err = channel
        .subscribe(None)
        .await
        .err()
        .expect("subscribe must fail");
    assert!(matches!(err, ChannelError::NotSupported(_)), "{err:?}");
}

async fn overwrite_replaces_queued_message(fixture: &dyn Fixture) {
    let channel = fixture
        .open(&scope("t", "ns"), &unique("overwrite"), &Options::default())
        .await;
    for payload in ["old", "new"] {
        let mut m = message(payload);
        m.idempotency_key = "key".to_string();
        m.conflict_resolution = ConflictResolutionPolicy::ConflictResolutionPolicyOverwrite as i32;
        channel.send(m).await.expect("send");
    }
    let queued = channel.try_receive(10).await.expect("try_receive");
    assert_eq!(payloads(&queued), ["new"]);
}
