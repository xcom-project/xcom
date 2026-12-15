# xcom

Run one job across several Linux machines you own that share a CPU architecture.

## Status

A viability prototype. `xcom run` places the `rustc` processes of a cargo
build, or any program you opt in, on other machines at exec time, and the
output is byte-identical to a local build. The measured results, in
`bench/`:

| Question | Result | Report |
|---|---|---|
| Does pooling two busy machines speed up three cargo builds? | Yes: median 0.694 of the best single machine's time, 9 of 9 rounds below 1.0. | `bench/m7-report.md` |
| Does it beat dividing the same builds between the machines as whole jobs? | No: the pool takes 1.214 times as long. | `bench/m7-report.md` |
| Does it pay for the test binaries of a Rust test suite? | No-go: every ceiling is 0.90 to 1.00. | `bench/m9-report.md` |
| Does it pay for many independent CPU-bound processes of 2 to 4 s? | Yes: median 0.697 and 0.589 of the best single machine, a no-cost ceiling of 0.659 and 0.575. | `bench/m10-report.md` |

Workers and runs are Linux only, and a worker must have the same CPU
architecture as home: another one is refused, because proc-macros and output
would differ. xcom places CPU processes only and has no GPU code. On macOS the
binary can pair, join, trust, be discovered, announce itself with
`xcom serve` and run `xcom sudo`; it cannot run work or be a worker.

A worker needs bubblewrap (`bwrap` on PATH) and FUSE: `fusermount3` (package
`fuse3`) and a `/dev/fuse` that the worker's user can read and write. Without
them `xcom run` exits 69 with "bwrap is not on PATH" or "cannot mount xcomfs".
`xcom doctor HOST` checks both, and `xcom doctor HOST --agent` hands what
fails to your coding agent ("When a check fails").

The machines in those reports are described by hardware profile only. The
protocol is specified in `docs/spec/`, with conformance suites in
`conformance/`. `docs/one-place-pairing.md` explains the join token.

```
xcom run [--workers loopback] [--place auto|home|remote] [--log FILE] -- cargo build --release
```

`--place remote` sends every eligible rustc to a worker, whatever the free
threads; an ineligible one still runs at home, because a worker cannot give it
stdin or paths outside the exported roots.

`--program PATH` (repeat, or `XCOM_PLACE=P1:P2`) lets the run place a program
besides rustc. Reach it through the wrapper, for example
`xcom run --workers HOST --program /x/bin/job -- bash -c 'seq 99 | xargs -P 28 -n1 "$RUSTC_WRAPPER" /x/bin/job'`.
It follows rustc's rules: paths under the exported roots, no stdin, outputs
only in writable roots (`CARGO_TARGET_DIR`), and under a root (then home's copy
runs) or the same sha256 on the worker. Anything else runs at home; the log says why.


## Pairing by code

Two machines pair by comparing six digits. No device ID is copied.

```
worker$ xcom pair --accept --as worker       # opens a window of at most 120 s
home$   xcom pair                            # finds it by mDNS; lists several
home$   xcom pair 100.64.0.73:7620           # or name it: for a tailnet or a VPN
      Code: 482 913                         # both screens show the same code
      This machine: home (K7QWXYZ-A2B3C4D-E5F6G7H)   # and the two IDs, swapped
      Other machine: worker (CH262ES-3KQ7XPM-RTW5NUB) at 100.64.0.73:7620
      Does the other machine show the same code? [y/N] y
paired worker (CH262ES) as worker: you may place work on it
```

Each side adds the other to its trust store with the opposite role. A window
pairs as a worker and `xcom pair` as a home unless `--as` says otherwise;
the other machine never decides your role. If the codes or the IDs differ,
answer `n`: nothing is stored. If several machines answer, `xcom pair` lists
them and you choose. A window shows at most three
codes, then closes. `--json` gives one JSON object per line for programs, and a
program answers the code question on stdin; there is no `--yes`. The window
and `xcom serve` need separate ports: stop one before the other. The protocol,
the attacks it stops and the rejected designs are in
`docs/spec/security.md`, "Pairing by code and discovery".

A worker that listens on a LAN address announces itself by mDNS
(`_xcom._tcp`: device ID, a short name, protocol version, architecture; no
paths, no user names). Then:

```
home$ xcom run --workers auto -- cargo build --release
```

uses every paired worker, tried where it was last reached, where you declared
it, and where mDNS finds it now, connecting with each one's pinned key. A
device that is not paired is never used. With no `--workers` and no source, a
machine that has paired a worker does the same; a machine that has paired none
does not search.

## Over a VPN

xcom works over any IP network: LAN, Tailscale, WireGuard, other VPNs.
Discovery by mDNS is LAN-only. Over a VPN, pair by address (or `--via-ssh`),
and auto reuses that address.

```
lab-2$ xcom pair --accept --listen 192.0.2.10:7620
home$  xcom pair lab-2.example.net:7620      # a name or an address; it is recorded
lab-2$ xcom serve --listen 192.0.2.10:7620
home$  xcom run --workers auto -- cargo build --release
home$  xcom trust set lab-2 --address lab-2.example.net --address 192.0.2.10
```

