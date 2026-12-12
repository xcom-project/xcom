# The event stream and the run directory

Every `xcom run` writes its events as NDJSON (one JSON object per line) to `events.ndjson` in its run directory. `--events FILE|-` writes a copy to a stream of your choice, through a queue of 8192 lines: a reader that falls further behind loses the copy, which ends there with one warning, and never slows the run. The file in the run directory is complete. This file is the contract for a program that follows a run: `xcom top`, a script, or a server that answers for runs it did not start. The reference writer is `src/live/event.rs` (`Body`). The reference reader is `src/live/state.rs` (`RunState`), which folds the events into the snapshot that `xcom top --json` prints.

Every key below is checked: `cargo nextest run -E 'test(/live::event::tests/)'` fails when an event carries a key that this file does not name, when this file names a key that no event carries, and when the broker emits an event kind that this file does not list.

## Version

The first key of every line is `v`, an integer. `v` is 1.

- A reader MUST read `v` first and MUST NOT read a line whose `v` it does not know.
- A reader MUST ignore a key it does not know, and MUST ignore an event kind it does not know. A new key or a new kind does not change `v`.
- A key that is removed or renamed, a change of a key's type, and a change of what a key means each raise `v` by one.
- A key shown as nullable is written as `null`, never left out.

Field names follow `docs/spec/run-log.md` where the meaning is the same: `id`, `argv0`, `crate`, `unit`, `placement`, `worker`, `reason`, `queue_ms`, `wall_ms`, `exit`, `signal`, `rerun`, `rerun_reason`.

## Common fields

These four keys open every line, in this order.

| Field | Type | Meaning |
|---|---|---|
| `v` | integer | The version of this format, 1. |
| `seq` | integer | The line's number in its run, from 1, with no gaps. A gap means a lost line. |
| `ts_ms` | integer | When the event happened, in milliseconds since the Unix epoch, on home's clock. |
| `event` | string | The kind of the event. See "Events". |

## Events

| Kind | When it is written |
|---|---|
| `run_started` | Once, first, before any worker starts. |
| `machine` | A worker connects, is refused, is left out, or is lost. Written once for each change. |
| `command_started` | Once, when the command has been started. Not written when the run fails before it starts. |
| `process_queued` | A process that xcom may place asked for a slot. |
| `process_placed` | The broker decided where the process runs. |
| `process_started` | The process is running on its machine. |
| `process_rerun` | The process's worker was lost or could not run it, so it runs again at home. |
| `process_exited` | The process ended, where it ran last. |
| `run_ended` | Once, last. |

A run writes `process_queued`, `process_placed` and `process_exited` for every process, in that order for one `id`. A process that is still placed when the command has ended, on a worker, at home or as a rerun, gets its `process_exited` before `run_ended`, with `exit` and `signal` null: the broker does not wait for it, and does not know how it ended. So does a process still waiting for a slot: it gets no `process_placed`, and its `process_exited` has `placement` `home` and `worker` null. `process_started` is written when the broker learns that the process runs: for a remote process when its worker says so, for a home process when the broker hands it its slot. `process_rerun` is written between `process_placed` and `process_exited`, at most once.

## run_started

| Field | Type | Meaning |
|---|---|---|
| `run_id` | string | The run's id, as in "Run directory". |
| `pid` | integer | The process id of `xcom run`. |
| `argv0` | string | The program the run was asked to run. The arguments are in `start.json`, not here. |
| `home_slots` | integer | Home's slots. |
| `workers` | string | How workers were chosen: `none`, `named`, `auto` or `source`. |
| `strict` | boolean | `--strict` was given. |
| `fallback_home` | boolean | `--fallback-home` was given. |

## machine

