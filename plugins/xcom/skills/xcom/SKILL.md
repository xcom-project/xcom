---
name: xcom
description: Run long, independent, CPU-heavy processes on paired machines with xcom, and follow the run. Use when a job is many separate processes, each well over about 0.25 s (compiler runs of a big cargo build, test shards, parameter sweeps, renders), and more than one machine is paired. Not for short processes, one long serial process, or work that needs stdin or files outside the project.
---

# xcom: run a job across paired machines

xcom starts a command on this machine and places its separate processes on other machines that this one has paired with. The command's own exit status and output stay the same as at home. The MCP server `xcom` (tools `run`, `status`, `events`, `output`, `cancel`, `runs`, `machines`, `doctor`) starts a run in the background and lets you poll it. `doctor` checks this machine and gives a fix for each problem.

## When xcom fits

Use it when all of these hold:

- The job is many processes that do not depend on each other's running state: `rustc` processes of a `cargo build`, test shards, a sweep, renders.
- Each process runs well over 0.25 s. A placed process costs about 0.16 s of fixed overhead (fitted on the prototype: 0.155 s to 0.161 s), so a process under about 0.25 s is faster at home.
- At least one worker is paired. Call `machines`: a device with the role `worker` can take work. With none, xcom runs everything at home and gains nothing.
- The process needs no stdin and writes only inside the project's build directory. Anything else runs at home, and the events say why.

Do not use it for:

- One long serial process. xcom places processes; it does not split one.
- A single build whose critical path is one long chain. The measured ceiling for 11 projects was 1.00 to 1.28 times, set by that path.
- A job of a few short commands. Run them directly.

## Run a job

1. Check the machines. Call `machines`. If no device has the role `worker`, tell the user that pairing needs a person (`xcom pair` on both machines) and stop; do not try to pair from here.
2. Start the run. Call `run` with:
   - `argv`: the command, with no shell. For a shell line use `["sh", "-c", "..."]`.
   - `cwd`: the absolute project directory.
   - `workers`: leave it out for `auto` (the paired workers found now). A name you give, such as `tls:lab-1:7620`, is a promise: if it cannot be used the run does not start.
   - `programs`: absolute paths of programs besides `rustc` that the run may place. The command reaches them through `"$RUSTC_WRAPPER" PROGRAM ARGS...`, for example `xargs -P 16 "$RUSTC_WRAPPER" /abs/path/job`.
3. Keep the `run_id`. It is the handle for every other call.
4. Poll `status` with the `run_id` every few seconds. Stop when `status` is `ended` or `died`.
5. Read the result as below.

A cargo build is `run` with `argv: ["cargo", "build", "--release"]` and the project as `cwd`; xcom sets `RUSTC_WRAPPER` for the command.

If `run` fails it says why and what to do. Exit 69 means a worker you named cannot be used: fix it, or call `run` again with `workers` left out.

## Poll without missing anything

`status` gives the state now: `status`, `job` (running, done, queued), and one row per machine. For the detail, call `events` with `after: 0`, then pass the last `next_after` as `after` on each call. `seq` has no gaps, so no event is missed or repeated. The run is fully read when `ended` is true and `more` is false.

`output` gives the command's standard output and standard error. Read on with `offset` set to `next_offset`. To see the end of a long log, set `offset` to `size` minus the bytes you want. `stderr` also holds xcom's own messages.

Polling costs tokens. Poll every 5 to 10 s while a run is young, and back off to 30 s for a long one. Do not read all events of a large run: use `status`, and read `events` only to answer a question.

## Read the summary

When `status` is `ended`:

- `exit` is the command's own exit code. It is the result of the job. `xcom_exit` is what `xcom run` exits with: the same, or 69 for a worker problem under `--strict`, or 125 for xcom's own failure.
- `problems` counts the workers that did not help. 0 means every worker did its part.
- `machines` has one row per machine. Read `state`, `placed`, `done`, `reran` and `unused`.

A run that `died` has a process that is gone and no summary. Its command may still run. Tell the user and look at `output` and `events` for the last thing it did.

## Tell a worker problem from a command problem

A worker problem never changes the command's `exit`: xcom runs a lost worker's processes again at home, so the build is correct, only slower. So when `exit` is non-zero, the command failed on its own. Read `output`, as you would after a local run.

A worker problem shows in `problems` above 0 and in the machine row:

| `state` | Meaning | What to do |
|---|---|---|
| `lost` | The worker was in use and its link or agent ended. Its processes ran again at home (`reran`). | Tell the user the worker dropped. The result is still valid. Check that the worker is up. |
| `refused` | The worker answered and would not work for this machine. `fix` says how to pair. | Tell the user the `fix`. Pairing needs a person. |
| `left_out` | xcom could not use it: another architecture, no answer, a failed check. `reason` and `why` say which. | Report `why`. The run went on at home. |
| `connected` or `busy` | The worker took work. | Nothing. |

A machine with `unused` set had nothing placed on it, and `unused` says why. A worker that is `connected` with `placed` 0 means no process was eligible: they were too short, needed stdin, or wrote outside the project.

Never retry a run only because a worker had a problem. The result is already correct.

## Cancel

`cancel` asks the run to stop: it records the request and sends SIGTERM, which xcom forwards to the command. The answer `cancel-requested` means that and no more. A command that ignores SIGTERM goes on. Poll `status` until it says `ended` before you say the run has stopped.

## Limits to tell the user

- `run` starts a command on this machine with the user's privileges. It can change files. State what you will run before you call it.
- xcom needs Linux for `run`. When `run` fails, or a tool says this machine cannot run, call `doctor` and give the user the `fix` of each failed or warned check.
- If the xcom tools are not in this conversation, the plugin's server did not start. In Claude Desktop, plain chat never starts it: tell the user to open Cowork or the Code tab, or Claude Code. Elsewhere, the xcom program is missing: tell the user to install it from https://xcom-project.github.io/xcom/, restart Claude, and run `xcom doctor` in a terminal.
- Another tool, `xcom top RUN_ID`, shows a run on a terminal.
