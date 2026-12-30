//! json-rpc 2.0 wire types for the `sa` protocol.

use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::error::RpcError;

/// protocol version carried by every `hello`. bumped on any breaking change.
pub const PROTOCOL_VERSION: u32 = 1;

/// version reported by `ping` and `hello`.
pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

/// the mandatory `"jsonrpc": "2.0"` member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct JsonRpc;

impl Serialize for JsonRpc {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str("2.0")
    }
}

impl<'de> Deserialize<'de> for JsonRpc {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(input)?;
        if raw == "2.0" {
            Ok(Self)
        } else {
            Err(de::Error::custom(format!(
                "expected jsonrpc \"2.0\", got {raw:?}"
            )))
        }
    }
}

/// a request identifier. absent on notifications.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum Id {
    /// a numeric request id.
    Number(i64),
    /// a string request id.
    String(String),
}

/// one json-rpc request or notification.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Request {
    /// always `"2.0"`.
    pub jsonrpc: JsonRpc,
    /// absent on a notification.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Id>,
    /// the method name.
    pub method: String,
    /// the method's params, omitted when there are none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl Request {
    /// a request with an id, so the daemon answers.
    #[must_use]
    pub fn new(id: Id, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JsonRpc,
            id: Some(id),
            method: method.into(),
            params,
        }
    }

    /// whether the request omits an id and is therefore a notification.
    #[must_use]
    pub const fn is_notification(&self) -> bool {
        self.id.is_none()
    }
}

/// one json-rpc response: a result or an error, never both.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Response {
    /// always `"2.0"`.
    pub jsonrpc: JsonRpc,
    /// the id of the request answered, absent for a parse error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Id>,
    /// the result, omitted when the response is an error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// the error, omitted when the response is a result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl Response {
    /// a successful response carrying `result`.
    #[must_use]
    pub const fn ok(id: Option<Id>, result: Value) -> Self {
        Self {
            jsonrpc: JsonRpc,
            id,
            result: Some(result),
            error: None,
        }
    }

    /// an error response carrying `error`.
    #[must_use]
    pub const fn err(id: Option<Id>, error: RpcError) -> Self {
        Self {
            jsonrpc: JsonRpc,
            id,
            result: None,
            error: Some(error),
        }
    }

    /// the successful result, or the carried error.
    ///
    /// # Errors
    ///
    /// Returns the carried [`RpcError`] when the response is an error, and an internal
    /// error when it carried neither a result nor an error.
    pub fn into_result(self) -> Result<Value, RpcError> {
        match (self.result, self.error) {
            (_, Some(error)) => Err(error),
            (Some(result), None) => Ok(result),
            (None, None) => Err(RpcError::new(
                crate::error::code::INTERNAL_ERROR,
                "response carried neither result nor error",
            )),
        }
    }
}

/// parameters of the mandatory first message on every connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HelloParams {
    /// the protocol version the client speaks.
    pub protocol: u32,
    /// the client's name, e.g. `sa` or `sa-tui`.
    pub client: String,
    /// the client's own version string.
    pub client_version: String,
}

impl HelloParams {
    /// the parameters a client sends to open a connection.
    #[must_use]
    pub fn new(
        protocol: u32,
        client: impl Into<String>,
        client_version: impl Into<String>,
    ) -> Self {
        Self {
            protocol,
            client: client.into(),
            client_version: client_version.into(),
        }
    }
}

/// the daemon's answer to `hello`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HelloResult {
    /// the protocol version the daemon speaks.
    pub protocol: u32,
    /// the daemon's package version.
    pub version: String,
    /// the commit the daemon was built from.
    #[serde(default)]
    pub build_rev: String,
    /// identifies this daemon process, so a window can refuse to attach to one daemon twice.
    #[serde(default)]
    pub instance_id: String,
}

impl HelloResult {
    /// the daemon's answer to a client's `hello`.
    #[must_use]
    pub fn new(
        protocol: u32,
        version: impl Into<String>,
        build_rev: impl Into<String>,
        instance_id: impl Into<String>,
    ) -> Self {
        Self {
            protocol,
            version: version.into(),
            build_rev: build_rev.into(),
            instance_id: instance_id.into(),
        }
    }
}

/// `ping` result. `uptime_seconds` is monotonic daemon uptime, not wall clock.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PingResult {
    /// the daemon's package version.
    pub version: String,
    /// monotonic uptime in seconds.
    pub uptime_seconds: u64,
    /// how many sessions the daemon holds.
    pub sessions: u64,
    /// the commit the daemon was built from.
    #[serde(default)]
    pub build_rev: String,
}

impl PingResult {
    /// the daemon's answer to `ping`.
    #[must_use]
    pub fn new(
        version: impl Into<String>,
        uptime_seconds: u64,
        sessions: u64,
        build_rev: impl Into<String>,
    ) -> Self {
        Self {
            version: version.into(),
            uptime_seconds,
            sessions,
            build_rev: build_rev.into(),
        }
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trips_a_request() {
        let req = Request::new(Id::Number(7), "ping", Some(json!({"nested": [1, 2, 3]})));
        let line = serde_json::to_string(&req).expect("serialise");
        let back: Request = serde_json::from_str(&line).expect("deserialise");
        assert_eq!(back.method, "ping");
        assert_eq!(back.id, Some(Id::Number(7)));
        assert!(!back.is_notification());
    }

    #[test]
    fn a_request_without_an_id_is_a_notification() {
        let req: Request = serde_json::from_str(r#"{"jsonrpc":"2.0","method":"events.subscribe"}"#)
            .expect("deserialise");
        assert!(req.is_notification());
    }

    #[test]
    fn rejects_a_wrong_jsonrpc_member() {
        let err = serde_json::from_str::<Request>(r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#)
            .expect_err("must reject");
        assert!(err.to_string().contains("2.0"), "{err}");
    }

    #[test]
    fn rejects_a_missing_jsonrpc_member() {
        assert!(serde_json::from_str::<Request>(r#"{"id":1,"method":"ping"}"#).is_err());
    }

    #[test]
    fn an_error_response_yields_the_error() {
        let resp = Response::err(
            Some(Id::String("a".into())),
            RpcError::new(crate::error::code::VERSION_MISMATCH, "nope"),
        );
        let line = serde_json::to_string(&resp).expect("serialise");
        assert!(!line.contains("result"), "result must be omitted: {line}");
        let back: Response = serde_json::from_str(&line).expect("deserialise");
        let err = back.into_result().expect_err("must be an error");
        assert_eq!(err.code, crate::error::code::VERSION_MISMATCH);
    }

    #[test]
    fn an_ok_response_yields_the_result() {
        let resp = Response::ok(Some(Id::Number(1)), json!({"ok": true}));
        let back: Response =
            serde_json::from_str(&serde_json::to_string(&resp).expect("serialise"))
                .expect("deserialise");
        assert_eq!(back.into_result().expect("result"), json!({"ok": true}));
    }
}
