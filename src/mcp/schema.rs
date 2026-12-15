//! The tools as `tools/list` gives them: name, description, annotations and
//! the input and output schemas. The schemas are the contract; `tests/mcp.rs`
//! checks every structured result against them.

use serde_json::{json, Value};

/// The tools, in a fixed order, so a client's cache and a model's prompt
/// cache stay valid.
pub fn tools() -> Vec<Value> {
    vec![
        run(),
        status(),
        events(),
        output(),
        cancel(),
        runs(),
        machines(),
        doctor(),
    ]
}

/// An object schema that allows only the properties it names.
fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn tool(name: &str, description: &str, shape: (Value, Value), hints: Value) -> Value {
    json!({
        "name": name,
        "title": name,
        "description": description,
        "inputSchema": shape.0,
        "outputSchema": shape.1,
        "annotations": hints,
    })
}

fn read_only() -> Value {
    json!({"readOnlyHint": true, "idempotentHint": true, "destructiveHint": false, "openWorldHint": false})
}

fn run_id() -> Value {
    json!({
        "type": "string",
        "pattern": "^[0-9]{8}T[0-9]{6}-[0-9a-f]{32}$",
        "description": "The run_id that `run` returned.",
    })
}

/// `anyOf` rather than a `type` array: a client that maps schemas onto a
/// single-`type` dialect (Inspector's `--strict` warns) can still read it.
fn nullable(kind: &str) -> Value {
    json!({"anyOf": [{"type": kind}, {"type": "null"}]})
}

fn integer_in(minimum: u64, maximum: u64, default: u64, what: &str) -> Value {
    json!({"type": "integer", "minimum": minimum, "maximum": maximum, "default": default, "description": what})
}

fn run() -> Value {
    let input = object(
        json!({
            "argv": {
                "type": "array",
                "items": {"type": "string"},
                "minItems": 1,
                "description": "The command and its arguments, run directly with no shell. Use [\"sh\", \"-c\", \"...\"] for a shell line.",
            },
            "cwd": {"type": "string", "description": "Absolute directory to start in. Default: the server's directory."},
            "workers": {
                "type": "string",
                "default": "auto",
                "description": "Where to place processes, as `xcom run --workers`: `auto` (paired workers found now), `loopback`, `tls:HOST[:PORT]` or an ssh host, comma-separated. A named worker that cannot be used stops the run.",
            },
            "programs": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Absolute paths of programs besides rustc that the run may place, as `xcom run --program`.",
            },
        }),
        &["argv"],
    );
    let output = object(
        json!({
            "run_id": run_id(),
            "run_dir": {"type": "string", "description": "The run's directory; it exists."},
            "command_started": {"type": "boolean"},
        }),
        &["run_id", "run_dir", "command_started"],
    );
    let description = "Start a command in the background with its processes placed on paired machines. \
Returns a run_id once the run's directory is written and the command has started. Poll `status` with it. \
The command runs on this machine with your privileges: it can change files.";
    let hints = json!({"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": true});
    tool("run", description, (input, output), hints)
}

fn machine_row() -> Value {
    json!({
        "type": "object",
        "required": ["name", "kind", "state"],
        "properties": {
            "name": {"type": "string"},
            "kind": {"type": "string", "enum": ["home", "worker"]},
            "state": {"type": "string", "enum": ["connected", "busy", "lost", "refused", "left_out"]},
            "transport": nullable("string"),
            "slots": nullable("integer"),
            "running": {"type": "integer"},
            "placed": {"type": "integer"},
            "done": {"type": "integer"},
            "failed": {"type": "integer"},
            "reran": {"type": "integer"},
            "rerun_in": {"type": "integer"},
            "peak": {"type": "integer"},
            "busy_ms": {"type": "integer"},
            "work_ms": {"type": "integer"},
            "per_s": {"type": "number"},
            "reason": nullable("string"),
            "why": nullable("string"),
            "fix": nullable("string"),
            "unused": nullable("string"),
        },
    })
}

fn status_states() -> Value {
    json!({"type": "string", "enum": ["starting", "running", "ended", "died"]})
}

