# Lifecycle and failure cases

This file gives the state machine of each role and the action of each role in every failure case. Frame layouts are in [frames.md](frames.md) and [files.md](files.md).

A **stream error** is any of these ([framing.md](framing.md)):

- End of stream inside a frame.
- A length out of range.
- An unknown tag.
- A truncated field.
- Trailing bytes.
- A string that is not UTF-8.
- An unknown enumeration code.

These are the codec checks of [framing.md](framing.md), "Codec checks and receiver checks". A frame that is well formed and wrong in meaning is not a stream error.

After a stream error a receiver MUST NOT read the stream again. The reference implementation cannot find the next frame boundary and does not try (`src/broker/core.rs::Broker::route_worker_frames`, `src/broker/core.rs::Broker::watch_home_capacity`, `src/agent.rs::serve_frames`).

## Stub

The stub runs one process. Its exit code is the exit code of that process.

| State | Event | Action | Next state |
|---|---|---|---|
| Start | `XCOM_SOCK` is not set | Run the program at home with `exec`. | End |
| Start | Connect to the socket fails | Print `broker at … unreachable`. Run at home. | End |
| Start | Connected | Send `Spawn` with `id` 0. | Awaiting placement |
| Awaiting placement | `Placement` `Home` | Replace the stub with the program. Use the `jobserver` string. | End |
| Awaiting placement | `Placement` `Remote` | Forward `SIGINT` and `SIGTERM` as `Signal`. | Relaying |
| Awaiting placement | Any other frame, or a read error, or end of stream | Print `broker did not answer`. Run at home. | End |
| Relaying | `Stdout`, `Stderr` | Write the bytes to own stdout or stderr. Add them to the forwarded buffer of that stream. | Relaying |
| Relaying | `Exit` code `c` | Exit with `c`. | End |
| Relaying | `Exit` signal `s` | Raise `s` on itself. | End |
| Relaying | `Error` | Print `xcom: ` and the message. Exit with 125. | End |
| Relaying | `Rerun` | Run the program at home (see below). | Rerunning |
| Relaying | Any other frame | Ignore it. | Relaying |
| Relaying | End of stream | Print `broker closed the connection before the process ended`. Exit with 125. | End |
| Relaying | Stream error | Print `broker connection broken`. Exit with 125. | End |
| Rerunning | The program ends | Exit with its code, or raise its signal. Exit with 125 if its output diverged. | End |

Sources: `src/stub.rs::exec`, `src/stub.rs::ask_placement`, `src/stub.rs::relay`.

**Exit codes of the stub.** 125: xcom itself failed. 127: the program was not found. 126: the program could not be run for another reason. These follow the codes of `env` and `timeout` (`src/stub.rs::XCOM_FAILED`, `src/stub.rs::fail_exec`).

**Running at home without the broker.** If the broker cannot answer, the stub MUST run the process at home. The user then gets the build, only without placement (`src/stub.rs::exec`).

**Writing output.** A reader that has gone away MUST NOT stop the stub. The exit code still has to reach the caller (`src/stub.rs::write_out`).

**Signals.** While relaying, a stub forwards `SIGINT` and `SIGTERM` to the broker as `Signal`. While it reruns the process, it sends them to the process id of the rerun (`src/stub.rs::forward_signals`).

### Rerun at home

The stub keeps every byte it wrote to stdout and to stderr. When `Rerun` arrives, the stub runs the program with the same `argv` and environment as a placement at home. If `jobserver` is not empty, it sets `CARGO_MAKEFLAGS` and `MAKEFLAGS` to it and removes `MFLAGS` (`src/rerun.rs::use_jobserver`, `src/rerun.rs::run`).

For each stream the stub compares the new output with the bytes it forwarded already:

