//! JSON-RPC framing, versions and routing. No state: a request is answered
//! from its own bytes and the run directories (`docs/mcp.md`, "Versions").

use serde_json::{json, Map, Value};

use super::error::{RpcError, ToolError, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR};
use super::{schema, tools};

pub const LATEST: &str = "2026-07-28";

/// Versions an `initialize` from an older host may ask for, newest first.
const LEGACY: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const META_PREFIX: &str = "io.modelcontextprotocol/";
const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";

/// The tool list never changes while the server runs.
const TOOLS_TTL_MS: u64 = 3_600_000;

const INSTRUCTIONS: &str = "xcom runs a command with its compile or batch processes placed \
on paired machines. Start a run with `run`; it returns a run_id at once. Poll `status` with \
that run_id until `status` is `ended`. `events` (with `after`) gives the detail and `output` \
the command's stdout and stderr. At the end read `exit` (the command's own result), `problems` \
and each machine's `state`: a worker that was lost or refused did not help, even when the \
command succeeded. `cancel` only asks; the run has stopped when `status` says `ended`. Use xcom \
for long, independent, CPU-heavy processes, each well over 0.25 s. When `run` fails or a tool says \
this machine cannot run, call `doctor`: it checks this machine and gives a fix for each problem.";

/// Which shape of request and result the caller speaks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
    /// 2026-07-28: `_meta` on every request, `resultType` on every result.
    Current,
    /// Before 2026: no `io.modelcontextprotocol/*` keys in `_meta`.
    Legacy,
}

/// The answer to one line, or nothing for a notification.
pub fn respond(line: &str) -> Option<Value> {
    let message: Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(e) => {
            return Some(failure(
                Value::Null,
                &RpcError::new(PARSE_ERROR, e.to_string()),
            ))
        }
    };
    let Some(object) = message.as_object() else {
        let why = "a message is one JSON object; batches are not supported";
        return Some(failure(Value::Null, &RpcError::new(INVALID_REQUEST, why)));
    };
    let id = object.get("id");
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        let why = "a request has a string `method`";
        return Some(failure(echo(id), &RpcError::new(INVALID_REQUEST, why)));
    };
    let id = id?;
    if !(id.is_string() || id.is_number()) {
        let why = "`id` is a string or a number";
        return Some(failure(Value::Null, &RpcError::new(INVALID_REQUEST, why)));
    }
    Some(match handle(method, object) {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => failure(id.clone(), &error),
    })
}

fn echo(id: Option<&Value>) -> Value {
    match id {
        Some(id) if id.is_string() || id.is_number() => id.clone(),
        _ => Value::Null,
    }
}

pub fn failure(id: Value, error: &RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": error.to_json()})
}

fn handle(method: &str, message: &Map<String, Value>) -> Result<Value, RpcError> {
    let params = match message.get("params") {
        None => Map::new(),
        Some(Value::Object(params)) => params.clone(),
        Some(_) => return Err(RpcError::invalid_params("`params` is an object")),
    };
    match method {
        "server/discover" => discover(&params),
        "initialize" => Ok(initialize(&params)),
        "ping" => ping(&params),
        "tools/list" => tools_list(&params),
        "tools/call" => tools_call(&params),
        other => Err(RpcError::new(
            METHOD_NOT_FOUND,
            format!("xcom mcp has no method `{other}`; it serves server/discover, tools/list and tools/call"),
        )),
    }
}

/// The dialect of a request, and the checks that go with it.
fn dialect(params: &Map<String, Value>) -> Result<Dialect, RpcError> {
    let meta = params.get("_meta").and_then(Value::as_object);
    let Some(meta) = meta.filter(|m| m.keys().any(|k| k.starts_with(META_PREFIX))) else {
        return Ok(Dialect::Legacy);
    };
    check_version(meta)?.ok_or_else(|| {
        RpcError::invalid_params(format!(
            "`_meta` has io.modelcontextprotocol keys but no `{VERSION_KEY}`"
        ))
    })?;
    match meta.get(CAPABILITIES_KEY) {
        Some(Value::Object(_)) => Ok(Dialect::Current),
        _ => Err(RpcError::invalid_params(format!(
            "`_meta` needs `{CAPABILITIES_KEY}`, an object; {{}} says the client has none"
        ))),
    }
}

/// `Some(())` when `_meta` names the version this server speaks, `None` when
/// it names none, and the -32022 error when it names another.
fn check_version(meta: &Map<String, Value>) -> Result<Option<()>, RpcError> {
    match meta.get(VERSION_KEY) {
        None => Ok(None),
        Some(Value::String(v)) if v == LATEST => Ok(Some(())),
        Some(Value::String(v)) => Err(RpcError::unsupported_version(v)),
        Some(_) => Err(RpcError::invalid_params(format!(
            "`{VERSION_KEY}` is a string"
        ))),
    }
}

fn server_info() -> Value {
    json!({"name": "xcom", "title": "xcom", "version": env!("CARGO_PKG_VERSION")})
}

/// Discovery needs no `_meta`: it is how a client learns the version. A
/// version in `_meta` is still checked.
fn discover(params: &Map<String, Value>) -> Result<Value, RpcError> {
    if let Some(meta) = params.get("_meta").and_then(Value::as_object) {
        check_version(meta)?;
    }
    Ok(json!({
        "resultType": "complete",
        "supportedVersions": [LATEST],
        "capabilities": {"tools": {}},
        "instructions": INSTRUCTIONS,
        "_meta": {SERVER_INFO_KEY: server_info()},
    }))
}

/// The answer for a host from before 2026. It sets no state: the host's
/// later requests carry nothing from it.
fn initialize(params: &Map<String, Value>) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    let version = LEGACY
        .iter()
        .find(|v| Some(**v) == asked)
        .unwrap_or(&LEGACY[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {"tools": {}},
        "serverInfo": server_info(),
        "instructions": INSTRUCTIONS,
    })
}

fn ping(params: &Map<String, Value>) -> Result<Value, RpcError> {
    match dialect(params)? {
        Dialect::Legacy => Ok(json!({})),
        Dialect::Current => Err(RpcError::new(
            METHOD_NOT_FOUND,
            "`ping` was removed in 2026-07-28; any request proves the server is up",
        )),
    }
}

fn tools_list(params: &Map<String, Value>) -> Result<Value, RpcError> {
    let mut result = json!({"tools": schema::tools()});
    if dialect(params)? == Dialect::Current {
        result["resultType"] = "complete".into();
        result["ttlMs"] = TOOLS_TTL_MS.into();
        result["cacheScope"] = "public".into();
    }
    Ok(result)
}

fn tools_call(params: &Map<String, Value>) -> Result<Value, RpcError> {
    let dialect = dialect(params)?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`name` is the tool's name, a string"))?;
    let arguments = match params.get("arguments") {
        None => json!({}),
        Some(arguments @ Value::Object(_)) => arguments.clone(),
        Some(_) => return Err(RpcError::invalid_params("`arguments` is an object")),
    };
    let mut result = match tools::call(name, arguments) {
        Ok(structured) => success(&structured),
        Err(ToolError::Failed(text)) => failed(&text),
        Err(ToolError::Rpc(error)) => return Err(error),
    };
    if dialect == Dialect::Current {
        result["resultType"] = "complete".into();
    }
    Ok(result)
}

/// The structured result, and the same JSON as text for a client that reads
/// only `content`.
fn success(structured: &Value) -> Value {
    json!({
        "content": [{"type": "text", "text": structured.to_string()}],
        "structuredContent": structured,
    })
}

fn failed(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}
