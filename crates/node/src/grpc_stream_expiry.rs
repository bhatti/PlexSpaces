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

//! Ends a gRPC response at the expiry of the token that authorized it.
//!
//! The auth layer checks a token when a call opens. A server stream (`Health/Watch`,
//! `StreamMessages`, `StreamConnectedNodes`, `DownloadBlob`, ...) can outlive that token, so
//! an expired or since-revoked credential would keep receiving data. Wrapping the response body
//! here bounds every stream by the token's `exp`, whatever the handler does, without the handler
//! knowing about tokens.
//!
//! ## Design
//! * One timer per stream (`tokio::time::sleep_until`), no polling. The remaining lifetime is
//!   taken from the injected [`Clock`] once, so a wall-clock `exp` maps onto tokio time and
//!   tests drive it with a [`plexspaces_common::ManualClock`] plus paused tokio time.
//! * Unary calls are unaffected: their handler has finished before the layer sees the response,
//!   and the body is already complete.
//! * Dropping the body on expiry cancels the handler's stream. The client sees the RPC end with
//!   `UNAUTHENTICATED` (HTTP trailers for native gRPC, a trailer frame for gRPC-Web). The
//!   base64 gRPC-Web text variant cannot take a trailer appended mid-stream, so it just ends.
//! * Revocation is not pushed to open streams: a revoked token's stream ends at its `exp`, the
//!   latest the credential could have been used anyway.

use axum::{body::Body, response::Response};
use bytes::Bytes;
use futures::StreamExt as _;
use http_body::Frame;
use http_body_util::{BodyStream, StreamBody};
use plexspaces_common::{Clock, GrpcKind};
use std::pin::Pin;
use std::time::Duration;
use tonic::Code;

const EXPIRED_MESSAGE: &str = "token expired while the stream was open";

/// Furthest deadline a stream is armed with (30 years, the horizon tokio itself uses for
/// "never").
const MAX_EXPIRY_HORIZON: Duration = Duration::from_secs(30 * 365 * 24 * 3600);

/// A response body that ends with an `UNAUTHENTICATED` status when its deadline passes.
struct Capped {
    frames: BodyStream<Body>,
    deadline: Pin<Box<tokio::time::Sleep>>,
    /// The final frame sent at the deadline; `None` for formats that cannot carry one.
    on_expiry: Option<Frame<Bytes>>,
    ended: bool,
}

/// Wraps `response` so that its body ends at `exp_secs` (epoch seconds, a token's `exp`).
pub(crate) fn end_at_expiry(response: Response, exp_secs: i64, clock: &dyn Clock) -> Response {
    let remaining_ms = exp_secs
        .saturating_mul(1000)
        .saturating_sub(clock.now_ms())
        .max(0);
    // A huge `exp` must not overflow the instant arithmetic; a deadline beyond the horizon is
    // never reached by a real stream anyway.
    let remaining =
        Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(0)).min(MAX_EXPIRY_HORIZON);
    let deadline = tokio::time::Instant::now() + remaining;
    let (parts, body) = response.into_parts();
    let on_expiry = expiry_frame(GrpcKind::of_headers(&parts.headers));
    let capped = Capped {
        frames: BodyStream::new(body),
        deadline: Box::pin(tokio::time::sleep_until(deadline)),
        on_expiry,
        ended: false,
    };
    let stream = futures::stream::unfold(capped, |mut capped| async move {
        if capped.ended {
            return None;
        }
        tokio::select! {
            // Checked first: once the token is dead nothing more is delivered, however busy the stream.
            biased;
            _ = capped.deadline.as_mut() => {
                capped.ended = true;
                capped.on_expiry.take().map(|frame| (Ok(frame), capped))
            }
            next = capped.frames.next() => next.map(|item| (item, capped)),
        }
    });
    Response::from_parts(parts, Body::new(StreamBody::new(stream)))
}