1. The stub drops the new bytes while they equal the forwarded bytes at the same position.
2. After the forwarded prefix, the stub writes new bytes as they come.
3. If a new byte differs from the forwarded byte at that position, the stub stops writing that stream. It lets the program finish.
4. If the stream ends before the forwarded prefix is complete, this is also a divergence.
5. After a divergence, the stub prints a message that names the stream and the byte position, and exits with 125. The caller never reads corrupt output.

Sources: `src/rerun.rs::Replay`, `src/rerun.rs::Replayed`. The tests are in `src/rerun.rs`.

**Condition on the process.** A rerun only works if the process writes the same bytes up to the point of loss. A process whose output depends on time or randomness can diverge. Then the stub fails the process. This is the safe result.

## Broker

### Worker states

| State | Event | Action | Next state |
|---|---|---|---|
| Starting | The broker starts the agent | Start a local child, or `ssh` and the agent, or a session over TLS ([security.md](security.md)). Create the file service. | Awaiting hello |
| Starting | Start fails | Print `worker NAME … left out`. Leave the worker out. | Out |
| Awaiting hello | `Hello` that passes the checks | Record `threads` and matching tools. | Live |
| Awaiting hello | No frame in 10 s, the wrong first frame, end of stream, or a failed check | Refuse the worker. End the agent. | Out |
| Live | Frame from the agent | Record the time. Check the frame ("Frames from a worker"). Handle the frame. | Live |
| Live | A frame the worker may not send | Record the violation. Run the loss procedure with `protocol_violation`. | Lost |
| Live | Loss event | Run the loss procedure. | Lost |
| Live | End of the run | Close the agent's stdin. Wait for it to end, at most 10 s. | Closed |
| Live | End of the run, and the agent has not ended in 10 s | Mark the worker lost with `shutdown_timeout`. Cut it off and kill the agent. Write the `machine` event and print one line. | Lost |
| Lost | Any event | None. Only the first loss event acts. | Lost |

Sources: `src/broker/workers.rs::start`, `src/broker/workers.rs::file_service`, `src/broker/workers.rs::HelloMismatch::fmt`, `src/broker/core.rs::Broker::route_worker_frames`, `src/broker/core.rs::Broker::watch_home_capacity`, `src/broker/mod.rs::start_workers`.

If no worker is live, the broker prints `no reachable worker; running everything at home` and every process runs at home (`src/broker/mod.rs::start_workers`).

### Process states

| State | Event | Action | Next state |
|---|---|---|---|
| Received | First frame of a stub connection is `Spawn` | Choose a place. Count the process against it. | Placed |
| Received | The first frame is anything else, or a read error | Close the connection. | End |
| Placed (home) | The place is `Home` | Take a slot of home's jobserver. Send `Placement` `Home`. Wait until the process ends. | End |
| Placed (worker) | The place is `Remote` | Send `Placement` `Remote`. Drain invalidations. Send `Spawn`. | Running |
| Running | `Started` | Record the times. | Running |
| Running | `Stdout`, `Stderr` | Forward to the stub if the worker is live and the process is not tainted ([files.md](files.md), "What a run exports"). Drop it if the process is tainted. | Running |
| Running | `Stats` | Record the numbers. | Running |
| Running | `Exit`, process not tainted, no output dropped | Forward to the stub. Close the stub's link. | End |
| Running | `Exit`, output of the process dropped after the loss | Do not forward it. Run the process again at home with the reason of the loss. | Rerun |
| Running | `Exit` or `Error`, process tainted | Do not forward it. Run the process again at home with the reason `unexported_path`, and log the paths withheld while it ran. | Rerun |
| Running | `Error` from the agent | Run the process again at home (see below). | Rerun |
| Running | The worker is lost | Run the process again at home. | Rerun |
| Running | `Signal` from the stub | Send `Signal` with the process's id to the agent. | Running |
| Running | The stub's connection ends | Send `Signal` `SIGKILL` to the agent for the id. | Orphaned |
| Rerun | The stub's connection ends | Clean up (phase 2). | End |

