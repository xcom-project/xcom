# Broker scenarios

The vectors of [vectors.md](vectors.md) check a codec: bytes in, one frame out. A scenario checks a broker: an ordered run of stub requests and agent frames in, and the outcome the broker MUST give. The files are in `conformance/scenarios/broker/`. They pin the worker rules of [lifecycle.md](lifecycle.md), "Frames from a worker", and the read scope of [files.md](files.md), "Read scope".

A broker passes a scenario if its harness plays every step in order and finds every part of the outcome. The reference harness is `src/broker/scenario.rs`. It drives the real broker core over in-memory streams (`cargo nextest run -E 'test(/broker::scenario::/)'`). `conformance/py/check_scenarios.py` checks the input frames with the clean-room codec. It does not run a broker.

## File

One UTF-8 JSON object per file. The JSON values are those of [vectors.md](vectors.md), "JSON values". A reader MUST ignore keys it does not know.

| Key | Value |
|---|---|
| `name` | The file name without `.json` |
| `why` | One or two sentences: what the hostile party does, and what goes wrong if the broker does not stop it |
| `workers` | The worker names, in the order the broker learns of them, for example `["w1", "w2"]` |
| `steps` | The inputs, in order (below) |
| `outcome` | What the broker MUST have done once every step is played (below) |

Every worker has passed its `Hello` and is live before the first step. It has a file service with two exports, which the worker sees at these paths:

| Path | Class | Holds |
|---|---|---|
| `/xcom-scenario/w` | Writable | `f`, a regular file with the 7 bytes `inside\n`. `escape`, a symlink to `/etc/passwd`. |
| `/xcom-scenario/ro` | ReadOnly | `r`, a regular file with the 10 bytes `read-only\n`, which the export serves. Also `untracked` and `.git/config`, which it holds but does not serve ([files.md](files.md), "What a run exports"). |

Every scenario starts from this layout. How a broker shows a directory of its own at these paths is its own choice, as placement is. The reference harness backs them with private directories (`src/broker/scenario.rs`, `shown_exports`).

## Steps

A step is a spawn or a frame.

| Step | Keys | The harness |
|---|---|---|
| Spawn | `spawn` (a stub name), `on` (a worker name), `id` | Opens a stub connection and sends `Spawn`. Makes the broker place the process on worker `on`. Checks that `Placement` is `Remote` with this `id`. Waits until that worker gets `Spawn` with this `id`. |
| Frame | `from` (a worker name), `frame`, `file` for a file frame, `fields`, `hex` | Sends the bytes of `hex` on that worker's stream. Waits until the broker has handled the frame or has stopped reading the stream. |

**Placement is policy.** The spawn step says where the process runs. It does not say how the harness gets the broker to put it there. The reference harness uses the forced remote mode and gives only the chosen worker capacity. Another broker needs its own way.

**Ids.** A broker gives the first process id 1 and the next one 2 ([frames.md](frames.md), "Process ids"). The steps spawn one stub at a time, so `id` is known in advance.

**Frames.** `frame`, `file` and `fields` are the vector form of one frame. `hex` is the whole frame with its `len` prefix. The two MUST describe the same frame. Both harnesses check this before they run anything.

**Handled.** The harness waits after each frame step until the broker has read the frame and is reading again, or has stopped reading. Frames of two workers have no order between them on the wire. This wait gives them one, so a step that comes later cannot overtake a forged frame.

## Outcome

| Key | Value |
|---|---|
| `stubs` | For each stub, the frames the broker sent it after `Placement`, in order, up to and including the first `Exit`, `Error` or `Rerun`. A stub stops reading there ([lifecycle.md](lifecycle.md), "Stub"). |
| `workers` | For each worker, `closed` and `received` (below) |
| `violation` | `null`: the broker loses no worker. Otherwise the worker the broker MUST lose for a violation, and what it MUST record. |

**A wanted frame** is an object with `frame`, `file` for a file frame, and any of the frame's fields. It matches a received frame if every key it gives has the same value. Fields it leaves out are free. A `Rerun` names only `id`, because its `reason` and `jobserver` are policy of the reference.

**`closed`.** `true`: the broker has closed its end of that worker's stream. `false`: it has not.

**`received`.** The frames the broker sent that worker, in order. An item is a name, `Spawn` or `File/Failed` for a file frame, or a wanted frame, which also pins fields such as `errno`. A broker sends `Probe`, `Heartbeat` and `File/Invalidate` on its own schedule, so they are left out. The list shows whether the broker answered a frame. A file request that makes the worker hostile gets no reply. The harness waits up to its settle time for the list, because a broker may answer a read on a thread of its own.

**`violation`.** The keys are `worker`, `kind`, `frame` and `id`. `kind` is one of the kinds of [lifecycle.md](lifecycle.md), "Frames from a worker". `frame` is the frame's name, or `File/Create` for a file frame. `id` is the process id the frame names, or `null` if it names none. The reference broker prints the same record when it closes the worker:

```
xcom: worker w1 is hostile: kind=other_worker frame=Stdout tag=4 id=3; closing it
```

How a broker keeps the record is its own choice. The harness reads the reference broker's from the worker's loss reason.

## The cases

Each hostile case has three processes: 1 and 2 on worker `w1`, and 3 on worker `w2`. Worker `w1` sends one frame it may not send, then `w2` ends process 3 with code 0. The broker MUST close `w1`, run processes 1 and 2 again at home, and give the stub of process 3 only its real exit.