The address you pair at is both remembered and declared. `xcom trust set`
replaces the declared list (`--no-address` clears it), and `xcom trust list`
shows it. A name, such as a Tailscale MagicDNS name, is resolved at each run,
so it survives a change of address. IPv6 works: `[2001:db8::7]:7620`. A wrong
or hostile address costs one failed try: the connection is pinned to the
worker's key. The details are in `docs/spec/security.md`, "Over a VPN".

## Pairing from the home

Reading a code on a headless worker is awkward. A join token is made on the
home and carried to the worker once:

```
home$   xcom pair --token                  # prints: printf '%s\n' SECRET | xcom join ADDRESS HOME-ID -
worker$ printf '%s\n' 3f9c61e2a7b84d05c1e6f0a9d2b7384e | xcom join 192.0.2.5:7620 K7QWXYZ-... -
home$   xcom pair --via-ssh worker           # the same, with `xcom join` run on the worker over ssh
home$   xcom pair --via-ssh worker --install # first push this xcom to the worker, checked by sha256
home$   xcom trust list                    # VIA shows code, token, ssh or manual, and WHEN
```

The secret is 128 bits, works once, and dies in 10 minutes (`--for`, at most
1 h) or after three wrong proofs. The worker pins the home by the device ID in
the line and the home accepts the worker's key only on the connection that
proves the secret, so a relay or a replay fails. The line holds the secret:
send it only over a channel you trust, which `--via-ssh` does for you. `--json`
gives programs one object per line. The threat model is in
`docs/spec/security.md`, "Joining with a token".

## The worker account on an ssh worker

A worker reached over ssh (`--workers HOST`) runs xcom's agent, and every
placed process, as the ssh login user. Placed processes then have that
user's rights on the worker.

To keep them apart from the login user, give them their own account:

1. Create a user named `agents` on the worker.
2. Add a sudoers rule that lets the ssh login user run any command as
   `agents` with no password. `sudo -n` never asks, so a rule that wants a
   password fails.
3. Pass `--worker-user agents` to `xcom run` and `xcom doctor`, or set
   `XCOM_WORKER_USER=agents`.

With `agents`, `xcom doctor HOST` checks the sudo rule first (`sudo_agents`)
and prints the fix. A worker reached over TLS (below) is not affected:
`xcom serve` runs as the user who started it.

## Workers over TLS, with no ssh

A worker can be reached over TLS with a device key on each machine, and pair
once. Each machine has one Ed25519 key; its device ID names it. Pair by code
(above), or by hand:

```
worker$ xcom id                                      # prints the worker's ID
home$   xcom id                                      # prints home's ID
home$   xcom trust add WORKER_ID --name worker --role worker
worker$ xcom trust add HOME_ID --name home --role home
worker$ xcom serve --listen 192.0.2.41:7620        # runs as you; Ctrl-C stops it
home$   xcom doctor tls:192.0.2.41:7620
home$   xcom run --workers tls:192.0.2.41:7620 -- cargo build --release
```

`xcom doctor HOST` checks a worker, on Linux. With no host it checks this
machine: its key, trust store and paired workers, that the first `xcom` on
PATH is this one, and on Linux bubblewrap and FUSE, which only warn there
because a home that places all its work on workers needs neither. The macOS
build has this local `doctor` too.
`xcom serve` listens on the loopback address unless `--listen` says
otherwise, and the machine's firewall must allow the port. ssh workers work
as before. The design is in `docs/spec/security.md`.

Check M1 on a Linux machine from the repository root: `cargo nextest run`,
then `bench/m1_loopback.sh`. `M1_TRANSPORT=tls bench/m1_loopback.sh` runs the
same checks against a worker that is a real `xcom serve` with its own key,
over TLS on loopback.

## When a check fails

Each failed line of `xcom doctor` carries a fix. Every machine is different,
so a fix can need more than one line. `xcom doctor --agent` runs the same
checks, then hands them to your own coding agent:

```
home$ xcom doctor --agent                       # claude if it is on PATH, else codex
home$ xcom doctor tls:192.0.2.41:7620 --agent=codex
```

It writes the report (`doctor-report.json`) and a troubleshooting guide
(`AGENTS.md`, from `docs/doctor-agent.md`) to a new directory that only you
can read. It then starts `claude` or `codex` there, and removes the directory
when the agent exits. xcom itself sends nothing over the network. The guide
maps each check to its causes, the read-only commands that confirm them, and
the fix. It tells the agent to explain before it changes anything, and to
never read xcom's keys. Put each HOST before `--agent`.

An agent session has no terminal in which to type a password. For a fix that
needs root, the guide tells the agent to use `xcom sudo`:

```
xcom sudo -- apt-get install bubblewrap fuse3
```