Sources: `src/broker/core.rs::Broker::serve_stub`, `src/broker/core.rs::Broker::place`, `src/broker/core.rs::Broker::serve_home`, `src/broker/core.rs::Broker::start_remote`, `src/broker/core.rs::Broker::on_stub_ended`, `src/broker/core.rs::Broker::on_worker_frame`, `src/broker/core.rs::Broker::queue_rerun`, `src/broker/core.rs::Broker::forward`, `src/broker/core.rs::Broker::nothing_left_on`, `src/broker/core.rs::Broker::log_line`, `src/broker/core.rs::Broker::workers_seen`.

**Placement waits.** If no machine that may run the process has a free slot, the process waits. When the run ends it stops waiting and is not placed; it gets its end like any other process still there ([events.md](events.md), [run-log.md](run-log.md)). It looks again at least every second (`src/broker/core.rs::SLOT_RECHECK`, `src/broker/core.rs::PROBE_POLL`, `src/broker/core.rs::Broker::place`, `src/broker/core.rs::Broker::measure_first`).

**First probe.** Before the first placement, the broker asks every live worker for a probe and probes home. It waits at most 3 seconds for each worker (`src/broker/core.rs::Broker::home_machine`, `src/broker/workers.rs::PROBE_WAIT`).

**Home placement.** The broker finds the stub's process by the peer credentials of the socket and waits for it with a process file descriptor. If that is not possible, it waits for the end of the stream at the `exec` (`src/peer.rs::PeerProcess::of`, `src/peer.rs::PeerProcess`, `src/broker/core.rs::Broker::serve_home`, `src/broker/core.rs::Broker::serve_remote`).

**Orphans.** A stub that disappears takes its process with it. The broker sends `SIGKILL`. The process and its output are dropped (`src/broker/core.rs::Broker::on_stub_ended`, `src/broker/core.rs::Broker::on_worker_frame`).

### Loss procedure

A worker is lost on one of these events. Only the first call acts (`src/broker/core.rs::Broker::rerun_at_home`).

| Reason code | Event | Source |
|---|---|---|
| `agent_exit` | The agent's stream ended and the agent itself died. | `src/broker/workers.rs::WorkerLink::stream_end_reason`, `src/broker/carrier.rs::SshAgent::client_was_killed` |
| `ssh_dead` | The stream ended and the ssh master died or the ssh client was killed. | `src/broker/carrier.rs`, `SshAgent` |
| `link_dead` | The stream ended because the TLS connection broke, and the worker did not close it. A worker that revoked this home mid-run also cuts the connection, so this is its reason too ([security.md](security.md), "Revocation"). | `src/broker/carrier.rs`, `TlsAgent` |
| `heartbeat_timeout` | The broker heard no frame for 10 s. | `src/broker/core.rs::Broker::watch_heartbeats`, `src/broker/core.rs::Broker::serve_stub` |
| `decode_error` | A stream error on the agent's stream. | `src/broker/core.rs::Broker::route_worker_frames`, `src/broker/core.rs::Broker::watch_home_capacity` |
| `put_failed` | Home could not apply a put. | `src/broker/core.rs::Broker::on_started`, `src/broker/core.rs::Broker::on_worker_lost` |
| `protocol_violation` | The worker sent a frame it may not send ("Frames from a worker"). | `src/broker/core.rs::Broker::route_worker_frames`, `src/broker/scope.rs` |
| `shutdown_timeout` | At the end of the run the agent did not end within 10 s of its stream closing. No process is left to rerun: the command has ended. | `src/broker/workers.rs`, `WorkerLink::shut_down` |

The broker MUST then do these steps in order. Steps 2 and 5 keep an orphaned worker from writing to home.

