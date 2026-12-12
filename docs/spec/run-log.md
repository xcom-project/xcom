# The run log

`xcom run --log FILE` writes one JSON object for each process the run placed or ran, one per line (JSONL), in the order the processes ended. The file is made empty when the run starts. This file is the contract for a program that reads it, such as a client that counts the processes a grant placed. The reference writer is `src/broker/log.rs` (`LogLine`), filled in by `log_line` in `src/broker/core.rs`.

Every field below is checked: `cargo nextest run -E 'test(/broker::log::tests/)'` fails when `LogLine` writes a key that this file does not name, or this file names a key that `LogLine` does not write.

## Version

The first key of every line is `v`, an integer. `v` is 1.

- A reader MUST read `v` first and MUST NOT read a line whose `v` it does not know.
- A reader MUST ignore a key it does not know. A new key does not change `v`.
- A key that is removed or renamed, a change of a key's type, and a change of what a key means each raise `v` by one.

## Fields

All keys are on every line, with these exceptions: the six file counters are present only when `files` applies (see the last rows). A key shown as `null` for a home process is written as `null`, not left out.

| Field | Type | Meaning |
|---|---|---|
| `v` | integer | The version of this format, 1. |
| `id` | integer | The process id of the run, from 1 in the order the broker saw the processes. |
| `argv0` | string | The program as the process named it. |
| `crate` | string or null | The `--crate-name` of a rustc process; null for any other. |
| `unit` | string or null | The unit's key: crate name, crate types and `-C` flags, as `name;types;flags`. Null when `crate` is. |
| `placement` | string | `home` or `remote`: where the broker decided the process runs. A rerun keeps the placement it was first given. |
| `worker` | string or null | The worker's name when `placement` is `remote`, otherwise null. |
| `reason` | string | Why placement decided so. See "Placement reasons". |
| `home_capacity` | number | Home's capacity in thread-equivalents when placement decided. |
| `home_running` | integer | Processes home was running then, this one not counted. |
| `worker_capacity` | number or null | The chosen worker's capacity in thread-equivalents; null when the process was not placed on a worker. |
| `worker_running` | integer or null | Processes the chosen worker was running then, this one not counted. |
| `worker_speed` | number or null | The chosen worker's thread speed against home's. |
| `workers` | array | Every live worker as placement saw it, whichever box won. Empty when no worker was live. See "Worker entries". |
| `queue_ms` | integer | Milliseconds from the stub's request to the process starting: the wait for a free slot, the first probe and the start. |
| `wall_ms` | integer | Milliseconds from the start to the end of the process. |
| `ended_unix_ms` | integer | When the process ended, in milliseconds since the Unix epoch, on home's clock. It began `wall_ms` less earlier. |
| `start_us` | integer or null | Remote only: microseconds from the spawn frame leaving home to the program exec'd on the worker, less the wait for a worker token (one round trip). |
| `agent_start_us` | integer or null | Remote only: microseconds from the worker's token to the exec, on the worker's clock. |
| `token_wait_us` | integer or null | Remote only: microseconds the process waited for a worker token, on the worker's clock. |
| `worker_run_us` | integer or null | Remote only: microseconds from exec to exit of the process, on the worker's clock. |
| `exit_flush_us` | integer or null | Remote only: microseconds from the exit to the exit frame leaving the worker. |
| `exit_to_home_us` | integer or null | Remote only: microseconds from the exit on the worker to the exit frame at home. |
| `exit` | integer or null | The exit code. Null for a home process, which nobody waits on (the stub becomes it), for a rerun, and when the process died by a signal. |
| `signal` | integer or null | The signal that ended a remote process; otherwise null. |
| `rerun` | boolean | True when the process ran again at home because its worker could not finish it. |
| `rerun_reason` | string or null | Why. Null when `rerun` is false. See "Rerun reasons". |
| `rerun_path` | string or null | For `unexported_path`, the first path home withheld while the process was live on its worker; otherwise null. |
| `removed_before_rerun` | integer | For a rerun: entries home removed of the lost process before the rerun, made after its last forwarded frame. Otherwise 0. |
| `removed_after_rerun` | integer | For a rerun: entries home removed after the rerun, made earlier and not rewritten by the rerun. Otherwise 0. |
| `put_bytes` | integer | Remote only, with file counters: bytes of the process's files put home. |
| `put_us` | integer | Remote only, with file counters: microseconds the puts took, summed over the process's threads. |
| `home_requests` | integer | Remote only, with file counters: requests that went home for the process. |
| `home_wait_us` | integer | Remote only, with file counters: microseconds waited for home's replies, summed over threads. |
| `cold_misses` | integer | Remote only, with file counters: content fetches the worker's cache could not serve. |
| `cold_miss_us` | integer | Remote only, with file counters: microseconds those fetches took. |

