# Fail loudly, show progress, stream events

This document is the design of three features of `xcom run`: a worker that fails makes noise, a person sees the job and the machines while it runs, and a program gets the same facts as NDJSON. The event and run-directory formats are in `docs/spec/events.md`. This document says why they are as they are.

## Why

Today a worker that is refused or fails to start gets one line on standard error ("left out"), and the run goes on at home with exit 0. A worker lost mid-run reruns its processes at home (rule 6) and says one line. In both cases the user's build is correct, and the user never learns that the worker did not help. Nothing shows a run in progress either: xcom stays silent while cargo or make prints their own progress.

One design carries all three features: the broker emits typed events, and one reducer folds them into the state of a run. The status block, the end summary, `xcom top` and `--events` are four views of that state. No view has facts that another lacks.

## Guidelines used

| Surface | Guideline | What it decides here |
|---|---|---|
| The command line | clig.dev | Errors say what happened and what to do. Standard output is for the command's output, or for data when the user asks. Respect `NO_COLOR`, `TERM=dumb` and a non-terminal. `--quiet` exists. |
| The status block | Nielsen heuristics 1 (visibility of system status) and 5 (error prevention) | The user always sees what runs where. A state is a word, never colour alone. |
| The event stream | A versioned format with a spec and a test, as `docs/spec/run-log.md` does | A program reads facts, not text. |

## Fail loudly

### Which worker problems stop the run

A worker problem is one of three kinds, and the kind decides.

| The worker was | Problem at start | Decision |
|---|---|---|
| Named by hand: `loopback`, an ssh host, `tls:HOST[:PORT]` | Refused, unreachable, wrong rustc, would not start | The run fails before the command starts. Exit 69. |
| Found by `--workers auto`, or with no `--workers` | A paired worker is not found, or not admitted | One warning line each, and an event. The run goes on. |
| Found by `--workers auto` alone | No worker is usable and at least one is paired | The run fails before the command starts. Exit 69. |
| Found by a worker source | A candidate is not admitted | One warning line each. The run fails only if the source offered candidates and none was admitted. |
| Found with no `--workers` and no source | None usable | A warning only. A bare `xcom run -- cargo build` on a laptop away from the network must still build. |

`--fallback-home` turns every failure before the start into a warning. The run then goes on at home and the end summary lists the worker as unused with its reason.

Rejected: failing on any miss, also under `auto`. A network that has two paired laptops, one asleep, would then fail every run. A discovery miss is expected, so it is a warning there; a named worker is a promise of the user, so a miss there is an error. Rejected: a global `--require-workers N`. It answers a question that nobody asked yet, and `--strict` plus the named list covers it.

### The error

A failure before the start prints what happened, what to do, and how to go on without the worker. The text of the cause comes from the transport, so a refusal keeps the fix that TLS gave it.

```
xcom: worker tls:lab-2 cannot be used: lab-2:7620 refused this machine: it has not paired device 4f2a9c1.
xcom:   to fix it: On the worker run: xcom trust add <device id> --name NAME --role home
xcom: nothing was started. Fix the worker and run again, or add --fallback-home to run at home.
```

The exit status is 69 (`EX_UNAVAILABLE` in `sysexits.h`: a service the run needs is not available). 125 stays xcom's own failure, as for a bad flag; 126 and 127 stay "cannot run the command". A script tells "a worker is the problem" from "xcom is broken" by the code.

Each cause has its next step.

| Cause | The next step in the message |
|---|---|
| The worker refused this machine | The fix of the transport: `xcom trust add ...` on the worker |
| The worker's rustc or protocol differs | Install the same rustc on the worker; `xcom doctor NAME` shows the difference |
| The worker did not answer or did not start | Check that it is up; `xcom doctor NAME` |

### A worker lost during the run

Rule 6 already reruns the lost worker's processes at home. That stays. What changes is how loud it is, and when. At the moment of the loss xcom writes one line to standard error, in the scroll area where the user already looks, and in bold red when colour is on:

