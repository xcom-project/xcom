# Frames

This file lists the 14 frames. Frame 11 (`File`) wraps the 20 file frames of [files.md](files.md). Field types are in [framing.md](framing.md).

Direction uses these letters: **S** stub, **B** broker, **A** agent. `S>B` means the stub sends and the broker receives.

| Tag | Name | Direction | Purpose |
|---|---|---|---|
| 1 | `Hello` | A>B | First frame of a session: version, tool versions, threads |
| 2 | `Spawn` | S>B, B>A | Start a process |
| 3 | `Started` | A>B | The process was started, with timings |
| 4 | `Stdout` | A>B, B>S | Output bytes |
| 5 | `Stderr` | A>B, B>S | Error output bytes |
| 6 | `Exit` | A>B, B>S | The process ended |
| 7 | `Signal` | S>B, B>A | Send a signal to the process |
| 8 | `Heartbeat` | A>B | The agent is alive, with load numbers |
| 9 | `Error` | A>B, B>S | The process could not run |
| 10 | `Placement` | B>S | Where the process runs |
| 11 | `File` | A>B, B>A | A file frame |
| 12 | `Rerun` | B>S | Run the process again at home |
| 13 | `Stats` | A>B | What the process cost, before its last frame |
| 14 | `Probe` | B>A | Measure the machine now |

Tags are defined in `crates/xcom-proto/src/frame.rs::tag`. The frame list is `crates/xcom-proto/src/frame.rs::Frame`.

## Frames a role does not expect

Direction is not checked when a frame is decoded. A role handles a decoded frame that it does not expect like this.

| Role | Receives | Action | Source |
|---|---|---|---|
| Agent | A frame other than `Spawn`, `Signal`, `Heartbeat`, `Probe` | If it has a file service, it passes the frame to that service. The service logs and ignores what it does not handle. Otherwise it logs and ignores the frame. | `src/agent.rs::serve_frames`, `src/fs/worker.rs::FsExtension::on_frame` |
| Broker (from an agent) | `Spawn`, `Signal`, `Probe`, `Placement`, `Rerun`, or a file frame that only home sends | MUST refuse it and treat the worker as hostile ([lifecycle.md](lifecycle.md), "Frames from a worker"). The same holds for a frame that names a process not live on that worker. | `src/broker/scope.rs`, `src/broker/core.rs::Broker::on_worker_frame`, `src/broker/core.rs::Broker::serve_file` |
| Broker (from an agent) | `Hello` after the first frame | Logs `sent an unexpected frame` and ignores it. | `src/broker/core.rs::Broker::handle_output` |
| Broker (from a stub) | Any frame except `Signal` after the first | Ignores it. | `src/broker/core.rs::Broker::on_stub_ended` |
| Stub | Any frame except `Stdout`, `Stderr`, `Rerun`, `Exit`, `Error` while it relays | Ignores it. | `src/stub.rs::relay` |

## Process ids

The stub does not know its process id. It sends `Spawn` with `id` 0 (`src/stub.rs::spawn_request`). The broker assigns the real id and returns it in `Placement` (`src/broker/core.rs::Broker::serve_stub`, `src/broker/core.rs::Broker::serve_remote`). The broker puts the real id in the `Spawn` it sends to the agent (`src/broker/core.rs::Broker::start_remote`). The stub does not read the id in later frames.

An id is unique within one broker run. The first id is 1 (`src/broker/core.rs::Broker::wait_for_log`).

---

## 1 `Hello`

Direction: A>B. Source: `crates/xcom-proto/src/frame.rs::Hello`, `crates/xcom-proto/src/frame.rs::encode_hello`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `version` | `u32` | The agent's protocol version. For this spec it is 5. |
| 2 | `fingerprints` | `map<string,string>` | A tool name to the version text of that tool. |
| 3 | `threads` | `u32` | The machine's threads. Each thread is one slot. |

**When sent.** The agent sends it first, before any other frame, after it creates its private directory and the jobserver (`src/agent.rs::serve_stdio_with`). The agent does not wait for a frame from the broker.

**Fields.**
- The reference agent fills `fingerprints` for `rustc`, `cc`, `clang` and `mold`. The text is the trimmed standard output of `rustc -vV`, `cc --version`, `clang --version` and `mold --version`. A tool that is missing, fails or prints non-UTF-8 has no entry (`src/fingerprint.rs::TOOLS`, `src/fingerprint.rs::version_of`).
- `threads` is the number of threads that the operating system reports, or 1 (`src/agent.rs::available_threads`).

