# xcom wire protocol, spec v0

xcom is a protocol and tool for running work across your own machines. It places a whole, unmodified process on another machine when the process starts. The other machine serves the process's files from the machine that asked, and sends back stdout, stderr and the exit status.

This spec describes protocol version 5 (`PROTOCOL_VERSION`, `crates/xcom-proto/src/frame.rs::PROTOCOL_VERSION`). A team can build a compatible implementation from these files alone. The reference implementation is the Rust crate in this repository.

## Status and evidence

- Every byte layout comes from the reference source. A citation names a file and an item in it, such as `crates/xcom-proto/src/frame.rs::read_frame`. It carries no line number, so an edit to the file does not break it. `conformance/py/check_citations.py` checks that each cited file exists and still defines each cited item.
- Each claim about behavior cites that source.
- Text marked **PROPOSED for v6** is a design. No code implements it. It is not part of the protocol until adopted. The TLS transport in [security.md](security.md) and below is built; it is not marked.
- The hex examples come from a separate encoder written from the layouts in this spec. `conformance/py/check_spec_examples.py` decodes each one with the independent Python codec and compares it with the prose beside it. The golden vectors in `crates/xcom-proto/vectors/` are the bytes that the reference codec writes.
- Places where the code looks wrong for a public protocol are in [OPEN-ISSUES.md](OPEN-ISSUES.md). The spec describes the code as it is.
- Citations that start `crates/xcom-proto/` point into the codec crate of this repository. Citations that start `src/` point into the rest of the reference implementation.
- The design rules that this spec cites are in [rules.md](rules.md). Other files cite them as "rule N".

## Files

| File | Content |
|---|---|
| [framing.md](framing.md) | Frame layout and primitive encodings |
| [frames.md](frames.md) | The 14 frames, field by field |
| [files.md](files.md) | The 20 file frames, leases and the put protocol |
| [lifecycle.md](lifecycle.md) | State machine of each role, and every failure case |
| [versioning.md](versioning.md) | Version number today, and the PROPOSED v6 rules |
| [security.md](security.md) | Trust model today, including the TLS transport with device keys, and the PROPOSED v6 pairing by code |
| [rules.md](rules.md) | The design rules that other files cite |
| [vectors.md](vectors.md) | The format of the conformance vectors in `crates/xcom-proto/vectors/` |
| [scenarios.md](scenarios.md) | The format of the broker scenarios in `conformance/scenarios/broker/`: hostile workers and the outcome a broker MUST give |
| [run-log.md](run-log.md) | The run log that `xcom run --log` writes: one JSON line for each process, with a version |
| [events.md](events.md) | The event stream of `xcom run`, the snapshot of `xcom top --json`, and the run directory that a server reads: all versioned |
| [grant-profile.md](grant-profile.md) | The grant profile: the issuer contract for a broker that hands out workers, and the scenarios in `conformance/scenarios/grant/` |
| [OPEN-ISSUES.md](OPEN-ISSUES.md) | Code that needs a decision before the protocol is public |

## Roles

The protocol has three roles. A machine can host more than one role. In the reference implementation the broker and the stubs run on home, and the agent runs on the worker.

| Role | Runs on | Job |
|---|---|---|
| Stub | Home | Stands in for one process. Asks where the process runs. Either becomes the process or relays its output. |
| Broker | Home | Decides where each process runs. Relays frames. Serves home's files to workers. |
| Agent | Worker | Starts processes. Reports their output and exit. Shows home's files to them. |

The broker has an internal part, the home file service. The agent has an internal part, the worker file client. Both use the file frames in [files.md](files.md).