| Field | Type | Meaning |
|---|---|---|
| `machine` | string | The worker's name, as the log names it in `worker`. |
| `state` | string | `connected`, `refused`, `left_out` or `lost`. See "Machine states". |
| `transport` | string or null | `loopback`, `ssh` or `tls`; null when the run never reached the worker. A `lost` event always has it. |
| `slots` | integer or null | The worker's slots; null unless `state` is `connected`, or `lost` after it was. A `lost` event always has it. |
| `reason` | string | A short code. See "Machine reasons". |
| `why` | string or null | One line for a person: what happened. |
| `fix` | string or null | One line for a person: what to do next. A `lost` event has one for `link_dead`, and none for the other reasons. |

## command_started

| Field | Type | Meaning |
|---|---|---|
| `command_pid` | integer | The process id of the command. |

## process_queued

| Field | Type | Meaning |
|---|---|---|
| `id` | integer | The process id of the run, as in the run log. |
| `argv0` | string | The program as the process named it. |
| `crate` | string or null | The `--crate-name` of a rustc process. |
| `unit` | string or null | The unit's key, as in the run log. |

## process_placed

| Field | Type | Meaning |
|---|---|---|
| `id` | integer | The process id. |
| `placement` | string | `home` or `remote`. |
| `worker` | string or null | The worker's name when `placement` is `remote`. |
| `reason` | string | The placement reason, as in the run log. |

## process_started

| Field | Type | Meaning |
|---|---|---|
| `id` | integer | The process id. |
| `placement` | string | `home` or `remote`. |
| `worker` | string or null | The worker's name when `placement` is `remote`. |

## process_rerun

| Field | Type | Meaning |
|---|---|---|
| `id` | integer | The process id. |
| `worker` | string | The worker that could not finish the process. |
| `rerun_reason` | string | Why, as in the run log. |

## process_exited

| Field | Type | Meaning |
|---|---|---|
| `id` | integer | The process id. |
| `placement` | string | Where the process was first placed, as the run log writes it: a rerun keeps `remote`. |
| `worker` | string or null | The worker it was placed on. |
| `exit` | integer or null | The exit code. Null for a home process, for a rerun, and when a signal ended it. |
| `signal` | integer or null | The signal that ended a remote process. |
| `rerun` | boolean | True when the process ended at home after `process_rerun`. |
| `rerun_reason` | string or null | The reason, when `rerun` is true. |
| `queue_ms` | integer | Milliseconds from the request to the start. |
| `wall_ms` | integer | Milliseconds from the start to the end. |

## run_ended

| Field | Type | Meaning |
|---|---|---|
| `ran` | boolean | The command started. False when the run failed before it started. |
| `exit` | integer or null | The command's exit code; null when it did not run or a signal ended it. |
| `signal` | integer or null | The signal that ended the command. |
| `xcom_exit` | integer | The status `xcom run` exits with: the command's, or 69 for a worker problem under a refusal or `--strict`, or 125 for xcom's own failure. |
| `elapsed_ms` | integer | Milliseconds from `run_started` to this event. |
| `problems` | integer | The number of workers in state `lost`, `refused` or `left_out`, or with a rerun (`reran` above 0). `--strict` makes a count above 0 exit 69, except for a worker whose only fault is `shutdown_timeout` with no rerun and no process that the end of the run found still placed there (an `Unknown` outcome, `process_exited` with no exit, no signal and `rerun` false): it counts here, and does not fail the run. |
| `summary` | object | The final state of the machines. See "Summary". |

## Summary

`summary` has one key, `machines`, an array of machine rows. A row is the same object that `xcom top --json` gives in its `machines`.

## Machine row

