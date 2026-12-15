# xcom mcp: a stateless MCP server for runs

`xcom mcp` lets an agent start an xcom run, poll it and read its result, with no terminal and no session. It speaks the Model Context Protocol over standard input and output, version 2026-07-28. It keeps no state of its own: every call reads or writes the run directory that `docs/spec/events.md` defines. Two `xcom mcp` processes on one state directory give the same answers, and a run outlives the server that started it.

It runs on Linux and macOS. The run tools need Linux, as `xcom run` does; off Linux they check their arguments, then answer that they need Linux (see "Tools").

## Guidelines used

| Surface | Guideline | What it decides here |
|---|---|---|
| The protocol | MCP 2026-07-28, with SEP-2575 (stateless) | No `initialize`, no session. `server/discover`. Every request carries `_meta`. Error codes -32022 and -32021. |
| The tools | The MCP tools spec, 2026-07-28 | Names in `[A-Za-z0-9_.-]`. An `inputSchema` and an `outputSchema` for each tool. `structuredContent` plus the same JSON as text. Bad arguments are -32602; a failed execution is `isError`. |
| The transport | The MCP stdio transport | Newline-delimited JSON. Only protocol messages on stdout. Logs on stderr. Exit on end of stdin. |

## Designs

| | (a) Hand-written server over the run directory | (b) `rmcp`, the official Rust SDK | (c) The Tasks extension | (d) Tools that run `xcom top` and `xcom run` |
|---|---|---|---|---|
| What it is | About 1,600 lines on `serde_json` (`src/mcp/`, 340 of them the tool schemas): read a line, route, answer | The SDK's server, with `transport-io` | `tools/call` returns a task; `tasks/get` polls it | Each tool spawns the CLI and returns its output |
| Dependencies | None new | 37 new crates, tokio among them, and a second `sha2` and `getrandom` | As (a) or (b), plus an extension no host is shown to support | None new |
| Fits xcom | Yes: xcom has no async runtime, and the files are the state | The way most Rust MCP servers do it, at the price of an async runtime in a blocking program | The run directory is a durable task, but there is no `tasks/list`, so `runs` is a plain tool anyway | A process per poll; the CLI's text, not typed data |

The choice is (a), with start-then-poll tools. Reasons:

- `rmcp` is a fine crate (Apache-2.0, 3.10.0 released 2026-11-12, 32 open issues on its README). `cargo tree` on a probe crate with `rmcp` (no default features, `server` and `transport-io`) shows 60 packages besides the probe, of which 37 (`rmcp` and 36 more, `tokio` among them) are not in xcom's own tree of 82. Measured with `cargo tree -e normal` on a Linux builder. xcom ships one binary that it pushes to workers and checks by hash, so each crate grows what a worker must trust and fetch. The server is a line loop, a router and eight functions that read files; the crate would replace the line loop, the errors and the router, about 430 of the 1,600 lines.
- Whether `rmcp` is stateless by default is not confirmed by any source read here. A hand-written server makes statelessness a fact of the code.
- The Tasks extension is rejected for now. Without a host that supports it, a run would have no way to be followed. The portable pattern is `run`, then `status` and `events` until the run ends. The cost: no protocol-level task listing and no standard cancel.
- (d) is rejected: it spawns a process per poll and parses text that was made for people. The server links the same `RunDir` and `RunState` that `xcom top` uses, so the views cannot disagree.

`vet-dep` was run on `rmcp`: reject.

## Transport and statelessness

The only transport is stdio. Streamable HTTP is not built: it needs authentication, Origin checks and a listener, and a local agent needs none of them. On stdio the trust boundary is the user who started the server, and the 0700 run directory they own.

Each line on stdin is one JSON-RPC message. The server answers each request on its own thread and writes one line to stdout under a lock, so responses may come in any order and a slow `run` does not block a poll. A line over 1 MiB is answered with -32600 and skipped. A JSON-RPC batch (an array) is -32600. At end of stdin the server finishes the requests in flight, then exits 0. A message with no `id` is a notification: it gets no answer. Logs and failures go to stderr; stdout carries protocol messages and nothing else.

The server holds nothing between requests: no map of runs, no cache, no counter. The only writes are the run directory that `run` makes (through `xcom run --detach`) and `cancel.json`.

## Versions