1. Mark the worker lost. Place nothing more on it. The state is for the rest of the run.
2. Cut the worker off. Drop all later file frames from it. Close the broker's end of the stream. Close the transport so that the worker's file view ends. End the agent's local process and wait for it (`src/broker/workers.rs::WorkerLink::fence`, `src/broker/workers.rs::WorkerLink::speed`, `src/broker/files/mod.rs::FileService::accept`).
3. Remove the worker's slots from the shared jobserver as the tokens return (`src/jobserver.rs::SharedJobserver::retire`).
4. Wake the processes that wait for a slot.
5. For each process on the worker, queue a `Rerun` behind the frames already queued for that process (`src/broker/core.rs::Broker::rerun_at_home`, `src/broker/core.rs::Broker::forward`).

Output frames from a lost worker are not forwarded. Its files may not have reached home, and the rerun writes the output again (`src/broker/core.rs::Broker::on_worker_lost`).

The broker keeps what it dropped in the order of the stream. An `Exit` or `Error` of a process MUST NOT be forwarded if the broker dropped any earlier output of that process. A forwarded `Exit` would give the stub a whole run with output missing. The process runs again at home, with the reason of the loss. An `Exit` the broker read before the loss, with no output of its process dropped, is the real end of the process and is forwarded. A stub therefore reads either every frame of its process up to its `Exit`, or `Rerun`.

### Frames from a worker

A worker is not trusted ([security.md](security.md)). A worker may speak only of the processes it was given. The broker checks every frame that a worker sends, before it acts on any part of it (`src/broker/scope.rs`, `src/broker/core.rs::Broker::on_worker_frame`, `src/broker/core.rs::Broker::serve_file`).

**Scope.** A process id is scoped to the worker session it was placed on. The id is **live** on that worker from just before the broker sends its `Spawn`. It stops being live when the broker reads its `Exit` or its `Error` from that worker, or when the broker reruns it at home or ends its route. An id stays out of scope for the rest of the run.

The broker MUST take a frame from worker W that names process X only if X is live on W. These frames name a process:

| Frame | The process it names |
|---|---|
| `Started`, `Stdout`, `Stderr`, `Exit`, `Error`, `Stats` | `id` |
| `File` with `Create`, `Mkdir` or `Put` | `writer`, if it is not `null` |

The broker MUST end the scope of X when it reads `Exit` or `Error` for X, in stream order. The next frame on the stream MUST then find X ended, even if the broker has not yet sent the exit to the stub.

Other file requests name no process. `Dir`, `Get`, `Stat` and `Roots` read the exports. `Rename`, `Unlink`, `Rmdir`, `SetAttr` and the `Chunk` of a put carry no `writer`. A `req` is the worker's own number on its own stream, and names nothing of another worker ([files.md](files.md), "Request ids").

**Read scope.** A file request is scoped by run, not by process. The broker MUST take a file request from worker W only while a run has a live process on W, and MUST check its paths against that run's roots. It checks both after the checks above, in stream order ([files.md](files.md), "Read scope"). So a worker reads nothing before its first `Spawn`, and nothing after the broker reads the `Exit` or `Error` of its last live process.

- A request while no run is live on W gets `Failed` (or `PutFailed` for a put) with `EACCES`. It is not a violation, and the broker MUST NOT lose W for it. A request from the last moments of an honest process can follow that process's `Exit` on the stream.
- A path that is not normal, or that is Outside every root, is a violation of kind `bad_path` or `outside_roots`. The broker handles it as below.

**Direction.** The broker MUST refuse a frame that no agent sends. These frames go only from a stub or the broker ([frames.md](frames.md), the direction column):

| Frames | Sent only by |
|---|---|
| `Spawn`, `Signal` | A stub and the broker |
| `Placement`, `Rerun` | The broker |
| `Probe` | The broker |
| `File` with `Listing`, `Content`, `Failed`, `Invalidate`, `Attrs`, `Done`, `RootList` or `PutFailed` | Home ([files.md](files.md), "Frame list") |

`Hello` after the first frame is not a direction fault. The broker logs and ignores it, as before.

**Kinds.** A refused frame has one kind:

