//! `xcom mcp` through the real binary, over a pipe (`docs/mcp.md`). The
//! tests that start or read runs need Linux; the protocol, `machines` and
//! `doctor` are tested everywhere.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Scratch, XCOM};
use serde_json::{json, Value};

const VERSION: &str = "2026-07-28";

/// A fake rustc that takes half a second, so a run has processes to place.
const SLOW_RUSTC: &str = "sleep 0.5\nexit 0\n";

struct Home {
    dir: Scratch,
}

impl Home {
    fn new(name: &str) -> Home {
        let home = Home {
            dir: Scratch::new(name),
        };
        std::fs::create_dir_all(home.work()).unwrap();
        std::fs::create_dir_all(home.dir.path().join("home")).unwrap();
        home
    }

    fn work(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn runs_dir(&self) -> PathBuf {
        self.state().join("runs")
    }

    fn xcom(&self, args: &[&str]) -> Command {
        let mut command = Command::new(XCOM);
        command
            .args(args)
            .current_dir(self.work())
            .env("XCOM_STATE_DIR", self.state())
            .env("HOME", self.dir.path().join("home"))
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XCOM_WORKER_SOURCE")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XCOM_DETACHED_RUN")
            .env_remove("XCOM_PLACE");
        command
    }

    fn server(&self) -> Server {
        Server::spawn(self.xcom(&["mcp"]))
    }

    /// A server whose PATH is `dir` alone.
    fn server_with_path(&self, dir: &Path) -> Server {
        let mut command = self.xcom(&["mcp"]);
        command.env("PATH", dir);
        Server::spawn(command)
    }

    /// An argv that starts `count` fake rustc processes at once.
    fn units(&self, count: usize) -> Vec<String> {
        let rustc = self.work().join("rustc");
        std::fs::write(&rustc, format!("#!/bin/sh\n{SLOW_RUSTC}")).unwrap();
        std::fs::set_permissions(&rustc, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let one = format!(
            "{XCOM} exec -- {} --crate-name u --crate-type lib & ",
            rustc.display()
        );
        let script = format!("{} wait", one.repeat(count));
        ["sh", "-c", &script].map(String::from).to_vec()
    }
}

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    out: BufReader<ChildStdout>,
    next_id: u64,
    /// Every structured result seen, with the tool that gave it.
    schemas: Vec<(String, Value)>,
}

impl Server {
    fn spawn(mut command: Command) -> Server {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("xcom mcp starts");
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Server {
            child,
            stdin: Some(stdin),
            out,
            next_id: 1,
            schemas: Vec::new(),
        }
    }
}

fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": VERSION,
        "io.modelcontextprotocol/clientInfo": {"name": "xcom-test", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

impl Server {
    fn send_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self.out.read_line(&mut line).unwrap();
        assert!(n > 0, "the server closed stdout");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {line}"))
    }

    /// A request as a 2026-07-28 client sends it, with `_meta`.
    fn rpc(&mut self, method: &str, mut params: Value) -> Value {
        params["_meta"] = meta();
        self.rpc_raw(method, params)
    }

    fn rpc_raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.send_line(&request.to_string());
        let response = self.recv();
        assert_eq!(response["id"], id, "{response}");
        response
    }

    /// The `result` of a `tools/call`, with the protocol error ruled out.
    fn call_result(&mut self, tool: &str, args: Value) -> Value {
        let response = self.rpc("tools/call", json!({"name": tool, "arguments": args}));
        assert!(response.get("error").is_none(), "{tool}: {response}");
        response["result"].clone()
    }

    /// A tool call that must succeed: its structured content, checked
    /// against the tool's output schema and against the text block.
    fn tool(&mut self, tool: &str, args: Value) -> Value {
        let result = self.call_result(tool, args);
        assert_ne!(result["isError"], true, "{tool}: {result}");
        let structured = result["structuredContent"].clone();
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, structured, "the text is the same JSON");
        self.schemas.push((tool.to_string(), structured.clone()));
        structured
    }

    /// A tool call that must fail as an execution failure: its text.
    fn tool_error(&mut self, tool: &str, args: Value) -> String {
        let result = self.call_result(tool, args);
        assert_eq!(result["isError"], true, "{tool}: {result}");
        result["content"][0]["text"].as_str().unwrap().to_string()
    }

    /// A tool call that must fail as a protocol error: the code.
    fn tool_code(&mut self, tool: &str, args: Value) -> i64 {
        let response = self.rpc("tools/call", json!({"name": tool, "arguments": args}));
        response["error"]["code"]
            .as_i64()
            .unwrap_or_else(|| panic!("{tool} {args}: no error in {response}"))
    }

    fn start(&mut self, home: &Home, argv: Vec<String>) -> String {
        let out = self.tool(
            "run",
            json!({"argv": argv, "cwd": home.work(), "workers": "loopback"}),
        );
        out["run_id"].as_str().unwrap().to_string()
    }

    fn wait_ended(&mut self, id: &str) -> Value {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let status = self.tool("status", json!({"run_id": id}));
            if status["status"] == "ended" {
                return status;
            }
            assert!(Instant::now() < until, "the run did not end: {status}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn close(mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < until,
                "xcom mcp did not exit at end of stdin"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------- a small JSON Schema check, for the output schemas ----------

/// A value and where it sits in the result, for error messages.
struct Found<'a> {
    value: &'a Value,
    at: String,
}

impl<'a> Found<'a> {
    fn within(&self, value: &'a Value, step: String) -> Found<'a> {
        Found {
            value,
            at: format!("{}{step}", self.at),
        }
    }
}

fn conforms(schema: &Value, found: &Found) -> Result<(), String> {
    let (value, at) = (found.value, &found.at);
    if let Some(branches) = schema["anyOf"].as_array() {
        let fits = branches.iter().any(|b| conforms(b, found).is_ok());
        return fits
            .then_some(())
            .ok_or(format!("{at}: {value} fits none of {branches:?}"));
    }
    if let Some(variants) = schema.get("enum") {
        return match variants.as_array().unwrap().contains(value) {
            true => Ok(()),
            false => Err(format!("{at}: {value} is not one of {variants}")),
        };
    }
    check_type(schema, found)?;
    match (value, schema.get("items")) {
        (Value::Object(_), _) => check_object(schema, found),
        (Value::Array(array), Some(items)) => array
            .iter()
            .enumerate()
            .try_for_each(|(n, item)| conforms(items, &found.within(item, format!("[{n}]")))),
        _ => Ok(()),
    }
}

fn check_type(schema: &Value, found: &Found) -> Result<(), String> {
    let value = found.value;
    let Some(kind) = schema["type"].as_str() else {
        return Ok(());
    };
    let is = match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        other => panic!("{}: the schema has the type '{other}'", found.at),
    };
    is.then_some(())
        .ok_or(format!("{}: {value} is not of type {kind}", found.at))
}

fn check_object(schema: &Value, found: &Found) -> Result<(), String> {
    let object = found.value.as_object().unwrap();
    for key in schema["required"].as_array().into_iter().flatten() {
        let key = key.as_str().unwrap();
        if !object.contains_key(key) {
            return Err(format!("{}: missing '{key}'", found.at));
        }
    }
    let properties = schema["properties"].as_object();
    for (key, item) in object {
        match properties.and_then(|p| p.get(key)) {
            Some(sub) => conforms(sub, &found.within(item, format!(".{key}")))?,
            None if schema["additionalProperties"] == false => {
                return Err(format!("{}: '{key}' is not in the schema", found.at))
            }
            None => {}
        }
    }
    Ok(())
}

/// Every structured result the server gave must match its tool's schema.
fn assert_results_conform(server: &mut Server) {
    let listed = server.rpc("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap().clone();
    for (name, structured) in std::mem::take(&mut server.schemas) {
        let tool = tools.iter().find(|t| t["name"] == name.as_str()).unwrap();
        let found = Found {
            value: &structured,
            at: name.clone(),
        };
        if let Err(why) = conforms(&tool["outputSchema"], &found) {
            panic!("{why}\n{structured}");
        }
    }
}

fn read_events(run_dir: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(run_dir.join("events.ndjson")).unwrap();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn is_long_run_id(id: &str) -> bool {
    let (stamp, tail) = id.split_once('-').unwrap_or(("", ""));
    stamp.len() == 15
        && stamp.as_bytes()[8] == b'T'
        && tail.len() == 32
        && tail
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// ---------- the protocol ----------

#[test]
fn server_discover_names_the_version_and_the_server_with_no_session() {
    let home = Home::new("discover");
    let mut server = home.server();
    for params in [json!({}), json!({"_meta": meta()})] {
        let response = server.rpc_raw("server/discover", params);
        let result = &response["result"];
        assert_eq!(result["supportedVersions"], json!([VERSION]), "{response}");
        assert!(result["capabilities"]["tools"].is_object(), "{response}");
        assert_eq!(
            result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "xcom"
        );
        assert!(result["instructions"].as_str().unwrap().contains("status"));
        assert_eq!(result["resultType"], "complete");
    }
}

#[test]
fn an_unsupported_version_is_32022_with_the_versions_the_server_has() {
    let home = Home::new("version");
    let mut server = home.server();
    let mut params = json!({"_meta": meta()});
    params["_meta"]["io.modelcontextprotocol/protocolVersion"] = "2025-11-25".into();
    let response = server.rpc_raw("tools/list", params.clone());
    assert_eq!(response["error"]["code"], -32022, "{response}");
    assert_eq!(response["error"]["data"]["supported"], json!([VERSION]));
    assert_eq!(response["error"]["data"]["requested"], "2025-11-25");
    let discover = server.rpc_raw("server/discover", params);
    assert_eq!(discover["error"]["code"], -32022, "{discover}");
}

#[test]
fn a_request_with_part_of_the_2026_meta_is_32602_and_an_empty_capability_set_is_fine() {
    let home = Home::new("meta");
    let mut server = home.server();
    let mut no_version = meta();
    no_version
        .as_object_mut()
        .unwrap()
        .remove("io.modelcontextprotocol/protocolVersion");
    let response = server.rpc_raw("tools/list", json!({"_meta": no_version}));
    assert_eq!(response["error"]["code"], -32602, "{response}");
    let mut no_caps = meta();
    no_caps
        .as_object_mut()
        .unwrap()
        .remove("io.modelcontextprotocol/clientCapabilities");
    let response = server.rpc_raw("tools/list", json!({"_meta": no_caps}));
    assert_eq!(response["error"]["code"], -32602, "{response}");
    let ok = server.rpc("tools/list", json!({}));
    assert!(ok["result"]["tools"].is_array(), "{ok}");
    assert_eq!(ok["result"]["resultType"], "complete");
}

#[test]
fn malformed_and_unknown_requests_get_the_json_rpc_codes() {
    let home = Home::new("codes");
    let mut server = home.server();
    server.send_line("{not json");
    assert_eq!(server.recv()["error"]["code"], -32700);
    server.send_line("[]");
    assert_eq!(server.recv()["error"]["code"], -32600);
    server.send_line(r#"{"jsonrpc":"2.0","id":7,"params":{}}"#);
    let response = server.recv();
    assert_eq!(response["error"]["code"], -32600, "{response}");
    assert_eq!(response["id"], 7);
    let unknown = server.rpc("resources/list", json!({}));
    assert_eq!(unknown["error"]["code"], -32601, "{unknown}");
    let ping = server.rpc("ping", json!({}));
    assert_eq!(
        ping["error"]["code"], -32601,
        "ping was removed in 2026-07-28"
    );
    let initialized = server.rpc("initialize", json!({}));
    assert!(
        initialized.get("result").is_some(),
        "initialize is answered"
    );
    let unknown_tool = server.tool_code("nope", json!({}));
    assert_eq!(unknown_tool, -32602);
}

#[test]
fn a_notification_gets_no_answer_and_the_server_exits_at_end_of_input() {
    let home = Home::new("eof");
    let mut server = home.server();
    server.send_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    server.send_line(
        r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
    );
    let response = server.rpc("tools/list", json!({}));
    assert!(response["result"]["tools"].is_array(), "{response}");
    let status = server.close();
    assert_eq!(status.code(), Some(0));
}

#[test]
fn a_request_in_the_last_line_is_answered_before_the_server_exits() {
    let home = Home::new("last-line");
    let out = home
        .xcom(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = out;
    let request = json!({"jsonrpc":"2.0","id":1,"method":"server/discover"});
    writeln!(out.stdin.take().unwrap(), "{request}").unwrap();
    let output = out.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout.lines().count(), 1, "{stdout}");
    let response: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(response["result"]["supportedVersions"].is_array());
}

// ---------- the initialize fallback ----------

#[test]
fn a_pre_2026_host_that_opens_with_initialize_is_served_in_the_old_shape() {
    let home = Home::new("legacy");
    let mut server = home.server();
    let init = server.rpc_raw(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {},
               "clientInfo": {"name": "old-host", "version": "1"}}),
    );
    let result = &init["result"];
    assert_eq!(result["protocolVersion"], "2025-06-18", "{init}");
    assert_eq!(result["serverInfo"]["name"], "xcom");
    assert!(result["capabilities"]["tools"].is_object());
    let newer = server.rpc_raw("initialize", json!({"protocolVersion": "2031-01-01"}));
    assert_eq!(newer["result"]["protocolVersion"], "2025-11-25");
    server.send_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    let list = server.rpc_raw("tools/list", json!({}));
    assert_eq!(
        list["result"]["tools"].as_array().unwrap().len(),
        8,
        "{list}"
    );
    assert!(list["result"].get("resultType").is_none(), "{list}");
    let ping = server.rpc_raw("ping", json!({}));
    assert_eq!(ping["result"], json!({}));
    let call = server.rpc_raw(
        "tools/call",
        json!({"name": "machines", "arguments": {}, "_meta": {"progressToken": 5}}),
    );
    assert!(
        call["result"]["structuredContent"]["devices"].is_array(),
        "{call}"
    );
    assert!(call["result"].get("resultType").is_none());
    let partial = server.rpc_raw(
        "tools/list",
        json!({"_meta": {"io.modelcontextprotocol/clientInfo": {"name": "x", "version": "1"}}}),
    );
    assert_eq!(partial["error"]["code"], -32602, "{partial}");
}

// ---------- the tool list ----------

#[test]
fn every_tool_has_a_valid_name_an_input_schema_and_an_output_schema() {
    let home = Home::new("list");
    let mut server = home.server();
    let list = server.rpc("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        ["run", "status", "events", "output", "cancel", "runs", "machines", "doctor"]
    );
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(
            (1..=128).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
            "{name}"
        );
        assert_eq!(tool["inputSchema"]["type"], "object", "{name}");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{name}");
        assert_eq!(tool["outputSchema"]["type"], "object", "{name}");
        assert!(tool["description"].as_str().unwrap().len() > 20, "{name}");
        assert!(tool["annotations"].is_object(), "{name}");
    }
    let by = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
    assert_eq!(by("run")["annotations"]["destructiveHint"], true);
    assert_eq!(by("run")["annotations"]["readOnlyHint"], false);
    for read_only in ["status", "events", "output", "runs", "machines", "doctor"] {
        let a = &by(read_only)["annotations"];
        assert_eq!(a["readOnlyHint"], true, "{read_only}");
        assert_eq!(a["idempotentHint"], true, "{read_only}");
    }
    assert_eq!(by("machines")["inputSchema"]["properties"], json!({}));
    assert_eq!(by("doctor")["inputSchema"]["properties"], json!({}));
}

// ---------- run, status, events ----------

#[cfg(target_os = "linux")]
#[test]
fn run_returns_an_id_whose_directory_is_already_written() {
    let home = Home::new("run");
    let mut server = home.server();
    let out = server.tool(
        "run",
        json!({"argv": ["sh", "-c", "sleep 1"], "cwd": home.work(), "workers": "loopback"}),
    );
    let id = out["run_id"].as_str().unwrap();
    assert!(is_long_run_id(id), "{id}");
    let dir = PathBuf::from(out["run_dir"].as_str().unwrap());
    assert_eq!(dir, home.runs_dir().join(id));
    assert!(dir.is_dir() && dir.join("start.json").is_file() && dir.join("pid").is_file());
    assert_eq!(out["command_started"], true);
    let start: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("start.json")).unwrap()).unwrap();
    assert_eq!(start["run_id"], id);
    assert_eq!(start["cwd"], home.work().to_str().unwrap());
    server.wait_ended(id);
    assert_results_conform(&mut server);
}

