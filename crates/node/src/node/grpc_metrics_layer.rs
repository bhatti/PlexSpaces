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

//! Records the standard gRPC server metrics of every gRPC request the node serves.
//!
//! `grpc_server_started_total`, `grpc_server_active_requests`, `grpc_server_handled_total`
//! (with the numeric `grpc_code`) and `grpc_server_handling_seconds` per bounded
//! `(grpc_service, grpc_method)`, the series the metric catalog lists. HTTP routes are not counted.
//!
//! ## Design decisions
//! - **A middleware on the final router, next to the in-flight counter.** The node's stack is
//!   axum middleware; this layer labels only the methods of the node's policy table (a client
//!   chooses the request path, so anything else is `unknown`).
//! - **One call lifecycle for metrics and tracing.** The same body wrapper that learns the end
//!   of a call also ends its OpenTelemetry server span (`grpc_tracing`), so a second wrapper per
//!   request is not needed.
//! - **The call ends with its response body.** The `grpc-status` of a successful call is in the
//!   trailers, which arrive after the handler returned, so the body is wrapped: the status of
//!   a trailers-only response (an error) is read from the headers, any other from the trailers.
//!   A body dropped before its trailers (the client went away) is counted as `CANCELLED` (1).
//!   Unlike the shutdown drain count, a long stream is therefore active for its whole life.
//! - **Hot path.** One boxed body wrapper per gRPC request and four metric updates; the label
//!   lookup takes one short mutex, as in the interceptor.
//! - **Stream messages are counted from the framing.** `grpc_server_msg_received_total` and
//!   `grpc_server_msg_sent_total` count completed length-prefixed messages, found by the same
//!   incremental [`FrameScan`] that reads the gRPC-Web status, so a message split across body
//!   chunks or sharing a chunk with others counts once. Only methods the policy table lists as
//!   streaming (`grpc_auth::streaming_methods`, checked against the protos) get a request
//!   wrapper or a response scan, so a unary call pays nothing. Binary gRPC-Web is counted like
//!   gRPC; a text gRPC-Web body is base64 and is not counted. Rejected: counting the handler's
//!   `Stream` items (not visible from a middleware, and gRPC-Web would differ).

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use http_body::{Body as HttpBody, Frame};

use super::grpc_tracing::TraceSlot;
use crate::grpc_auth::StreamingMethod;

/// Numeric `grpc-status` of a cancelled call.
const CANCELLED: &str = "1";
/// Numeric `grpc-status` of a call that ended without any status.
const UNKNOWN: &str = "2";

/// The `(service, method)` labels of every method the node serves; the service is the last
/// dotted segment of the gRPC service name (`/plexspaces.actor.v1.ActorService/SpawnActor` is
/// `ActorService`, `SpawnActor`). Computed once, so a call does a lookup and no parsing.
struct MetricsState {
    methods: HashMap<String, MethodInfo>,
    /// Hand each call a [`TraceSlot`] for the tracing layer inside the auth layer.
    trace_calls: bool,
}

/// The labels of a served method and which directions of it stream.
struct MethodInfo {
    service: String,
    method: String,
    request_stream: bool,
    response_stream: bool,
}

fn labels_of(path: &str) -> Option<(String, String)> {
    let (service_path, method) = path.strip_prefix('/')?.split_once('/')?;
    let service = service_path.rsplit('.').next()?;
    (!service.is_empty() && !method.is_empty()).then(|| (service.to_string(), method.to_string()))
}

/// Wraps every route of `app` so that gRPC requests are recorded in the `grpc_server_*` series.
///
/// Only the paths in `served` get their own labels: the path of a request is the client's choice,
/// so labelling it would let an unauthenticated caller create a series per made-up path. Any
/// other path is `unknown`.
///
/// The methods in `streaming` (a subset of `served`) have their messages counted in the
/// directions they stream; every other call counts none.
///
/// With `trace_calls`, each call carries a [`TraceSlot`] that the tracing layer (inside the auth
/// layer) fills with the call's server span and that this lifecycle ends (one body wrapper
/// serves both).
pub(super) fn record_grpc_metrics(
    app: Router,
    served: impl IntoIterator<Item = String>,
    streaming: impl IntoIterator<Item = StreamingMethod>,
    trace_calls: bool,
) -> Router {
    let streaming: HashMap<&str, StreamingMethod> = streaming
        .into_iter()
        .map(|method| (method.path, method))
        .collect();
    let methods = served
        .into_iter()
        .filter_map(|path| {
            let (service, method) = labels_of(&path)?;
            let directions = streaming.get(path.as_str());
            let info = MethodInfo {
                service,
                method,
                request_stream: directions.is_some_and(|d| d.client),
                response_stream: directions.is_some_and(|d| d.server),
            };
            Some((path, info))
        })
        .collect();
    let state = MetricsState {
        methods,
        trace_calls,
    };
    app.layer(from_fn_with_state(Arc::new(state), record))
}