| Kind | The frame |
|---|---|
| `wrong_direction` | Only a stub or the broker sends it. |
| `not_placed` | It names an id that no worker was given. |
| `other_worker` | It names an id placed on another worker. |
| `ended` | It names an id of this worker's that is no longer live. |
| `bad_path` | A file request names a path that is not absolute, or has an empty, `.` or `..` component. |
| `outside_roots` | A file request names a path that is under no export root and on the way to none. |
| `too_many_reads` | A file read arrives while 256 reads are in flight at home, answered or not. The worker has 8 FUSE handler threads, each with one read at a time (read from `src/fs/worker.rs`). |
| `too_many_puts` | A `Put` arrives while 64 puts are unfinished. The worker sends a put from a FUSE handler or its sweep thread, so about 9 at most (worked out from `src/fs/worker.rs`, not measured). |

**A refused frame makes the worker hostile.** The broker MUST:

1. Not act on the frame. Nothing of it reaches a stub, the file service or the log of a process.
2. Write one record with the worker, the kind, the frame's name and tag, and the id it names, if any. The reference writes `xcom: worker NAME is hostile: kind=KIND frame=FRAME tag=TAG id=ID; closing it` to stderr (`src/broker/core.rs::Broker::route_worker_frames`).
3. Read nothing more from that worker.
4. Lose the worker with the reason `protocol_violation`, by the loss procedure above. So the broker cuts the worker off. It drops the output of the worker's processes that is queued and not yet forwarded. It removes the files they made since their last forwarded frame. It reruns each of them at home with `Rerun`.

After a worker is lost, the broker drops its frames without the check. The worker is cut off, and its processes leave the scope as they are rerun (`src/broker/core.rs::Broker::on_worker_frame`).

The cases are in [scenarios.md](scenarios.md), and a broker can run them.

### Rerun procedure

For one process the broker MUST:

1. Remove the process from the routes.
2. If the stub is gone, or reruns are switched off (a control of the reference implementation), clean up and send `Error` with the text `worker NAME lost (REASON)`. Stop.
3. Phase 1 of clean-up ([rules.md](rules.md), rule 6): remove the files that the process created since its last forwarded frame, if the file is unchanged (`src/broker/core.rs::Broker::end_route`, `src/broker/core.rs::Broker::finish`).
4. Move the process from the worker's count to home's count.
5. Send `Rerun` with the reason and home's jobserver string. Close the broker's end of the link to the stub.
6. When the stub's connection ends, do phase 2 of clean-up: remove every file that the lost process created and that the rerun did not rewrite. If nothing else runs on that worker, also remove files with no known process (`src/broker/core.rs::Broker::finish`, `src/broker/core.rs::Broker::log_line`).

A removal or rename over an older file is not undone. The rerun repeats it ([rules.md](rules.md), rule 6). A rerun takes no slot at home.

**Reasons.** The broker gives `Rerun` and the log one of these reasons.

| Reason | When |
|---|---|
| `agent_exit`, `ssh_dead`, `link_dead`, `heartbeat_timeout`, `decode_error`, `put_failed`, `protocol_violation` | The worker was lost ("Loss procedure"). |
| `spawn_error` | A live worker sent `Error` because it could not run the process. |
| `unexported_path` | The process was tainted: home withheld a path from its worker while it was live there, so it may have gone on with a wrong answer ([files.md](files.md), "What a run exports"). Its end, `Exit` with any status or `Error`, is not forwarded. The worker is not lost and is told nothing. The log line of the process has `rerun_reason` `unexported_path` and `rerun_path`, the first path withheld. The broker prints every path. |
| `forced` | A control of the reference implementation. |

**A tainted process ends on its own.** For `unexported_path` the worker does not know that it was told a withheld path, so the process goes on and ends as it would. The broker MUST NOT stop it with `Signal`: a kill right after a guessed read would tell a hostile worker that the name exists. While the process runs, the broker drops its output that came off the stream after the taint. Output before the taint was written before home's reply, and the rerun at home writes the same bytes first, so the rerun check holds. Without the drop, cargo could act on output that follows from the withheld answer. Pipelined builds start dependent compiles from a rustc's artifact notice, and a rerun whose output differs makes the stub fail with 125. Rule 6 phase 1 then removes the files the process made after its last forwarded frame, which includes all it made after the taint.