| Request | Answer |
|---|---|
| `server/discover` | `supportedVersions: ["2026-07-28"]`, `capabilities: {"tools": {}}`, `instructions`, and `serverInfo` in the result `_meta` under `io.modelcontextprotocol/serverInfo`, as the spec has it since #3002. `_meta` is optional here: discovery is how a client learns the version, so it cannot require one. A `_meta` that names another version gets -32022. |
| Any other request with `io.modelcontextprotocol/protocolVersion` in `_meta` | The version must be `2026-07-28`, else -32022 with `data: {supported: ["2026-07-28"], requested}`. `clientCapabilities` must be present, else -32602. `clientInfo` is optional. |
| `initialize` | The legacy answer, for hosts that predate 2026. See below. |
| `ping` | `{}` when the request has no 2026 `_meta`; -32601 when it has, because 2026-07-28 removed `ping`. |
| `tools/list`, `tools/call` | As below. |
| Anything else with an `id` | -32601. |

-32021 (a missing client capability) is never returned. No tool needs a client capability: nothing here samples, elicits or asks for roots. A client that sends `"clientCapabilities": {}` can use every tool.

### The `initialize` fallback

A host from before 2026 sends `initialize`, then `notifications/initialized`, then requests with no `io.modelcontextprotocol/*` keys in `_meta`. A stateless server cannot remember the handshake, so it does not try:

1. `initialize` answers with the protocol version the client asked for when it is `2025-11-25`, `2025-06-18`, `2025-03-26` or `2024-11-05`, else `2025-11-25`. The result has `capabilities`, `serverInfo` at the top level (the old place) and `instructions`. It sets no state.
2. A request with no `io.modelcontextprotocol/*` key at all in `_meta` is a legacy request. It is served, and its result has the old shape: no `resultType`, no `ttlMs`, no `cacheScope`.
3. A request with some `io.modelcontextprotocol/*` key but no `protocolVersion` is malformed: -32602.

The cost is a deviation from SEP-2575, which says a request missing `_meta` fields must be rejected. A 2026 client that sends nothing at all is served as a legacy one instead of refused. The alternative, to answer `initialize` with an error, locks out Claude Code and the other hosts that still open with it, and gains nothing a stateless server can check. Both paths return the same JSON in `structuredContent` and in the text block, so a client that ignores `structuredContent` (2024-11-05) reads the text.

## Tools

Eight tools. Each has an `inputSchema` (`type: object`, `additionalProperties: false`) and an `outputSchema`; the schemas are the output of `tools/list`. A result carries `structuredContent` and the same JSON, compact, as one text block. Tool names and fields use `snake_case`.

| Tool | Annotations | Does |
|---|---|---|
| `run` | not read-only, destructive, not idempotent, open world | Starts a command in the background. |
| `status` | read-only, idempotent | The state of a run. |
| `events` | read-only, idempotent | The events of a run after a sequence number. |
| `output` | read-only, idempotent | The standard output or error of a detached run. |
| `cancel` | not read-only, destructive, idempotent | Asks a run to stop. |
| `runs` | read-only, idempotent | The recent runs. |
| `machines` | read-only, idempotent | The paired devices. |
| `doctor` | read-only, idempotent | This machine's checks, each failure with its fix. |

The server runs on Linux and macOS. Off Linux, `machines` and `doctor` work, the list still has all eight tools, and `run`, `status`, `events`, `output`, `cancel` and `runs` check their arguments as on Linux (a bad one is -32602), then answer `isError` with a text that says the run tools need Linux and to call `doctor` or run `xcom doctor`.

A host must not trust the annotations (the spec says so). Nothing here relies on them; they are hints for a host's prompt.

### run

| Input | Type | Meaning |
|---|---|---|
| `argv` | array of strings, at least one | The command and its arguments. Run directly, with no shell. |
| `cwd` | string, absolute | Where it starts. Default: the server's directory. |
| `workers` | string | `xcom run --workers`: `auto`, `loopback`, `tls:HOST[:PORT]`, an ssh host, comma-separated. Default `auto`. |
| `programs` | array of absolute paths | `xcom run --program`: programs besides rustc that the run may place. |

It runs `xcom run --detach --workers=WORKERS [--program=P]... -- ARGV...` in `cwd` and waits as `--detach` does: until the command has started or the run has failed. It returns:

