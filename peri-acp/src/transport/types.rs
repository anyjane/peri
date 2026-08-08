//! Core transport types for ACP JSON-RPC 2.0 communication.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// JSON-RPC request/response identifier.
///
/// Mirrors the ACP spec: can be a string or number.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    String(String),
    Number(i64),
}

impl RequestId {
    /// 宽松 id 解码：字符串/数字原样保留，其余（null/布尔等）统一归为 `Number(0)`。
    /// 与 stdio 解码口径一致（曾出现 WS 解码拒绝 stdio 接受的帧的接线分歧）。
    pub fn from_value(v: &Value) -> RequestId {
        match v {
            Value::String(s) => RequestId::String(s.clone()),
            Value::Number(n) => RequestId::Number(n.as_i64().unwrap_or(0)),
            _ => RequestId::Number(0),
        }
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RequestId::String(s) => write!(f, "{s}"),
            RequestId::Number(n) => write!(f, "{n}"),
        }
    }
}

/// An incoming JSON-RPC 2.0 message from the transport.
///
/// serde 仅供 WebSocket 传输（`peri-tui/src/web/`）直接解析/序列化浏览器帧；
/// mpsc/stdio 传输仍手工编解码，不受影响。帧按字段匹配：带 `id`+`method`
/// 为 Request、仅 `method` 为 Notification、带 `result`/`error` 为 Response。
///
/// 注意 `Result<Value, AcpError>` 的 serde **默认**表示是 `{"Ok":..}`/`{"Err":..}`，
/// 与 JSON-RPC 帧不符，因此本枚举实现手工 `Serialize`/`Deserialize`：
/// 成功帧 `{"id":..,"result":..}`、失败帧 `{"id":..,"error":{code,message}}`。
#[derive(Debug, Clone)]
pub enum IncomingMessage {
    /// A request that expects a response.
    Request {
        id: RequestId,
        method: String,
        params: Value,
    },
    /// A notification that does not expect a response.
    Notification { method: String, params: Value },
    /// A response to a previous request.
    Response {
        id: RequestId,
        result: Result<Value, AcpError>,
    },
}

impl Serialize for IncomingMessage {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        match self {
            Self::Request { id, method, params } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("method", method)?;
                map.serialize_entry("params", params)?;
                map.end()
            }
            Self::Notification { method, params } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("method", method)?;
                map.serialize_entry("params", params)?;
                map.end()
            }
            Self::Response { id, result } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("id", id)?;
                match result {
                    Ok(v) => map.serialize_entry("result", v)?,
                    Err(e) => map.serialize_entry("error", e)?,
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for IncomingMessage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        let value = Value::deserialize(deserializer)?;
        let obj = value
            .as_object()
            .ok_or_else(|| D::Error::custom("ACP message must be a JSON object"))?;

        let id = obj.get("id").cloned().map(|v| RequestId::from_value(&v));

        // 有 method → Request / Notification（params 缺省为 null，与 stdio 解码一致）
        if let Some(method) = obj.get("method").and_then(|m| m.as_str()) {
            let params = obj.get("params").cloned().unwrap_or(Value::Null);
            return match id {
                Some(id) => Ok(Self::Request {
                    id,
                    method: method.to_string(),
                    params,
                }),
                None => Ok(Self::Notification {
                    method: method.to_string(),
                    params,
                }),
            };
        }

        // 无 method → Response：`result` 与 `error` 二选一
        if obj.contains_key("result") || obj.contains_key("error") {
            let id = id.ok_or_else(|| D::Error::custom("Response missing id"))?;
            let result = if let Some(r) = obj.get("result") {
                Ok(r.clone())
            } else {
                let err = serde_json::from_value::<AcpError>(
                    obj.get("error").cloned().unwrap_or(Value::Null),
                )
                .map_err(D::Error::custom)?;
                Err(err)
            };
            return Ok(Self::Response { id, result });
        }

        Err(D::Error::custom("unknown ACP message shape"))
    }
}

/// ACP transport-level error, compatible with JSON-RPC 2.0 error objects.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl AcpError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

impl fmt::Display for AcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ACP error [{}]: {}", self.code, self.message)
    }
}

impl std::error::Error for AcpError {}

#[cfg(test)]
mod tests {
    use super::*;

    /// Response 成功帧 roundtrip：`{"id":..,"result":..}`，不得出现 `{"Ok":..}`。
    #[test]
    fn test_response_ok_roundtrip_产出result帧() {
        let msg = IncomingMessage::Response {
            id: RequestId::Number(7),
            result: Ok(serde_json::json!({ "deleted": true })),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            !json.contains("Ok"),
            "不得序列化为 serde Result 表示: {json}"
        );
        assert_eq!(json, r#"{"id":7,"result":{"deleted":true}}"#);

        let parsed: IncomingMessage = serde_json::from_str(&json).unwrap();
        match parsed {
            IncomingMessage::Response {
                id: RequestId::Number(7),
                result: Ok(v),
            } => assert_eq!(v, serde_json::json!({ "deleted": true })),
            other => panic!("应解析为 Response Ok，实际: {other:?}"),
        }
    }

    /// Response 失败帧 roundtrip：`{"id":..,"error":{code,message}}`。
    #[test]
    fn test_response_err_roundtrip_产出error帧() {
        let msg = IncomingMessage::Response {
            id: RequestId::String("abc".into()),
            result: Err(AcpError::new(-32603, "boom")),
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(
            !json.contains("Err"),
            "不得序列化为 serde Result 表示: {json}"
        );
        assert_eq!(
            json,
            r#"{"id":"abc","error":{"code":-32603,"message":"boom"}}"#
        );

        let parsed: IncomingMessage = serde_json::from_str(&json).unwrap();
        match parsed {
            IncomingMessage::Response {
                id: RequestId::String(ref s),
                result: Err(e),
            } if s == "abc" => {
                assert_eq!(e.code, -32603);
                assert_eq!(e.message, "boom");
            }
            other => panic!("应解析为 Response Err，实际: {other:?}"),
        }
    }

    /// Request 缺省 params 时按 `null` 解码（与 stdio 解码器一致）。
    #[test]
    fn test_request_missing_params_defaults_null() {
        let parsed: IncomingMessage =
            serde_json::from_str(r#"{"id":3,"method":"session/list"}"#).unwrap();
        match parsed {
            IncomingMessage::Request { id, method, params } => {
                assert_eq!(id, RequestId::Number(3));
                assert_eq!(method, "session/list");
                assert_eq!(params, Value::Null);
            }
            other => panic!("应解析为 Request，实际: {other:?}"),
        }
    }

    /// 非对象帧与未知形状应报错，而非静默吞掉。
    #[test]
    fn test_malformed_frames_报错() {
        assert!(serde_json::from_str::<IncomingMessage>("[1,2,3]").is_err());
        assert!(serde_json::from_str::<IncomingMessage>(r#"{"id":1}"#).is_err());
        assert!(serde_json::from_str::<IncomingMessage>(r#"{"error":{}}"#).is_err());
    }
}