```
┌─ Home machine ───────────────────┐
│    ┌────────────────────────┐    │
│    │          stub          │    │
│    │ one per placed process │    │
│    └────────────────────────┘    │
│                 ▲                │
│     frames on a local socket     │
│                 ▼                │
│ ┌──────────────────────────────┐ │
│ │            broker            │ │
│ │ places, relays, serves files │ │
│ └──────────────────────────────┘ │
│                 ▲                │
└─────────────────╫────────────────┘
    frames on one ordered stream
                  ║
                  ║
┌─────────────────╫────────────────┐
│                 ▼                │
│ ┌──────────────────────────────┐ │
│ │            agent             │ │
│ │ starts and signals processes │ │
│ └───────────────┬──────────────┘ │
│                 │            ▲   │
│          starts, signals     │   │
│                 ▼            │   │
│      ┌────────────────┐      │   │
│      │ placed process │      │   │
│      │   unmodified   │      │   │
│      └─────────┬──────┘      │   │
│     reads and writes files   │   │
│                ▼  file requests  │
│           ┌──────────────────┴─┐ │
│           │    file client     │ │
│           │ shows home's files │ │
│           └────────────────────┘ │
└─ Worker machine ─────────────────┘

══▶ the frame stream between machines
```

### Transports

Both links carry the same framing ([framing.md](framing.md)). Each link is one reliable, ordered byte stream.

| Link | Reference transport | Source |
|---|---|---|
| Stub to broker | Unix stream socket. The path is in the `XCOM_SOCK` environment variable. | `src/stub.rs::SOCKET_VAR`, `src/stub.rs::exec` |
| Broker to agent, local | The agent's stdin and stdout. The broker starts the agent as a child process (`loopback`). | `src/broker/carrier.rs`, `open_loopback` |
| Broker to agent, ssh | The same, through `ssh`. A spec such as `worker`, or a worker from the worker source. | `src/broker/carrier.rs`, `open_ssh`; `src/remote.rs` |
| Broker to agent, TLS | The same stream inside TLS 1.3 with device keys. A spec `tls:HOST[:PORT]`, or a source candidate with `tls_port`. | `src/broker/carrier.rs`, `open_tls`; `src/tls.rs` |

The agent moves its frame stream off file descriptor 1 and points fd 1 at stderr. A stray print then cannot corrupt the stream (`src/agent.rs::take_stdout_for_frames`).

#### The transport interface

The broker runs unchanged over any transport. A transport gives it, for each worker, what `open` in `src/broker/carrier.rs` returns:

| Part | Contract |
|---|---|
| Writer | Bytes to the agent. Dropping it ends the stream toward the agent, as closing a child's stdin does. |
| Reader | Bytes from the agent. End of stream means the agent or the link is gone. |
| `serves_files` | True when the agent shows home's files, so home starts the file service. False only for `loopback`. |
| `stream_end_reason` | Why the reader ended: `agent_exit`, `ssh_dead` or `link_dead`. |
| `fence` | Cuts the worker off at once, so a lost worker cannot write home after the clean-up. |
| `has_ended` | True once the agent has ended. The broker waits for it, at most 10 s, after it closes the stream. |
| `shut_down` | Removes what a worker that has ended left. A worker that did not end in time is cut off with `fence` instead. |
| `abort` | Ends a worker whose agent failed to start. |

A new transport needs these and nothing else in the broker. `ssh_dead` and `link_dead` are the two ways a link, as against an agent, ends.

#### TLS transport

A worker listens with `xcom serve`. For each session it starts one agent, `xcom worker --stdio`, as the user that runs `xcom serve`, and carries the agent's stdio over the connection. This is how sshd starts a command per login. The alternative is one long-lived agent that serves every home. It needs a session id in every frame, so it changes the protocol, and it shares one account's mounts, cache and jobserver across homes. It was not chosen. The cost of one agent per session is a process per session and one more copy through a pipe.

After the handshake ([security.md](security.md)) and before the first frame, home sends `Open` and the worker answers `Reply`. Each is a 4-byte big-endian length, at most 65536, and that many bytes of JSON.

`Open`:

| Field | Type | Meaning |
|---|---|---|
| `transport` | u32 | 1. A worker that reads another number answers `ok: false`. |
| `view` | object or null | What ssh puts on the agent's command line: `uid`, `gid`, `hostname`, `rustup`, `roots` (absolute paths) and `aliases` (pairs of absolute paths). Null starts a plain agent with no view of home's files (`xcom doctor` uses it). |
| `programs` | array of paths | Programs besides rustc that the agent hashes for home. Absolute. |
| `nice` | i32, 0 to 19 | The agent's niceness. |
| `toolchain` | string or null | Home's `RUSTUP_TOOLCHAIN`. |