```
┌──────┐          ┌────────┐          ┌───────┐
│ stub │          │ broker │          │ agent │
└───┬──┘          └────┬───┘          └───┬───┘
    │                  ├── Spawn (id N) ─▶│
    │                  │◀──── Stdout ─────┤
    │◀──── Stdout ─────┤                  │
    │                  │                  ├──┐ worker is lost
    │                  │                  │◀─┘
    │                  ├──┐ no frame for 10 s, or stream ends
    │                  │◀─┘               │
    │                  ├──┐ cuts off the worker, removes the process's new files
    │                  │◀─┘               │
    │◀─ Rerun (id N) ──┤                  │
    ├──┐ runs the process at home, drops forwarded bytes
    │◀─┘               │                  │
    ├─── stub ends ───▶│                  │
   ─┴─                ─┴─                ─┴─
```

### Ordering the broker keeps

- Frames of one process reach the stub in the order the agent sent them. The broker keeps one queue for each process, so a slow stub does not hold up the worker's reader (`src/broker/core.rs::Route`, `src/broker/core.rs::Broker::run_lane`, `src/broker/core.rs::Broker::send_spawn`).
- `Rerun` comes after every output frame that was queued before it.
- File frames of one worker are handled in stream order (`src/broker/files/mod.rs::FileService::accept`).

## Agent

| State | Event | Action | Next state |
|---|---|---|---|
| Start | Process starts | Move the frame stream off fd 1. Start the file service. Create the private directory and the jobserver. | Start |
| Start | Ready | Send `Hello`. Start the sampler. | Serving |
| Serving | `Spawn` | Note the niceness. Register the id. Run the process on its own thread (below). | Serving |
| Serving | `Signal` | Send the signal to the process group, or keep it until the pid exists. | Serving |
| Serving | `Probe` | Measure on a new thread. Send `Heartbeat`. | Serving |
| Serving | `Heartbeat` | Ignore. | Serving |
| Serving | Another frame | Give it to the file service, or log and ignore it. | Serving |
| Serving | End of stream | Shut down. | End |
| Serving | Stream error | Print `broker stream broken`. Shut down. | End |
| Serving | `SIGINT`, `SIGTERM`, `SIGHUP` | Shut down. Remove the private directory. End by that signal. | End |

Sources: `src/agent.rs::serve_stdio_with`, `src/agent.rs::clean_up_on_signal`, `src/agent.rs::serve_frames`.

**Running a process.** On the thread of the process the agent MUST:

1. Wait for the file service to apply every invalidation that came before the `Spawn` (`src/agent.rs::serve_frames`, `src/fs/worker.rs::FsExtension::spawn_gate`).
2. Build the command ([frames.md](frames.md), `Spawn`). Take a token from the jobserver. This wait is `queued_us`.
3. Start the process with stdin closed, stdout and stderr piped, in its own process group (`src/agent.rs::Agent::spawn_child`).
4. Wait until the process has started the program. Send `Started`. If this send fails, end the process and report `Error` (`src/agent.rs::Agent::run_process`).
5. Read stdout and stderr and send them as `Stdout` and `Stderr`.
6. Wait for the process to end. Read the pipes to the end and send the output. A process the program left running can hold the pipes open for good, so the agent waits for the pipes for 2 s after the process ended, counted from the exit, and no output moves this deadline. If every pipe ended before it, the agent goes on. At the deadline it sends `SIGKILL` to the process group, then fixes what each unfinished pipe still owes: the bytes the agent has read and not yet sent, plus the bytes in the pipe at that moment. The agent sends exactly those bytes, for as long as home needs, and then goes on; a pipe that reaches its end first stops sooner. Output that the agent has read and not yet sent, because home reads slowly, is never cut. A holder that left the group (for example with `setsid`) can write after that moment: the agent drops those bytes, and a pipe it keeps open does not delay the `Exit`. The agent keeps the process's leader unreaped until after the group is killed, so the group id cannot belong to another process. It closes the output, sends the `Exit`, and sends no `Stdout` or `Stderr` for the process after that, so none follows the `Exit`.
7. Remove the id. Complete the pending puts of the process. Send `Stats` if there is a file service. Send `Exit`, or `Error` if any step failed (`src/agent.rs::Agent::start`, `src/agent.rs::Agent::send_last`).