**Broker rules.**
1. The broker MUST wait at most 10 seconds for the first frame. After that it refuses the worker with `no hello within 10s` (`src/broker/workers.rs::HELLO_TIMEOUT`, `src/broker/workers.rs::check_hello`).
2. The first frame MUST be `Hello`. Another frame gives `expected hello`. End of stream gives `agent exited before saying hello` (`src/broker/workers.rs::check_hello`).
3. The broker MUST refuse a `Hello` whose `version` differs from its own. The message is `speaks protocol X, home speaks Y` (`src/broker/workers.rs::check_hello`).
4. The reference broker also refuses a `Hello` with no `rustc` entry, or with a `rustc` text that differs from home's (`src/broker/workers.rs::check_hello`). This is a policy of the reference implementation. See issue 4 in [OPEN-ISSUES.md](OPEN-ISSUES.md).
5. The broker records which tools match (`src/fingerprint.rs::matching`) and uses the match when it decides where a process can run.
6. When the broker refuses a worker, it ends the agent and removes the worker from the run (`src/remote.rs::spawn_agent`, `src/broker/workers.rs::start`).

The agent never checks a version. Home sends no `Hello`. See [versioning.md](versioning.md).

Example (`version` 5, `rustc` to `rustc 1.99.1`, `threads` 12):

```
26 00 00 00 01 05 00 00 00 01 00 00 00 05 00 00 00 72 75 73 74 63 0c 00 00 00 72 75 73 74 63 20 31 2e 39 39 2e 31 0c 00 00 00
```

## 2 `Spawn`

Direction: S>B, then B>A. Source: `crates/xcom-proto/src/frame.rs::Spawn`, `crates/xcom-proto/src/frame.rs::encode_spawn`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `id` | `u64` | The process id. 0 from a stub. The broker's id from the broker. |
| 2 | `argv` | `list<bytes>` | The program and its arguments. |
| 3 | `cwd` | `bytes` | The working directory, as an absolute path at home. |
| 4 | `env` | `list<pair<bytes,bytes>>` | The complete environment. |
| 5 | `nice` | `i32` | The niceness of the stub at home. |

**S>B.** The stub sends one `Spawn` as the first frame on its socket. It fills `argv` from its own arguments, `cwd` from its working directory, `env` from its environment, and `nice` from its own niceness (`src/stub.rs::spawn_request`). The stub removes these variables from `env`: `XCOM_SOCK`, `SSH_AUTH_SOCK`, `SSH_AGENT_PID`, `SSH_CLIENT`, `SSH_CONNECTION`, `SSH_TTY`, `DISPLAY`, `WAYLAND_DISPLAY`, `DBUS_SESSION_BUS_ADDRESS`, `XDG_RUNTIME_DIR` and `XDG_SESSION_ID` (`src/stub.rs::SESSION_VARS`, `src/stub.rs::forwardable_env`). A stub SHOULD remove variables that belong to the login session of its user.

**B>A.** After a `Placement` with `Remote`, the broker first sends all pending file invalidations ([files.md](files.md)). It then sends `Spawn` with the broker's id (`src/broker/core.rs::Broker::relay_signals`).

**Agent rules.**
1. The agent MUST reject an empty `argv`. It answers with `Error` and the message `spawn request has an empty argv` (`src/agent.rs::Agent::spec_for`, `src/agent.rs::Agent::start`).
2. The agent MUST give the process exactly the environment in `env`, with one change. It removes `CARGO_MAKEFLAGS`, `MAKEFLAGS` and `MFLAGS`. It then sets `CARGO_MAKEFLAGS` and `MAKEFLAGS` to the worker's own jobserver (`src/agent.rs::Agent::spec_for`, `src/jobserver.rs::JOBSERVER_VARS`, `src/jobserver.rs::rewrite_env`). The reference launcher clears all other inherited variables (`src/launcher.rs::PlainLauncher`).
3. The agent MUST start the process with stdin closed (`/dev/null`), and with stdout and stderr connected to pipes that the agent reads (`src/agent.rs::Agent::spawn_child`). The protocol has no frame that carries stdin.
4. The agent MUST start the process in its own process group, so that a signal reaches the process and its children (`src/agent.rs::Agent::spawn_child`, `src/agent.rs::Agent::deliver`).
5. The agent SHOULD run the process at niceness `nice`. If the agent has no right to set a lower niceness, the process keeps the agent's niceness and still runs (`src/agent.rs::renice_self`).
6. The agent MUST end the process if the agent ends (`src/agent.rs::die_with`).
7. The agent waits for a job slot before it starts the process. The wait is the `queued_us` of `Started` (`src/agent.rs::Agent::run_process`).
8. When a process cannot start, the agent MUST send `Error`. It MUST NOT send `Started` or `Exit` for that id (`src/agent.rs::Agent::start`).