`Reply`: `ok` (bool) and `error` (string or null). On `ok: false` the worker closes the connection. The reasons are a bad `Open`, an agent that does not start, and `N sessions are running; the limit is N`.

After `Reply` with `ok: true`, every byte is the frame stream, from the agent's `Hello` on. The first frame the agent sends is `Hello` with version 5, as over ssh.

The process that carries a session is a pump (`src/pump.rs`). One thread owns the TLS connection and moves bytes to and from two local descriptors, so the broker's many writer threads and its one reader thread see an ordinary socket.

#### Worker source

A worker source prints one JSON object: `{"workers": [Candidate, ...], "pending": bool}` (`src/discover/source.rs::Listing`, `src/discover/source.rs::parse`). `pending` is required on every answer: `"pending": false` when the list is final, or `"pending": true` when more workers may follow. The field carries the transition logic: if it could be left out, a forgotten field would quietly degrade to running at home and never checking again. xcom refuses any non-object answer (such as a JSON array) or an object without a boolean `pending` field with an error that names the field and says how to fix it (`the worker source's answer has no "pending" field; a source must print "pending": false when its list is final, or true when more workers may follow`), and refuses any duplicate key anywhere in the JSON with an error naming the key. Readers MUST ignore unknown fields that are not duplicated. `{"workers": [], "pending": true}` is valid.

A source MUST exit after printing and MUST leave no process holding its stdout or stderr. At the end of the run, `xcom` kills any in-flight source process group and waits at most 1 s (`src/broker/pending.rs::STOP_TIMEOUT`) for the poller to finish reading before stopping its wait; it does not track a source's background helpers.

A worker source may offer a TLS worker. A candidate with `tls_port` is reached over TLS, and `device_id` is then required and pins the one device it must be. `login`, `worker_account` and `host_key` are not used. A worker source for ssh workers gives none of these fields, so it stays ssh. Only a non-pending first answer may list ssh workers: when the first answer has `"pending": true`, its workers and those of every later answer go through the late path, where a candidate without `tls_port` and `device_id` is left out (`xcom: worker NAME: a worker that joins after the start must be a TLS worker; left out`) with its `machine` event (`src/broker/pending.rs::dispatch_candidate`), and nothing is written to `known_hosts` for it (`src/discover/mod.rs::judge_late_tls`). Admission for a TLS candidate is: the device is paired as a worker, the port answers, and a plain agent says `Hello` with version 5 (`src/discover/mod.rs`, `examine_tls`).

When the first answer has `"pending": true`, `xcom run` starts the command at once and admits the workers listed in that answer and in later reads through the late path in the background, reading the source again every 100 ms (`src/broker/pending.rs::POLL_INTERVAL`) in a thread of its own until an answer is not pending or the command has ended. Each read dispatches every unseen candidate (by name, at most once) to the bounded late-admission pool (`src/broker/pending.rs::MAX_CONCURRENT_ADMISSIONS`, up to 8 concurrent admissions; extra candidates wait their turn) so a stalled endpoint does not delay healthy workers listed later, checks it with the same TLS admission checks (`src/discover/mod.rs::judge_late_tls` reads the trust store at that admission, so a worker trusted after `xcom` started is admitted), and adds each worker that starts to the broker (`src/broker/core.rs::Broker::add_worker`). Tool version probes run by late admission time out and are killed and reaped at timeout or shutdown (`src/fingerprint.rs::PROBE_TIMEOUT`). Placement sees each late worker from its first heartbeat on. A later read never removes a worker.

The start stop rule (`src/broker/policy.rs::stops_run`, `Selection::Source`: offered workers, none started) applies only when the first answer is not pending. A worker listed later that cannot be used is left out with `xcom: worker NAME: WHY; left out` and its `machine` event, and the run goes on. A later read that fails or prints bad JSON ends the polling, is reported once, and the run goes on with the workers it has.

