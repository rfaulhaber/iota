//! The JSON-RPC 2.0 message model for the language-server wire (L-1).
//!
//! Params and results stay [`serde_json::Value`] at this layer. Typed
//! interpretation belongs to the feature shims, which know which method
//! they asked for. Parsing is deliberately lenient about a *response's*
//! internals: a response we can classify but not fully read still
//! resolves its pending request (as an error), because the alternative
//! is a parked command that hangs forever on a server bug.

use serde_json::{Map, Value, json};
use thiserror::Error;

/// A request id. iota mints integers ([`crate::ServerInstance`] owns the
/// counter); servers may use strings for their own requests, so both
/// kinds survive a round trip.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RequestId {
    Number(i64),
    String(String),
}

impl RequestId {
    pub fn to_json(&self) -> Value {
        match self {
            RequestId::Number(n) => json!(n),
            RequestId::String(s) => json!(s),
        }
    }

    fn from_json(value: &Value) -> Result<RequestId, MessageError> {
        match value {
            Value::Number(n) => n.as_i64().map(RequestId::Number).ok_or(MessageError::BadId),
            Value::String(s) => Ok(RequestId::String(s.clone())),
            _ => Err(MessageError::BadId),
        }
    }
}

/// The `error` member of a failed response.
#[derive(Debug, Clone, PartialEq)]
pub struct ResponseError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

/// JSON-RPC's InternalError code, reused for locally synthesized
/// failures (a response whose body was unreadable).
pub const INTERNAL_ERROR: i64 = -32603;

/// JSON-RPC's MethodNotFound code: how a server's request is declined.
pub const METHOD_NOT_FOUND: i64 = -32601;

/// An inbound payload that cannot be mapped onto [`Message`] at all.
/// The reader loop logs and drops these; framing is unaffected.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum MessageError {
    #[error("JSON-RPC payload is not an object")]
    NotAnObject,
    #[error("id is neither an integer nor a string")]
    BadId,
    #[error("method is not a string")]
    BadMethod,
    #[error("message has neither method nor id")]
    Unclassifiable,
}

/// One JSON-RPC message, either direction.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request {
        id: RequestId,
        method: String,
        params: Value,
    },
    Response {
        id: RequestId,
        result: Result<Value, ResponseError>,
    },
    Notification {
        method: String,
        params: Value,
    },
}

impl Message {
    /// Serialize for the wire. Null params are omitted rather than sent,
    /// matching the spec's optional `params` member.
    pub fn into_json(self) -> Value {
        let mut obj = Map::new();
        obj.insert("jsonrpc".into(), json!("2.0"));
        match self {
            Message::Request { id, method, params } => {
                obj.insert("id".into(), id.to_json());
                obj.insert("method".into(), json!(method));
                if !params.is_null() {
                    obj.insert("params".into(), params);
                }
            }
            Message::Notification { method, params } => {
                obj.insert("method".into(), json!(method));
                if !params.is_null() {
                    obj.insert("params".into(), params);
                }
            }
            Message::Response { id, result } => {
                obj.insert("id".into(), id.to_json());
                match result {
                    Ok(value) => {
                        obj.insert("result".into(), value);
                    }
                    Err(err) => {
                        let mut error = Map::new();
                        error.insert("code".into(), json!(err.code));
                        error.insert("message".into(), json!(err.message));
                        if let Some(data) = err.data {
                            error.insert("data".into(), data);
                        }
                        obj.insert("error".into(), Value::Object(error));
                    }
                }
            }
        }
        Value::Object(obj)
    }

    /// Classify an inbound payload. `method` present means request (with
    /// id) or notification (without); otherwise an id means a response.
    pub fn from_json(value: Value) -> Result<Message, MessageError> {
        let Value::Object(mut obj) = value else {
            return Err(MessageError::NotAnObject);
        };
        let id = obj.remove("id");
        match obj.remove("method") {
            Some(Value::String(method)) => {
                let params = obj.remove("params").unwrap_or(Value::Null);
                match id {
                    Some(id) => Ok(Message::Request {
                        id: RequestId::from_json(&id)?,
                        method,
                        params,
                    }),
                    None => Ok(Message::Notification { method, params }),
                }
            }
            Some(_) => Err(MessageError::BadMethod),
            None => match id {
                Some(id) => Ok(Message::Response {
                    id: RequestId::from_json(&id)?,
                    result: response_result(obj),
                }),
                None => Err(MessageError::Unclassifiable),
            },
        }
    }
}