#[cfg(target_os = "linux")]
#[test]
fn run_ids_are_not_guessable() {
    let home = Home::new("entropy");
    let mut server = home.server();
    let mut tails = std::collections::BTreeSet::new();
    for _ in 0..4 {
        let id = server.start(&home, vec!["true".into()]);
        assert!(is_long_run_id(&id), "{id}");
        tails.insert(id.split_once('-').unwrap().1.to_string());
    }
    assert_eq!(tails.len(), 4);
}

#[cfg(target_os = "linux")]
#[test]
fn status_and_events_match_the_files_also_after_the_run_ends() {
    let home = Home::new("match");
    let mut server = home.server();
    let id = server.start(&home, home.units(6));
    let live = server.tool("status", json!({"run_id": id}));
    assert!(
        ["starting", "running", "ended"].contains(&live["status"].as_str().unwrap()),
        "{live}"
    );
    let ended = server.wait_ended(&id);
    let dir = home.runs_dir().join(&id);
    let before: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();

    let top = home.xcom(&["top", "--json", &id]).output().unwrap();
    let mut top: Value = serde_json::from_slice(&top.stdout).unwrap();
    top["cancel_requested"] = false.into();
    assert_eq!(ended, top, "status is the snapshot of xcom top --json");
    assert_eq!(ended["status"], "ended");
    assert_eq!(ended["job"]["done"], 6, "{ended}");
    assert_eq!(ended["machines"][0]["name"], "home");

    let file = read_events(&dir);
    let events = server.tool("events", json!({"run_id": id, "limit": 1000}));
    assert_eq!(events["events"], Value::Array(file.clone()));
    assert_eq!(events["next_after"], file.last().unwrap()["seq"]);
    assert_eq!(events["ended"], true);
    assert_eq!(events["more"], false);
    assert_eq!(file.last().unwrap()["event"], "run_ended");
    let summary: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["xcom_exit"], ended["xcom_exit"]);

    let after = server.tool("events", json!({"run_id": id, "after": 10_000}));
    assert_eq!(after["events"], json!([]));
    assert_eq!(after["next_after"], 10_000);

    let again: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(before, again, "reading a run changes nothing in it");
    assert_results_conform(&mut server);
}