A dialog shows the exact command and asks for your password. On Linux the
dialog is zenity or kdialog; on macOS it is osascript. xcom runs
`sudo -A -k -- COMMAND` with itself as sudo's askpass program, so the password
goes from the dialog to sudo and is never on disk, in the environment, in argv
or on the command's standard input. `-k` makes sudo ignore any cached login and
keep none, so one approval runs one command; a `NOPASSWD` rule that covers the
command runs it with no dialog. The command is argv, with no shell, and reads
the standard input of `xcom sudo`. With no dialog, or a command over 1000
characters, nothing runs: xcom prints the `sudo` line for you to run and exits
75. A cancelled dialog or a refused password exits 77. Each case where nothing
ran ends with a line that starts `xcom sudo: nothing ran`.

## Watching a run

`xcom run` says when a worker does not help. A worker named with `--workers`
that cannot be used stops the run before it starts, exit 69, with the fix;
`--fallback-home` runs at home instead. `--workers auto` warns for each
paired worker it does not find, and stops only when it finds none. A worker
lost mid-run gets a red line at that moment, and the end summary lists each
machine with what it ran, what it reran and why one sat idle. `--strict`
turns any of that into exit 69 when the command itself succeeded, except a
worker that only failed to end within 10 s of the end of the run with every
process finished: xcom reports it and the run keeps the command's status. A
worker that failed to end with a process still placed there fails `--strict`.

On a terminal, `xcom run` pins a status block under the command's output:
the job, and each machine with its slots and rate. `NO_COLOR`, `TERM=dumb`,
`--quiet` and a non-terminal each get the quiet form. `xcom top [RUN]` shows
a run from another pane, and `xcom top --json` prints its state for a
program. `xcom run --events FILE|-` writes the events as NDJSON, and
`--detach` starts a run in the background and prints its id. The design is
`docs/live-view.md`, the formats are `docs/spec/events.md`, and a recorded
run is in `docs/live-view/`.

## Use from an agent

An agent can run xcom two ways. Through the command line it runs
`xcom run --detach -- COMMAND`, which prints a run id once the command has
started, then `xcom top --json ID` for the state and `xcom top` for a person. Through
MCP it calls `xcom mcp`, a stateless server on standard input and output
(protocol 2026-07-28, with the old `initialize` handshake answered for older
hosts). Its eight tools are `run`, `status`, `events`, `output`, `cancel`,
`runs`, `machines` and `doctor`; a run is started once and polled by id, and
every call reads the run directory, so two servers agree and a run outlives
the server that started it. `machines` is read-only: pairing needs a person at
both machines. `doctor` checks this machine, as `xcom doctor --json` does. The
design, the errors and the security rules are in `docs/mcp.md`. `xcom mcp`
also runs on macOS, where `machines` and `doctor` work and the run tools say
they need Linux, as `xcom run` does.

The Claude plugin (a skill that says when xcom fits and how to read a run, the
server, and a prompt before `run` starts a command) installs from this
repository, which is its marketplace. In Claude Code:

```
/plugin marketplace add xcom-project/xcom
/plugin install xcom@xcom
```

In Claude Desktop: Plugins, Add, Add marketplace, Add from a repository,
`xcom-project/xcom`, Sync, then Add to this computer on xcom. The tools work in
Cowork and the Code tab. Install `xcom` first; `plugins/xcom/README.md` has
the details and what to do when the tools do not appear.

Or only the server, in Claude Code (checked with `claude mcp add --help`):

```
claude mcp add xcom -- xcom mcp
```

Another MCP host runs the same command. The stanzas below are the usual shape
for each host. None was run against that host: treat them as unverified.

| Host | Where | Stanza |
|---|---|---|
| Claude Desktop, Cursor (unverified) | `claude_desktop_config.json`, `.cursor/mcp.json` | `{"mcpServers": {"xcom": {"command": "xcom", "args": ["mcp"]}}}` |
| VS Code (unverified) | `.vscode/mcp.json` | `{"servers": {"xcom": {"command": "xcom", "args": ["mcp"]}}}` |
| Codex CLI (unverified) | `~/.codex/config.toml` | `[mcp_servers.xcom]` with `command = "xcom"` and `args = ["mcp"]` |

The server is checked with the official MCP Inspector
(`npx @modelcontextprotocol/inspector --cli --format json -e XCOM_STATE_DIR=DIR xcom mcp --method tools/list`).

## Working thesis

The protocol is not the hard part. Splitting the job is. Each class of job splits
at a different seam:

| Job class | Seam | Prior art |
|---|---|---|
| Independent tasks (sweeps, test shards) | None needed | HTCondor, Ray, Nomad batch |
| Task graphs (compiles, pipelines) | Content-addressed actions | Bazel Remote Execution API, sccache-dist |
| Coupled numeric work (LLM inference, training) | Layers or tensors | exo, MLX distributed, llama.cpp RPC |

The network sets the limit. 1 GbE moves about 125 MB/s; an M-series memory bus
moves 400 GB/s or more. A split pays only when a task does a lot of compute per
byte it ships.

## License

MIT OR Apache-2.0, at your option: `LICENSE-MIT` and `LICENSE-APACHE`.