```
xcom: worker lab-2 LOST (heartbeat_timeout); 3 processes there run again at home.
```

On a terminal the line first clears the line the cursor is on. cargo leaves its progress bar there with the cursor at the start of it, and a message written on top would sit among what is left of the bar (found by replaying a recording of a cargo build; fixed). Not on a terminal: no escape sequence is written.

A rerun for another cause (the worker could not start a process, or home withheld a path) keeps its own line as it has today.

### The end summary

The summary goes to standard error when the command has ended, after the workers are shut down.

```
xcom: run 20261117T142530-4f2a ended in 1:12; the command exited 0
  MACHINE  STATE      PLACED  DONE  FAILED  RERAN  PEAK  BUSY  NOTE
  home     idle            4     7       -      0   7/7  0:09  took 3 reruns
  lab-1    connected      41    41       0      0   6/8  0:58
  lab-2    LOST            9     6       0      3   3/8  0:20  lost (heartbeat_timeout)
  lab-3    REFUSED         0     0       0      0      -     -  refused
  lab-3: lab-3:7620 refused this machine: it has not paired device 4f2a9c1.
    to fix it: On the worker run: xcom trust add <device id> --name NAME --role home
xcom: 2 worker problems. Add --strict to make a run like this exit 69.
```

This sample is written by hand to show a refusal; `docs/live-view/` has a summary that a real run printed.

| When | Printed |
|---|---|
| Standard error is a terminal | Always |
| Not a terminal, and a worker had a problem | Yes |
| Not a terminal, no problem | No: a clean run adds no line to the stderr of the command (`bench/m1_loopback.sh` compares it byte for byte with a plain build) |
| `--quiet`, no problem | No |
| `--quiet`, a problem | Yes. A problem is never silenced. |

Columns: `PLACED` is the processes placed there; `DONE`, those that ended there; `FAILED`, of those, the ones that exited non-zero (a compile error counts: the column says what the process did, not whose fault it was); `RERAN`, the processes that ran again at home; `PEAK`, the most processes at once over the slots (a process count, not cores; home can pass its slots, because a rerun takes none); `BUSY`, the time with at least one process running. The `NOTE` of a machine with nothing placed on it says why: a refused or left-out worker has its reason there and its full text under the table, with the fix; a connected worker has the placement reasons of what stayed home. On a terminal a row is cut to the width of the terminal, so the note is short and the sentence is under the table.

### The exit status

Default: the exit status of the command, unchanged, also when a worker was lost and its processes reran. `--strict` makes a run whose command succeeded exit 69 when any worker had a problem. A command that failed keeps its own code.

Reasons for the default. The exit status of `xcom run -- make` is `make`'s exit status. A script, a CI step and a developer's `&&` all depend on that. A rerun at home gives the same output (rule 6, tested), so the build is correct, and a non-zero status would tell the caller that the build failed when it did not. The cost is that a worker's loss is a non-event for a script. The summary and the event stream carry it, and `--strict` is for the caller that wants to refuse such a run: CI, and the benchmark scripts that must not time a run that fell back.

Rejected: a distinct non-zero status by default. It turns an optimisation into a source of failures: a flaky laptop on the network would break the build of everyone who uses `auto`. Rejected: an environment variable that sets `--strict`. One way to ask is enough until someone needs two.

## The live view

### Three designs

| | (a) Pinned block under the output | (b) Full-screen mode | (c) `xcom top` in another pane |
|---|---|---|---|
| What it is | A few lines at the bottom of the terminal that xcom redraws; the command's output scrolls above | xcom takes the alternate screen; a panel of machines, and a pane with the command's output | A second command that reads a run and shows it |
| The command's output | Untouched: it writes to the terminal itself, and keeps its colours, its progress bars and `isatty` | xcom must carry it (a pty), so `isatty` and ordering change, and stdout and stderr merge | Untouched |
| Who it serves | Anyone who runs a command, with no new habit | Someone who wants a dashboard | Someone with two panes, or another program |
| The existing system that does this | cargo's progress bar, docker build, `nix` | `ratatui` tools, `btop` | `htop` and `watch` beside a job |
| Cost | The terminal is shared; a program that clears the screen disturbs the block until the next redraw | A pty relay for the command: the biggest change and the biggest risk to its output | A second command to start |