#[cfg(target_os = "linux")]
#[test]
fn polling_with_after_returns_every_event_once_and_in_order() {
    let home = Home::new("poll");
    let mut server = home.server();
    let id = server.start(&home, home.units(8));
    let mut seen: Vec<u64> = Vec::new();
    let mut after = 0u64;
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let page = server.tool("events", json!({"run_id": id, "after": after, "limit": 3}));
        let events = page["events"].as_array().unwrap();
        assert!(events.len() <= 3);
        for event in events {
            seen.push(event["seq"].as_u64().unwrap());
        }
        after = page["next_after"].as_u64().unwrap();
        if page["ended"] == true && page["more"] == false {
            break;
        }
        assert!(Instant::now() < until, "the run did not end");
        std::thread::sleep(Duration::from_millis(30));
    }
    let total = read_events(&home.runs_dir().join(&id)).len() as u64;
    assert!(total > 20, "the run has events to page through: {total}");
    let expected: Vec<u64> = (1..=total).collect();
    assert_eq!(seen, expected, "no gap, no duplicate");
    assert_results_conform(&mut server);
}

// ---------- output ----------

#[cfg(target_os = "linux")]
#[test]
fn output_reads_a_detached_runs_logs_in_pieces_that_join_to_the_whole() {
    let home = Home::new("output");
    let mut server = home.server();
    let id = server.start(
        &home,
        ["sh", "-c", "echo héllo-out; echo oops-err >&2"]
            .map(String::from)
            .to_vec(),
    );
    server.wait_ended(&id);
    let dir = home.runs_dir().join(&id);
    let whole_out = std::fs::read_to_string(dir.join("stdout.log")).unwrap();
    assert_eq!(whole_out, "héllo-out\n");
    for limit in [1u64, 2, 5, 100] {
        let mut joined = String::new();
        let mut offset = 0u64;
        loop {
            let page = server.tool(
                "output",
                json!({"run_id": id, "stream": "stdout", "offset": offset, "limit": limit}),
            );
            joined.push_str(page["text"].as_str().unwrap());
            let next = page["next_offset"].as_u64().unwrap();
            assert!(
                next > offset || next == page["size"].as_u64().unwrap(),
                "{page}"
            );
            offset = next;
            assert_eq!(page["size"], whole_out.len());
            if offset == whole_out.len() as u64 {
                assert_eq!(page["ended"], true);
                break;
            }
        }
        assert_eq!(joined, whole_out, "limit {limit}");
    }
    let err = server.tool("output", json!({"run_id": id, "stream": "stderr"}));
    assert!(err["text"].as_str().unwrap().contains("oops-err"), "{err}");
    let default = server.tool("output", json!({"run_id": id}));
    assert_eq!(default["stream"], "stdout");
    assert_results_conform(&mut server);
}