| Field | Type | Meaning |
|---|---|---|
| `name` | string | `home`, or the worker's name. |
| `kind` | string | `home` or `worker`. |
| `state` | string | `connected`, `busy`, `lost`, `refused` or `left_out`. `busy` is `connected` with a process running; events never carry it. |
| `transport` | string or null | As in `machine`. |
| `slots` | integer or null | Its slots. |
| `running` | integer | Processes running there now. |
| `placed` | integer | Processes placed there. A rerun stays counted where it was first placed. |
| `done` | integer | Processes that ended there. |
| `failed` | integer | Of those, the ones that exited non-zero or by a signal. Always 0 for home, whose exits are not known. |
| `reran` | integer | Processes of this machine that ran again at home. |
| `rerun_in` | integer | Reruns that home took from workers. 0 for a worker. |
| `peak` | integer | The most processes it ran at once. |
| `busy_ms` | integer | Milliseconds with at least one process running. |
| `work_ms` | integer | The sum of the milliseconds its processes ran. |
| `per_s` | number | Processes that ended there per second: over the last 10 s while the run is live, over the whole run once it has ended. |
| `reason` | string or null | The machine reason of its last `machine` event. |
| `why` | string or null | What happened to it, as in `machine`. |
| `fix` | string or null | What to do, as in `machine`. |
| `unused` | string or null | Set when nothing was placed on it: one line saying why. |

## Snapshot

`xcom top --json` prints one line: the state of one run, folded from its events at the time of the call.

| Field | Type | Meaning |
|---|---|---|
| `v` | integer | 1. |
| `run_id` | string | The run's id. |
| `status` | string | `starting` (before `command_started`), `running`, `ended` (the run wrote `run_ended`), or `died` (its pid is gone and it wrote no `run_ended`). |
| `pid` | integer | The process id of `xcom run`. |
| `command` | string | The program the run runs (`argv0`). |
| `started_unix_ms` | integer | `ts_ms` of `run_started`. |
| `elapsed_ms` | integer | Until now while live, until `run_ended` after it. |
| `job` | object | See "Snapshot job". |
| `machines` | array | Machine rows, home first. |
| `problems` | integer | As in `run_ended`. |
| `exit` | integer or null | The command's exit code once known. |
| `xcom_exit` | integer or null | As in `run_ended`, once known. |

## Snapshot job

| Field | Type | Meaning |
|---|---|---|
| `running` | integer | Processes placed and not yet ended. |
| `done` | integer | Processes that ended. |
| `queued` | integer | Processes that asked for a slot and are not placed. |
| `at_home` | integer | Running processes whose machine is home. |
| `remote` | integer | Running processes whose machine is a worker. |
| `reruns` | integer | Processes that ran again at home. |
| `per_s` | number | Processes that ended per second, as in a machine row. |

## Machine states

| State | Meaning |
|---|---|
| `connected` | The worker started and takes processes. |
| `refused` | The worker answered, and would not work for this home. `fix` says how to pair. |
| `left_out` | The run could not use the worker, for a reason other than refusal. |
| `lost` | The worker was in use, and its link or agent ended. Its processes ran again at home. |

## Machine reasons

A new code is not a change of `v`; a reader treats an unknown code as `other`.

| Value | Meaning |
|---|---|
| `started` | `connected`. |
| `refused` | The worker would not work for this home. |
| `mismatch` | The worker speaks another protocol, or has another rustc. |
| `not_admitted` | A discovered worker failed a check (too far, no reach, no key, doctor failed). `why` has the state. |
| `not_found` | A paired worker did not answer on the network. |
| `other_arch` | A paired worker announced another architecture than home. |
| `start_failed` | The agent did not start for another reason. `why` has the error. |
| `agent_exit`, `heartbeat_timeout`, `decode_error`, `ssh_dead`, `link_dead`, `put_failed`, `protocol_violation` | `lost`, for the reason the run log gives as `rerun_reason` in `docs/spec/run-log.md`. |
| `shutdown_timeout` | `lost`, after the command ended: the agent did not end within 10 s of the end of the run, and was killed. No process reran, so the run log has no line for it. The run still ends and writes `summary.json`. When every process had finished, `--strict` does not fail the run for it: it is reported, not fatal. A worker that still had a process placed when the run ended (that process has a `process_exited` with no exit and no signal) fails `--strict` (tested: `a_worker_that_failed_to_end_in_time_with_a_process_unfinished_fails_strict`). A worker lost for another reason first keeps that reason: no `shutdown_timeout` event follows, and the worker still fails `--strict`. A worker that was marked lost while the run was ending, with no event (its stream ended and its agent did not), gets the `shutdown_timeout` event, because no event has named a reason yet (tested: `a_stuck_agent_is_told_when_its_stream_ending_was_lost_without_an_event`, `strict_does_not_fail_a_run_for_an_agent_that_only_failed_to_end_in_time`, `a_stuck_agent_does_not_replace_the_reason_a_worker_was_lost_for`, `a_later_shutdown_timeout_does_not_hide_the_loss_that_came_first`). |