fn is_grpc(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/grpc"))
}

fn status_of(headers: &HeaderMap) -> Option<String> {
    headers
        .get("grpc-status")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

fn is_grpc_web_text(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/grpc-web-text"))
}

fn is_grpc_web_binary(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/grpc-web") && !value.contains("-text"))
}

async fn record(
    State(state): State<Arc<MetricsState>>,
    mut request: Request,
    next: Next,
) -> Response {
    if !is_grpc(request.headers()) {
        return next.run(request).await;
    }
    let path = request.uri().path();
    let info = state.methods.get(path);
    let (service, method) = info.map_or_else(
        || ("unknown".to_string(), "unknown".to_string()),
        |info| (info.service.clone(), info.method.clone()),
    );
    metrics::counter!("grpc_server_started_total", "grpc_service" => service.clone(), "grpc_method" => method.clone())
        .increment(1);
    metrics::gauge!("grpc_server_active_requests", "grpc_service" => service.clone(), "grpc_method" => method.clone())
        .increment(1.0);
    // Messages are counted per method the node lists as streaming, never for a unary call or a
    // made-up path. A text gRPC-Web body is base64, which the scanner does not decode.
    let countable = !is_grpc_web_text(request.headers());
    let counts_received = countable && info.is_some_and(|info| info.request_stream);
    let counts_sent = countable && info.is_some_and(|info| info.response_stream);
    let message_counter = |name: &'static str| metrics::counter!(name, "grpc_service" => service.clone(), "grpc_method" => method.clone());
    if counts_received {
        let received = message_counter("grpc_server_msg_received_total");
        request = request.map(|body| {
            Body::new(CountedRequest {
                inner: body,
                scan: FrameScan::default(),
                received,
            })
        });
    }
    let sent = counts_sent.then(|| message_counter("grpc_server_msg_sent_total"));
    let web = is_grpc_web_binary(request.headers());
    let scan = (web || sent.is_some()).then(FrameScan::default);
    let trace = state
        .trace_calls
        .then(|| Arc::new(TraceSlot::new(&service, &method)));
    if let Some(slot) = &trace {
        request.extensions_mut().insert(Arc::clone(slot));
    }
    let mut call = Call {
        service,
        method,
        started: Instant::now(),
        finished: false,
        trace,
    };

    let response = next.run(request).await;
    let (parts, body) = response.into_parts();
    // A trailers-only response (every error) carries its status in the headers.
    if let Some(code) = status_of(&parts.headers) {
        call.finish(Ended::Status(&code));
        return Response::from_parts(parts, body);
    }
    // A body that is already complete will never deliver trailers (a framework 404 or 415): the
    // call ended without a gRPC status, which is not a cancellation.
    if body.is_end_stream() {
        call.finish(Ended::NoStatus);
        return Response::from_parts(parts, body);
    }
    Response::from_parts(
        parts,
        Body::new(Counted {
            inner: body,
            call,
            scan,
            sent,
        }),
    )
}

/// How a call ended.
enum Ended<'a> {
    /// The numeric `grpc-status` it carried.
    Status(&'a str),
    /// The client went away before the status.
    Cancelled,
    /// The response ended without any status (and a text gRPC-Web body, whose status is
    /// base64 inside the body, which this layer does not decode).
    NoStatus,
}

/// One gRPC call being measured; finishing it twice records it once.
struct Call {
    service: String,
    method: String,
    started: Instant,
    finished: bool,
    trace: Option<Arc<TraceSlot>>,
}

impl Call {
    fn finish(&mut self, ended: Ended<'_>) {
        if std::mem::replace(&mut self.finished, true) {
            return;
        }
        let code = match ended {
            Ended::Status(code) => code,
            Ended::Cancelled => CANCELLED,
            Ended::NoStatus => UNKNOWN,
        };
        metrics::gauge!("grpc_server_active_requests", "grpc_service" => self.service.clone(), "grpc_method" => self.method.clone())
            .decrement(1.0);
        metrics::counter!(
            "grpc_server_handled_total",
            "grpc_service" => self.service.clone(),
            "grpc_method" => self.method.clone(),
            "grpc_code" => code.to_string(),
        )
        .increment(1);
        metrics::histogram!("grpc_server_handling_seconds", "grpc_service" => self.service.clone(), "grpc_method" => self.method.clone())
            .record(self.started.elapsed().as_secs_f64());
        if let Some(slot) = &self.trace {
            // No status observed leaves the span's status unset rather than calling it an error.
            slot.finish(match ended {
                Ended::NoStatus => None,
                _ => Some(code),
            });
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.finish(Ended::Cancelled);
    }
}

/// A request body of a streaming method that counts the messages it delivers.
struct CountedRequest {
    inner: Body,
    scan: FrameScan,
    received: metrics::Counter,
}

impl HttpBody for CountedRequest {
    type Data = <Body as HttpBody>::Data;
    type Error = <Body as HttpBody>::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled {
            if let Some(data) = frame.data_ref() {
                let messages = self.scan.feed(data);
                if messages > 0 {
                    self.received.increment(messages);
                }
            }
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// A response body that finishes its call when the body ends.
struct Counted {
    inner: Body,
    call: Call,
    /// Present for a binary gRPC-Web body (its status is a trailer frame inside the body) and
    /// for a streaming response whose messages are counted.
    scan: Option<FrameScan>,
    /// Counts the messages of a streaming response.
    sent: Option<metrics::Counter>,
}

impl HttpBody for Counted {
    type Data = <Body as HttpBody>::Data;
    type Error = <Body as HttpBody>::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        match &polled {
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(scan), Some(data)) = (self.scan.as_mut(), frame.data_ref()) {
                    let messages = scan.feed(data);
                    if let (Some(sent), true) = (&self.sent, messages > 0) {
                        sent.increment(messages);
                    }
                }
                if let Some(trailers) = frame.trailers_ref() {
                    match status_of(trailers) {
                        Some(code) => self.call.finish(Ended::Status(&code)),
                        None => self.call.finish(Ended::NoStatus),
                    }
                }
            }
            Poll::Ready(Some(Err(_))) => self.call.finish(Ended::NoStatus),
            Poll::Ready(None) => {
                let code = self.scan.as_ref().and_then(|scan| scan.status.clone());
                match code {
                    Some(code) => self.call.finish(Ended::Status(&code)),
                    None => self.call.finish(Ended::NoStatus),
                }
            }
            Poll::Pending => {}
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Longest gRPC-Web trailer payload buffered; the status line comes first, so a larger trailer
/// block (a long message) only loses its tail.
const MAX_WEB_TRAILER_BYTES: usize = 4096;

/// Walks the length-prefixed frames of a gRPC body, however the transport cuts it into chunks.
/// A frame is `flag: u8 | length: u32 big endian | payload`. It counts the completed messages
/// and, for a binary gRPC-Web body, reads the status from the trailer frame (flag bit 0x80,
/// payload `grpc-status: N\r\n...`). Only a trailer payload is buffered.
///
/// One scanner serves the message counters and the gRPC-Web status so a body is walked once.
#[derive(Default)]
struct FrameScan {
    head: [u8; 5],
    head_len: usize,
    left: usize,
    in_frame: bool,
    is_trailer: bool,
    payload: Vec<u8>,
    status: Option<String>,
}

impl FrameScan {
    /// Consumes the next chunk and returns how many messages (not trailer frames) it completed.
    fn feed(&mut self, mut bytes: &[u8]) -> u64 {
        let mut messages = 0;
        while !bytes.is_empty() {
            if !self.in_frame {
                let take = (5 - self.head_len).min(bytes.len());
                self.head[self.head_len..self.head_len + take].copy_from_slice(&bytes[..take]);
                self.head_len += take;
                bytes = &bytes[take..];
                if self.head_len < 5 {
                    return messages;
                }
                self.head_len = 0;
                self.in_frame = true;
                self.is_trailer = self.head[0] & 0x80 != 0;
                let length = [self.head[1], self.head[2], self.head[3], self.head[4]];
                self.left = u32::from_be_bytes(length) as usize;
                self.payload.clear();
            } else {
                let take = self.left.min(bytes.len());
                if self.is_trailer {
                    let room = MAX_WEB_TRAILER_BYTES.saturating_sub(self.payload.len());
                    self.payload.extend_from_slice(&bytes[..take.min(room)]);
                }
                self.left -= take;
                bytes = &bytes[take..];
            }
            if self.in_frame && self.left == 0 {
                self.in_frame = false;
                if self.is_trailer {
                    self.read_status();
                } else {
                    messages += 1;
                }
            }
        }
        messages
    }

    fn read_status(&mut self) {
        let text = String::from_utf8_lossy(&self.payload);
        self.status = text.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("grpc-status")
                .then(|| value.trim().to_string())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Method, StatusCode};
    use axum::routing::{get, post};
    use http_body_util::BodyExt;
    use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
    use tower::ServiceExt;

    const OK_METHOD: &str = "/plexspaces.test.v1.TestService/Ok";
    const ERROR_METHOD: &str = "/plexspaces.test.v1.TestService/Fail";
    const BIDI_METHOD: &str = "/plexspaces.test.v1.TestService/Bidi";
    const SERVER_STREAM_METHOD: &str = "/plexspaces.test.v1.TestService/Watch";
    const UNARY_METHOD: &str = "/plexspaces.test.v1.TestService/Unary";
    const HTTP_ROUTE: &str = "/api/v1/plain";
    /// More distinct made-up paths than any label cap would hold.
    const MADE_UP_PATHS: u64 = 600;

    /// A gRPC response that ends with `grpc-status: 0` in its trailers, like a unary success.
    fn with_trailers(code: &'static str) -> Response {
        let mut trailers = HeaderMap::new();
        trailers.insert("grpc-status", code.parse().unwrap());
        let body = http_body_util::Full::new(bytes::Bytes::from_static(b"payload"))
            .with_trailers(async move { Some(Ok::<_, std::convert::Infallible>(trailers)) });
        Response::builder()
            .header(header::CONTENT_TYPE, "application/grpc")
            .body(Body::new(body))
            .unwrap()
    }

    fn app() -> Router {
        let router = Router::new()
            .route(OK_METHOD, post(|| async { with_trailers("0") }))
            .route(
                ERROR_METHOD,
                post(|| async {
                    // Trailers-only: the status is in the headers and the body is empty.
                    Response::builder()
                        .header(header::CONTENT_TYPE, "application/grpc")
                        .header("grpc-status", "5")
                        .body(Body::empty())
                        .unwrap()
                }),
            )
            .route(HTTP_ROUTE, get(|| async { StatusCode::OK }))
            .route(BIDI_METHOD, post(echo_in_chunks))
            .route(SERVER_STREAM_METHOD, post(echo_in_chunks))
            .route(UNARY_METHOD, post(echo_in_chunks))
            .fallback(echo_in_chunks);
        record_grpc_metrics(
            router,
            [
                OK_METHOD,
                ERROR_METHOD,
                BIDI_METHOD,
                SERVER_STREAM_METHOD,
                UNARY_METHOD,
            ]
            .map(String::from),
            [
                StreamingMethod {
                    path: BIDI_METHOD,
                    client: true,
                    server: true,
                },
                StreamingMethod {
                    path: SERVER_STREAM_METHOD,
                    client: false,
                    server: true,
                },
            ],
            false,
        )
    }

    /// Frames `payload` as one gRPC message.
    fn message(payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0];
        bytes.extend((payload.len() as u32).to_be_bytes());
        bytes.extend(payload);
        bytes
    }

    /// Reads the whole request body, then answers with the same bytes cut into `CHUNK` byte
    /// body frames, so the response messages straddle frame boundaries.
    async fn echo_in_chunks(body: Body) -> Response {
        const CHUNK: usize = 3;
        let bytes = body.collect().await.unwrap().to_bytes();
        let chunks: Vec<_> = bytes
            .chunks(CHUNK)
            .map(|chunk| Ok::<_, std::convert::Infallible>(bytes::Bytes::copy_from_slice(chunk)))
            .collect();
        Response::builder()
            .header(header::CONTENT_TYPE, "application/grpc")
            .body(Body::from_stream(futures::stream::iter(chunks)))
            .unwrap()
    }

    fn grpc_request_with(path: &str, body: Vec<u8>) -> Request {
        let mut request = grpc_request(path);
        *request.body_mut() = Body::from(body);
        request
    }

    /// Posts `messages` to `path` as one body and drains the response; returns the
    /// `(received, sent)` counts.
    async fn message_counts(path: &str, messages: &[&[u8]]) -> (u64, u64) {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let body: Vec<u8> = messages.iter().flat_map(|m| message(m)).collect();

        app()
            .oneshot(grpc_request_with(path, body))
            .await
            .unwrap()
            .into_body()
            .collect()
            .await
            .unwrap();

        (
            counter(&snapshotter, "grpc_server_msg_received_total", &[]),
            counter(&snapshotter, "grpc_server_msg_sent_total", &[]),
        )
    }

    #[tokio::test]
    async fn a_bidirectional_stream_counts_the_messages_of_both_directions() {
        // Three messages in one request body; the response cuts them into 3-byte frames, so
        // every message is split across frames and one frame holds the end of one message and
        // the start of the next.
        let (received, sent) = message_counts(BIDI_METHOD, &[b"alpha", b"be", b"gamma!"]).await;
        assert_eq!((received, sent), (3, 3));
    }

    #[tokio::test]
    async fn a_server_stream_counts_only_the_messages_it_sends() {
        let (received, sent) = message_counts(SERVER_STREAM_METHOD, &[b"a", b"b"]).await;
        assert_eq!((received, sent), (0, 2));
    }

    #[tokio::test]
    async fn a_unary_call_counts_no_messages() {
        let (received, sent) = message_counts(UNARY_METHOD, &[b"a", b"b"]).await;
        assert_eq!((received, sent), (0, 0));
    }

    #[tokio::test]
    async fn a_made_up_path_counts_no_messages() {
        let (received, sent) =
            message_counts("/plexspaces.test.v1.TestService/MadeUp", &[b"a", b"b"]).await;
        assert_eq!((received, sent), (0, 0));
    }

    #[tokio::test]
    async fn stream_message_counters_carry_the_bounded_method_labels() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let request = grpc_request_with(BIDI_METHOD, message(b"x"));
        app()
            .oneshot(request)
            .await
            .unwrap()
            .into_body()
            .collect()
            .await
            .unwrap();

        let labels = [("grpc_service", "TestService"), ("grpc_method", "Bidi")];
        assert_eq!(
            counter(&snapshotter, "grpc_server_msg_received_total", &labels),
            1
        );
        assert_eq!(
            counter(&snapshotter, "grpc_server_msg_sent_total", &labels),
            1
        );
    }

    #[tokio::test]
    async fn a_text_grpc_web_stream_is_not_counted() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let mut request = grpc_request_with(BIDI_METHOD, message(b"x"));
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            "application/grpc-web-text".parse().unwrap(),
        );
        app()
            .oneshot(request)
            .await
            .unwrap()
            .into_body()
            .collect()
            .await
            .unwrap();

        assert_eq!(
            counter(&snapshotter, "grpc_server_msg_received_total", &[]),
            0
        );
        assert_eq!(counter(&snapshotter, "grpc_server_msg_sent_total", &[]), 0);
    }

    #[test]
    fn the_frame_scan_counts_messages_however_the_bytes_are_cut() {
        let mut bytes = message(b"one");
        bytes.extend(message(b""));
        bytes.extend(message(b"three"));
        for cut in 0..=bytes.len() {
            let mut scan = FrameScan::default();
            let counted = scan.feed(&bytes[..cut]) + scan.feed(&bytes[cut..]);
            assert_eq!(counted, 3, "cut at {cut}");
        }
        let mut one_by_one = FrameScan::default();
        assert_eq!(bytes.iter().map(|b| one_by_one.feed(&[*b])).sum::<u64>(), 3);
        let mut partial = FrameScan::default();
        assert_eq!(
            partial.feed(&bytes[..bytes.len() - 1]),
            2,
            "an unfinished message is not counted"
        );
    }

    #[test]
    fn the_frame_scan_does_not_count_the_trailer_frame() {
        let trailer = b"grpc-status: 0\r\n";
        let mut bytes = message(b"one");
        bytes.push(0x80);
        bytes.extend((trailer.len() as u32).to_be_bytes());
        bytes.extend(trailer);
        let mut scan = FrameScan::default();
        assert_eq!(scan.feed(&bytes), 1);
        assert_eq!(scan.status.as_deref(), Some("0"));
    }

    fn grpc_request(path: &str) -> Request {
        Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::CONTENT_TYPE, "application/grpc")
            .body(Body::empty())
            .unwrap()
    }

    fn counter(snapshotter: &Snapshotter, name: &str, labels: &[(&str, &str)]) -> u64 {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, _, _, _)| key.key().name() == name)
            .filter(|(key, _, _, _)| {
                labels
                    .iter()
                    .all(|(k, v)| key.key().labels().any(|l| l.key() == *k && l.value() == *v))
            })
            .map(|(_, _, _, value)| match value {
                DebugValue::Counter(n) => n,
                _ => 0,
            })
            .sum()
    }

    fn gauge(snapshotter: &Snapshotter, name: &str) -> f64 {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, _, _, _)| key.key().name() == name)
            .map(|(_, _, _, value)| match value {
                DebugValue::Gauge(g) => g.into_inner(),
                _ => 0.0,
            })
            .sum()
    }

    #[tokio::test]
    async fn a_successful_call_is_handled_with_code_zero_once_its_body_ends() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let response = app().oneshot(grpc_request(OK_METHOD)).await.unwrap();
        assert_eq!(
            gauge(&snapshotter, "grpc_server_active_requests"),
            1.0,
            "active until the trailers"
        );
        response.into_body().collect().await.unwrap();

        let labels = [("grpc_service", "TestService"), ("grpc_method", "Ok")];
        assert_eq!(
            counter(&snapshotter, "grpc_server_started_total", &labels),
            1
        );
        assert_eq!(
            counter(
                &snapshotter,
                "grpc_server_handled_total",
                &[labels[0], labels[1], ("grpc_code", "0")]
            ),
            1
        );
        assert_eq!(gauge(&snapshotter, "grpc_server_active_requests"), 0.0);
    }

    #[tokio::test]
    async fn a_trailers_only_error_is_handled_with_the_code_of_its_headers() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        app().oneshot(grpc_request(ERROR_METHOD)).await.unwrap();

        let labels = [("grpc_method", "Fail"), ("grpc_code", "5")];
        assert_eq!(
            counter(&snapshotter, "grpc_server_handled_total", &labels),
            1
        );
        assert_eq!(gauge(&snapshotter, "grpc_server_active_requests"), 0.0);
    }

    #[tokio::test]
    async fn a_call_dropped_before_its_trailers_is_cancelled_and_decrements_the_gauge() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let response = app().oneshot(grpc_request(OK_METHOD)).await.unwrap();
        drop(response);

        let labels = [("grpc_method", "Ok"), ("grpc_code", CANCELLED)];
        assert_eq!(
            counter(&snapshotter, "grpc_server_handled_total", &labels),
            1
        );
        assert_eq!(gauge(&snapshotter, "grpc_server_active_requests"), 0.0);
    }

    #[tokio::test]
    async fn a_complete_body_without_a_status_is_an_error_not_a_cancellation() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let router = record_grpc_metrics(
            Router::new().fallback(|| async {
                // What the framework answers for a path no service handles.
                Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .header(header::CONTENT_TYPE, "application/grpc")
                    .body(Body::empty())
                    .unwrap()
            }),
            [OK_METHOD.to_string()],
            [],
            false,
        );

        router.oneshot(grpc_request(OK_METHOD)).await.unwrap();

        let labels = [("grpc_method", "Ok"), ("grpc_code", UNKNOWN)];
        assert_eq!(
            counter(&snapshotter, "grpc_server_handled_total", &labels),
            1
        );
        assert_eq!(gauge(&snapshotter, "grpc_server_active_requests"), 0.0);
    }

    #[tokio::test]
    async fn http_routes_are_not_recorded() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let request = Request::builder()
            .uri(HTTP_ROUTE)
            .body(Body::empty())
            .unwrap();
        app().oneshot(request).await.unwrap();

        assert_eq!(counter(&snapshotter, "grpc_server_started_total", &[]), 0);
    }

    #[tokio::test]
    async fn a_path_the_node_does_not_serve_cannot_take_a_label_slot() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _guard = metrics::set_default_local_recorder(&recorder);
        let router = record_grpc_metrics(
            Router::new().fallback(|| async { with_trailers("0") }),
            [OK_METHOD.to_string()],
            [],
            false,
        );

        for n in 0..MADE_UP_PATHS {
            let path = format!("/plexspaces.test.v1.TestService/Made{n}");
            router
                .clone()
                .oneshot(grpc_request(&path))
                .await
                .unwrap()
                .into_body()
                .collect()
                .await
                .unwrap();
        }
        router
            .oneshot(grpc_request(OK_METHOD))
            .await
            .unwrap()
            .into_body()
            .collect()
            .await
            .unwrap();

        let unknown = [("grpc_service", "unknown"), ("grpc_method", "unknown")];
        let served = [("grpc_service", "TestService"), ("grpc_method", "Ok")];
        let made_up = MADE_UP_PATHS;
        assert_eq!(
            counter(&snapshotter, "grpc_server_started_total", &unknown),
            made_up
        );
        assert_eq!(
            counter(&snapshotter, "grpc_server_started_total", &served),
            1,
            "the real method keeps its label"
        );
    }

    mod tracing {
        use super::*;
        use crate::node::grpc_tracing::{trace_authenticated_calls, GrpcTracer};
        use axum::response::IntoResponse;
        use opentelemetry::trace::{Status, TraceContextExt};
        use opentelemetry::Context as OtelContext;
        use opentelemetry_sdk::trace::{InMemorySpanExporter, Sampler, SdkTracerProvider};
        use std::sync::Mutex;

        const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        const PUBLIC_METHOD: &str = "/grpc.health.v1.Health/Check";
        const WEB_METHOD: &str = "/plexspaces.test.v1.TestService/Web";

        /// A `grpc-web` body: a data frame, then the trailer frame `status`, cut in two chunks
        /// in the middle of the trailer's 5-byte header.
        fn web_response(content_type: &'static str, status: &str) -> Response {
            let trailer = format!("grpc-status: {status}\r\n");
            let mut bytes = vec![0, 0, 0, 0, 2, b'h', b'i', 0x80];
            bytes.extend((trailer.len() as u32).to_be_bytes());
            bytes.extend(trailer.as_bytes());
            let (first, second) = bytes.split_at(9);
            let chunks = [first.to_vec(), second.to_vec()]
                .map(|chunk| Ok::<_, std::convert::Infallible>(bytes::Bytes::from(chunk)));
            Response::builder()
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from_stream(futures::stream::iter(chunks)))
                .unwrap()
        }

        struct Fixture {
            router: Router,
            exporter: InMemorySpanExporter,
            seen_trace: std::sync::Arc<Mutex<Option<String>>>,
        }

        /// `trace_authenticated_calls` over the handlers, an optional refusal in front of it
        /// (what the auth layer does to a bad token), and the lifecycle layer outside.
        fn fixture(refuse: bool) -> Fixture {
            let exporter = InMemorySpanExporter::default();
            let provider = SdkTracerProvider::builder()
                .with_simple_exporter(exporter.clone())
                .with_sampler(Sampler::AlwaysOn)
                .build();
            let seen_trace: std::sync::Arc<Mutex<Option<String>>> = Default::default();
            let seen = seen_trace.clone();
            let handler = post(move || {
                let seen = seen.clone();
                async move {
                    let id = OtelContext::current()
                        .span()
                        .span_context()
                        .trace_id()
                        .to_string();
                    *seen.lock().unwrap() = Some(id);
                    with_trailers("13")
                }
            });
            let routes = Router::new()
                .route(OK_METHOD, handler)
                .route(PUBLIC_METHOD, post(|| async { with_trailers("0") }))
                .route(
                    WEB_METHOD,
                    post(|| async { web_response("application/grpc-web", "13") }),
                )
                .route(
                    "/plexspaces.test.v1.TestService/WebText",
                    post(|| async { web_response("application/grpc-web-text", "0") }),
                );
            let tracer = std::sync::Arc::new(GrpcTracer::for_tests(provider));
            let mut router = trace_authenticated_calls(routes, tracer, crate::grpc_auth::AccessPolicies::default());
            if refuse {
                router = router.layer(axum::middleware::from_fn(
                    |_: Request, _: axum::middleware::Next| async {
                        StatusCode::UNAUTHORIZED.into_response()
                    },
                ));
            }
            // The fixture's router owns the tracer: dropping the last router shuts the exporter
            // down, so every call goes through a clone.
            let router = record_grpc_metrics(
                router,
                [OK_METHOD, PUBLIC_METHOD, WEB_METHOD].map(String::from),
                [],
                true,
            );
            Fixture {
                router,
                exporter,
                seen_trace,
            }
        }

        #[tokio::test]
        async fn an_authenticated_call_runs_in_its_span_and_ends_it_with_the_trailers() {
            let f = fixture(false);
            let mut request = grpc_request(OK_METHOD);
            request
                .headers_mut()
                .insert("traceparent", TRACEPARENT.parse().unwrap());
            let response = f.router.clone().oneshot(request).await.unwrap();
            // The span is still open: the call ends with its trailers.
            assert!(f.exporter.get_finished_spans().unwrap().is_empty());
            response.into_body().collect().await.unwrap();

            assert_eq!(
                f.seen_trace.lock().unwrap().as_deref(),
                Some("4bf92f3577b34da6a3ce929d0e0e4736")
            );
            let spans = f.exporter.get_finished_spans().unwrap();
            assert_eq!(spans.len(), 1);
            assert_eq!(spans[0].name, "TestService/Ok");
            assert!(
                matches!(spans[0].status, Status::Error { .. }),
                "INTERNAL (13)"
            );
        }

        #[tokio::test]
        async fn a_call_dropped_before_its_trailers_still_ends_its_span() {
            let f = fixture(false);
            let response = f
                .router
                .clone()
                .oneshot(grpc_request(OK_METHOD))
                .await
                .unwrap();
            drop(response);
            assert_eq!(f.exporter.get_finished_spans().unwrap().len(), 1);
        }

        #[tokio::test]
        async fn a_refused_call_is_not_traced_whatever_trace_context_it_carries() {
            let f = fixture(true);
            let mut request = grpc_request(OK_METHOD);
            request
                .headers_mut()
                .insert("traceparent", TRACEPARENT.parse().unwrap());
            f.router
                .clone()
                .oneshot(request)
                .await
                .unwrap()
                .into_body()
                .collect()
                .await
                .unwrap();
            assert!(f.exporter.get_finished_spans().unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_public_call_is_not_traced() {
            let f = fixture(false);
            let mut request = grpc_request(PUBLIC_METHOD);
            request
                .headers_mut()
                .insert("traceparent", TRACEPARENT.parse().unwrap());
            f.router
                .clone()
                .oneshot(request)
                .await
                .unwrap()
                .into_body()
                .collect()
                .await
                .unwrap();
            assert!(f.exporter.get_finished_spans().unwrap().is_empty());
        }

        fn web_request(path: &str, content_type: &'static str) -> Request {
            let mut request = grpc_request(path);
            request
                .headers_mut()
                .insert(header::CONTENT_TYPE, content_type.parse().unwrap());
            request
        }

        #[tokio::test]
        async fn a_binary_grpc_web_status_is_read_from_the_trailer_frame() {
            let f = fixture(false);
            let request = web_request(WEB_METHOD, "application/grpc-web");
            f.router
                .clone()
                .oneshot(request)
                .await
                .unwrap()
                .into_body()
                .collect()
                .await
                .unwrap();
            let spans = f.exporter.get_finished_spans().unwrap();
            assert_eq!(spans.len(), 1);
            assert!(
                matches!(spans[0].status, Status::Error { .. }),
                "INTERNAL (13) was read"
            );
        }

        #[tokio::test]
        async fn a_text_grpc_web_call_without_a_readable_status_is_not_an_error_span() {
            let f = fixture(false);
            let request = web_request(
                "/plexspaces.test.v1.TestService/WebText",
                "application/grpc-web-text",
            );
            f.router
                .clone()
                .oneshot(request)
                .await
                .unwrap()
                .into_body()
                .collect()
                .await
                .unwrap();
            let spans = f.exporter.get_finished_spans().unwrap();
            assert_eq!(spans.len(), 1);
            assert_eq!(spans[0].status, Status::Unset);
        }
    }

    #[test]
    fn the_web_trailer_scan_reads_a_status_across_chunk_boundaries() {
        let trailer = b"grpc-message: x\r\ngrpc-status: 14\r\n";
        let mut bytes = vec![0, 0, 0, 0, 3, 1, 2, 3, 0x80];
        bytes.extend((trailer.len() as u32).to_be_bytes());
        bytes.extend(trailer);
        for cut in 0..bytes.len() {
            let mut scan = FrameScan::default();
            scan.feed(&bytes[..cut]);
            scan.feed(&bytes[cut..]);
            assert_eq!(scan.status.as_deref(), Some("14"), "cut at {cut}");
        }
        let mut data_only = FrameScan::default();
        data_only.feed(&bytes[..8]);
        assert_eq!(data_only.status, None);
    }
}