**Shut down.** The agent sends `SIGKILL` to the process group of every running process. It then tells the file service that the stream ended, which unmounts the view (`src/agent.rs::Agent::shut_down`, `src/agent.rs::Agent::kill_all`). A process also gets `SIGKILL` if the agent ends, so a killed agent leaves no process running (`src/agent.rs::die_with`).

**Heartbeats stop** when a send fails, because the broker is gone (`src/agent.rs::start_sampler`).

## Failure cases

Each row says what each role MUST do. A dash means the role is not affected.

| Case | Stub | Broker | Agent |
|---|---|---|---|
| Worker lost | Gets `Rerun`. Runs at home. | Loss procedure. Rerun procedure. | Ends when its stream ends (see "Broker lost"). |
| Rerun output differs | Stops writing. Exits with 125. | — | — |
| Home withholds a path while the process runs | Gets `Rerun` with reason `unexported_path`. Runs at home. | Answers `ENOENT`. Taints every process of the run live on the worker. Drops their later output, and reruns each when it ends. Prints the paths. The worker stays live. | Passes `ENOENT` on. Sends the process's files, `Stats` and `Exit` or `Error` as usual. |
| Agent cannot start the process | Gets `Rerun` with reason `spawn_error`. | Gets `Error`. Prints `could not run process`. Reruns the process. The worker stays live. | Sends `Error` and, with a file service, `Stats`. |
| Rerun is not possible (stub gone, or reruns off) | Gets `Error`, exits with 125. | Cleans up. Sends `Error` with `worker NAME lost (REASON)`. | — |
| Unknown tag, or any stream error, from an agent | — | Prints `worker NAME sent a frame home cannot read`. Loses the worker with `decode_error`. | — |
| Unknown tag, or any stream error, from the broker | — | — | Prints `broker stream broken`. Shuts down. |
| Unknown tag, or any stream error, from a stub | — | Closes the connection. (If it is the first frame, it returns at once. Later it treats the stub as ended.) | — |
| Unknown tag, or any stream error, from the broker (stub side) | Prints `broker connection broken`. Exits with 125. If it is waiting for `Placement`, it runs at home. | — | — |
| Frame too large, or `len` 0 | As "stream error". | As "stream error". | As "stream error". |
| Version mismatch in `Hello` | — | Refuses the worker with `speaks protocol X, home speaks Y`. Ends the agent. Leaves the worker out. | Ends when its stream ends. |
| No `Hello` in 10 s, or end of stream before it | — | Refuses the worker. Ends the agent. | — |
| Unexpected frame (by direction) | Ignores it. | From a stub: ignores it. From an agent: the worker is hostile ("Frames from a worker"). | Logs and ignores it. |
| Frame for an id that is not live on the sending worker | — | The worker is hostile ("Frames from a worker"). | Drops a `Signal`. |
| File request while no run is live on the worker | — | Answers `EACCES` and acts on nothing. The worker stays live. | The call that made the request fails with `EACCES`. |
| File request with a path that is not normal or Outside every root | — | The worker is hostile ("Frames from a worker"). | Ends when its stream ends. |
| Hostile worker | Gets `Rerun` for each of its processes on that worker. Runs at home. | Records the violation. Loses the worker with `protocol_violation`. | Ends when its stream ends. |
| Stub vanishes | Gone. | Sends `SIGKILL` for the id. Drops the output. | Ends the process group. |
| Broker lost (stream ends) | — | — | Sends `SIGKILL` to every process group. Unmounts. Ends. |
| Put fails at home | — | Sends `PutFailed`. Loses the worker with `put_failed`. | Closes the file client. All later file calls fail with `EIO`. |
| Signal arrives before the pid exists | — | — | Keeps one signal. Sends it when the pid exists. |
| End of the run | — | Waits up to 2 s for logging. Closes each agent's stdin and waits, at most 10 s, for all agents at once. Removes the remote session directory. | Sees end of stream. Shuts down. |
| Agent does not end at the end of the run | — | After 10 s: loses the worker with `shutdown_timeout`, cuts it off, kills the agent and leaves its session directory for the next session. The run ends and writes `summary.json`. `--strict` does not turn this into exit 69 when every process had finished: the stuck agent is reported and the run keeps the command's status. It does when a process was still placed on that worker as the run ended. | — |
| `SIGINT`, `SIGTERM` or `SIGHUP` after the command ended | — | Does not wait for the agents any more: cuts off and kills each agent that has not ended. The run ends at once. The signal goes to no process, because the command is gone. | — |

