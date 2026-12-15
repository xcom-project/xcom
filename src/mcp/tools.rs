//! The eight tools: parse the arguments and hand them to the module that
//! does the work. Off Linux the run tools answer that they need Linux.

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use super::args::{
    EventsArguments, OutputArguments, RunArgument, RunArguments, RunCall, RunsArguments,
};
use super::error::{RpcError, ToolError};
use super::machines;
#[cfg(target_os = "linux")]
use super::{cancel, reads, start};
use crate::doctor_local;

type Done = Result<Value, ToolError>;

pub fn call(name: &str, arguments: Value) -> Done {
    match name {
        "run" => run_call(parse::<RunArguments>(arguments)?.checked()?),
        "status" => run_call(parse::<RunArgument>(arguments)?.status()),
        "events" => run_call(parse::<EventsArguments>(arguments)?.checked()?),
        "output" => run_call(parse::<OutputArguments>(arguments)?.checked()?),
        "cancel" => run_call(parse::<RunArgument>(arguments)?.cancel()),
        "runs" => run_call(parse::<RunsArguments>(arguments)?.checked()?),
        "machines" => machines::list(parse::<NoArguments>(arguments)?),
        "doctor" => doctor(parse::<NoArguments>(arguments)?),
        other => Err(ToolError::Rpc(RpcError::invalid_params(format!(
            "unknown tool `{other}`; the tools are run, status, events, output, cancel, runs, machines and doctor"
        )))),
    }
}

#[cfg(target_os = "linux")]
fn run_call(call: RunCall) -> Done {
    match call {
        RunCall::Run(request) => start::run(request),
        RunCall::Status(id) => reads::status(&id),
        RunCall::Events(id, want) => reads::events(&id, &want),
        RunCall::Output(id, span) => reads::output(&id, &span),
        RunCall::Cancel(id) => cancel::request(&id),
        RunCall::Runs(limit) => reads::runs(limit),
    }
}

/// The arguments were checked as on Linux; only the work needs Linux.
#[cfg(not(target_os = "linux"))]
fn run_call(_: RunCall) -> Done {
    Err(ToolError::failed(format!(
        "the run tools (run, status, events, output, cancel, runs) need Linux, and this machine \
         runs {}. Call the `doctor` tool, or run `xcom doctor`, to see what this machine can do.",
        std::env::consts::OS
    )))
}

/// Arguments by their type: a missing, mistyped or unknown one is -32602.
fn parse<T: DeserializeOwned>(arguments: Value) -> Result<T, ToolError> {
    serde_json::from_value(arguments)
        .map_err(|e| ToolError::invalid_params(format!("bad arguments: {e}")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoArguments {}

/// This machine's `xcom doctor --json`. A failed check is in the report,
/// not a tool failure.
fn doctor(_: NoArguments) -> Done {
    serde_json::to_value(doctor_local::local_report())
        .map_err(|e| ToolError::failed(format!("cannot write the report: {e}")))
}
