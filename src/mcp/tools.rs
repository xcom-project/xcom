//! The seven tools: parse the arguments, read or write the run directory,
//! build the structured result that `schema.rs` describes.

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use super::error::{RpcError, ToolError};
use super::store::{EventsAfter, LogSpan, Run, RunId, Store, Stream};
use super::{cancel, machines, start};

type Done = Result<Value, ToolError>;

pub fn call(name: &str, arguments: Value) -> Done {
    match name {
        "run" => start::run(parse(arguments)?),
        "status" => status(parse(arguments)?),
        "events" => events(parse(arguments)?),
        "output" => output(parse(arguments)?),
        "cancel" => cancel::request(parse(arguments)?),
        "runs" => runs(parse(arguments)?),
        "machines" => machines::list(parse::<NoArguments>(arguments)?),
        other => Err(ToolError::Rpc(RpcError::invalid_params(format!(
            "unknown tool `{other}`; the tools are run, status, events, output, cancel, runs and machines"
        )))),
    }
}

/// Arguments by their type: a missing, mistyped or unknown one is -32602.
fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, ToolError> {
    serde_json::from_value(arguments)
        .map_err(|e| ToolError::invalid_params(format!("bad arguments: {e}")))
}

/// `limit` inside `1..=most`, or -32602 saying what is allowed.
pub fn limit_within(limit: Option<u64>, (default, most): (u64, u64)) -> Result<usize, ToolError> {
    let limit = limit.unwrap_or(default);
    match (1..=most).contains(&limit) {
        true => Ok(limit as usize),
        false => Err(ToolError::invalid_params(format!(
            "`limit` is from 1 to {most}, not {limit}"
        ))),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoArguments {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunArgument {
    pub run_id: RunId,
}

fn run_of(argument: &RunArgument) -> Result<Run, ToolError> {
    Store::open()?.run(&argument.run_id)
}

fn status(argument: RunArgument) -> Done {
    let run = run_of(&argument)?;
    let mut out = serde_json::to_value(run.snapshot()).unwrap_or_default();
    out["cancel_requested"] = run.cancel_requested().into();
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventsArguments {
    run_id: RunId,
    after: Option<u64>,
    limit: Option<u64>,
}

fn events(arguments: EventsArguments) -> Done {
    let want = EventsAfter {
        after: arguments.after.unwrap_or(0),
        limit: limit_within(arguments.limit, (200, 1000))?,
    };
    let run = Store::open()?.run(&arguments.run_id)?;
    let page = run.events_after(&want);
    Ok(json!({
        "run_id": run.id(),
        "events": page.events,
        "next_after": page.next_after,
        "more": page.more,
        "ended": page.ended,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputArguments {
    run_id: RunId,
    stream: Option<Stream>,
    offset: Option<u64>,
    limit: Option<u64>,
}

fn output(arguments: OutputArguments) -> Done {
    let stream = arguments.stream.unwrap_or(Stream::Stdout);
    let span = LogSpan {
        stream,
        offset: arguments.offset.unwrap_or(0),
        limit: limit_within(arguments.limit, (8192, 65536))?,
    };
    let run = Store::open()?.run(&arguments.run_id)?;
    let chunk = run.log(&span)?;
    Ok(json!({
        "run_id": run.id(),
        "stream": stream,
        "text": chunk.text,
        "offset": span.offset.min(chunk.size),
        "next_offset": chunk.next_offset,
        "size": chunk.size,
        "ended": chunk.ended,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunsArguments {
    limit: Option<u64>,
}

fn runs(arguments: RunsArguments) -> Done {
    let limit = limit_within(arguments.limit, (20, 50))?;
    let rows: Vec<Value> = Store::open()?.recent(limit).iter().map(row_of).collect();
    Ok(json!({"runs": rows}))
}

fn row_of(run: &Run) -> Value {
    let snap = run.snapshot();
    json!({
        "run_id": run.id(),
        "status": snap.status,
        "command": snap.command,
        "started_unix_ms": snap.started_unix_ms,
        "elapsed_ms": snap.elapsed_ms,
        "problems": snap.problems,
        "exit": snap.exit,
        "xcom_exit": snap.xcom_exit,
        "cancel_requested": run.cancel_requested(),
    })
}