Sources: see the sections above. The end of the run: `src/broker/core.rs::LOG_GRACE`, `src/broker/core.rs::HOME_SAMPLE_EVERY`, `src/broker/core.rs::Broker::shut_down_workers`, `src/broker/core.rs::Broker::route_worker_frames`, `src/broker/workers.rs::WorkerLink::shut_down`, `src/broker/workers.rs::start`.

## Timing parameters

The protocol needs a few times. These are the values of the reference implementation.

| Parameter | Value | Requirement | Source |
|---|---|---|---|
| Maximum frame length | 64 MiB | MUST | `crates/xcom-proto/src/frame.rs::MAX_FRAME_LEN` |
| Wait for `Hello` | 10 s | SHOULD | `src/broker/workers.rs::HELLO_TIMEOUT` |
| Silence before a worker is lost | 10 s | SHOULD | `src/broker/core.rs::Broker` |
| Interval of agent heartbeats | 2 s | SHOULD be at most 2 s | `src/agent.rs::SAMPLE_EVERY`, `src/agent.rs::BEAT_EVERY_SAMPLES` |
| Wait for the first probe | 3 s | MAY | `src/broker/workers.rs::PROBE_WAIT` |
| Pending file goes home after close | 2 s | SHOULD | `src/fs/shared.rs::PENDING_FOR` |
| Pending bytes before an early put | 1 GiB | SHOULD | `src/fs/shared.rs::PENDING_BYTES` |
| Racy window | 20 ms | SHOULD | `src/broker/files/mod.rs::COALESCE` |
| Chunk size | 256 KiB for files, 64 KiB for output | SHOULD | `crates/xcom-proto/src/file.rs::CHUNK`, `src/agent.rs::OUTPUT_CHUNK` |
| Tries for a changing file | 3 | MAY | `src/fs/shared.rs::GET_ATTEMPTS` |
| Output wait at end of run | 2 s | MAY | `src/broker/core.rs::HOME_SAMPLE_EVERY` |
| Wait for an agent to end at the end of run | 10 s | SHOULD | `src/shutdown.rs` |
| Wait for a process's output after it ended, counted from the exit, then `SIGKILL` to its group | 2 s | SHOULD | `src/agent.rs`, `PUMP_GRACE` |
| TCP keepalive of a TLS session | idle 10 s, then 4 probes 5 s apart | SHOULD, with a user timeout of 30 s | `src/tls.rs`, `set_liveness` |

The silence limit and the heartbeat interval go together. The agent MUST send a frame often enough that the broker's limit does not expire while the agent is alive. The only liveness check from home to the agent is the transport: over TLS, TCP keepalive and a user timeout of about 30 s on both ends; over ssh, its keepalive. See issue 17 in [OPEN-ISSUES.md](OPEN-ISSUES.md).