Example (`id` 7, `argv` `/bin/true -x`, `cwd` `/w`, `env` `K=v`, `nice` 10):

```
38 00 00 00 02 07 00 00 00 00 00 00 00 02 00 00 00 09 00 00 00 2f 62 69 6e 2f 74 72 75 65 02 00 00 00 2d 78 02 00 00 00 2f 77 01 00 00 00 01 00 00 00 4b 01 00 00 00 76 0a 00 00 00
```

## 3 `Started`

Direction: A>B. Source: `crates/xcom-proto/src/frame.rs::Frame`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `id` | `u64` | The process id. |
| 2 | `queued_us` | `u64` | Microseconds from the arrival of `Spawn` to the grant of a job slot. |
| 3 | `start_us` | `u64` | Microseconds from the grant of the slot to the exec of the program. |

**When sent.** Once per process, after the agent saw the exec of the program and before it starts to read output (`src/agent.rs::Agent::run_process`). Both times are durations measured on the worker with a monotonic clock (`src/agent.rs::Agent::run_process`). They do not need a shared clock.

**Broker rules.** The broker records the times and does not forward the frame to the stub (`src/broker/core.rs::Broker::serve_file`, `src/broker/core.rs::Broker::queue_rerun`, `src/broker/core.rs::Broker::rerun_at_home`). If the agent cannot send `Started`, it ends the process and sends `Error` (`src/agent.rs::Agent::run_process`).

Example (`id` 7, `queued_us` 12, `start_us` 340):

```
19 00 00 00 03 07 00 00 00 00 00 00 00 0c 00 00 00 00 00 00 00 54 01 00 00 00 00 00 00
```

## 4 `Stdout` and 5 `Stderr`

Direction: A>B, then B>S. Source: `crates/xcom-proto/src/frame.rs::Frame`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `id` | `u64` | The process id. |
| 2 | `bytes` | `bytes` | Output bytes. |

**When sent.** The agent reads each pipe and sends what it reads at once, in pieces of up to 65536 bytes (`src/agent.rs::OUTPUT_CHUNK`, `src/agent.rs::pump`). A receiver MUST accept any piece up to the frame limit. A piece can be empty in the decoder. The agent never sends one.

**Rules.**
- Bytes of one stream (stdout or stderr) arrive in order. The two streams have no order between them, because two threads read the pipes (`src/agent.rs::Agent::start_pumps`).
- Before the agent sends an output frame, it MUST send every file that the process wrote and has not yet put home ([rules.md](rules.md), rule 1, [files.md](files.md), `src/agent.rs::Agent::output_sender`).
- After the process exits, the agent MUST send all output that remains in the pipes before `Exit` (`src/agent.rs::Agent::run_process`).
- The broker forwards output to the stub only while the worker is alive (`src/broker/core.rs::Broker::on_worker_lost`).
- The stub writes the bytes to its own stdout or stderr. A closed reader does not stop the stub (`src/stub.rs::relay`, `src/stub.rs::write_out`).

Example (`Stdout`, `id` 7, `hi` and a new line):

```
10 00 00 00 04 07 00 00 00 00 00 00 00 03 00 00 00 68 69 0a
```

## 6 `Exit`

Direction: A>B, then B>S. Source: `crates/xcom-proto/src/frame.rs::Frame`, `crates/xcom-proto/src/frame.rs::encode_exit_status`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `id` | `u64` | The process id. |
| 2 | `kind` | `u8` | 0: the process ended with an exit code. 1: a signal ended it. |
| 3 | `value` | `i32` | The exit code, or the signal number. |