The choice: build (a) as the default on a terminal and (c) as `xcom top`. Do not build (b) for `xcom run`. The block gives the user the status without a change of habit and without touching the command's output; the top gives the full table and is the surface for programs. (b) needs the pty relay, and the relay changes what the command sees: what `isatty(1)` answers, the order of stdout and stderr, how a stdin read works. xcom's contract is that the command does not notice xcom; one feature does not pay for breaking it. `xcom top` shows the machines panel in a pane of its own at no risk to the command.

### How (a) does not fight the command's output

xcom does not read or carry the command's output. It reserves the bottom rows of the terminal with a scroll region (DECSTBM, `ESC [ top ; bottom r`), and draws its block in the rows below the region. The terminal then scrolls the command's output inside the region, and the block does not move. Alternatives, rejected: redrawing the block between the command's lines needs the pty relay, as (b) does; a status line in the terminal title shows too little and is not reliable under tmux.

The rules of the drawing:

1. The block has a fixed height for the whole run: a header, a job line, a column line, and one row for each machine, at most 6 (the rest as "+N more"). The height is known when the command starts, because the workers have started.
2. A redraw is one `write(2)` of at most 4 KiB, which saves the cursor (`ESC 7`), writes each row at its absolute position, and restores the cursor (`ESC 8`). A terminal takes one write whole, so the command's output cannot land in the middle of a row. xcom's own warning lines are written at the cursor in the scroll area, like the command's.
3. A redraw happens every 250 ms, and each one resets the region and sets it again. If the command cleared the screen or moved the region, the block is back within 250 ms.
4. The block restores the terminal on every way out: the end of the run, a signal that xcom handles (SIGINT, SIGTERM, SIGHUP), and a panic (a panic hook and a `Drop`). SIGKILL cannot be handled, and no code can undo it: it leaves the region set until the next `xcom run` on that terminal draws (pinning and every redraw reset the region first) or the user runs `reset`. `xcom run --help` says so. This is the known cost.
5. The end of the block: the region is reset, the rows of the block are erased, the cursor goes back to where the command left it, and the summary prints there.

### When the block is drawn

| Condition | What the user sees |
|---|---|
| Standard error is a terminal, `TERM` is not `dumb`, the terminal has 12 rows and 40 columns or more, `NO_COLOR` is unset | The pinned block, in colour, with a spinner in the header |
| The same, with `NO_COLOR` set | The pinned block, no colour, no spinner. A state is a word (`LOST`, `REFUSED`), so no information is lost. |
| Standard error is a terminal, `TERM=dumb` or too small | A plain line every 10 s while something changes: `xcom: 64 done, 6 running, 23 queued; lab-1 4/8, lab-2 LOST` |
| Standard error is not a terminal | Nothing live, no escape sequence at all. Only the summary when a worker had a problem. |
| `--quiet` | Nothing live, the clean summary dropped. Warnings and problems stay. |

The block writes to standard error and never to standard output. The command's standard output is not xcom's to use. With `--events -`, xcom takes standard output for the events and gives the command's standard output to standard error; see below.

### Dependencies

No new crate. The block needs six escape sequences and the terminal size. `ioctl(TIOCGWINSZ)` comes from `libc`, which xcom has; `std::io::IsTerminal` answers whether standard error is a terminal. `crossterm` and `ratatui` solve input, resize events, Windows consoles and widgets, and xcom needs none of them: its views are rows of text, it is Linux only, and its only input is Ctrl-C. They would add crates to a binary that is pushed to workers and checked by its hash; I did not measure how many. `vet-dep` was not run, because no dependency is taken.

## The event stream and the run directory

### The run directory

Every run records itself in `runs/RUN_ID/` in xcom's state directory: `start.json`, `pid`, `events.ndjson`, and `summary.json` at the end (the full layout is in `docs/spec/events.md`). The events file is always written, with or without `--events`.