/// Read a response body leniently: a malformed `error` member gets
/// default code/message, and a body with neither `result` nor `error`
/// becomes a synthesized error. Either way the pending request resolves
/// instead of hanging.
fn response_result(mut obj: Map<String, Value>) -> Result<Value, ResponseError> {
    if let Some(error) = obj.remove("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or(INTERNAL_ERROR);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("malformed error object")
            .to_string();
        let data = error.get("data").cloned();
        return Err(ResponseError {
            code,
            message,
            data,
        });
    }
    match obj.remove("result") {
        Some(value) => Ok(value),
        None => Err(ResponseError {
            code: INTERNAL_ERROR,
            message: "response carried neither result nor error".to_string(),
            data: None,
        }),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trips() {
        let msg = Message::Request {
            id: RequestId::Number(7),
            method: "textDocument/hover".into(),
            params: json!({"position": {"line": 1, "character": 2}}),
        };
        let wire = msg.clone().into_json();
        assert_eq!(wire["jsonrpc"], "2.0");
        assert_eq!(Message::from_json(wire).unwrap(), msg);
    }

    #[test]
    fn notification_without_params_omits_the_member() {
        let wire = Message::Notification {
            method: "exit".into(),
            params: Value::Null,
        }
        .into_json();
        assert!(wire.get("params").is_none());
        assert!(wire.get("id").is_none());
        let parsed = Message::from_json(wire).unwrap();
        assert_eq!(
            parsed,
            Message::Notification {
                method: "exit".into(),
                params: Value::Null,
            }
        );
    }

    #[test]
    fn string_ids_survive() {
        let msg = Message::Response {
            id: RequestId::String("srv-1".into()),
            result: Ok(json!(null)),
        };
        assert_eq!(Message::from_json(msg.clone().into_json()).unwrap(), msg);
    }

    #[test]
    fn error_responses_parse() {
        let parsed = Message::from_json(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "error": {"code": -32601, "message": "method not found"},
        }))
        .unwrap();
        let Message::Response { id, result } = parsed else {
            panic!("expected a response");
        };
        assert_eq!(id, RequestId::Number(3));
        assert_eq!(
            result,
            Err(ResponseError {
                code: -32601,
                message: "method not found".into(),
                data: None,
            })
        );
    }

    #[test]
    fn response_with_neither_result_nor_error_synthesizes_failure() {
        let parsed = Message::from_json(json!({"jsonrpc": "2.0", "id": 4})).unwrap();
        let Message::Response { result, .. } = parsed else {
            panic!("expected a response");
        };
        assert_eq!(result.unwrap_err().code, INTERNAL_ERROR);
    }

    #[test]
    fn junk_is_rejected_with_the_right_classification() {
        assert_eq!(
            Message::from_json(json!([1, 2])),
            Err(MessageError::NotAnObject)
        );
        assert_eq!(
            Message::from_json(json!({"jsonrpc": "2.0"})),
            Err(MessageError::Unclassifiable)
        );
        assert_eq!(
            Message::from_json(json!({"method": 12})),
            Err(MessageError::BadMethod)
        );
        assert_eq!(
            Message::from_json(json!({"id": true})),
            Err(MessageError::BadId)
        );
    }

    #[test]
    fn server_request_with_id_classifies_as_request() {
        let parsed = Message::from_json(json!({
            "jsonrpc": "2.0",
            "id": "cfg-1",
            "method": "workspace/configuration",
            "params": {"items": []},
        }))
        .unwrap();
        assert!(
            matches!(parsed, Message::Request { id: RequestId::String(s), .. } if s == "cfg-1")
        );
    }
}