**When sent.** Once, after the process ended and after all its output. `Stats` comes immediately before it (`src/agent.rs::Agent::send_last`). An exit that has neither a code nor a signal is sent as code -1 (`src/agent.rs::exit_status_of`).

**Stub rules.** For kind 0 the stub exits with `value`. For kind 1 the stub raises the same signal on itself, so that its parent sees the same death (`src/stub.rs::relay`, `src/signals.rs::reraise`). Signal numbers are not portable. See issue 10 in [OPEN-ISSUES.md](OPEN-ISSUES.md).

Example (`id` 7, code 0):

```
0e 00 00 00 06 07 00 00 00 00 00 00 00 00 00 00 00 00
```

## 7 `Signal`

Direction: S>B, then B>A. Source: `crates/xcom-proto/src/frame.rs::Frame`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `id` | `u64` | The process id. The broker ignores it when it comes from a stub. |
| 2 | `signo` | `i32` | A signal number. |

**S>B.** The stub installs handlers for `SIGINT` and `SIGTERM` and forwards each as `Signal` with `id` 0 (`src/stub.rs::forward_signals`). The broker takes the process id from the connection, not from the frame (`src/broker/core.rs::Broker::on_stub_ended`).

**B>A.** The broker sends `Signal` with the real id. It also sends `SIGKILL` when the stub's connection ends before the process ends (`src/broker/core.rs::Broker::on_stub_ended`, `src/broker/core.rs::Broker::on_worker_frame`).

**Agent rules.**
- The agent MUST send the signal to the process group of the process (`src/agent.rs::Agent::deliver`).
- A signal for an id that the agent does not run is ignored (`src/agent.rs::Agent::signal`).
- A signal that arrives before the process has a pid is kept and sent when the pid exists. The agent keeps one signal. A later signal replaces an earlier one (`src/agent.rs::Agent::signal`, `src/agent.rs::Agent::record_pid`). See issue 19 in [OPEN-ISSUES.md](OPEN-ISSUES.md).
- A signal number that the agent does not know is logged and dropped (`src/signals.rs::send_group`).

Example (`id` 7, signal 15):

```
0d 00 00 00 07 07 00 00 00 00 00 00 00 0f 00 00 00
```

## 8 `Heartbeat`

Direction: A>B. Accepted and ignored in B>A. Source: `crates/xcom-proto/src/frame.rs::Frame`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `capacity_milli` | `u32` | The capacity of the machine, in thousandths of a thread. [Rule 5](rules.md). |
| 2 | `running` | `u32` | The processes placed on the machine now, including those that wait for a slot. |
| 3 | `speed_milli` | `u32` | The speed of one thread, in thousandths of millions of spin iterations per CPU second. 0 means the agent has not measured it yet. |

**When sent.** The agent reads the scheduler time of its processes every second. It sends a heartbeat every second reading, that is, every 2 seconds (`src/agent.rs::SAMPLE_EVERY`, `src/agent.rs::BEAT_EVERY_SAMPLES`, `src/agent.rs::start_sampler`). It also sends one at once after it answers a `Probe` (`src/agent.rs::Agent::probe_first`). Once the agent has measured its speed, `speed_milli` is at least 1 (`src/agent.rs::Agent::beat`). A value too large for `u32` saturates (`src/agent.rs::milli`).

**Broker rules.**
- Every frame from an agent, of any type, shows that the agent is alive (`src/broker/core.rs::Broker::route_worker_frames`). The broker MUST treat a worker as lost when it has heard no frame for a timeout. The reference timeout is 10 seconds (`src/broker/core.rs::HEARTBEAT_TIMEOUT`, `src/broker/core.rs::Broker`, `src/broker/core.rs::Broker::watch_heartbeats`, `src/broker/core.rs::Broker::serve_stub`).
- The broker uses `capacity_milli` and `speed_milli`. It ignores `running`, because its own count is current at placement time (`src/broker/core.rs::Broker::handle_output`).
- An agent SHOULD send a heartbeat at least every 2 seconds, so that the reference timeout does not expire.

Example (`capacity_milli` 4800, `running` 3, `speed_milli` 612500):

```
0d 00 00 00 08 c0 12 00 00 03 00 00 00 94 58 09 00
```

## 9 `Error`