fn status() -> Value {
    let input = object(json!({"run_id": run_id()}), &["run_id"]);
    let output = object(
        json!({
            "v": {"type": "integer"},
            "run_id": run_id(),
            "status": status_states(),
            "cancel_requested": {"type": "boolean"},
            "pid": {"type": "integer"},
            "command": {"type": "string"},
            "started_unix_ms": {"type": "integer"},
            "elapsed_ms": {"type": "integer"},
            "job": {
                "type": "object",
                "required": ["running", "done", "queued", "at_home", "remote", "reruns", "per_s"],
                "properties": {
                    "running": {"type": "integer"}, "done": {"type": "integer"},
                    "queued": {"type": "integer"}, "at_home": {"type": "integer"},
                    "remote": {"type": "integer"}, "reruns": {"type": "integer"},
                    "per_s": {"type": "number"},
                },
            },
            "machines": {"type": "array", "items": machine_row()},
            "problems": {"type": "integer", "description": "Workers that were lost, refused or left out, or whose processes reran."},
            "exit": nullable("integer"),
            "xcom_exit": nullable("integer"),
        }),
        &[
            "v",
            "run_id",
            "status",
            "cancel_requested",
            "pid",
            "command",
            "started_unix_ms",
            "elapsed_ms",
            "job",
            "machines",
            "problems",
            "exit",
            "xcom_exit",
        ],
    );
    let description = "The state of a run, from its files: `status` (starting, running, ended, died), the job's counts, \
one row per machine, and once it ends `exit` (the command's own exit code) and `problems`. Works for a run that is \
live, finished or dead. `died` means the run's process is gone and it wrote no summary.";
    tool("status", description, (input, output), read_only())
}

fn events() -> Value {
    let input = object(
        json!({
            "run_id": run_id(),
            "after": {"type": "integer", "minimum": 0, "default": 0, "description": "Return events with a `seq` above this. Pass the last `next_after`."},
            "limit": integer_in(1, 1000, 200, "Most events to return."),
        }),
        &["run_id"],
    );
    let output = object(
        json!({
            "run_id": run_id(),
            "events": {
                "type": "array",
                "items": {"type": "object", "required": ["v", "seq", "ts_ms", "event"]},
            },
            "next_after": {"type": "integer", "description": "The `seq` of the last event returned, or `after` when none."},
            "more": {"type": "boolean", "description": "More events exist beyond `limit`."},
            "ended": {"type": "boolean", "description": "The run has ended. When true, the events returned include `run_ended`."},
        }),
        &["run_id", "events", "next_after", "more", "ended"],
    );
    let description = "The events of a run, oldest first, after a sequence number. Poll with `after` set to the last \
`next_after`; `seq` has no gaps, so no event is missed or repeated. Stop when `ended` is true and `more` is false. \
Event kinds are in docs/spec/events.md.";
    tool("events", description, (input, output), read_only())
}

fn output() -> Value {
    let input = object(
        json!({
            "run_id": run_id(),
            "stream": {"type": "string", "enum": ["stdout", "stderr"], "default": "stdout"},
            "offset": {"type": "integer", "minimum": 0, "default": 0, "description": "Byte offset to read from."},
            "limit": integer_in(1, 65536, 8192, "Most bytes to return."),
        }),
        &["run_id"],
    );
    let output = object(
        json!({
            "run_id": run_id(),
            "stream": {"type": "string", "enum": ["stdout", "stderr"]},
            "text": {"type": "string"},
            "offset": {"type": "integer"},
            "next_offset": {"type": "integer", "description": "Pass as `offset` to read on."},
            "size": {"type": "integer", "description": "The log's size in bytes now. To see the end, set `offset` to size minus the bytes wanted."},
            "ended": {"type": "boolean"},
        }),
        &[
            "run_id",
            "stream",
            "text",
            "offset",
            "next_offset",
            "size",
            "ended",
        ],
    );
    let description = "The standard output or standard error of a run started by `run` (a detached run). \
stderr holds xcom's own messages as well as the command's. Read on with `offset` = `next_offset` until it equals `size` and `ended` is true.";
    tool("output", description, (input, output), read_only())
}

