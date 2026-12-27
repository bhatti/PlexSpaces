// SPDX-License-Identifier: AGPL-3.0-or-later
//! Where a received frame goes, the same on both ends of a session.

use plexspaces_proto::actor::v1::AskReplyResponse;
use plexspaces_proto::transport::ws::v1::{ws_frame, WsFrame};

use crate::inbox::{Delivery, Inbox, Request};
use crate::pending_asks::WsPendingAsks;

/// The id a response is filed under: its own, else the frame's.
fn response_id<'a>(own: &'a str, frame: &'a str) -> &'a str {
    if own.is_empty() {
        frame
    } else {
        own
    }
}

/// Routes a `Tell`, `Ask`, `AskResponse` or `Error` frame of the session with `peer`; any other
/// frame is returned for the caller.
///
/// An `AskResponse` resolves the ask sent to `peer`, an `Error` fails the ask it names, and a
/// `Tell` or `Ask` is queued for the handler without waiting (see [`crate::inbox`]). An `Error`
/// that names no pending ask is returned too.
pub fn route_frame(
    frame: WsFrame,
    peer: &str,
    asks: &WsPendingAsks,
    inbox: &Inbox,
) -> Option<WsFrame> {
    match frame.payload {
        Some(ws_frame::Payload::AskResponse(response)) => {
            let id = response_id(&response.request_id, &frame.request_id).to_string();
            asks.resolve(peer, &id, response);
        }
        Some(ws_frame::Payload::Error(error)) => {
            let failure = AskReplyResponse {
                request_id: error.request_id.clone(),
                success: false,
                error_message: format!("server error {}: {}", error.code, error.message),
                ..Default::default()
            };
            // An error that names no ask (a ping, say) belongs to the caller.
            if !asks.resolve(peer, &error.request_id, failure) {
                return Some(WsFrame {
                    payload: Some(ws_frame::Payload::Error(error)),
                    ..frame
                });
            }
        }
        Some(ws_frame::Payload::Tell(tell)) => inbox.offer(Delivery {
            request_id: frame.request_id,
            request: Box::new(Request::Tell(tell)),
        }),
        Some(ws_frame::Payload::Ask(ask)) => inbox.offer(Delivery {
            request_id: response_id(&ask.request_id, &frame.request_id).to_string(),
            request: Box::new(Request::Ask(ask)),
        }),
        _ => return Some(frame),
    }
    None
}