Two designs for how `xcom top` reads a run:

| | A server in the run | Files only |
|---|---|---|
| How | The run listens on a unix socket and sends snapshots | The run appends to files; a reader folds them |
| A reader needs | The run to be alive | Nothing running |
| A finished or dead run | Gone | Still readable |
| Server code in xcom | A thread, a socket, a protocol | None |

The choice is files only. It is what lets `xcom top`, and any server that a tool puts in front of xcom, answer for a run it did not start and for one that ended or died, with no state of its own. The cost is a poll: a live view re-reads the file every 250 ms, which reads new bytes only. A reader sees a partial last line, so the spec says to keep a trailing part with no newline for the next read.

Rejected: a SQLite file. A reader would need a driver, a lock protocol and a dependency, and nothing here needs a query.

### `--events FILE|-`

`--events FILE` writes a copy of the events to `FILE`, made empty when the run starts; a FIFO or `/dev/fd/N` works. `--events -` writes them to standard output. Standard output carries the command's output too, so with `-` xcom hands the command's standard output to its own standard error, and says so in `--help`. Then standard output is NDJSON and nothing else, and standard error stays for people. Rejected: a separate `--events-fd N`. A script that wants a descriptor writes `--events /dev/fd/3`.

A write that fails (a closed pipe) ends the copy with one warning; the run goes on, and the file in the run directory is not affected.

### `xcom top`

`xcom top [RUN_ID] [--json]`.

| Case | Output |
|---|---|
| `--json` | One line: the snapshot of the run, then exit 0. For a program. |
| A terminal, no `--json` | The full table on the alternate screen, redrawn every 250 ms until the run ends or Ctrl-C; the final frame stays as plain text. |
| Not a terminal, no `--json` | One plain frame. |
| No `RUN_ID` | The newest live run; with none live, the newest run, marked as ended. |
| No run at all | Exit 1: `xcom: no run found in STATE_DIR/runs. Start one with xcom run -- COMMAND` |
| An id that is not a run, or a prefix of two | Exit 1, and the ids that match |

`xcom top` needs only the files. Its view has the same rows as the summary, with the running counts and the rate of each machine.

### Detached runs

`xcom run --detach -- COMMAND` is for a caller that cannot hold a terminal: an agent, a server, a script. It starts the run in a new session, waits until the command has started (or the run has failed before it), prints the run id and exits. Its stdin is `/dev/null`; the command's stdout and all xcom's and the command's stderr go to files in the run directory. `--detach` with `--events -` is an error: there is no standard output to give.

A run that cannot start (a refused named worker) is not reported as started: `--detach` exits with the run's code and prints its error. Reason: a caller that gets an id and exit 0 will wait for a run that never existed.

Cancel: SIGTERM to the pid in the run directory. xcom already forwards it to the command and ends in order.

### An MCP server on top

`xcom mcp` is this server: stateless, with every call a read of the run directory. Its design is `docs/mcp.md`.

## What the code does

| Part | Where |
|---|---|
| Events, and their serde types | `src/live/event.rs` |
| The reducer: events to a snapshot, and the end summary | `src/live/state.rs` |
| The event hub: assigns `seq`, writes the files, feeds the reducer | `src/live/hub.rs` |
| The run directory: ids, files, pruning | `src/live/rundir.rs` |
| Rendering: block, summary and top table, as pure functions of a snapshot | `src/live/render.rs` |
| The terminal: mode choice, the scroll region, the redraw thread | `src/live/terminal.rs` |
| `xcom top` | `src/top_cmd.rs` |
| The start policy: which failures stop the run | `src/broker/policy.rs` |
| `--detach` | `src/live/detach.rs` |
| `loopback:NAME`, so a run can have several loopback workers with distinct names (tests, demos) | `src/broker/workers.rs` |
| Replaying and recording a terminal | `bench/cast_screen.py`, `bench/live_view_capture.py` |

