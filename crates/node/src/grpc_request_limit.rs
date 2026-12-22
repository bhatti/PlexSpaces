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

//! Request size caps applied to a gRPC body before the caller is admitted.
//!
//! The auth layer bounds what an unauthenticated caller can make the node buffer. The bound
//! is per gRPC message, not per call: a client-streaming or bidirectional RPC may send any
//! number of messages, each within the method's `max_request_bytes`.
//!
//! ## Design
//! * Native gRPC: a gRPC message is a 5-byte header (compressed flag, 4-byte big-endian
//!   length) and a payload. [`limit_each_message`] reads the header and refuses a message
//!   declaring more than the limit before any of its payload is pulled from the connection.
//!   The stream itself is unbounded.
//! * gRPC-Web has no client streaming, so a request is one message: the whole body is capped
//!   ([`limit_whole_body`]); the base64 text flavour at the encoded size of the limit.
//! * A body error that is not the limit (client reset, protocol error) keeps its own status
//!   and is never reported as "request too large".
//!
//! Rejected: exempting streaming methods from the cap. Nothing would then bound what an
//! unauthenticated caller buffers before admission.

use axum::body::Body;
use futures::StreamExt as _;
use http_body_util::{BodyExt as _, LengthLimitError, Limited};
use tonic::Status;

/// Bytes of the gRPC message header: compressed flag and big-endian payload length.
const FRAME_HEADER_LEN: usize = 5;

/// The one text a refused message carries; no detail about the limit or the sender.
const TOO_LARGE: &str = "request too large";

/// The one text of a body that failed for a reason other than the limit and has no status.
const UNREADABLE: &str = "request body could not be read";

/// The size of `limit` bytes as gRPC-Web text (base64, with padding and a little slack).
pub(crate) fn web_text_limit(limit: usize) -> usize {
    limit.saturating_mul(4).div_ceil(3).saturating_add(4)
}

/// Where the reader is inside the length-prefixed message framing.
struct FrameReader {
    limit: usize,
    header: [u8; FRAME_HEADER_LEN],
    header_len: usize,
    payload_left: usize,
}

/// A message header declared more than the limit.
struct FrameTooLarge;

impl FrameReader {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            header: [0; FRAME_HEADER_LEN],
            header_len: 0,
            payload_left: 0,
        }
    }

    /// Accounts for the next `chunk` of the body, wherever it cuts the framing. Refuses at the
    /// header that declares more than the limit.
    fn feed(&mut self, mut chunk: &[u8]) -> Result<(), FrameTooLarge> {
        while !chunk.is_empty() {
            if self.payload_left > 0 {
                let skipped = self.payload_left.min(chunk.len());
                self.payload_left -= skipped;
                chunk = &chunk[skipped..];
                continue;
            }
            let taken = (FRAME_HEADER_LEN - self.header_len).min(chunk.len());
            self.header[self.header_len..self.header_len + taken].copy_from_slice(&chunk[..taken]);
            self.header_len += taken;
            chunk = &chunk[taken..];
            if self.header_len == FRAME_HEADER_LEN {
                self.header_len = 0;
                let [_, a, b, c, d] = self.header;
                let declared =
                    usize::try_from(u32::from_be_bytes([a, b, c, d])).unwrap_or(usize::MAX);
                if declared > self.limit {
                    return Err(FrameTooLarge);
                }
                self.payload_left = declared;
            }
        }
        Ok(())
    }
}

/// The status of a body error that is not the size limit: its own when it carries one (a
/// client reset, a protocol error), a fixed text otherwise.
fn unreadable(error: Box<dyn std::error::Error + Send + Sync>) -> Status {
    Status::try_from_error(error).unwrap_or_else(|_| Status::internal(UNREADABLE))
}

/// Ends the body with RESOURCE_EXHAUSTED at the first message header that declares more than
/// `limit` bytes, without reading that message's payload.
pub(crate) fn limit_each_message(body: Body, limit: usize) -> Body {
    let state = Some((body.into_data_stream(), FrameReader::new(limit)));
    Body::from_stream(futures::stream::unfold(state, |state| async move {
        let (mut stream, mut reader) = state?;
        match stream.next().await? {
            Ok(chunk) => match reader.feed(&chunk) {
                Ok(()) => Some((Ok(chunk), Some((stream, reader)))),
                Err(FrameTooLarge) => Some((Err(Status::resource_exhausted(TOO_LARGE)), None)),
            },
            Err(error) => Some((Err(unreadable(error.into())), None)),
        }
    }))
}

