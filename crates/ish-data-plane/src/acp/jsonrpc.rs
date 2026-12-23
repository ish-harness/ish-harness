//! JSON-RPC 2.0 framing for ACP (newline-delimited messages).

use crate::events::{UiError, UiErrorCode};
use serde_json::{json, Value};

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;

/// One inbound line, classified.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: Value,
        outcome: Result<Value, RpcError>,
    },
}

/// A JSON-RPC error object.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    /// An ish error: JSON-RPC code of [`UiErrorCode`], `error.data.code` the stable string.
    pub fn from_ui(error: &UiError) -> Self {
        let mut data = json!({"code": error.code.as_str()});
        if !error.details.is_null() {
            data["details"] = error.details.clone();
        }
        Self {
            code: error.code.jsonrpc(),
            message: error.message.clone(),
            data: Some(data),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({"code": self.code, "message": self.message});
        if let Some(data) = &self.data {
            value["data"] = data.clone();
        }
        value
    }

    /// The stable ish code in `error.data.code`, if present.
    pub fn ish_code(&self) -> Option<UiErrorCode> {
        self.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .and_then(UiErrorCode::parse)
    }
}

/// Parse one line. `Err` carries the JSON-RPC error to answer (with `id` null) for a line that is
/// not valid JSON (-32700) or not a JSON-RPC message (-32600).
pub fn parse_line(line: &str) -> Result<Incoming, Box<(Value, RpcError)>> {
    let value: Value = serde_json::from_str(line).map_err(|e| {
        Box::new((
            Value::Null,
            RpcError::new(PARSE_ERROR, format!("parse error: {e}")),
        ))
    })?;
    classify(value)
}

pub fn classify(value: Value) -> Result<Incoming, Box<(Value, RpcError)>> {
    let Some(object) = value.as_object() else {
        return Err(Box::new((
            Value::Null,
            RpcError::new(INVALID_REQUEST, "a JSON-RPC message is a JSON object"),
        )));
    };
    let id = object.get("id").cloned();
    let err_id = id.clone().unwrap_or(Value::Null);
    let invalid =
        |message: &str| Box::new((err_id.clone(), RpcError::new(INVALID_REQUEST, message)));
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(invalid("jsonrpc must be \"2.0\""));
    }
    if let Some(method) = object.get("method") {
        let Some(method) = method.as_str() else {
            return Err(invalid("method must be a string"));
        };
        let params = object.get("params").cloned().unwrap_or(Value::Null);
        return Ok(match id {
            Some(id) if !id.is_null() => Incoming::Request {
                id,
                method: method.to_string(),
                params,
            },
            _ => Incoming::Notification {
                method: method.to_string(),
                params,
            },
        });
    }
    let Some(id) = id else {
        return Err(invalid("a message needs a method or an id"));
    };
    if let Some(error) = object.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or(INTERNAL_ERROR);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return Ok(Incoming::Response {
            id,
            outcome: Err(RpcError {
                code,
                message,
                data: error.get("data").cloned(),
            }),
        });
    }
    match object.get("result") {
        Some(result) => Ok(Incoming::Response {
            id,
            outcome: Ok(result.clone()),
        }),
        None => Err(invalid("a response needs result or error")),
    }
}

pub fn request(id: &Value, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

pub fn result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

pub fn error(id: &Value, error: &RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": error.to_json()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_messages() {
        assert!(matches!(
            parse_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#),
            Ok(Incoming::Request { .. })
        ));
        assert!(matches!(
            parse_line(r#"{"jsonrpc":"2.0","method":"session/cancel","params":{}}"#),
            Ok(Incoming::Notification { .. })
        ));
        assert!(matches!(
            parse_line(r#"{"jsonrpc":"2.0","id":"a","result":{}}"#),
            Ok(Incoming::Response { outcome: Ok(_), .. })
        ));
        let (id, err) = *parse_line("{nope").unwrap_err();
        assert_eq!((id, err.code), (Value::Null, PARSE_ERROR));
        let (_, err) = *parse_line(r#"{"id":1,"method":"x"}"#).unwrap_err();
        assert_eq!(err.code, INVALID_REQUEST);
    }

    #[test]
    fn ish_errors_carry_the_stable_code() {
        let err = RpcError::from_ui(&UiError::session_not_found("s1"));
        assert_eq!(err.code, -32002);
        assert_eq!(err.ish_code(), Some(UiErrorCode::SessionNotFound));
    }
}
