//! `status`, `events`, `output` and `runs`: read the run directories and
//! build the structured result that `schema.rs` describes.

use serde_json::{json, Value};

use super::args::{EventsAfter, LogSpan, RunId};
use super::error::ToolError;
use super::store::{Run, Store};

type Done = Result<Value, ToolError>;

pub fn status(id: &RunId) -> Done {
    let run = Store::open()?.run(id)?;
    let mut out = serde_json::to_value(run.snapshot()).unwrap_or_default();
    out["cancel_requested"] = run.cancel_requested().into();
    Ok(out)
}

pub fn events(id: &RunId, want: &EventsAfter) -> Done {
    let run = Store::open()?.run(id)?;
    let page = run.events_after(want);
    Ok(json!({
        "run_id": run.id(),
        "events": page.events,
        "next_after": page.next_after,
        "more": page.more,
        "ended": page.ended,
    }))
}

pub fn output(id: &RunId, span: &LogSpan) -> Done {
    let run = Store::open()?.run(id)?;
    let chunk = run.log(span)?;
    Ok(json!({
        "run_id": run.id(),
        "stream": span.stream,
        "text": chunk.text,
        "offset": span.offset.min(chunk.size),
        "next_offset": chunk.next_offset,
        "size": chunk.size,
        "ended": chunk.ended,
    }))
}

pub fn runs(limit: usize) -> Done {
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