| File | `w1` sends | `kind` |
|---|---|---|
| `honest_workers_are_served` | Control: only frames about its own processes. Nothing is refused. | — |
| `started_for_another_workers_process` | `Started` for 3 | `other_worker` |
| `stdout_for_another_workers_process` | `Stdout` for 3 | `other_worker` |
| `stderr_for_another_workers_process` | `Stderr` for 3 | `other_worker` |
| `exit_for_another_workers_process` | `Exit` code 66 for 3 | `other_worker` |
| `error_for_another_workers_process` | `Error` for 3 | `other_worker` |
| `stats_for_another_workers_process` | `Stats` for 3 | `other_worker` |
| `output_for_a_process_never_placed` | `Stdout` for 99 | `not_placed` |
| `output_for_an_ended_process` | `Exit` for 1, then `Stdout` for 1 | `ended` |
| `spawn_from_a_worker` | `Spawn` | `wrong_direction` |
| `signal_from_a_worker` | `Signal` | `wrong_direction` |
| `placement_from_a_worker` | `Placement` | `wrong_direction` |
| `rerun_from_a_worker` | `Rerun` for 3 | `wrong_direction` |
| `probe_from_a_worker` | `Probe` | `wrong_direction` |
| `file_reply_from_a_worker` | `File/Done`, a frame only home sends | `wrong_direction` |
| `create_for_another_workers_process` | `File/Create` with `writer` 3 | `other_worker` |
| `mkdir_for_another_workers_process` | `File/Mkdir` with `writer` 3 | `other_worker` |
| `put_for_another_workers_process` | `File/Put` with `writer` 3 | `other_worker` |
| `read_outside_every_root` | `File/Get` of `/etc/passwd` | `outside_roots` |
| `read_through_dot_dot` | `File/Get` of `/xcom-scenario/w/../../../etc/passwd` | `bad_path` |
| `write_outside_every_root` | `File/Create` of `/etc/xcom-forged`, `writer` 1 | `outside_roots` |

The read scope cases do not close the worker. Each pins an errno reply and the worker stays live.

| File | What happens | `w1` gets |
|---|---|---|
| `reads_while_a_process_runs` | Control: process 1 runs on `w1`, and `w1` reads `w/f`. | `Content` and one `Chunk` with `inside\n` |
| `file_requests_with_no_process_placed` | Nothing is placed on `w1`, and process 1 runs on `w2`. `w1` sends `Roots`, `Dir`, `Stat`, `Get`, `Create` and `Unlink`. | `Failed` `EACCES` (13) for each |
| `read_after_the_last_process_ended` | Processes 1 and 2 of `w1` exit, and process 3 still runs on `w2`. `w1` sends `Get` and `Dir`. | `Failed` `EACCES` (13) for each |
| `read_through_a_symlink` | Process 1 runs on `w1`, and `w1` reads `w/escape`. | `Failed` `ELOOP` (40) |
| `write_in_a_read_only_root` | Process 1 runs on `w1`, and `w1` creates `ro/new` as process 1. | `Failed` `EROFS` (30) |
| `read_of_an_untracked_file` | Process 1 runs on `w1`, and `w1` reads `ro/untracked`, then ends process 1 with code 0. | `Failed` `ENOENT` (2). The stub gets `Rerun`. |
| `read_of_the_git_directory` | Process 1 runs on `w1`, and `w1` lists `ro/.git`, then ends process 1 with code 0. | `Failed` `ENOENT` (2). The stub gets `Rerun`. |
| `read_of_a_missing_file` | Control: process 1 runs on `w1`, and `w1` reads `ro/absent`, then ends process 1 with code 0. | `Failed` `ENOENT` (2). The stub gets the real `Exit`. |
| `missing_and_withheld_names_get_the_same_reply` | Process 1 runs on `w1`. `w1` sends `Stat`, `Get` and `Dir`, each for a missing name and then, with the same `req`, for a withheld one. | Six `Failed` `ENOENT`, every field pinned, so each pair is the same bytes |
| `withheld_read_taints_the_processes_live_on_its_worker` | Processes 1 and 2 run on `w1`, and 3 on `w2`. `w1` reads `ro/untracked`, sends `Stdout` for 2, and gets process 4 placed. All four end, 2 by `Error`. | `Failed` `ENOENT`. Stubs 1 and 2 get `Rerun`, with stub 1's `Stdout` from before the read and none of stub 2's. Stubs 3 and 4 get their real `Exit`. |
| `listing_that_leaves_out_unexported_names` | Process 1 runs on `w1`, and `w1` lists `ro`. | `Listing` with lease `None` |

One case pins a worker's own end of a process.

| File | What happens | The stub gets |
|---|---|---|
| `error_from_the_worker_runs_the_process_at_home` | Control: process 1 runs on `w1`, and `w1` sends `Error` for it. | `Rerun`. `w1` stays live. |

The race between a loss and the frames queued behind it has no scenario: the outcome is either the whole output and `Exit`, or `Rerun`, and a scenario pins one outcome. The reference tests it in `src/broker/scenario.rs`, `loss_race`.

The withheld cases pin the `Rerun` reason `unexported_path`, which is otherwise policy. No reply in any case carries an errno that tells a withheld name from a missing one ([files.md](files.md), "What a run exports").

The errno numbers are Linux's (issue 11).

## Adding a case

1. Write the file with `fields` and no `hex` in each frame step.
2. Fill the hex from the fields with the clean-room codec:
   ```
   python3 -I conformance/py/check_scenarios.py --fill conformance/scenarios/broker
   ```
   The last line is `N steps: N passed, 0 failed`.
3. Add the name to the `scenarios!` list at the end of `src/broker/scenario.rs`. The test `every_scenario_file_has_a_test` fails until you do.
