// SPDX-License-Identifier: AGPL-3.0-or-later
//! Frames both ends of a session build the same way.

use plexspaces_proto::actor::v1::AskReplyResponse;
use plexspaces_proto::node::v1::{PingRequest, PingResponse};
use plexspaces_proto::transport::ws::v1::{ws_frame, WsError, WsFrame};
use prost::Message as _;
use tokio::sync::mpsc;

/// The frame answering an ask: the reply, or an unsuccessful reply carrying the error message.
/// Either way it carries the WS-layer `request_id` (an inner layer may have set its own).
pub fn ask_response_frame(request_id: String, result: Result<AskReplyResponse, String>) -> WsFrame {
    let response = match result {
        Ok(mut response) => {
            response.request_id = request_id.clone();
            response
        }
        Err(error_message) => AskReplyResponse {
            request_id: request_id.clone(),
            success: false,
            error_message,
            ..Default::default()
        },
    };
    WsFrame {
        request_id,
        payload: Some(ws_frame::Payload::AskResponse(response)),
    }
}

/// The answer to a `NodePing`: this node is alive. The sequence number is echoed for the
/// prober's correlation; a session end has no membership state to piggyback.
pub fn ping_response_frame(frame_request_id: &str, node_id: &str, ping: &PingRequest) -> WsFrame {
    WsFrame {
        request_id: frame_request_id.to_string(),
        payload: Some(ws_frame::Payload::NodePingResponse(PingResponse {
            request_id: ping.request_id.clone(),
            node_id: node_id.to_string(),
            sequence_number: ping.sequence_number,
            ..Default::default()
        })),
    }
}

/// Sends an error frame. `request_id` echoes the frame that caused it so the peer can correlate
/// it with the request in flight on a multiplexed session.
pub async fn send_error(
    tx: &mpsc::Sender<Vec<u8>>,
    request_id: &str,
    code: u32,
    message: &str,
) -> Result<(), ()> {
    let frame = WsFrame {
        request_id: request_id.to_string(),
        payload: Some(ws_frame::Payload::Error(WsError {
            request_id: request_id.to_string(),
            code,
            message: message.to_string(),
        })),
    };
    tx.send(frame.encode_to_vec()).await.map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_carries_the_ws_request_id_for_replies_and_failures() {
        let reply = AskReplyResponse {
            request_id: "inner-id".into(),
            success: true,
            ..Default::default()
        };
        for (result, success, error_message) in [
            (Ok(reply), true, ""),
            (Err("no such actor".to_string()), false, "no such actor"),
        ] {
            let frame = ask_response_frame("ws-id".into(), result);
            assert_eq!(frame.request_id, "ws-id");
            let Some(ws_frame::Payload::AskResponse(response)) = frame.payload else {
                panic!("expected an ask response payload");
            };
            assert_eq!(response.request_id, "ws-id");
            assert_eq!(response.success, success);
            assert_eq!(response.error_message, error_message);
        }
    }
}