## Terms

| Term | Meaning |
|---|---|
| home | The machine that starts the process and owns its files. |
| worker | A machine that runs a process for home. |
| placed process | A process that runs on a worker. |
| frame | One message: `len`, `tag`, body. |
| `id` | The process id of a frame. The broker assigns it. It starts at 1 (`src/broker/core.rs::Broker::wait_for_log`). |
| `req` | The request id of a file frame. The worker assigns it. It starts at 1 (`src/fs/client.rs::Client::new`). |
| export root | A directory tree of home that workers can see. |
| lease | Home's promise about a directory listing ([files.md](files.md)). |
| validator | The tuple that tells whether a cached file is current ([files.md](files.md)). |
| put | The worker sends the content of a file it wrote back to home. |
| rerun | Home runs a process again at home because its worker was lost. |

## One process, start to end

The diagram shows a process that the broker places on a worker.

```
┌──────┐                      ┌────────┐                      ┌───────┐
│ stub │                      │ broker │                      │ agent │
└───┬──┘                      └────┬───┘                      └───┬───┘
    ├──────── Spawn (id 0) ───────▶│                              │
    │◀╶ Placement (Remote, id N) ╶╶┤                              │
    │                              ├──────── Spawn (id N) ───────▶│
    │                              │◀───────── Started ───────────┤
    │                              │◀─ File requests and Stdout ──┤
    │                              ├╶╶╶╶╶╶╶╶ File replies ╶╶╶╶╶╶╶▶│
    │◀────── Stdout, Stderr ───────┤                              │
    │                              │◀────────── Stats ────────────┤
    │                              │◀─────────── Exit ────────────┤
    │◀─────────── Exit ────────────┤                              │
   ─┴─                            ─┴─                            ─┴─

╶╶▶ reply
```

[lifecycle.md](lifecycle.md) shows the same flow when the worker is lost.

## Scope

The wire protocol carries process start, output, exit, signals, load reports and file access. It does not define these parts. Each is a policy or mechanism of the reference implementation.

| Not in the protocol | Reference behavior | Source |
|---|---|---|
| Which processes are eligible | `rustc` with crate type `lib`, `rlib` or `proc-macro`, and any other program that the user opts in with `--program` or `XCOM_PLACE`. | `src/eligibility.rs::PLACEABLE_CRATE_TYPES`, `src/eligibility.rs::assess` |
| Where a process goes | The box with the highest expected rate. | `src/placement.rs::decide` |
| How the worker shows home's files | A FUSE mount. The placed process runs in a closed namespace with no network. | `src/fs/worker.rs`, `src/launcher.rs::Args::identity` |
| Job slots | A GNU make jobserver FIFO on each box. | `src/jobserver.rs` |

Two parts of the reference implementation leak into the wire format. They are listed in [OPEN-ISSUES.md](OPEN-ISSUES.md): the `rustc` fingerprint in `Hello`, and the `MAKEFLAGS` string in `Placement` and `Rerun`.

## Conformance language

The key words MUST, MUST NOT, REQUIRED, SHALL, SHALL NOT, SHOULD, SHOULD NOT, RECOMMENDED, NOT RECOMMENDED, MAY and OPTIONAL are to be read as in BCP 14 ([RFC 2119](https://www.rfc-editor.org/rfc/rfc2119), [RFC 8174](https://www.rfc-editor.org/rfc/rfc8174)). They carry this meaning only when they appear in capitals.

- A requirement marked MUST describes what the reference implementation does and what an interoperating peer needs. The cited source line shows the behavior.
- The phrase "the reference implementation" marks a behavior that is not a requirement. A conforming implementation MAY differ.
- A conforming **stub**, **broker** or **agent** follows every MUST in [framing.md](framing.md), [frames.md](frames.md), [files.md](files.md) and [lifecycle.md](lifecycle.md) that names its role.
- A conforming implementation of a role MUST speak protocol version 5.