Direction: A>B, then B>S. Source: `crates/xcom-proto/src/frame.rs::Frame`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `id` | `u64` | The process id. |
| 2 | `message` | `string` | A text for a person. It has no error code. |

The tag has two uses. See issue 8 in [OPEN-ISSUES.md](OPEN-ISSUES.md).

| Direction | Meaning | Receiver action | Source |
|---|---|---|---|
| A>B | The agent could not run the process. The worker is not lost. | The broker runs the process again at home, with the reason `spawn_error`, or `unexported_path` if the process is tainted ([files.md](files.md), "What a run exports"). | `src/agent.rs::Agent::start`, `src/broker/core.rs` (`handle_output`) |
| B>S | The process failed and the broker will not rerun it. | The stub prints `xcom: ` and the message to stderr and exits with 125. | `src/broker/core.rs::Broker::nothing_left_on`, `src/stub.rs::relay`, `src/stub.rs::fail` |

The agent sends `Stats` before `Error` when it has a file service (`src/agent.rs::Agent::send_last`). Its times are zero in that case (`src/agent.rs::Agent::send_last`).

Example (`id` 7, `no`):

```
0f 00 00 00 09 07 00 00 00 00 00 00 00 02 00 00 00 6e 6f
```

## 10 `Placement`

Direction: B>S. Source: `crates/xcom-proto/src/frame.rs::Frame`, `crates/xcom-proto/src/frame.rs::encode_body`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `id` | `u64` | The broker's process id. |
| 2 | `place` | `u8` | 0 `Home`: run at home. 1 `Remote`: run on a worker. |
| 3 | `reason` | `string` | Why the broker chose this place. Informational. |
| 4 | `jobserver` | `string` | For `Home`, the `MAKEFLAGS` of home's jobserver. Empty for `Remote`. |

**When sent.** Once, as the reply to the first `Spawn` of the stub (`src/broker/core.rs::Broker::serve_home`, `src/broker/core.rs::Broker::serve_remote`).

**Stub rules.**
- A stub MUST wait for `Placement` after it sends `Spawn`. If the next frame is not `Placement`, or the read fails, the stub runs the process at home and prints `xcom: broker did not answer` (`src/stub.rs::exec`, `src/stub.rs::ask_placement`).
- For `Home`, the stub replaces itself with the process (`exec`). It sets `CARGO_MAKEFLAGS` and `MAKEFLAGS` to `jobserver` and removes `MFLAGS`, unless `jobserver` is empty (`src/stub.rs::exec_home_under`, `src/rerun.rs::use_jobserver`). The connection is close-on-exec and ends at the exec (`src/stub.rs::exec`).
- For `Remote`, the stub relays frames until the process ends ([lifecycle.md](lifecycle.md)).

**Reasons.** The reference broker writes `forced_home`, `no_worker`, `highest_rate`, `home_highest_rate`, `forced_remote`, or an ineligibility code such as `crate_type_bin` (`src/placement.rs::decide`, `src/eligibility.rs::Ineligible`). The stub ignores the reason (`src/stub.rs::ask_placement`). See issue 7.

Example (`id` 3, `Remote`, `highest_rate`, empty `jobserver`):

```
1e 00 00 00 0a 03 00 00 00 00 00 00 00 01 0c 00 00 00 68 69 67 68 65 73 74 5f 72 61 74 65 00 00 00 00
```

## 11 `File`

Direction: A>B and B>A. Source: `crates/xcom-proto/src/frame.rs::Frame`, `crates/xcom-proto/src/frame.rs::encode_body`, `crates/xcom-proto/src/frame.rs::decode_body`.

The body is one file frame: a file frame tag (`u8`) and its fields. [files.md](files.md) lists all 20.

**Broker rules.** The broker MUST apply the frames of one worker in stream order. It handles reads on other threads. It applies a change before it reads the next frame. So the writer's output and exit, which follow the change, arrive after it (`src/broker/files/mod.rs::FileService::accept`). The broker ignores a `File` frame from a worker that has no file service (`src/broker/core.rs::Broker::on_started`, `src/broker/core.rs::Broker::on_stats`).

## 12 `Rerun`

Direction: B>S. Source: `crates/xcom-proto/src/frame.rs::Frame`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `id` | `u64` | The broker's process id. |
| 2 | `reason` | `string` | Why the broker reruns the process. |
| 3 | `jobserver` | `string` | The `MAKEFLAGS` of home's jobserver, as in `Placement`. |