| Field | Meaning |
|---|---|
| `run_id` | The id, 128 bits of randomness (see "Run ids"). |
| `run_dir` | The run's directory. It exists, and `start.json` is in it, before this returns. |
| `command_started` | True when the command had started. False only when `--detach` gave up waiting after 60 s and the run goes on. |

A run that cannot start (a named worker that refuses, a bad `--program`) is `isError` with xcom's own error text and exit status, and no id: a caller that has an id waits for a run that never existed. The next step in the text is the fix xcom printed, or, for exit 69, `xcom doctor`.

A `workers` item that is empty or begins with `-` is -32602: ssh would read it as an option. A relative `cwd`, a relative `programs` entry and a NUL byte in any argument are -32602 too.

### status

Input: `run_id`. Output: the object `xcom top --json` prints (`docs/spec/events.md`, "Snapshot": `status`, `command`, `job`, `machines`, `problems`, `exit`, `xcom_exit` and the rest), plus `cancel_requested`, a boolean. `status` is `starting`, `running`, `ended` or `died`. A finished run answers the same way as a live one.

### events

Input: `run_id`, `after` (integer, default 0), `limit` (integer 1 to 1000, default 200). Output: `events`, the lines of `events.ndjson` whose `seq` is above `after`, oldest first, at most `limit`; `next_after`, the `seq` of the last event returned, or `after` when none; `more`, true when events beyond `limit` exist; `ended`, true when `summary.json` exists.

To follow a run: call with `after` 0, then with `after` set to the last `next_after`, until `ended` is true and `more` is false. `seq` has no gaps, so no event is missed or repeated. The server checks `summary.json` before it reads the events, so `ended: true` means that the events it returned include `run_ended`. Only complete lines are read; a half-written last line waits for the next call.

### output