Pure functions take the environment as arguments (terminal or not, `TERM`, `NO_COLOR`, the size), so tests need no terminal for the rules, and one test uses a pty for the real thing.

## Tests

Each behaviour below has a test that fails without the change. Run against the code before it, 18 of the 21 tests in `tests/live.rs` fail, and so do the two new tests in `tests/auto_cli.rs`. The 3 that pass are negative controls: a clean run adds nothing to standard error, and no escape sequence is written without a terminal or on a dumb one.

| Behaviour | Test |
|---|---|
| A named worker that refused this machine fails the run, exit 69, with the fix; `--fallback-home` runs it at home; `--strict` | `tests/live.rs` |
| `--workers auto` with a paired worker that is not found fails; a bare run only warns | `tests/auto_cli.rs` |
| A worker lost mid-run: the loud line, a summary row with the reruns, the events | `tests/live.rs` |
| The events of a two-worker run are valid, numbered without gaps, in order, complete, and in the spec | `tests/live.rs` |
| The block goes to the terminal on standard error, never to standard output; absent without a terminal; plain under `NO_COLOR`, `TERM=dumb` and `--quiet` (a pty) | `tests/live.rs` |
| `xcom top` lists the machines of a live run, and answers for a finished one and a dead one | `tests/live.rs` |
| `--detach` returns the id of a started run, and the failure of one that did not start | `tests/live.rs` |
| An event, a key or a file of the run directory missing from the spec | `src/live/event.rs` |
| The reducer, the renderer, the mode rules, the pinning sequences, the policy, the run directory, the queue of a copy | unit tests in `src/live/` and `src/broker/policy.rs` |

`bench/cast_screen.py` replays a recording into a screen, and `bench/live_view_capture.py` makes one, so "the block does not overwrite the command's output" is checked from the bytes.

## A recorded run

`bench/live_view_capture.py` ran `xcom run --workers loopback:lab-1,loopback:lab-2 -- cargo build` on a pseudo-terminal of 100 by 28, over a workspace of 25 small crates, and killed lab-2's agent 5 s in. The files are in `docs/live-view/`.

| File | What it is |
|---|---|
| `loopback-two-workers.cast` | The recording, in asciicast v2: `asciinema play` plays it. |
| `screen-mid-run.txt` | The whole screen 4 s in: cargo's output above, the block below. |
| `status-block-mid-run.txt` | The block of that screen, below. |
| `top-mid-run.txt` | `xcom top` at the same moment. |
| `screen-after-loss.txt` | The screen 1.5 s after the kill: the loud line, and the block with lab-2 `LOST`. |
| `screen-final.txt` | The screen at the end: the block gone, the summary where the output ended. |

The block, 4 s in:

```
xcom 20261116T194728-119d  cargo  0:04 running \
jobs  3 done, 16 running, 0 queued; home 7, remote 9; 0.8/s
MACHINE  STATE  SLOTS           DONE  RATE   NOTE
home     busy   [########] 7/7     3  0.8/s
lab-1    busy   [####....] 4/8     0  -
lab-2    busy   [#####...] 5/8     0  -
```

The end of the run:

```
xcom: run 20261116T194728-119d ended in 0:19; the command exited 0
  MACHINE  STATE      PLACED  DONE  FAILED  RERAN  PEAK  BUSY  NOTE
  home     idle           11    18       -      0  14/7  0:17  took 7 reruns
  lab-1    connected      10    10       0      0   8/8  0:18
  lab-2    LOST            7     0       0      7   7/8  0:04  lost (agent_exit)
xcom: 1 worker problem. Add --strict to make a run like this exit 69.
```

The screens are made by `bench/cast_screen.py` from the bytes of the recording. `bench/cast_screen.py FILE --check` replays the recording write by write and counts the moments when a line of the block stands where the command writes: 0 on this recording, and 434 on a copy of it with the scroll-region sequences taken out.

## Left for later

| What | Why not now |
|---|---|
| `xcom run --tui` (design b) | Needs the pty relay; see above. |
| `XCOM_STRICT` and a config-file default | One way to ask is enough until someone needs two. |