fn cancel() -> Value {
    let input = object(json!({"run_id": run_id()}), &["run_id"]);
    let output = object(
        json!({
            "run_id": run_id(),
            "outcome": {"type": "string", "enum": ["cancel-requested", "ended", "died"]},
            "signal_sent": {"type": "boolean"},
            "message": {"type": "string"},
            "exit": nullable("integer"),
            "xcom_exit": nullable("integer"),
            "signal": nullable("integer"),
        }),
        &[
            "run_id",
            "outcome",
            "signal_sent",
            "message",
            "exit",
            "xcom_exit",
            "signal",
        ],
    );
    let description = "Ask a run to stop: records the request and sends SIGTERM, which xcom forwards to the command. \
`cancel-requested` means only that: a command that ignores SIGTERM goes on. The run has stopped when `status` says `ended`. \
Repeating it is safe.";
    let hints = json!({"readOnlyHint": false, "destructiveHint": true, "idempotentHint": true, "openWorldHint": false});
    tool("cancel", description, (input, output), hints)
}

fn runs() -> Value {
    let input = object(
        json!({"limit": integer_in(1, 50, 20, "Most runs to return.")}),
        &[],
    );
    let row = object(
        json!({
            "run_id": run_id(),
            "status": status_states(),
            "command": {"type": "string"},
            "started_unix_ms": {"type": "integer"},
            "elapsed_ms": {"type": "integer"},
            "problems": {"type": "integer"},
            "exit": nullable("integer"),
            "xcom_exit": nullable("integer"),
            "cancel_requested": {"type": "boolean"},
        }),
        &[
            "run_id",
            "status",
            "command",
            "started_unix_ms",
            "elapsed_ms",
            "problems",
            "exit",
            "xcom_exit",
            "cancel_requested",
        ],
    );
    let output = object(json!({"runs": {"type": "array", "items": row}}), &["runs"]);
    let description = "The most recent runs on this machine, newest first, with their state. Use it to find a run_id.";
    tool("runs", description, (input, output), read_only())
}

fn machines() -> Value {
    let input = object(json!({}), &[]);
    let device = object(
        json!({
            "name": {"type": "string"},
            "device_id": {"type": "string"},
            "roles": {"type": "array", "items": {"type": "string", "enum": ["worker", "home"]}},
            "paired_via": nullable("string"),
            "paired_unix": nullable("integer"),
            "last_seen_address": nullable("string"),
        }),
        &[
            "name",
            "device_id",
            "roles",
            "paired_via",
            "paired_unix",
            "last_seen_address",
        ],
    );
    let output = object(
        json!({"devices": {"type": "array", "items": device}}),
        &["devices"],
    );
    let description = "The devices paired with this machine, their roles (`worker`: work may be placed on it) and the \
address each was last seen at. Read-only: pairing needs a person at both machines.";
    tool("machines", description, (input, output), read_only())
}

fn doctor() -> Value {
    let input = object(json!({}), &[]);
    let check = object(
        json!({
            "check": {"type": "string"},
            "status": {"type": "string", "enum": ["pass", "fail", "warn", "skip"]},
            "detail": {"type": "string"},
            "fix": nullable("string"),
        }),
        &["check", "status", "detail", "fix"],
    );
    let host = object(
        json!({
            "host": {"type": "string"},
            "checks": {"type": "array", "items": check},
        }),
        &["host", "checks"],
    );
    let output = object(
        json!({
            "ok": {"type": "boolean", "description": "No check failed. `warn` does not fail the report."},
            "hosts": {"type": "array", "items": host},
        }),
        &["ok", "hosts"],
    );
    let description = "Check this machine for what xcom needs, as `xcom doctor --json`: the device key, the paired \
workers, that the `xcom` on PATH is this one, and on Linux bubblewrap and FUSE. Each failed check has a `fix`. Call it \
when `run` fails or a tool says this machine cannot run. Read-only; nothing goes over the network.";
    tool("doctor", description, (input, output), read_only())
}