**When sent.** Once, when the worker of a remote process is lost, when the agent sent `Error` for the process, or when a tainted process ended. It is the last frame that the broker sends on that connection. The broker sends all output of the lost process before it (`src/broker/core.rs::Broker::rerun_at_home`, `src/broker/core.rs::Broker::forward`, `src/broker/core.rs::Broker::nothing_left_on`).

**Reasons.** The reference broker writes the loss reason (`agent_exit`, `heartbeat_timeout`, `decode_error`, `ssh_dead`, `link_dead`, `put_failed`, `protocol_violation`), `forced`, `spawn_error`, or `unexported_path` (`src/broker/workers.rs::LossReason::as_str`, `src/broker/workers.rs::WorkerLink`, `src/broker/core.rs::Broker::clean_up_before_rerun`).

**Stub rules.** The stub runs the process again at home. It drops from the new output the bytes it has already forwarded. [lifecycle.md](lifecycle.md) gives the details (`src/stub.rs::relay`, `src/rerun.rs::Replay`, `src/rerun.rs::run`).

Example (`id` 3, `agent_exit`, `jobserver` `-j`):

```
1d 00 00 00 0c 03 00 00 00 00 00 00 00 0a 00 00 00 61 67 65 6e 74 5f 65 78 69 74 02 00 00 00 2d 6a
```

## 13 `Stats`

Direction: A>B. Source: `crates/xcom-proto/src/frame.rs::FileStats`, `crates/xcom-proto/src/frame.rs::Frame`, `crates/xcom-proto/src/frame.rs::encode_stats`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `id` | `u64` | The process id. |
| 2 | `put_bytes` | `u64` | Bytes of the process's files that the worker put home. |
| 3 | `put_us` | `u64` | Microseconds that the puts took. |
| 4 | `home_requests` | `u64` | File requests that went home for the process. |
| 5 | `home_wait_us` | `u64` | Microseconds that the process waited for the replies. |
| 6 | `cold_misses` | `u64` | Content fetches that the cache could not serve. |
| 7 | `cold_miss_us` | `u64` | Microseconds that the cold misses took. |
| 8 | `run_us` | `u64` | Microseconds from the exec to the exit of the process. |
| 9 | `flush_us` | `u64` | Microseconds from the exit to the moment the `Exit` frame leaves. |

**When sent.** Once, immediately before `Exit` or `Error`, and only by an agent that has a file service. A loopback agent with no file service sends none (`src/agent.rs::Agent::send_last`). A broker MUST accept a process that ends with no `Stats`. Times are on the worker's clock and are durations. Wait times are summed over the threads of the process (`crates/xcom-proto/src/frame.rs::FileStats`).

**Broker rules.** The broker records the numbers for its log. It does not forward them (`src/broker/core.rs::Broker::rerun_at_home`).

Example (`id` 3, values 1 to 6, then `run_us` 7 and `flush_us` 8):

```
49 00 00 00 0d 03 00 00 00 00 00 00 00 01 00 00 00 00 00 00 00 02 00 00 00 00 00 00 00 03 00 00 00 00 00 00 00 04 00 00 00 00 00 00 00 05 00 00 00 00 00 00 00 06 00 00 00 00 00 00 00 07 00 00 00 00 00 00 00 08 00 00 00 00 00 00 00
```

## 14 `Probe`

Direction: B>A. Source: `crates/xcom-proto/src/frame.rs::Frame`, `crates/xcom-proto/src/frame.rs::decode_body`.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `nice` | `i32` | The niceness at which the agent measures its speed. |

**When sent.** Once per session, before the first placement (`src/broker/workers.rs::WorkerLink::ask_for_probe`, `src/broker/workers.rs::WorkerLink::probe_pending`, `src/broker/core.rs::Broker::home_machine`). The agent runs one spinner per slot for 200 ms at that niceness. It records the speed and answers with a `Heartbeat` at once (`src/agent.rs::Agent::probe_first`). The broker waits up to 3 seconds for the answer and then goes on (`src/broker/workers.rs::PROBE_WAIT`, `src/broker/workers.rs::WorkerLink::shut_down`).

Example (`nice` 10):

```
05 00 00 00 0e 0a 00 00 00
```