Input: `run_id`, `stream` (`stdout` or `stderr`, default `stdout`), `offset` (bytes, default 0), `limit` (bytes, 1 to 65536, default 8192). Output: `text` (UTF-8, cut at a character boundary), `offset`, `next_offset`, `size` (the file's size now), `ended`. Read on with `offset: next_offset` until `next_offset` equals `size` and `ended` is true; to see the end of a long log, set `offset` to `size` minus what you want. A run that was not detached has no log files: `isError`, saying that its output went to the terminal that started it.

### cancel

Input: `run_id`. It writes `cancel.json` in the run directory (once; a repeat keeps the first time) and sends SIGTERM to the run's process. xcom forwards the signal to the command and ends the run in order, as Ctrl-C does. Cancel is cooperative: a command that ignores SIGTERM goes on.

| `outcome` | When |
|---|---|
| `cancel-requested` | The run is live. It says nothing about whether the command has stopped. |
| `ended` | The run had already ended. The fields `exit`, `xcom_exit` and `signal` come from `summary.json`. Nothing is signalled. |
| `died` | The run's process is gone and it wrote no summary. Nothing is signalled, and the command may still run: the text says so. |

The result also has `signal_sent` (true only when this call sent the signal) and `message`, which says what to do next. The server never says "stopped". Only `summary.json` says a run is over: poll `status` until `ended`. The server signals only a process that is the run: its name is the same as this server's, it started at the time `start.json` records in `pid_start_ticks`, and for a detached run its environment names this run id. A pid that was reused by another program is left alone, even one that is another xcom of the same user: its start time differs, and `cancel` says `died` and signals nothing. A run that recorded no start time (an older xcom made it) is not signalled either: `cancel` fails and tells the caller to stop it by hand.

### runs

Input: `limit` (1 to 50, default 20). Output: `runs`, newest first: `run_id`, `status`, `command`, `started_unix_ms`, `elapsed_ms`, `problems`, `exit`, `xcom_exit`, `cancel_requested`. A run from before the long ids exists in the state directory but is not listed and not readable here (see below).

### machines

No input. Output: `devices`: `name`, `device_id`, `roles` (`worker`, `home`), `paired_via`, `paired_unix`, and `last_seen_address` (`IP:PORT` from the file `seen`, or null). It reads the trust store and `seen`. It makes no key, writes nothing and changes no trust: pairing needs a person at both machines (`docs/spec/security.md`), and no tool over MCP pairs, trusts or removes a device.

### doctor

No input. Output: the object `xcom doctor --json` prints for this machine: `ok`, and `hosts` with one entry, `this machine`, whose `checks` each have `check`, `status` (`pass`, `fail`, `warn`, `skip`), `detail` and `fix` (a string, or null). The checks are `device_key`, `trust_store`, `worker_paired` (a device paired as a worker; a `warn` when none is, since a run then stays at home), `xcom_on_path` (the `xcom` that PATH gives first is this server's binary; another one first fails, none only warns, since the Claude plugin's launcher also looks in `~/.cargo/bin`), and on Linux `bwrap_userns` and `fuse`, which only warn here because a home that places all its work on workers needs neither; off Linux, `platform` says that runs need Linux, as a `warn`. A `warn` can carry a `fix`. A failed check is not a tool failure: the result is not `isError`, and `ok` is false. The troubleshooting guide for each check is `docs/doctor-agent.md`.

## Errors

| Case | Answer |
|---|---|
| Not JSON | -32700, id null |
| Not a request object, a batch, a line over 1 MiB | -32600 |
| Unknown method | -32601 |
| Unknown tool, a missing or mistyped argument, an unknown argument, a `run_id` that is not an id, a bad `workers` item, a missing 2026 `_meta` field | -32602, naming the argument |
| Unsupported version | -32022 with `supported` and `requested` |
| A run id that is well formed and names no run; a run that did not start; no log files; a `cwd` that is not a directory | `isError: true`; the text says what happened and the next step (`runs` lists the ids) |

## Security

| Risk | What stops it |
|---|---|
| A path out of the run directory | No argument is a path to read. A tool reads fixed names (`start.json`, `pid`, `events.ndjson`, `summary.json`, `stdout.log`, `stderr.log`, `cancel.json`) under `runs/RUN_ID`, and `RUN_ID` is a strict pattern: `..`, `/`, a prefix or a lower-case mismatch is refused before any file is touched. The directory must be a real directory, not a link, and the log files are opened with `O_NOFOLLOW`. |
| Guessing a run id | The id was `YYYYMMDDTHHMMSS-` and four hex digits: the time is known, and the pid and clock left under 16 bits. An id is now `YYYYMMDDTHHMMSS-` and 32 hex digits from the system random source (`ring`): 128 bits. The server takes only the long form, and never a prefix. The directory is 0700, so this is a second layer. |
| A reused pid for `cancel` | See `cancel`. |
| `run` reads files | It starts xcom, which reads what it reads today. The server adds no file read. Its argument `programs` goes through the CLI's own check. |
| Pairing or trust changes | None. `machines` and `doctor` are read-only. |
| `doctor` runs programs | It looks up `xcom` and `bwrap` on PATH, and `fusermount3` as a worker's mount does (`FUSERMOUNT_PATH`, NixOS's wrapper, then PATH). On Linux it runs one probe, `bwrap --unshare-user --unshare-pid --unshare-net --die-with-parent --ro-bind / / -- XCOM --version`, where XCOM is the server's own binary by its absolute path: nothing from PATH runs inside, the view is read-only, and the probe is stopped after 10 s. It opens `/dev/fuse` and closes it. It reads the device key and the trust store, makes no key, writes nothing, and sends nothing over the network. |
| A tool that runs commands | `run` is marked destructive and open world. The Claude Code plugin asks before it (`plugins/xcom/`). |

## Not built

| What | Why |
|---|---|
| Streamable HTTP | See "Transport". |
| Progress notifications | Start-then-poll needs none, and a notification needs a request that stays open. |
| `subscriptions/listen`, resources, prompts | Nothing to push: a client polls. |
| Tasks extension | See "Designs". |
| A tool that reads any file of a run | Nothing asks for it, and each one is a path to confine. |

## What the code does

| Part | Where |
|---|---|
| The loop, the framing, the threads | `src/mcp/mod.rs` |
| Methods, versions, errors | `src/mcp/protocol.rs` |
| The tool router, and the needs-Linux answer | `src/mcp/tools.rs` |
| The run tools' arguments, checked on every platform | `src/mcp/args.rs` |
| Tool definitions and schemas | `src/mcp/schema.rs` |
| The run directory, confined | `src/mcp/store.rs` |
| `status`, `events`, `output`, `runs` | `src/mcp/reads.rs` |
| `run` and `cancel` | `src/mcp/start.rs`, `src/mcp/cancel.rs` |
| `machines` | `src/mcp/machines.rs` |
| `doctor`'s checks | `src/doctor_local.rs` |

The tests are `tests/mcp.rs`, through the real binary, with a loopback worker.