/// Ends the body with RESOURCE_EXHAUSTED once more than `limit` bytes were read.
pub(crate) fn limit_whole_body(body: Body, limit: usize) -> Body {
    let limited = Limited::new(body, limit).map_err(|error| {
        if error.is::<LengthLimitError>() {
            Status::resource_exhausted(TOO_LARGE)
        } else {
            unreadable(error)
        }
    });
    Body::new(limited)
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Bytes read from `body`, or the gRPC status it ended with (found under however many
    /// body wrappers the error went through).
    pub(crate) async fn read_body(body: Body) -> Result<usize, Status> {
        let mut stream = body.into_data_stream();
        let mut total = 0;
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => total += chunk.len(),
                Err(error) => {
                    let mut inner = error.into_inner();
                    loop {
                        match inner.downcast::<axum::Error>() {
                            Ok(wrapper) => inner = wrapper.into_inner(),
                            Err(other) => {
                                let status = other.downcast::<Status>();
                                return Err(*status.expect("the body ends with a status"));
                            }
                        }
                    }
                }
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// A gRPC message: uncompressed flag, big-endian length, `len` payload bytes.
    fn frame(declared: usize, payload: usize) -> Vec<u8> {
        let mut bytes = vec![0u8];
        bytes.extend_from_slice(&u32::try_from(declared).unwrap().to_be_bytes());
        bytes.resize(FRAME_HEADER_LEN + payload, 7);
        bytes
    }

    /// A body delivering `chunks` one by one, counting how many were pulled.
    fn chunked(chunks: Vec<Vec<u8>>, pulled: &Arc<AtomicUsize>) -> Body {
        let pulled = pulled.clone();
        Body::from_stream(futures::stream::iter(chunks).map(move |chunk| {
            pulled.fetch_add(1, Ordering::SeqCst);
            Ok::<_, std::io::Error>(chunk)
        }))
    }

    use super::test_support::read_body as read;

    fn counter() -> Arc<AtomicUsize> {
        Arc::new(AtomicUsize::new(0))
    }

    #[tokio::test]
    async fn many_small_messages_totalling_more_than_the_limit_pass() {
        let chunks: Vec<_> = (0..10).map(|_| frame(40, 40)).collect();
        let total = 10 * (FRAME_HEADER_LEN + 40);
        let body = limit_each_message(chunked(chunks, &counter()), 100);
        assert_eq!(read(body).await.unwrap(), total);
    }

    #[tokio::test]
    async fn a_message_of_exactly_the_limit_passes_and_one_byte_more_is_refused() {
        let at = limit_each_message(chunked(vec![frame(100, 100)], &counter()), 100);
        assert_eq!(read(at).await.unwrap(), FRAME_HEADER_LEN + 100);
        let over = limit_each_message(chunked(vec![frame(101, 101)], &counter()), 100);
        assert_eq!(
            read(over).await.unwrap_err().code(),
            tonic::Code::ResourceExhausted
        );
    }

    #[tokio::test]
    async fn a_message_over_the_limit_is_refused_at_its_header_before_its_payload_is_read() {
        let pulled = counter();
        let header_only = frame(101, 0);
        let payload = vec![7u8; 101];
        let body = limit_each_message(chunked(vec![header_only, payload], &pulled), 100);
        assert_eq!(
            read(body).await.unwrap_err().code(),
            tonic::Code::ResourceExhausted
        );
        assert_eq!(
            pulled.load(Ordering::SeqCst),
            1,
            "the payload chunk was never pulled"
        );
    }

    #[tokio::test]
    async fn a_header_split_across_chunks_is_still_judged() {
        let whole = frame(101, 101);
        for cut in 1..FRAME_HEADER_LEN {
            let chunks = vec![whole[..cut].to_vec(), whole[cut..].to_vec()];
            let body = limit_each_message(chunked(chunks, &counter()), 100);
            let code = read(body).await.unwrap_err().code();
            assert_eq!(code, tonic::Code::ResourceExhausted, "cut at {cut}");
        }
        // One byte at a time, a message at the limit followed by a second one.
        let mut bytes = frame(100, 100);
        bytes.extend(frame(100, 100));
        let singles: Vec<_> = bytes.iter().map(|byte| vec![*byte]).collect();
        let body = limit_each_message(chunked(singles, &counter()), 100);
        assert_eq!(read(body).await.unwrap(), bytes.len());
    }

    #[tokio::test]
    async fn an_empty_message_does_not_hide_the_next_header() {
        let mut bytes = frame(0, 0);
        bytes.extend(frame(101, 101));
        let body = limit_each_message(chunked(vec![bytes], &counter()), 100);
        assert_eq!(
            read(body).await.unwrap_err().code(),
            tonic::Code::ResourceExhausted
        );
    }

    #[tokio::test]
    async fn a_body_error_that_is_not_the_limit_keeps_its_own_kind() {
        let reset =
            |error: Result<Vec<u8>, Status>| Body::from_stream(futures::stream::iter(vec![error]));
        let own = limit_each_message(reset(Err(Status::unavailable("peer gone"))), 100);
        assert_eq!(
            read(own).await.unwrap_err().code(),
            tonic::Code::Unavailable
        );

        let io = Body::from_stream(futures::stream::iter(vec![Err::<Vec<u8>, _>(
            std::io::Error::other("reset"),
        )]));
        let status = read(limit_each_message(io, 100)).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(status.message(), UNREADABLE);
    }

    #[tokio::test]
    async fn the_whole_body_cap_refuses_one_byte_over_and_keeps_other_errors() {
        let at = limit_whole_body(Body::from(vec![0u8; 100]), 100);
        assert_eq!(read(at).await.unwrap(), 100);
        let over = limit_whole_body(Body::from(vec![0u8; 101]), 100);
        assert_eq!(
            read(over).await.unwrap_err().code(),
            tonic::Code::ResourceExhausted
        );

        let failing = Body::from_stream(futures::stream::iter(vec![Err::<Vec<u8>, _>(
            Status::cancelled("client reset"),
        )]));
        let cancelled = read(limit_whole_body(failing, 100)).await.unwrap_err();
        assert_eq!(cancelled.code(), tonic::Code::Cancelled);
        let io = Body::from_stream(futures::stream::iter(vec![Err::<Vec<u8>, _>(
            std::io::Error::other("reset"),
        )]));
        let internal = read(limit_whole_body(io, 100)).await.unwrap_err();
        assert_eq!(internal.code(), tonic::Code::Internal);
    }

    #[test]
    fn the_text_limit_is_the_encoded_size_of_the_limit_plus_slack() {
        assert_eq!(web_text_limit(3), 8);
        assert_eq!(web_text_limit(100), 138);
        for len in 0..200usize {
            let encoded = len.div_ceil(3) * 4;
            assert!(web_text_limit(len) >= encoded, "{len}");
        }
    }
}
