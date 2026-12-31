//! MessagePack framing helpers (DESIGN §6.1).
//!
//! Thin wrappers over `rmp-serde`. Structs encode positionally (compact) and
//! enums as a single-key map, so the wire stays small without a hand-rolled
//! MessagePack-RPC array layer. The transport owns message *framing* (length
//! prefix / socket boundaries); this module only turns one message into bytes
//! and back.

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Failure to encode or decode a protocol message.
#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("failed to encode protocol message: {0}")]
    Encode(#[from] rmp_serde::encode::Error),
    #[error("failed to decode protocol message: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
}

/// Encode a message to a MessagePack byte buffer.
pub fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, CodecError> {
    Ok(rmp_serde::to_vec(message)?)
}

/// Decode a message from a MessagePack byte buffer.
pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, CodecError> {
    Ok(rmp_serde::from_slice(bytes)?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::ids::{RequestId, ViewId};
    use crate::input::{KeyCode, KeyEvent, Modifiers};
    use crate::message::{
        ClientNotification, ClientRequest, FromClient, FromServer, HelloResult, ProtocolError,
        ServerResponse,
    };
    use crate::render::{
        CursorMarker, LineHint, LineUpdate, Place, StyleId, StyledSpan, ViewDelta,
    };
    use crate::version::{PROTOCOL_VERSION, ProtocolVersion};

    use super::*;

    fn round_trip<T>(value: &T) -> T
    where
        T: Serialize + DeserializeOwned,
    {
        let bytes = encode(value).unwrap();
        decode(&bytes).unwrap()
    }

    #[test]
    fn hello_request_round_trips() {
        let msg = FromClient::Request {
            id: RequestId(1),
            request: ClientRequest::Hello {
                client_name: "debug-client".to_owned(),
                version: PROTOCOL_VERSION,
            },
        };
        assert_eq!(round_trip(&msg), msg);
    }

    #[test]
    fn key_notification_round_trips() {
        let msg = FromClient::Notification(ClientNotification::Key(KeyEvent::new(
            KeyCode::Char('x'),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        )));
        assert_eq!(round_trip(&msg), msg);
    }

    #[test]
    fn view_delta_round_trips() {
        let msg =
            FromServer::Notification(crate::message::ServerNotification::ViewDelta(ViewDelta {
                view: ViewId(7),
                version: 42,
                place: Place {
                    top_line: 3,
                    placement: 1,
                    following: true,
                    report: 2,
                    lines: 9,
                },
                truncate: Some(3),
                lines: vec![LineUpdate {
                    line: 0,
                    spans: vec![StyledSpan {
                        text: "hello".to_owned(),
                        style: StyleId(0),
                    }],
                    hints: vec![LineHint::Fill(StyleId(4))],
                }],
                cursors: vec![CursorMarker {
                    line: 0,
                    column: 5,
                    primary: true,
                }],
            }));
        assert_eq!(round_trip(&msg), msg);
    }

    #[test]
    fn response_ok_round_trips() {
        let msg = FromServer::Response {
            id: RequestId(1),
            result: Ok(ServerResponse::Hello(HelloResult {
                server_name: "iota".to_owned(),
                version: PROTOCOL_VERSION,
            })),
        };
        assert_eq!(round_trip(&msg), msg);
    }

    #[test]
    fn response_err_round_trips() {
        let msg = FromServer::Response {
            id: RequestId(2),
            result: Err(ProtocolError::IncompatibleVersion {
                server: PROTOCOL_VERSION,
                client: ProtocolVersion::new(1, 0),
            }),
        };
        assert_eq!(round_trip(&msg), msg);
    }

    #[test]
    fn decode_rejects_garbage() {
        let err = decode::<FromClient>(&[0xc1, 0xff, 0x00]);
        assert!(matches!(err, Err(CodecError::Decode(_))));
    }
}