#[cfg(target_os = "linux")]
#[test]
fn output_of_a_run_that_was_not_detached_says_where_its_output_went() {
    let home = Home::new("output-attached");
    let id = "20261117T142530-0123456789abcdef0123456789abcdef";
    let dir = home.runs_dir().join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let mut server = home.server();
    let text = server.tool_error("output", json!({"run_id": id}));
    assert!(text.contains("detach"), "{text}");
}

// ---------- cancel ----------

#[cfg(target_os = "linux")]
#[test]
fn cancel_says_requested_until_the_summary_says_ended() {
    let home = Home::new("cancel-stubborn");
    let mut server = home.server();
    // The shell ignores SIGTERM, which xcom forwards to it: the run must go on.
    let id = server.start(
        &home,
        ["sh", "-c", "trap '' TERM; sleep 2"]
            .map(String::from)
            .to_vec(),
    );
    let cancel = server.tool("cancel", json!({"run_id": id}));
    assert_eq!(cancel["outcome"], "cancel-requested", "{cancel}");
    assert_eq!(cancel["signal_sent"], true);
    assert!(home.runs_dir().join(&id).join("cancel.json").is_file());
    let status = server.tool("status", json!({"run_id": id}));
    assert_ne!(
        status["status"], "ended",
        "the command ignored the signal: {status}"
    );
    assert_eq!(status["cancel_requested"], true);
    let again = server.tool("cancel", json!({"run_id": id}));
    assert_eq!(again["outcome"], "cancel-requested");
    let ended = server.wait_ended(&id);
    assert_eq!(ended["cancel_requested"], true);
    let last = server.tool("cancel", json!({"run_id": id}));
    assert_eq!(last["outcome"], "ended", "{last}");
    assert_eq!(last["signal_sent"], false);
    assert_eq!(last["xcom_exit"], ended["xcom_exit"]);
    assert_results_conform(&mut server);
}

#[cfg(target_os = "linux")]
#[test]
fn cancel_stops_a_command_that_listens_and_the_summary_records_it() {
    let home = Home::new("cancel-polite");
    let mut server = home.server();
    let id = server.start(&home, ["sleep", "30"].map(String::from).to_vec());
    let started = Instant::now();
    let cancel = server.tool("cancel", json!({"run_id": id}));
    assert_eq!(cancel["outcome"], "cancel-requested");
    let ended = server.wait_ended(&id);
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(ended["exit"].is_null(), "a signal ended it: {ended}");
    let dir = home.runs_dir().join(&id);
    let summary: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("summary.json")).unwrap()).unwrap();
    assert_eq!(summary["signal"], 15, "{summary}");
}

#[cfg(target_os = "linux")]
#[test]
fn cancel_never_signals_a_process_that_is_not_the_run() {
    let home = Home::new("cancel-pid");
    let mut bystander = Command::new("sleep").arg("30").spawn().unwrap();
    let id = "20261117T142530-0123456789abcdef0123456789abcdef";
    let dir = home.runs_dir().join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("pid"), format!("{}\n", bystander.id())).unwrap();
    let mut server = home.server();
    let cancel = server.tool("cancel", json!({"run_id": id}));
    assert_eq!(cancel["outcome"], "died", "{cancel}");
    assert_eq!(cancel["signal_sent"], false);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        bystander.try_wait().unwrap().is_none(),
        "the bystander was signalled"
    );
    let _ = bystander.kill();
    let _ = bystander.wait();
}