/// The closing frame for a response of the given kind (native trailers when it is not gRPC-Web).
fn expiry_frame(kind: Option<GrpcKind>) -> Option<Frame<Bytes>> {
    let status = Code::Unauthenticated as i32;
    if kind == Some(GrpcKind::WebText) {
        return None;
    }
    if kind == Some(GrpcKind::Web) {
        // gRPC-Web carries trailers in the body: flag 0x80, a big-endian length, then header lines.
        let text = format!("grpc-status: {status}\r\ngrpc-message: {EXPIRED_MESSAGE}\r\n");
        let mut frame = Vec::with_capacity(5 + text.len());
        frame.push(0x80);
        frame.extend_from_slice(&(text.len() as u32).to_be_bytes());
        frame.extend_from_slice(text.as_bytes());
        return Some(Frame::data(Bytes::from(frame)));
    }
    let mut trailers = axum::http::HeaderMap::new();
    trailers.insert(
        "grpc-status",
        status
            .to_string()
            .parse()
            .expect("digits are a header value"),
    );
    trailers.insert(
        "grpc-message",
        EXPIRED_MESSAGE
            .replace(' ', "%20")
            .parse()
            .expect("percent-encoded text"),
    );
    Some(Frame::trailers(trailers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use plexspaces_common::ManualClock;
    use std::sync::Arc;

    /// A response whose body stays open until the returned sender is dropped.
    fn open_stream(
        content_type: &str,
    ) -> (
        tokio::sync::mpsc::Sender<Result<Bytes, std::io::Error>>,
        Response,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
        let response = Response::builder()
            .header("content-type", content_type)
            .body(body)
            .unwrap();
        (tx, response)
    }

    fn clock_at(now_secs: i64) -> Arc<ManualClock> {
        Arc::new(ManualClock::at(now_secs * 1000))
    }

    #[tokio::test(start_paused = true)]
    async fn a_native_stream_ends_with_unauthenticated_trailers_at_the_token_expiry() {
        let clock = clock_at(1_000);
        let (tx, response) = open_stream("application/grpc");
        let mut body = end_at_expiry(response, 1_030, clock.as_ref()).into_body();

        tx.send(Ok(Bytes::from_static(b"event"))).await.unwrap();
        let first = body.frame().await.unwrap().unwrap();
        assert_eq!(first.into_data().unwrap(), Bytes::from_static(b"event"));

        // Thirty seconds later the token is dead, though the handler is still streaming.
        tokio::time::advance(Duration::from_secs(30)).await;
        let last = body.frame().await.unwrap().unwrap();
        let trailers = last.into_trailers().unwrap();
        assert_eq!(trailers["grpc-status"], "16");
        assert!(trailers["grpc-message"]
            .to_str()
            .unwrap()
            .contains("expired"));
        assert!(body.frame().await.is_none(), "nothing follows the status");
        tx.send(Ok(Bytes::from_static(b"late")))
            .await
            .expect_err("the handler's stream is cancelled");
        assert!(
            tx.is_closed(),
            "the send failed because the receiving side was dropped"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_absurdly_distant_expiry_does_not_overflow_or_end_the_stream() {
        let clock = clock_at(1_000);
        let (tx, response) = open_stream("application/grpc");

        let mut body = end_at_expiry(response, i64::MAX, clock.as_ref()).into_body();

        tx.send(Ok(Bytes::from_static(b"event"))).await.unwrap();
        let frame = body.frame().await.unwrap().unwrap();
        assert_eq!(frame.into_data().unwrap(), Bytes::from_static(b"event"));
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_delivered_before_the_expiry_is_reached() {
        let clock = clock_at(1_000);
        let (tx, response) = open_stream("application/grpc");
        let mut body = end_at_expiry(response, 1_030, clock.as_ref()).into_body();

        tokio::time::advance(Duration::from_secs(29)).await;
        tx.send(Ok(Bytes::from_static(b"still-valid")))
            .await
            .unwrap();
        let frame = body.frame().await.unwrap().unwrap();
        assert_eq!(
            frame.into_data().unwrap(),
            Bytes::from_static(b"still-valid")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_that_finishes_first_is_left_alone() {
        let clock = clock_at(1_000);
        let (tx, response) = open_stream("application/grpc");
        let mut body = end_at_expiry(response, 1_030, clock.as_ref()).into_body();

        tx.send(Ok(Bytes::from_static(b"done"))).await.unwrap();
        drop(tx);
        assert!(body.frame().await.unwrap().unwrap().is_data());
        assert!(body.frame().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn an_already_expired_token_ends_the_stream_at_once() {
        let clock = clock_at(2_000);
        let (_tx, response) = open_stream("application/grpc");
        let mut body = end_at_expiry(response, 1_000, clock.as_ref()).into_body();

        let trailers = body
            .frame()
            .await
            .unwrap()
            .unwrap()
            .into_trailers()
            .unwrap();
        assert_eq!(trailers["grpc-status"], "16");
    }

    #[tokio::test(start_paused = true)]
    async fn grpc_web_gets_its_status_as_a_trailer_frame() {
        let clock = clock_at(1_000);
        let (_tx, response) = open_stream("application/grpc-web+proto");
        let mut body = end_at_expiry(response, 1_005, clock.as_ref()).into_body();

        tokio::time::advance(Duration::from_secs(5)).await;
        let data = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(data[0], 0x80, "trailer frame flag");
        let length = u32::from_be_bytes(data[1..5].try_into().unwrap()) as usize;
        assert_eq!(length, data.len() - 5);
        let text = std::str::from_utf8(&data[5..]).unwrap();
        assert!(text.starts_with("grpc-status: 16\r\n"), "{text}");
        assert!(body.frame().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn grpc_web_text_just_ends() {
        let clock = clock_at(1_000);
        let (_tx, response) = open_stream("application/grpc-web-text+proto");
        let mut body = end_at_expiry(response, 1_005, clock.as_ref()).into_body();

        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(body.frame().await.is_none());
    }
}