The six file counters (`put_bytes` to `cold_miss_us`) are written together or not at all. They are absent from a home line and from a remote line whose worker sent no counters. A reader treats an absent counter as unknown, not as 0.

A process still placed, or still waiting for a slot, when the command has ended gets its line when the run ends, with `exit` and `signal` null, before `run_ended` is written. Its `wall_ms` is the time up to then.

A rerun is one line, written when the process has run again at home. It keeps `placement` `remote` and the lost worker's name in `worker`. Count the processes a worker finished as the lines with `placement` `remote` and `rerun` false.

## Worker entries

Each entry of `workers` is what placement saw of one live worker.

| Field | Type | Meaning |
|---|---|---|
| `name` | string | The worker's name. |
| `capacity` | number | Its capacity in thread-equivalents. |
| `running` | integer | Processes it was running, this one not counted. |
| `speed` | number | Its thread speed against home's. |

## Rerun reasons

A rerun has one of these `rerun_reason` values. The first six are the loss of the worker's link or agent, `protocol_violation` is a worker that broke the protocol, and the rest are as shown.

| Value | Meaning |
|---|---|
| `agent_exit` | The agent ended. |
| `heartbeat_timeout` | The worker stopped answering heartbeats. |
| `decode_error` | A frame from the worker could not be decoded. |
| `ssh_dead` | The ssh connection ended without the agent closing it. |
| `link_dead` | The TLS connection broke without the worker closing it. |
| `put_failed` | Home could not apply a file the worker put. |
| `protocol_violation` | The worker sent a frame it may not send. Home closed it. |
| `spawn_error` | A live worker could not run the process. |
| `unexported_path` | Home withheld a path while the process was live on its worker, so it may have gone on with an answer a run at home would not give. |
| `forced` | The fault `--fault rerun-placed` ran the process again with no worker lost. |

A client that wants to tell "the grant ended under the run" from other reruns reads the five link reasons: `agent_exit`, `heartbeat_timeout`, `decode_error`, `ssh_dead` and `link_dead`. The tests above check that each reason the broker can give is in the table. They do not check the wording.

## Placement reasons

`reason` is a short code, not free text. As of `v` 1 the codes are as follows. A new code is not a change of `v`, so a reader treats an unknown code as "other".

| Value | Meaning |
|---|---|
| `forced_home` | `--place home`. |
| `forced_remote` | `--place remote` and a worker was chosen. |
| `no_worker` | No live worker. |
| `highest_rate` | Auto mode chose a worker because its rate was the highest. |
| `home_highest_rate` | Auto mode kept the process at home because home's rate was the highest. |
| `not_rustc`, `no_crate_type`, `crate_type_bin`, `stdin_arg`, `response_file`, `path_not_exported`, `output_not_writable` | The process is not eligible for a worker, for the reason the code names (`docs/spec/lifecycle.md`). |
| `crate_type_<type>` | The crate type `<type>`, with `-` written as `_`, is not one that a worker runs. |
| `run_ended` | The command ended while the process still waited for a free slot. It was never placed: `placement` is `home`, `exit` and `signal` are null, and `queue_ms` is the whole wait. |
| `fingerprint_mismatch_<tool>` | The worker's `<tool>` differs from home's. |

Source of the codes: `src/placement.rs` (`decide`) and `src/eligibility.rs` (`Ineligible::code`). Observed by reading the source on 2026-11-17; a test does not pin them.