## Run directory

Each run has a directory `runs/RUN_ID/` in xcom's state directory (`$XCOM_STATE_DIR`, else `$XDG_STATE_HOME/xcom`, else `~/.local/state/xcom`). The directory is mode 0700 and its files 0600. A program that reads these files needs no running xcom.

`RUN_ID` is `YYYYMMDDTHHMMSS-` and 32 lower-case hex digits: the start time in UTC, then 128 random bits, so an id cannot be guessed. Ids sort by start time, so the newest run is the greatest id. Runs made before 2026-11-17 end in four hex digits; a reader may read them, and a server that gives ids to other programs does not (`docs/mcp.md`, "Security").

| File | Written | Meaning |
|---|---|---|
| `start.json` | Before the first event. | One object: `v`, `run_id`, `pid`, `pid_start_ticks` (when the process of `pid` started, field 22 of `/proc/PID/stat`, in clock ticks after boot; absent in a run that an older xcom made, and `null` where `/proc` cannot say), `started_unix_ms`, `cwd`, `argv` (this xcom's own arguments, the command included, as strings), `detached`. |
| `pid` | With `start.json`. | The process id of `xcom run`, in decimal, with a newline. |
| `events.ndjson` | Appended as events happen. | The events of this file, one line each. Complete lines only: a reader keeps a trailing part without a newline for the next read. |
| `summary.json` | Once, after `run_ended`, by an atomic rename. | One object: `v`, `run_id`, then the keys of `run_ended` without `v`, `seq`, `ts_ms` and `event`. Its presence means the run is over. |
| `stdout.log`, `stderr.log` | Detached runs only. | The command's standard output, and everything xcom and the command wrote to standard error. |
| `cancel.json` | When a program asks the run to stop (`xcom mcp` does). | One object: `v`, `requested_unix_ms`. A record of the request only: the run does not read it, and `summary.json` is what says the run is over. |

A run is live when `pid` names a live process and `summary.json` does not exist. When `pid` is gone and `summary.json` does not exist, the run died: `xcom top` reports `died`. xcom removes the oldest finished runs when it starts a new one, keeping the newest 50. It never removes a live run.

## Detached runs

`xcom run --detach [OPTIONS] -- COMMAND...` starts the run in its own session, prints its `RUN_ID` and a newline on standard output, and exits 0. It exits only once the run has written `command_started` or has ended, so a run that cannot start does not look like one that started:

- When the command started, the exit status is 0.
- When the run ended before the command started, `xcom run --detach` prints the run's standard error on its own standard error and exits with the status the run exited with (69 for a worker that cannot be used).
- When neither happened within 60 s, it prints the id with a warning on standard error and exits 0.

## How a server reads this

A server that answers for runs it did not start needs these three reads and nothing else.

| Ask | Read |
|---|---|
| Which runs exist | The names in `runs/`, sorted. |
| What is run X doing | `xcom top --json X`, or fold `events.ndjson` with the rules above. |
| Is run X over | `summary.json` exists, or `status` is `died`. |

A tool that starts a run uses `xcom run --detach`, with `--events` only if it wants a second copy. A tool that cancels a run sends SIGTERM to the pid in `pid`: xcom forwards it to the command, ends the run in order and writes `summary.json`. A SIGTERM after the command has ended is not forwarded: it ends the wait for the agents, which are killed, and the run writes `summary.json` at once.
