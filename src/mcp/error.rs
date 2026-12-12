//! The two ways a call goes wrong: a protocol error, which the client's
//! request earned, and a tool failure, which the model can act on
//! (`docs/mcp.md`, "Errors").

use serde_json::{json, Value};

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const UNSUPPORTED_VERSION: i64 = -32022;

#[derive(Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    pub fn unsupported_version(requested: &str) -> Self {
        RpcError {
            data: Some(json!({
                "supported": [super::protocol::LATEST],
                "requested": requested,
            })),
            ..Self::new(
                UNSUPPORTED_VERSION,
                format!(
                    "protocol version {requested} is not supported; use {}",
                    super::protocol::LATEST
                ),
            )
        }
    }

    pub fn to_json(&self) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
    }
}

#[derive(Debug)]
pub enum ToolError {
    /// The request itself is wrong: a JSON-RPC error.
    Rpc(RpcError),
    /// The request was fine and the work failed: `isError`, with the text.
    Failed(String),
}

impl ToolError {
    pub fn failed(text: impl Into<String>) -> Self {
        ToolError::Failed(text.into())
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        ToolError::Rpc(RpcError::invalid_params(message))
    }
}

impl From<RpcError> for ToolError {
    fn from(error: RpcError) -> Self {
        ToolError::Rpc(error)
    }
}