/// A process `/proc` names `xcom`, as a reused pid might be: another xcom of
/// the same user, here an `xcom mcp` that waits on its standard input.
fn bystander_named_xcom(home: &Home) -> (Child, ChildStdin) {
    let mut child = home
        .xcom(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    (child, stdin)
}

/// A run directory whose pid is `pid`, recorded as started at `ticks`.
fn run_dir_of(home: &Home, (pid, ticks): (u32, Option<u64>)) -> String {
    let id = "20261117T142530-0123456789abcdef0123456789abcdef";
    let dir = home.runs_dir().join(id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("pid"), format!("{pid}\n")).unwrap();
    let mut start = json!({
        "v": 1, "run_id": id, "pid": pid, "started_unix_ms": 0,
        "cwd": "/", "argv": [], "detached": false,
    });
    if let Some(ticks) = ticks {
        start["pid_start_ticks"] = ticks.into();
    }
    std::fs::write(dir.join("start.json"), start.to_string()).unwrap();
    id.to_string()
}

#[cfg(target_os = "linux")]
#[test]
fn cancel_never_signals_a_reused_pid_that_is_named_like_xcom() {
    let home = Home::new("cancel-reuse");
    let (mut bystander, _stdin) = bystander_named_xcom(&home);
    // The run's process started long before this one: the pid was reused.
    let id = run_dir_of(&home, (bystander.id(), Some(1)));
    let mut server = home.server();
    let cancel = server.tool("cancel", json!({"run_id": id}));
    assert_eq!(cancel["outcome"], "died", "{cancel}");
    assert_eq!(cancel["signal_sent"], false);
    assert!(
        cancel["message"].as_str().unwrap().contains("start time"),
        "{cancel}"
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        bystander.try_wait().unwrap().is_none(),
        "the bystander was signalled"
    );
    let _ = bystander.kill();
    let _ = bystander.wait();
}

#[cfg(target_os = "linux")]
#[test]
fn cancel_does_not_signal_a_run_that_recorded_no_start_time() {
    let home = Home::new("cancel-unrecorded");
    let (mut bystander, _stdin) = bystander_named_xcom(&home);
    let id = run_dir_of(&home, (bystander.id(), None));
    let mut server = home.server();
    let text = server.tool_error("cancel", json!({"run_id": id}));
    assert!(text.contains("kill"), "{text}");
    std::thread::sleep(Duration::from_millis(200));
    assert!(bystander.try_wait().unwrap().is_none());
    let _ = bystander.kill();
    let _ = bystander.wait();
}

// ---------- confinement ----------

#[cfg(target_os = "linux")]
#[test]
fn a_run_id_that_is_not_an_id_is_refused_before_any_file_is_touched() {
    let home = Home::new("traversal");
    let secret = home.dir.path().join("secret");
    std::fs::create_dir_all(&secret).unwrap();
    std::fs::write(secret.join("events.ndjson"), "{\"seq\":1}\n").unwrap();
    std::fs::write(secret.join("stdout.log"), "secret").unwrap();
    let mut server = home.server();
    let real = server.start(&home, vec!["true".into()]);
    server.wait_ended(&real);
    let bad = [
        "..".to_string(),
        "../secret".to_string(),
        "../../state/runs".to_string(),
        secret.to_str().unwrap().to_string(),
        format!("{real}/../../../secret"),
        format!("{real}/"),
        format!("{real}\0"),
        real[..20].to_string(),
        real.to_uppercase(),
        "20261117T142530-4f2a".to_string(),
        String::new(),
    ];
    for id in &bad {
        for tool in ["status", "events", "output", "cancel"] {
            let code = server.tool_code(tool, json!({"run_id": id}));
            assert_eq!(code, -32602, "{tool} {id:?}");
        }
    }
    assert_eq!(server.tool_code("status", json!({"run_id": 5})), -32602);
    assert_eq!(server.tool_code("status", json!({})), -32602);
}

#[cfg(target_os = "linux")]
#[test]
fn an_id_that_names_no_run_is_an_execution_failure_with_the_next_step() {
    let home = Home::new("unknown");
    let mut server = home.server();
    let id = "20261117T142530-0123456789abcdef0123456789abcdef";
    for tool in ["status", "events", "output", "cancel"] {
        let text = server.tool_error(tool, json!({"run_id": id}));
        assert!(text.contains("runs"), "{tool}: {text}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_directory_that_is_a_link_is_not_followed() {
    let home = Home::new("symlink");
    let outside = home.dir.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(
        outside.join("events.ndjson"),
        "{\"v\":1,\"seq\":1,\"ts_ms\":1,\"event\":\"x\"}\n",
    )
    .unwrap();
    std::fs::create_dir_all(home.runs_dir()).unwrap();
    let id = "20261117T142530-0123456789abcdef0123456789abcdef";
    std::os::unix::fs::symlink(&outside, home.runs_dir().join(id)).unwrap();
    let mut server = home.server();
    let text = server.tool_error("events", json!({"run_id": id}));
    assert!(text.contains("not a run directory"), "{text}");
    let runs = server.tool("runs", json!({}));
    assert_eq!(runs["runs"], json!([]));
}

#[cfg(target_os = "linux")]
#[test]
fn a_log_file_that_is_a_link_is_not_followed() {
    let home = Home::new("symlink-log");
    let id = "20261117T142530-0123456789abcdef0123456789abcdef";
    let dir = home.runs_dir().join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let secret = home.dir.path().join("secret.txt");
    std::fs::write(&secret, "do not read").unwrap();
    std::os::unix::fs::symlink(&secret, dir.join("stdout.log")).unwrap();
    let mut server = home.server();
    let result = server.call_result("output", json!({"run_id": id}));
    assert_eq!(result["isError"], true, "{result}");
    assert!(!result.to_string().contains("do not read"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_from_before_long_ids_is_not_served() {
    let home = Home::new("legacy-id");
    let old = "20261117T142530-4f2a";
    std::fs::create_dir_all(home.runs_dir().join(old)).unwrap();
    let mut server = home.server();
    assert_eq!(server.tool_code("status", json!({"run_id": old})), -32602);
    let runs = server.tool("runs", json!({}));
    assert_eq!(runs["runs"], json!([]));
}

// ---------- arguments and failures ----------

#[cfg(target_os = "linux")]
#[test]
fn bad_run_arguments_are_32602() {
    let home = Home::new("args-run");
    let mut server = home.server();
    let bad = [
        json!({}),
        json!({"argv": []}),
        json!({"argv": "make"}),
        json!({"argv": [1]}),
        json!({"argv": ["true"], "extra": 1}),
        json!({"argv": ["true"], "cwd": "relative/dir"}),
        json!({"argv": ["true"], "workers": "-oProxyCommand=x"}),
        json!({"argv": ["true"], "workers": "a,-b"}),
        json!({"argv": ["true"], "programs": ["relative"]}),
        json!({"argv": ["true"], "programs": "/x"}),
        json!({"argv": ["a\u{0}b"]}),
    ];
    for args in bad {
        assert_eq!(server.tool_code("run", args.clone()), -32602, "{args}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bad_arguments_of_the_read_tools_are_32602() {
    let home = Home::new("args-read");
    let mut server = home.server();
    for (tool, args) in [
        ("events", json!({"run_id": "x", "after": -1})),
        ("output", json!({"run_id": "x", "stream": "stdin"})),
        ("runs", json!({"limit": 0})),
        ("runs", json!({"limit": 1000})),
        ("machines", json!({"x": 1})),
    ] {
        assert_eq!(
            server.tool_code(tool, args.clone()),
            -32602,
            "{tool} {args}"
        );
    }
    let id = "20261117T142530-0123456789abcdef0123456789abcdef";
    assert_eq!(
        server.tool_code("events", json!({"run_id": id, "limit": 0})),
        -32602
    );
    assert_eq!(
        server.tool_code("output", json!({"run_id": id, "limit": 70000})),
        -32602
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_run_that_cannot_start_is_an_error_with_a_next_step() {
    let home = Home::new("cannot-start");
    let mut server = home.server();
    let nowhere = home.dir.path().join("missing");
    let text = server.tool_error("run", json!({"argv": ["true"], "cwd": nowhere}));
    assert!(text.contains("missing"), "{text}");

    let text = server.tool_error(
        "run",
        json!({"argv": ["true"], "cwd": home.work(), "workers": "tls:127.0.0.1:1"}),
    );
    assert!(text.contains("69"), "{text}");
    assert!(text.contains("xcom doctor"), "{text}");
}

#[cfg(target_os = "linux")]
#[test]
fn run_places_a_program_it_is_given() {
    let home = Home::new("programs");
    let mut server = home.server();
    let prog = home.work().join("prog");
    std::fs::write(&prog, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&prog, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let script = r#"[ -n "$RUSTC_WRAPPER" ] && "$RUSTC_WRAPPER" "$0_PROG""#;
    let script = script.replace("$0_PROG", prog.to_str().unwrap());
    let out = server.tool(
        "run",
        json!({"argv": ["sh", "-c", script], "cwd": home.work(), "workers": "loopback",
               "programs": [prog]}),
    );
    let id = out["run_id"].as_str().unwrap().to_string();
    let ended = server.wait_ended(&id);
    assert_eq!(ended["xcom_exit"], 0, "{ended}");
    assert_eq!(
        ended["job"]["done"], 1,
        "the program was a process of the run: {ended}"
    );
}

// ---------- machines, runs, two servers ----------

#[test]
fn machines_lists_the_paired_devices_and_changes_nothing() {
    let home = Home::new("machines");
    let other = Home::new("machines-other");
    let id = String::from_utf8(other.xcom(&["id"]).output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_string();
    let added = home
        .xcom(&["trust", "add", &id, "--name", "lab-1", "--role", "worker"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(added.success());
    std::fs::write(
        home.state().join("seen"),
        json!({"workers": {id.clone(): {"address": "10.0.0.5", "port": 7620}}}).to_string(),
    )
    .unwrap();
    let files = |h: &Home| -> Vec<(String, Vec<u8>)> {
        let mut all: Vec<_> = std::fs::read_dir(h.state())
            .unwrap()
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| {
                (
                    e.file_name().into_string().unwrap(),
                    std::fs::read(e.path()).unwrap(),
                )
            })
            .collect();
        all.sort();
        all
    };
    let before = files(&home);
    let mut server = home.server();
    let out = server.tool("machines", json!({}));
    let devices = out["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1, "{out}");
    assert_eq!(devices[0]["name"], "lab-1");
    assert_eq!(devices[0]["device_id"], id.as_str());
    assert_eq!(devices[0]["roles"], json!(["worker"]));
    assert_eq!(devices[0]["last_seen_address"], "10.0.0.5:7620");
    assert_eq!(devices[0]["paired_via"], "manual");
    assert_eq!(files(&home), before, "machines wrote nothing");
    assert_results_conform(&mut server);
}

#[test]
fn machines_with_nothing_paired_is_an_empty_list() {
    let home = Home::new("machines-none");
    let mut server = home.server();
    let out = server.tool("machines", json!({}));
    assert_eq!(out["devices"], json!([]));
    assert!(!home.state().join("device.key").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn runs_lists_the_newest_first_and_honours_the_limit() {
    let home = Home::new("runs");
    let mut server = home.server();
    let a = server.start(&home, vec!["true".into()]);
    std::thread::sleep(Duration::from_millis(1100));
    let b = server.start(&home, vec!["true".into()]);
    server.wait_ended(&a);
    server.wait_ended(&b);
    let all = server.tool("runs", json!({}));
    let ids: Vec<&str> = all["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["run_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [b.as_str(), a.as_str()]);
    assert_eq!(all["runs"][0]["status"], "ended");
    assert_eq!(all["runs"][0]["command"], "true");
    let one = server.tool("runs", json!({"limit": 1}));
    assert_eq!(one["runs"].as_array().unwrap().len(), 1);
    assert_results_conform(&mut server);
}

#[cfg(target_os = "linux")]
#[test]
fn two_server_processes_give_the_same_answers() {
    let home = Home::new("two");
    let mut a = home.server();
    let mut b = home.server();
    let id = a.start(&home, home.units(4));
    // B never saw the start, and is asked while the run is live.
    let live = b.tool("status", json!({"run_id": id}));
    assert_eq!(live["run_id"], id.as_str());
    a.wait_ended(&id);
    for (tool, args) in [
        ("status", json!({"run_id": id})),
        ("events", json!({"run_id": id, "after": 3, "limit": 7})),
        ("output", json!({"run_id": id})),
        ("runs", json!({})),
        ("machines", json!({})),
    ] {
        let from_a = a.tool(tool, args.clone());
        let from_b = b.tool(tool, args);
        assert_eq!(from_a, from_b, "{tool}");
    }
    drop(a);
    let after = b.tool("status", json!({"run_id": id}));
    assert_eq!(
        after["status"], "ended",
        "the run outlives the server that started it"
    );
    assert_results_conform(&mut b);
}

// ---------- doctor, and the run tools off Linux ----------

#[test]
fn doctor_gives_this_machines_report_and_a_failed_check_is_not_a_tool_error() {
    let home = Home::new("doctor");
    let bin = home.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink(XCOM, bin.join("xcom")).unwrap();
    let mut server = home.server_with_path(&bin);
    let report = server.tool("doctor", json!({}));
    // Nothing paired, no bwrap on this PATH: each only warns, on every platform.
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["hosts"][0]["host"], "this machine");
    let checks = report["hosts"][0]["checks"].as_array().unwrap();
    let check = |name: &str| {
        checks
            .iter()
            .find(|c| c["check"] == name)
            .unwrap_or_else(|| panic!("no {name} in {report}"))
            .clone()
    };
    assert_eq!(check("device_key")["status"], "warn");
    assert_eq!(check("xcom_on_path")["status"], "pass", "{report}");
    let paired = check("worker_paired");
    assert_eq!(
        paired["status"], "warn",
        "a run with no worker still runs at home"
    );
    assert!(
        paired["fix"].as_str().unwrap().contains("xcom pair"),
        "{paired}"
    );
    if cfg!(target_os = "linux") {
        let bwrap = check("bwrap_userns");
        assert_eq!(bwrap["status"], "warn", "{bwrap}");
        assert!(
            bwrap["detail"]
                .as_str()
                .unwrap()
                .starts_with("bwrap is not on PATH"),
            "{bwrap}"
        );
        assert!(bwrap["fix"].as_str().unwrap().contains("bubblewrap"));
        // FUSERMOUNT_PATH or NixOS's wrapper may still find fusermount3.
        let fuse = check("fuse");
        assert!(
            fuse["status"] == "warn" || fuse["status"] == "pass",
            "{fuse}"
        );
    } else {
        assert_eq!(check("platform")["status"], "warn");
    }
    assert!(!home.state().join("device.key").exists());
    assert_eq!(server.tool_code("doctor", json!({"x": 1})), -32602);
    assert_results_conform(&mut server);

    let cli = home
        .xcom(&["doctor", "--json"])
        .env("PATH", &bin)
        .output()
        .unwrap();
    assert_eq!(cli.status.code(), Some(0));
    let cli: Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(
        cli, report,
        "the tool gives what `xcom doctor --json` prints"
    );

    let other = home.dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let fake = other.join("xcom");
    std::fs::write(&fake, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut shadowed = home.server_with_path(&other);
    let failed = shadowed.tool("doctor", json!({}));
    assert_eq!(failed["ok"], false, "{failed}");
    let on_path = failed["hosts"][0]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["check"] == "xcom_on_path")
        .unwrap()
        .clone();
    assert_eq!(on_path["status"], "fail", "{on_path}");
}

#[cfg(not(target_os = "linux"))]
#[test]
fn off_linux_the_run_tools_say_they_need_linux_and_name_doctor() {
    let home = Home::new("needs-linux");
    let mut server = home.server();
    let id = "20261117T142530-0123456789abcdef0123456789abcdef";
    for (tool, args) in [
        ("run", json!({"argv": ["true"]})),
        ("status", json!({"run_id": id})),
        ("events", json!({"run_id": id})),
        ("output", json!({"run_id": id})),
        ("cancel", json!({"run_id": id})),
        ("runs", json!({})),
    ] {
        let text = server.tool_error(tool, args);
        assert!(text.contains("need Linux"), "{tool}: {text}");
        assert!(text.contains("doctor"), "{tool}: {text}");
    }
    for (tool, args) in [
        ("run", json!({})),
        ("run", json!({"argv": []})),
        ("run", json!({"argv": ["true"], "cwd": "relative"})),
        ("status", json!({})),
        ("status", json!({"run_id": "../x"})),
        ("events", json!({"run_id": id, "limit": 0})),
        ("output", json!({"run_id": id, "stream": "stdin"})),
        ("cancel", json!({"run_id": id, "extra": 1})),
        ("runs", json!({"limit": 1000})),
    ] {
        assert_eq!(
            server.tool_code(tool, args.clone()),
            -32602,
            "{tool} {args}: checked as on Linux"
        );
    }
    let listed = server.rpc("tools/list", json!({}));
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 8);
}
