# Security

## Threat model

xcom runs code on a second machine and lets that machine write files on the first. A wrong trust decision gives one machine control of the other. This section names the threats.

| Threat | What the party can do |
|---|---|
| Attacker on the LAN | Read, change, drop, replay and inject packets. Answer discovery queries with false names and addresses. Connect to any open port, including the port of `xcom serve` and of a pairing window. Race a real machine to a pairing window. Sit between two machines that pair ("Pairing by code"). |
| Malicious worker | Send any frame to the broker. Return wrong output, wrong files and wrong numbers. Claim a toolchain it does not have. |
| Malicious home | Send any frame to an agent. Start any program in the worker's account. Ask for any file the worker can read. |

A machine whose operating system is already under the attacker's control is out of scope. So is another process of the same user on home, because it can reach the stub socket (see "Today").

The design assumes that all machines belong to one owner, and that the code to place is the owner's own code. A worker is still trusted for the bytes it returns. Home loads a proc-macro that a worker built and ships an rlib that a worker built. A malicious worker can therefore run code at home. Rule 7 ([rules.md](rules.md)) closes the other paths. It does not close this one.

## What each side may trust (protocol 5)

| Side | MAY trust | MUST NOT trust |
|---|---|---|
| Home about a worker | That the transport shows the worker's identity (see "Today"). That frames arrive in the order sent. | The output, the files and the exit status of a placed process. The `Hello` tool versions. The numbers in `Heartbeat` and `Stats`. The `id` and `writer` fields: home checks them against its own record of where it placed each process (below). That a file request is for work it runs, or that its path stays in the roots: home checks both (below). The text of `Error`. |
| Worker about home | Nothing about the content. By design the worker runs what home asks, as the worker's account. | — |
| Stub about the broker | The broker of the same user, reached through a private directory. | — |
| Broker about a stub | The stub of the same user. | — |

A worker owner MUST pair only with a home whose code the owner is willing to run. The protocol does not limit what `Spawn` can start. The isolation of the process is the job of the launcher on the worker, not of the protocol (`src/agent.rs::Agent::spec_for`, `src/launcher.rs::NamespaceLauncher`).

The protocol has no authentication and no encryption. It relies on its transport for both. A transport MUST give confidentiality, integrity and authentication of both peers. A plain TCP stream is not a conforming transport. The reference implementation has two: ssh and TLS with device keys (below).

### A worker speaks only of its own processes

A worker can send any frame. Home MUST NOT let one worker act on a process of another worker, or speak for home or a stub. [lifecycle.md](lifecycle.md), "Frames from a worker", has the rules. In short:

- Home MUST scope every process id to the worker session it placed the process on. A frame from worker W that names process X (`Started`, `Stdout`, `Stderr`, `Exit`, `Error`, `Stats`, or the `writer` of `Create`, `Mkdir` or `Put`) is taken only while X is live on W.
- Home MUST refuse from a worker every frame that only a stub, the broker or home sends: `Spawn`, `Signal`, `Placement`, `Rerun`, `Probe`, and the file replies and notices.
- On a refused frame home MUST treat the worker as hostile. It records the violation and does not act on the frame. It stops reading the worker and loses it with `protocol_violation`, which reruns the worker's processes at home under rule 6 ([rules.md](rules.md)).

This stops one worker from forging the output, the exit or the files of a process that another worker runs. It does not make a worker's own output true. A worker still returns what it likes for the processes it runs. After a violation its processes run again at home. Output it forwarded before the violation has reached the user. The rerun either repeats those bytes or stops at the first byte that differs and exits with 125 ([lifecycle.md](lifecycle.md), "Rerun at home").

[scenarios.md](scenarios.md) gives the hostile cases as files that a broker can run.

### A worker reads only while it runs work

Pairing a worker MUST NOT give it read access to home's files. A worker reads home's files only to serve the processes that home placed on it. [files.md](files.md), "Read scope", has the rules. In short:

- Home MUST serve a file request from worker W only while a run has a live process on W. Before the first `Spawn`, and after home reads the `Exit` or `Error` of W's last live process, every file request gets `EACCES`, reads and changes alike.
- Home MUST check that every path of a request is normal and lies under a root of a live run. A path that leaves the roots makes W hostile (`bad_path`, `outside_roots`). Home opens every path beneath its root's descriptor and follows no link, so a symlink gets `ELOOP` and is not read through.
- A refusal for no live run is not a violation, because an honest worker can send such a request. A path that leaves the roots is a violation, because an honest worker never sends one.

**Why the unit is the run and not the process.** A worker runs all the processes that home places on it, as one account. It can read their memory, their open files and every byte that it fetches for them. A scope for each process inside one worker would stop nothing that the worker cannot already do. The useful line is between a worker with work and a worker without it.

**What it does not stop.** While a run is live on a worker, that worker can read every file that the roots serve, not only the files that its processes open. Two workers of one run see the same files. The roots and the files they serve are kept narrow for this reason ("What a run exports").

### What a run exports

A run exports these roots, and nothing else (`src/broker/roots.rs`).

| Root | Class | Why a placed process needs it |
|---|---|---|
| The git top level of the working directory, or the working directory outside git. Only the files git tracks (below). | ReadOnly | The sources: the crate and the files that `include_str!` and `#[path]` name. Their full set is known only when rustc runs. |
| Each path dependency of the build that is outside the git top level. Only its tracked files, or every file if it is in no repository. | ReadOnly | The sources of that dependency. Cargo reports it (`cargo metadata --offline`). |
| `$CARGO_HOME/registry/src` | Static | The unpacked sources of registry dependencies, which rustc compiles. |
| `$CARGO_HOME/git/checkouts` | Static | The checked-out sources of git dependencies. |
| `CARGO_TARGET_DIR`, or `target` in the project | Writable | rustc reads the `.rlib` and `.rmeta` of the dependencies and writes its outputs here. |
| `CARGO_BUILD_BUILD_DIR`, if set | Writable | Cargo's intermediate outputs, as for the target directory. |

These are not exported. The toolchain: the worker uses its own, shown at home's path (`src/launcher.rs`, `worker_rustup`). Cargo's configuration and credentials. The registry index and the `.crate` archives. The git databases, which hold every revision of a private git dependency.

**A ReadOnly root serves files, not a directory.** The git top level held `.git`, the untracked files next to the sources (an `.env`, a key, notes) and sibling projects, and a worker that was paired could read all of it. A ReadOnly root now serves only the files git tracks, listed once when the run starts. The rules are in [files.md](files.md), "What a run exports". In short:

- `.git` is never served. Untracked and ignored files are not served. `xcom run --export-untracked` adds the untracked ones that git does not ignore.
- A file named `.env*`, `*.pem`, `*.key`, `id_*` or `credentials*`, in any case, is not served, even when tracked and even with `--export-untracked`. A committed `.env` is still a secret. The only way to serve one is to name that file: `--export-file PATH`.
- A directory listing does not name what is not served. A withheld path gets `ENOENT`, byte for byte the reply to a missing one, so a worker cannot confirm that a guessed name such as `.env` exists. It cannot read it.
- The worker passes that `ENOENT` on, so the process that asked may go on with a wrong answer. Home records which processes were live on the worker at the read, holds back their later output, and runs each of them again at home when it ends. The build is the build at home ([lifecycle.md](lifecycle.md), "Rerun procedure"). The cost is time, not correctness: a process that ran beside the asker runs again too.
- A worker can still learn that a directory holds an entry that is not served (its listing has lease `None`), and that one of its processes ran again at home (home rewrites that process's files). Neither names the entry ([files.md](files.md), "What a run exports").
- `xcom doctor --exports` lists what a run started in the current directory would export and what it would hold back. It needs no worker.

**No root covers the home directory.** Home MUST NOT export the home directory or a directory above it, in the form written or in the resolved form. A dotfiles repository makes the git top level the home directory. A command run from the home directory outside git does the same. If the git top level covers home, home exports the working directory in its place, unless that covers home too. A process that names a path outside the exported roots runs at home (`src/eligibility.rs`, `check_paths`). The reference prints `xcom: PATH holds your home directory, so no worker sees it; processes that need it run at home (run from a project below home)`.

**No Writable root holds a root of a narrower class.** Withholding and the read-only class follow a path's text. A worker that renamed a directory between a Writable root and a ReadOnly root below it (for example `CARGO_TARGET_DIR=/srv/ci` with the checkout at `/srv/ci/src/proj`) would read the withheld files and write into the read-only tree through the Writable root's name. Home MUST NOT export such a Writable root, and MUST refuse with `EBUSY` any change to a directory that holds another export ([files.md](files.md), "A directory between two exports"). The first rule alone is not enough: the second holds even if a root list gets past the first. The reference prints `xcom: PATH is writable and holds PATH2, which workers may only read, so no worker uses PATH; processes that write there run at home (set CARGO_TARGET_DIR and CARGO_BUILD_BUILD_DIR to directories outside the project and its dependencies)`. Reviewer reproduction: a rename of the directory, a `Get` of the withheld `.env` and a `Put` of an executable git hook all succeeded before the fix.

---

## Today: the model of the reference implementation

### Transport: ssh

For a worker named by an ssh spec or by the worker source the broker starts the agent with `ssh`. The frame stream is the standard input and output of that command (`src/remote.rs::spawn_agent`). The broker opens one ssh master connection for each worker and runs commands over it (`src/ssh.rs::Master`, `src/ssh.rs::Master::open`).

Every connection uses these options (`src/ssh.rs::trust_options`):

| Option | Effect |
|---|---|
| `BatchMode=yes` | No prompt. The connection fails instead of asking. |
| `StrictHostKeyChecking=yes` | An unknown or changed host key stops the connection. |
| `GlobalKnownHostsFile=/dev/null` | The system list of host keys is not used. |
| `UserKnownHostsFile=<path>` | Only the keys that xcom pinned are used. |
| `UpdateHostKeys=no` | The server cannot add keys to the pinned list. |
| `ConnectTimeout=10` | A connect attempt ends after 10 s. |
| `ServerAliveInterval=5`, `ServerAliveCountMax=3` | A silent server ends the connection after about 15 s. |

**State directory.** xcom keeps its device key, trust store, admission cache (`workers.json`), `seen` file and pinned host keys in one directory: `$XCOM_STATE_DIR` when it is set and not empty, otherwise `$XDG_STATE_HOME/xcom`, or `~/.local/state/xcom` (`state_dir` in `src/ssh.rs`). `XCOM_STATE_DIR` is the directory itself, with no `xcom` added. It moves only xcom's own files, so a command that `xcom run` starts keeps the caller's `XDG_STATE_HOME`. A program that needs a device identity of its own for one run, such as a broker that starts a worker per grant, sets it (`tests/state_dir.rs`).

**Pinned host keys.** The pinned keys are in `known_hosts` in xcom's state directory: `$XDG_STATE_HOME/xcom/known_hosts`, or `~/.local/state/xcom/known_hosts` (`src/ssh.rs::state_dir`, `src/ssh.rs::known_hosts_path`). xcom does not trust a key on first use. The command `xcom doctor` shows the key that a worker offers and the command that pins it. The operator runs that command (`src/doctor.rs::check_pinned`, `src/ssh.rs::open_failure`). For a worker from a worker source, the source gives the host key, and xcom writes its session `known_hosts` from it. A worker with no recorded key is not admitted.

**Credentials.** xcom never creates or stores a login credential. It reaches a worker only through an ssh agent or through a control socket that someone else opened. With `XCOM_SSH_CONTROL_PATH` set, a missing master is an error, and never a direct login (`src/ssh.rs::CONTROL_PATH_ENV`, `src/ssh.rs::control_path_from_env`, `src/ssh.rs::Master::require_shared`, `src/ssh.rs::Master::attach`, `src/ssh.rs::Master::client_options`).

**Host names.** The broker refuses a host name that starts with `-`. It also refuses a name with a character outside letters, digits and `.-_:`. So ssh cannot read the name as an option (`src/ssh.rs::check_host`).

### Transport: TLS with device keys

An alternative to ssh, built in `src/device.rs`, `src/trust.rs`, `src/tls.rs`, `src/pump.rs`, `src/serve.rs` and `src/broker/carrier.rs`. A worker reached as `tls:HOST[:PORT]` uses it. A worker reached by an ssh spec or from the worker source still uses ssh, unchanged. The frame protocol stays at version 5: the transport is not a frame.

**Device identity.** Each machine has one Ed25519 key, made on first use by `xcom id`, `xcom serve`, or a run with a TLS worker. A run with only ssh workers never makes it.

| Item | Rule |
|---|---|
| File | `device.key` in the state directory, PKCS#8, made with mode `0600` in a directory of mode `0700`. |
| Check at every load | A regular file, not a link, owned by the user, with no group or other permission bits. Otherwise xcom refuses to use it and prints `chmod 600 PATH`. |
| Creation | Written to a private temporary file, then hard-linked into place. Two first uses at once end with one key. |
| Device ID | SHA-256 of the 44-byte SubjectPublicKeyInfo of the public key. Hashing the DER form and not the raw 32 bytes ties the ID to the algorithm. |
| Text form | RFC 4648 base32, a Luhn mod-32 check character after each 13 characters, groups of 7 joined by `-`: 56 characters and 7 dashes. This is Syncthing's form. Base32 has no `0`/`O` or `1`/`l` pair to confuse when read aloud or typed from a phone, and a mistyped character fails its check at `xcom trust add` and not as a silent refusal later. Input is read in any case, with or without dashes. |

A device is its key. A new key is a new device and needs new pairings.

**Trust store.** `trust` in the state directory lists the paired devices:

```
xcom-trust 1
# ID NAME ROLES
CH262ES-... worker worker
retired 7PX63GS-... old-laptop
```

A `retired` line records a device that `xcom trust remove` took out. It trusts nothing. It lets `xcom serve` tell a revoked device from a stranger when it logs a refusal. At most 64 are kept, oldest first out. Pairing the device again deletes its line.

| Role | Meaning |
|---|---|
| `worker` | This machine may place work on that device. This machine, as home, accepts that device as a worker. |
| `home` | That device may place work on this machine. This machine, as worker, accepts that device as a home. |

A device can have both. Names are unique and are one word of letters, digits, `-`, `_` and `.`.

- Writes go to a private temporary file and a rename, under a lock, so a reader sees the old file or the new one, and two `xcom trust` commands do not lose each other's change. The temporary file is made with `O_EXCL` and mode 0600, so a link planted at its name is replaced, never written through.
- Home reads the store through one descriptor that it opens with `O_NOFOLLOW` and checks with `fstat`, not by checking the path and then reading it, so the file cannot change between the check and the read. xcom makes the state directory with mode 0700. A state directory that another user owns, or that group or others can write, is refused like a bad file, with the fix in the error: another user could replace the store there (tested: `a_state_directory_others_can_write_is_refused_with_the_fix`, `a_link_where_the_temporary_file_goes_is_not_written_through`, `a_store_is_saved_privately_and_read_back`).
- A store that cannot be read whole is refused whole. A bad line, an unknown role, a duplicate, a missing header, or a file that is not the user's or that group or others can write, makes `xcom serve` and `xcom run` trust nobody until it is fixed. xcom does not skip the bad line, because the rest would then mean something the file does not say. The error names the line.
- The file is not signed. Anyone who can write to the state directory can already change the key and the binary, which is why the directory is checked.

**Handshake.** TLS 1.3 only, with raw public keys ([RFC 7250](https://www.rfc-editor.org/rfc/rfc7250)) in both directions and no certificates. TLS 1.2 is not built in. Each side sends its SubjectPublicKeyInfo as its certificate and signs with Ed25519. Each side then takes the SHA-256 of the key the other presented and decides:

| Side | Policy |
|---|---|
| Worker (`xcom serve`) about a home | The device is in the trust store with the role `home`. |
| Home about a worker | The device is in the trust store with the role `worker`, and, when the worker came from a source with a `device_id`, is exactly that device. |

The store is checked at every handshake (one `stat`, and a read when the file changed), so a pairing takes effect without a restart. ALPN is `xcom/5`, the frame protocol version; a peer that speaks another version fails the handshake before any frame. Session tickets and resumption are off: every session proves its key again.

A refusal gives the peer the alert `access_denied`, and each side says what to do:

| Case | Worker log | Home prints |
|---|---|---|
| Home not paired | `ADDR: refused: device ID is not paired` | `ADDR refused this machine: it has not paired device ID. On the worker run: xcom trust add ID --name NAME --role home` |
| Worker not paired | n/a | `ADDR was refused here: device ID is not paired. pair it on this machine: xcom trust add ID --name NAME --role worker` |
| Paired for the other role | `... is paired, but not as a home` | The matching line with the role to add. |
| Pinned device differs | n/a | `the peer is device X, not the pinned Y` |
| Trust store unusable | `the trust store is unusable: ...` | The same text on whichever side holds the bad store. |

**Revocation.** `xcom trust remove` takes effect on new connections at once. `xcom serve` also looks at the store every second and cuts a session whose home is no longer paired as a home. The agent then sees its stdin close, kills its processes and unmounts. An unreadable store ends no session; it refuses new ones. The cut gives home no reason. The worker cannot send one: the frames of an agent name processes, so a frame from the worker that is not an agent's is a violation ([lifecycle.md](lifecycle.md), "Frames from a worker"), and the TLS library offers no alert to send mid-session. Home sees the connection break and loses the worker with `link_dead`. Its `machine` event has a `fix` that names both causes: the network, and a worker that removed this machine (`xcom trust add` on the worker pairs it again). A frame or alert that tells home the reason would change the wire format, so it is not part of this version.

**Exposure.** `xcom serve` listens on the loopback address unless `--listen ADDR:PORT` says otherwise. A peer that is not paired can open a TCP connection and start a handshake; it learns nothing else.

| Limit | Value | Why |
|---|---|---|
| Handshakes open at once | 32 in all and 4 for each source address. The accept loop takes the place before it starts the handshake's thread, in one critical section (`src/admission.rs`), so a burst cannot start more. At a limit the gate closes the oldest connection that has sent no byte yet and gives its place to the newcomer; the newcomer is closed unread only when every connection in the way has sent a byte. The place frees when the handshake ends or its thread panics. | Bounds the threads and sockets an unpaired peer can hold. An idle connection is the cheapest to lose, so a stranger holding idle connections cannot lock out a paired home (tested: `idle_connections_from_a_stranger_do_not_lock_out_a_paired_home`: 243 of 243 tries refused before, none after, in 5 s on loopback with 32 idle connections kept open). |
| Time to the first byte | 2 s from accept, separate from the setup timeout. A connection that has sent nothing by then is closed, silently (tested: `a_connection_that_sends_nothing_is_closed_long_before_the_setup_timeout`). | A client sends its hello at once. An idle connection must not keep its place for the whole setup timeout. |
| Time for the handshake and the first message | One deadline of 10 s from the first byte, for the whole exchange. A peer that sends a byte at a time is cut at the deadline; a timeout on each read would restart with every byte. | Slowloris. |
| Cost of a peer that is not paired | The place, the handshake's cryptography and one `stat` of the trust store. No agent starts, no directory is made, no file is opened: the store is read again only when the file changes. | A flood costs CPU for the handshakes and nothing on disk. |
| Accept errors | After an error that does not clear by itself, such as EMFILE, the accept loop of `xcom serve`, of a pairing window and of a join offer waits 100 ms and logs the first error of the run (tested: `a_persistent_accept_error_is_logged_once_and_does_not_spin`: 598 ms of CPU in 600 ms before, under 200 ms after; for the window `a_persistent_accept_error_is_noted_once_and_does_not_spin`: 578 ms before, under 200 ms after). A peer that resets before it is accepted costs no wait. | A full file table must not turn the loop into a busy loop that starves the sessions. |
| File reads in flight for a worker | 16 threads answer; at most 256 reads are taken and unanswered (running or queued). The 257th is a breach (`too_many_reads`) and loses the worker. A thread that cannot start is handled, not a panic (release builds abort on one). | A worker that stops reading its stream and floods `Get` made home start a thread for each request: 500 reads on a stalled stream took threads from 2 to 502 before (reviewer's measurement; tested: `reads_on_a_stalled_stream_do_not_each_take_a_thread`: 200 reads took 200 threads before, at most 20 after). |
| Unfinished puts for a worker | 64. The 65th is a breach (`too_many_puts`). Each holds two descriptors. | `Put` frames with no chunks held two descriptors each: 100 puts took 5 to 206 descriptors before (reviewer's measurement; tested: `puts_that_never_get_a_chunk_do_not_each_hold_two_descriptors`, `the_put_past_the_cap_is_a_breach_before_it_holds_anything`). |
| Refusal log | Weighed by who is refused, below. | A flood cannot fill the disk, and cannot hide the refusal an owner needs. |
| Sessions | `--max-sessions` (default 8) for paired homes. | Bounds what a paired home can start. |

**Which address is a source.** An IPv4 address; an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) as that IPv4 address; any other IPv6 address as its /64. Without that, one host with a /64 (2^64 addresses) or one that writes its IPv4 address both ways would have a share for each (tested: `an_ipv4_mapped_ipv6_address_counts_as_the_ipv4_address`, `addresses_in_one_ipv6_64_count_as_one_source`).

**Stalled handshakes.** A peer that sends one byte and stalls is not idle, so it is not the first to go. It is protected for 3 s (`STALLED_AFTER`), which is far longer than an honest handshake takes; after that, when the gate is full, the oldest such handshake is closed for the next arrival (tested: `handshakes_that_send_a_byte_and_stall_do_not_lock_out_a_paired_home_for_the_setup_timeout`: with 32 such connections from 8 addresses the home was locked out for the whole 6 s test before, and gets in after about 3 s now; `a_handshake_that_has_stalled_is_evicted_for_a_newcomer_at_a_full_gate`). An idle connection is always closed before a stalled one. A caller leaves the gate with `Ticket::finish` before it does what cannot be undone; `finish` says whether the gate had closed the connection first, and then the caller stops without spending the token, counting a guess or starting an agent (tested: `a_connection_the_gate_closed_does_not_spend_the_token`, `a_connection_the_gate_closed_burns_no_guess_and_takes_no_place`). The window and the offer listen without blocking, and a socket they accept is made blocking at once, because macOS passes `O_NONBLOCK` on to it and a non-blocking socket ignores the read timeout of the first-byte wait (tested: `a_connection_taken_from_a_nonblocking_listener_is_blocking`, `a_first_byte_that_comes_after_the_accept_is_waited_for`; Linux does not pass the flag on, so these tests pass there before the fix too and guard the macOS case only through the explicit flag check). A window gives up its place in the gate when it takes the one place for a comparison, so a person who takes a minute over a code is not a stalled handshake (tested: `a_person_comparing_codes_for_longer_than_the_stall_time_is_not_cut_by_a_flood`, which failed with `Broken pipe` while the window kept its place). The offer does the same once the proof is accepted, and whether a token was spent is the token's own state, not the gate's: a gate that closed the proven join's connection must not make the offer report "expired" over a join that was written (tested: `a_join_past_its_proof_is_not_lost_when_a_flood_fills_the_gate_mid_exchange`, which failed with `no machine joined in 4 s and the token is dead` before).

**What the gate does not stop.** An attacker with many source addresses that opens new connections steadily can win most of the arrivals at a full gate, so a paired home may need several tries during the attack; the gate bounds how long and how much, it does not make the port immune. A paired home that shares an address (or an IPv6 /64) with the attacker shares its 4 places. A fix would need a cookie or a proof of work before the TLS handshake; it is not built. The per-source cap and the stall rule were added after a review found that the first version kept a started handshake until the setup deadline (`a_burst_of_stalled_connections_never_runs_more_than_a_sources_share_of_handshakes` shows the cap: peak 32 before the gate, 4 after).

**The refusal log.** A refusal is logged by its weight, so noise from strangers cannot use up the room that a real refusal needs.

| Weight | Which refusals | Limit |
|---|---|---|
| Paired | A device that is paired for another role, or that was paired once and removed (the `retired` line). The line names the device. | None from noise. A ceiling of 1000 lines for each 60 s window holds back a paired device that loops, and the window summary counts what it held back. |
| This machine's own fault | The trust store cannot be read. | The first line for each reason in a window, then a count. |
| Noise | A device that was never paired, a key that is not Ed25519, a handshake that fails, times out or sends garbage. | 3 lines for each source address in a window. Up to 64 addresses are told apart; the rest share one bucket of 10 lines. So a flood writes at most 202 lines in a window, from wherever it comes. |

A timer ends each window and writes one line that says how much it held back, with the three loudest source addresses and their counts. The line comes even if no other connection follows. A refused peer also gets its alert before the socket closes: the worker sends a FIN and reads what the peer already sent for up to 200 ms, because, as inferred from three tests that failed with 'Broken pipe' on a loaded box, closing a socket that holds unread bytes makes the kernel send a reset, and the peer's next write fails before it reads the alert.

The agent runs as the user that runs `xcom serve`; there is no `sudo` and no `agents` account, so `--worker-user` does not apply to a TLS worker.

**What it costs.** TLS ends in `xcom serve`, and the agent's plaintext crosses a local pipe: one more copy and one more thread for each session than ssh has. The binary is not pushed: the owner of the worker installs xcom, and a home and a worker of different builds meet at the `Hello` check, as before. Pairing by code is below.

### The worker account (ssh)

The agent runs as an account chosen by `--worker-user` or `XCOM_WORKER_USER`. The default, `self`, is the ssh login user. The other value, `agents`, is a separate account reached with `sudo -n -u agents`, which keeps placed processes apart from the login user's files and keys (`src/ssh.rs::WorkerUser`).

### The agent binary (ssh)

The broker sends its own executable to the worker. The worker stores it as `~/.cache/xcom/bin/<sha256>/xcom`. The script checks the sha256 with `sha256sum -c` before it makes the file executable and moves it into place. The name holds the hash, so a different binary is a different path (`src/push.rs::own_binary_hash`, `src/push.rs::store_binary_script`). The session directory is made with `umask 077` (`src/remote.rs::make_session_dir`).

### The stub socket

The broker creates a private directory with mode `0700` and puts its socket there (`src/private_dir.rs::PrivateDir::create`, `src/broker/mod.rs::Session::start`). Any process that can reach the socket can submit a `Spawn`. The directory mode is the only access control.

### The placed process

The reference launcher runs the process in a closed namespace. It unshares the user, process, network, hostname, IPC and cgroup namespaces. It ends the process when the agent ends. It shows system directories read-only and home's files through the view. The placed process therefore has no network (`src/launcher.rs::Args::identity`).

### What home enforces on file access

| Control | Source |
|---|---|
| Only export roots are visible, and only while a run is live on the worker. A path that leaves them closes the worker. | `src/broker/files/exports.rs::locate`, `src/broker/files/admit.rs` |
| No root covers the home directory. The cargo roots are `registry/src` and `git/checkouts` only. | `src/broker/roots.rs` |
| A ReadOnly root serves the files git tracked at the start of the run. `.git` and secret-shaped files are never served unless named, and a listing does not name what is withheld. A withheld path gets the reply of a missing one, and taints the processes live on the worker. | `src/broker/files/served.rs`, `src/broker/files/mod.rs`, `src/broker/files/taint.rs` |
| Every worker path is opened under the root's descriptor with `openat2` and no symlink is followed. | `src/broker/files/exports.rs::Exports::open_beneath`, `src/broker/files/exports.rs::Export::fd` |
| The protocol has no symlink, hard link or device operation. Listings omit them. | `src/broker/files/mod.rs::FileService::read_listing`, `src/broker/files/mod.rs::FileService::list_above` |
| Home reports permission bits only. A change with setuid or setgid is refused. | `src/broker/files/mod.rs::attr_of`, `src/broker/files/mod.rs::is_racy`, `src/broker/files/apply.rs::set_attr` |
| Only Writable roots take changes. An export root cannot be created, removed or renamed, and neither can a directory that holds another export that is not a plain Writable root (`EBUSY`). A Writable root that holds such an export is not exported. | `src/broker/files/apply.rs::FileService::parent`, `src/broker/files/apply.rs::FileService::ensure_writable`, `src/broker/roots.rs` (`shadowing_of`) |
| A put goes to a temporary file and is renamed into place. | `src/broker/files/apply.rs::FileService::finish_put` |
| A lost worker is cut off before the clean-up, so nothing of it lands after. | `src/broker/files/mod.rs::Quiet`, `src/broker/files/mod.rs::FileService::accept` |

### Known gaps

These are in [OPEN-ISSUES.md](OPEN-ISSUES.md).

- **Issue 16.** The broker and the stub print worker-supplied text to the terminal of the user, with no filtering.
- **Issue 21.** An agent starts one thread for each `Spawn`. A malicious home can use up threads on the worker.
- **Issue 17.** The agent has no timeout for a silent broker. It depends on the transport to end the stream.

---

## Pairing by code and discovery

Built in `src/pair/`, `src/pair_cmd.rs`, `src/mdns.rs` and `src/discover/auto.rs`. The design has not been reviewed by a cryptographer; it should be before anyone relies on it against a determined attacker. The comparison with other systems (Bluetooth, magic-wormhole, Syncthing) is from memory and was not checked against their documents. Statements marked "tested" name the test that shows them.

### Why

Without pairing by code, the owner runs `xcom id` on one machine, `xcom trust add` on the other, and the same the other way round. The check characters catch a typo, but a person still copies a 63-character string between machines, twice. Pairing by code takes one command on each machine and one comparison of six digits.

### Use

Two machines, one person at each (or one person who can see both screens).

1. On the machine that will do the work, open a window:

   ```
   worker$ xcom pair --accept --as worker
   xcom pair: waiting up to 120 s on 0.0.0.0:7620 as worker (CH262ES-...), pairing as a worker.
     On the other machine run: xcom pair   (or: xcom pair THIS-MACHINE:7620)
   ```

2. On the other machine, connect. `xcom pair` finds the window by mDNS. `xcom pair HOST[:PORT]` names it, for a network with no multicast (a tailnet, a VPN, a firewall that drops UDP 5353):

   ```
   home$ xcom pair                    # or: xcom pair 100.64.0.73:7620
   xcom pair: found worker (CH262ES) at 192.0.2.41:7620, pairing as a worker

         Code: 482 913

     This machine:   mac (K7QWXYZ-A2B3C4D-E5F6G7H)
     Other machine:  worker (CH262ES-3KQ7XPM-RTW5NUB) at 192.0.2.41:7620

     The other screen must show the same code, and the same two IDs the other way round.
     It will be trusted as: worker.
     Does the other machine show the same code? [y/N]
   ```

3. Both screens show the same six digits, and the two IDs, swapped. Each ID is shown to 20 characters (100 bits, three groups of the ID with their check character), not the 7 of `short` (35 bits): an attacker who can grind keys until one has the first 35 bits of an ID would otherwise show a lookalike on the screen. `short` stays in log lines, where it names no one to a person who is deciding. Each person types `y`. Each machine then adds the other to its trust store, and prints `paired worker (CH262ES) as worker: you may place work on it`.

If the codes differ, type `n` (or anything but `y`). Nothing is stored on either machine.

| Command | Does |
|---|---|
| `xcom pair --accept` | Opens a window and advertises it. Waits for one pairing. |
| `xcom pair` | Looks for windows for 2.5 s and keeps every record it hears. It tries each address of each record and sets aside those that do not answer. If exactly one address answers, it uses it. If more than one does (two machines, two records that claim one name or ID, or one machine with two addresses), it lists them all and the person chooses: a numbered question on a terminal, or an error that lists them for a program. None: an error. |
| `xcom pair HOST[:PORT]` | Connects to that address. No mDNS. The port is 7620 unless given. On the home, the address is recorded for `--workers auto` ([Over a VPN](#over-a-vpn)). |
| `xcom pair --list` | Lists the windows on the network, and pairs nothing. |

| Flag | Meaning |
|---|---|
| `--as worker\|home` | The role this machine plays. (`--role` is a deprecated alias that prints a warning.) The default is `worker` with `--accept` and `home` without it. The other machine never sets it: a window that says "I am home" does not turn the machine that connected into its worker. Two machines of one role are refused with the flag to use. |
| `--listen ADDR:PORT` | With `--accept`: where to listen. Default `0.0.0.0:7620`. |
| `--window SECS` | With `--accept`: how long the window stays open. Default 120, and 120 is the most; a larger value is cut to 120. |
| `--name NAME` | What to call the other machine in this machine's trust store. Default: the name it gave, which is its host name. |
| `--no-mdns` | With `--accept`: do not advertise the window. |
| `--json` | One JSON object per line on stdout (below). A program answers the code question with a line `y` or `n` on stdin. |

The role names what a machine does, as the trust store does ([Trust store](#transport-tls-with-device-keys)): the machine run with `--as worker` gets the other stored as `home`, and the other machine gets it stored as `worker`. A device that is already paired keeps its name and gains the role, so pairing the other way round later adds to the first pairing and does not replace it.

**Output.** Results go to stdout. Questions, notes and errors go to stderr. Exit status is 0 after a pairing and 125 for any failure. With `--json`, stdout holds these objects, one per line, and a failure also writes `{"event":"failed","error":...}` there:

| `event` | Fields |
|---|---|
| `waiting` | `listen`, `device_id`, `name`, `role`, `window_secs` |
| `found` | `name`, `device_id`, `port` (`xcom pair` after mDNS) |
| `code` | `code` (six digits), `from`, `own` (`name`, `device_id`), `peer` (`name`, `device_id`), `peer_roles`, `answer_within_secs` |
| `note` | `message` |
| `paired` | `name`, `device_id`, `roles`, `change` (`new`, `changed`, `unchanged`) |

There is no `--yes`. The comparison by a person is the authentication, and a flag that skips it would make the six digits decoration. A program that wants to pair must read the `code` event, show the code to a person, and write that person's answer to stdin.

**Failures.** Every error says what happened and what to do next. The cases (tested in `tests/pair.rs` and `tests/pair_cli.rs`):

| Case | What the command says |
|---|---|
| Nothing listens at the address | `... Check the address and that 'xcom pair --accept' is running there` |
| No window found by mDNS | `no pairing window found on this network. On the other machine run xcom pair --accept ... If this network passes no multicast ... xcom pair HOST:7620` |
| Port already used | `cannot listen on ADDR; is xcom serve or another pairing window running there? Stop it, or give another port with --listen` |
| Both machines claim one role | `both machines are pairing as worker; ... `xcom pair --accept` is a worker unless --as says otherwise, and `xcom pair` is a home unless --as says otherwise. Give one of them --as home` |
| Every window found pairs as this machine does | `every pairing window found pairs as a home, as this machine does: ... If this machine is to be the worker, run xcom pair --as worker` |
| More than one address answers | `3 machines are waiting to pair:` and a numbered list, then `name the one you mean: xcom pair HOST:PORT` |
| Person says no | `you said the codes differ, so nothing was paired. If the codes really differed, someone on the network may be between the two machines` |
| The other person says no | `the person at the other machine did not confirm, so nothing was paired; nothing was added here` |
| Reveal does not match commitment | `the other machine's reveal does not match its commitment ... Do not retry on this network until you know who` |
| Another machine is already being compared | The window turns the second attempt away before it reveals anything, and it costs no guess. The command says that the window cannot take this attempt now and to run both commands again. |
| Window over | `no pairing completed in 120 s and the window is closed. Run xcom pair --accept again when the other machine is ready` |
| Three attempts reached the code exchange, none confirmed | `3 attempts reached the code exchange and none was confirmed, so the window is closed. If the codes differed each time, or an attempt ended without a code, something on the network may be between the two machines or trying to pair` |
| The name is taken by another device | `the name 'worker' already belongs to device ...; pick another name ... Nothing was paired; run again with --name NAME`. Checked after the commitments and nonces are swapped and before the code is shown, so no person sees a code for it. A window counts it as a guess: it does not refuse at the peer's hello, because a free refusal there would tell a stranger, without limit, which names the trust store holds. A stranger can learn at most three names per window, the guesses it can use anyway (tested: `a_name_that_belongs_to_another_device_costs_a_guess_and_shows_no_code`). |
| The address is this machine | `that address is this machine; give the address of the other one` |

### Protocol

`xcom pair --accept` listens on its own port. It is not `xcom serve`: the two cannot share a port, and a pairing window never starts an agent or reads a file. The ALPN of a pairing channel is `xcom-pair/1`; a session channel's is `xcom/5`. A client of one that dials the other fails the handshake (tested: `a_pairing_client_cannot_talk_to_a_serve_socket_and_leaves_no_trust`, `a_session_client_cannot_use_a_pairing_window`).

```
initiator (xcom pair)                        acceptor (xcom pair --accept)
  TLS 1.3, raw public keys, ALPN xcom-pair/1; both sides accept any Ed25519 key
  Hello{version, role?, name, commit=C_I}  ->  <-  Hello{version, role, name, commit=C_A}
  Reveal{nonce=n_I}                        ->  <-  Reveal{nonce=n_A}     (each only after the other's Hello)
  both: check C_peer = H(commit label, side, peer key, peer nonce); else abort
  both: CODE = trunc6(H(label, K_I, K_A, n_I, n_A, exporter))
  people compare CODE
  Decision{accept}                         ->  <-  Decision{accept}
  both yes: each writes the other to its trust store
```

- `C = SHA-256("xcom pairing v1 commit" || side || key || nonce)`. The side and the committer's key are inside it, so a commitment cannot be reflected back to its maker or moved to another key (tested).
- `CODE`: the first 8 bytes of `SHA-256("xcom pairing v1 code" || K_I || K_A || n_I || n_A || exporter)` as a number, modulo 10^6, shown as `482 913`. `K` is the 44-byte SubjectPublicKeyInfo as the handshake showed it. `exporter` is 32 bytes of TLS exporter output, label `EXPORTER-xcom-pairing` (RFC 8446 section 7.5). Every field has a fixed length, so two inputs never concatenate to the same bytes. Changing the exporter, either key or a nonce changes the code (tested).
- Nonces are 32 bytes from the system's random source.
- Each side states its own role, and the two must differ. A side never takes a role from the other: the dialer is a home unless its own `--as` says worker.
- A message of the wrong kind at any step aborts. Each message is at most 64 KiB, as for the session setup.

**Half-pairing.** Each side stores the other after it has said `yes` and has read the other's `yes`. If the connection breaks between the two answers, one side may have stored the other and the other not. This is the two-generals problem, and the harm is small: the side that stored the device had a person confirm the code. The failing side says that nothing was paired. `xcom trust list` shows the truth, and `xcom trust remove` undoes it.

**Why the commitments.** A code that is only a hash of the two keys can be forged. The attacker sits between Alice and Bob and needs one key toward Alice and another toward Bob whose codes are equal. Each fresh key is a draw from 10^6 codes on its side, so the first collision comes after about 1000 keys on each side (a birthday collision). Measured by `without_commitments_a_forger_finds_agreeing_codes_with_few_keys` on a 16-thread Linux workstation, a debug build, 15 runs: 130 to 2146 keys on each side (median 831), 0.07 to 1.1 s (median 0.43 s). With the commitments, each side must fix its nonce before it sees the other's, so the code is uniform in the attacker's view and one attempt succeeds with probability 10^-6.

### Threat model of pairing

The attacker is on the LAN during pairing. It can spoof mDNS, connect to any port, race a real machine, relay traffic and change it. It does not control either machine and cannot see the screens. It can make a person type `y` only by fooling that person: nothing here defends against a person who types `y` without comparing the codes.

| Attack | Why it fails or is caught |
|---|---|
| Forge an mDNS record that points `xcom pair` at the attacker's window | The attacker's window shows a code. The real window shows nothing, or shows a code for another connection. The person compares, sees no match, types `n`. mDNS is a hint and grants nothing. |
| Copy a real window's name, ID and instance name into a second record, so that the dialer finds one window and not two | The finder keeps every record, not one for each instance name, and tries every address. Two answering addresses are a choice for a person, never an automatic pick (tested: `two_windows_that_claim_one_name_force_a_choice_and_nothing_is_paired`; the spoofer received nothing). The code screen shows the first 20 characters of the window's ID and of this machine's, so the person can tell which window the dialer reached. |
| A window that says "I am home", to make the dialer its worker | The dialer's role is its own: a home unless `--as` says otherwise. The window's offer is refused with the flag to use (tested: `a_window_that_offers_the_dialer_the_worker_role_is_refused_without_role`). |
| Relay the TLS stream untouched | There is no such thing: each side signs the handshake with its own key, so the attacker must end the TLS session on each side. |
| End a TLS session on each side and forward the pairing messages untouched | The commitments name the keys. The first reveal fails the commitment check on both sides and no code is shown (tested: `a_relay_that_forwards_the_messages_fails_the_commitment_check`). |
| End a session on each side and run the protocol honestly on both legs with its own key | Each leg is valid, with a different key pair, different nonces and a different exporter. The people see two codes that differ with probability 1 - 10^-6 (tested: `a_relay_that_swaps_in_its_own_keys_makes_the_two_codes_differ`). The attacker can claim "the other person confirmed" on each leg; that does not matter, because the people answer on what they see. |
| Choose keys or a nonce after seeing the honest ones, to make the two codes agree | The commitments are sent before any nonce. A reveal that does not match its commitment aborts (tested: `a_reveal_that_does_not_match_its_commitment_aborts`). Nobody reveals before holding the other's commitment (tested: `nobody_reveals_before_it_holds_the_other_commitment`). |
| Grind keys offline against the code | Without the commitments, 130 to 2146 keys each side (above). With them, the code depends on the honest nonce, which the attacker does not know when it picks its keys. |
| Reflect a side's own commitment back to it | The commitment holds the side and the key; the reflected one fails (tested: `a_reflected_commitment_is_refused`). |
| Replay a recorded pairing | A TLS session has fresh ephemeral keys; the nonces are fresh and the exporter differs. A replay yields a different code. |
| Guess: connect many times, hoping one code matches | A window lets at most 3 attempts reach its reveal (`MAX_GUESSES`), then closes. Each is a 10^-6 chance, so at most 3 x 10^-6 for a window. A window exists only when a person ran `xcom pair --accept`, and closes after at most 120 s (tested: `after_three_codes_that_nobody_confirmed_the_window_closes_and_refuses_the_fourth`). |
| Learn the code, then hang up before revealing, and try again | The window reveals its nonce as soon as it holds the peer's commitment, so from then on the peer can work out the code. The attempt is counted at that moment, atomically and before the reveal goes out, whether or not a person is ever shown a code. Without this, the attacker learned 498 codes in 10 s at no cost and a man in the middle could repeat until the two codes agreed (tested: `a_peer_that_hangs_up_before_its_own_reveal_still_uses_up_the_guesses`: 498 codes learned and the window open before; 3 learned and the window closed after). A stranger can still use up the three and close the window: the window fails closed, and the person opens another. |
| Race the real machine: connect first | One attempt at a time past the commitment exchange. The attacker's attempt shows a code to the person, who types `n` because the other screen shows nothing; it counts as one of the three. The real machine's attempt, if it arrives while that one is being compared, is turned away before the window reveals, and the command says to run both again. |
| Hold a place and say nothing | The window takes up to 8 handshakes at once and 4 from one address (`HANDSHAKE_LIMITS`, the gate of `src/admission.rs` that `xcom serve` uses). A connection that has sent nothing in 2 s is closed, and at a limit the oldest one that has sent nothing is closed for the newcomer. So a stranger's idle connections cannot keep the other person out (tested: `silent_connections_do_not_keep_the_other_person_out_of_the_window`, which failed before with `unexpected end of file`). The one place that is serialised is the comparison, which starts at the window's reveal; it is taken before the reveal, so a connection that cannot have it learns nothing. The swap of commitments and nonces has 10 s in all, so the place frees. A person's comparison is bounded by the window. |
| Flood the port | The gate above; a connection that finds every place held by connections that have sent something is closed unread. Concurrent attackers are counted atomically at the reveal: eight peers that learn the code and hang up at once learn at most three codes (tested: `peers_that_grind_at_once_learn_no_more_codes_than_the_guesses_allow`). A connection that never reaches the window's reveal does not use up the three (tested: `connections_that_never_reach_a_code_do_not_use_up_the_guesses`), because the window revealed nothing and no code could have been learned. |
| Wait for a window to be left open | The window closes at 120 s at the latest, an attempt in progress included (tested: `the_window_closes_on_time_and_refuses_the_attempt_after_it`, `an_attempt_still_waiting_for_a_person_when_the_window_closes_is_cut`). The listener is closed, so the next connection is refused. |
| Make the pairing socket do what the session socket does | Different ALPN, different listener. A pairing window starts no agent and opens no file. |

**What it does not stop.** An attacker who can keep a window busy or send junk can stop a pairing (denial of service); the person runs the command again. An attacker who fools the person into typing `y` wins. A machine that is already compromised is out of scope, as everywhere in this document.

**Cost of the failures.** A mismatch costs a retry and tells the owner something is wrong on the network. A commitment failure costs the same. Neither stores anything.

### Designs compared

| | Pairing over the TLS channel, accept-any-key (built) | A separate pairing protocol | Typed secret and a PAKE (magic-wormhole, SPAKE2) | Today: copy the IDs |
|---|---|---|---|---|
| What the people do | Run a command at each end; compare six digits | The same | One person reads a code from one screen and types it on the other | Copy two 63-character IDs, twice |
| What authenticates | The comparison, bound to the TLS keys and exporter | The same, if its own framing binds the keys | The secret, if guessed no more than a few times | The person's copying, checked by Luhn characters |
| Code to add | `src/pair/`: about 1,400 lines with its unit tests (counted with `wc -l`), and one policy that takes any key | A second framing, handshake and encryption, or none at all | A PAKE library to vet, and a rendezvous or direct channel | None |
| Channel binding | The exporter and both keys are in the code | Must be built; a plain TCP stream has none | Built in to the PAKE, not to TLS | Not applicable |
| Attack surface of an open window | A TLS handshake with any key, then three small JSON messages | A parser for a second protocol | A PAKE exchange | None |
| Chance that an attempt succeeds for an attacker | 10^-6 per attempt that reaches the reveal, 3 per window | 10^-6 if built as here | About 1/65536 per attempt with a 16-bit code (magic-wormhole's default, from memory) | Zero while the IDs are right |

Built: the first column. It reuses the transport that already exists, and what it adds is the commitment, the policy, the window and the dialer. It costs a listener that accepts a handshake from any key for at most two minutes, and the risk is that one policy accepts any key: that policy exists only in `src/pair/session.rs`, is used only with ALPN `xcom-pair/1`, and the channel carries only `Hello`, `Reveal` and `Decision`. It costs a person at both ends, which is the price of not copying IDs.

Rejected: a separate protocol. It would duplicate what TLS gives (a key proof, an encrypted channel, an exporter), and a plain TCP stream gives no binding between the code and the channel. The nearest existing system is Bluetooth's numeric comparison, which also commits before it reveals and compares six digits; it commits on one side only, and here both sides commit. Rejected: the typed secret with a PAKE. It has the shortest ceremony, but it adds a dependency that needs a vet, a typed code is a secret that can be read over a shoulder, and the guess odds are worse than 10^-6 unless the code is long.

### Joining with a token

Built in `src/pair/{token,offer,join}.rs`, `src/token_cmd.rs` and `src/join_cmd.rs`. It has had the same review as pairing by code: none by a cryptographer. The design and its rejected alternatives are in [../one-place-pairing.md](../one-place-pairing.md). Statements marked "tested" name the test that shows them; mutation runs (a guard removed, the named tests fail) are in the commit message of the change that built it.

**Why.** Pairing by code needs a person at both screens. A headless worker has none. A join token moves the one secret to the home, which the person already sits at.

**Use.**

```
home$   xcom pair --token                 # prints one line, waits up to 10 min
        printf '%s\n' 3f9c61e2a7b84d05c1e6f0a9d2b7384e | xcom join 192.0.2.5:7620 K7QWXYZ-... -
worker$ printf '%s\n' 3f9c61e2a7b84d05c1e6f0a9d2b7384e | xcom join 192.0.2.5:7620 K7QWXYZ-... -
paired mac (K7QWXYZ) as home: it may place work on this machine

home$   xcom pair --via-ssh worker [--install]   # the same, run on worker over ssh
home$   xcom trust list
NAME  ROLES   VIA    WHEN (UTC)        DEVICE ID
worker  worker  ssh    2026-11-17 02:31  CH262ES-...
```

| Command | Does |
|---|---|
| `xcom pair --token [--for 10m] [--as home \| --join-as worker] [--listen ADDR:PORT] [--advertise HOST] [--name NAME] [--json]` | Opens a listener, prints the join line, waits for one machine. `--for` is 1 s to 1 h. `--join-as` is the role of the machine that joins, default `worker`; `--as` is the role of this machine, and the joiner takes the other. The two exclude each other. `--role` is a deprecated alias for `--join-as`, with a warning. `--via-ssh` passes `--as` to `xcom join` when the joiner is not a worker. `--advertise` replaces the address in the line; without it the line holds the listen address, or this machine's address on the route to the network. With `--json` the line is the `join` field of an event `token`, beside `address`, `device_id`, `secret`, `role` and `expires_in_secs`; the result is the `paired` event of pairing by code. |
| `xcom join HOST[:PORT] HOME-ID SECRET [--as worker\|home] [--name NAME] [--json]` | Dials the home, proves the secret, stores the home. `SECRET` of `-` reads it from one line of stdin; the line that `xcom pair --token` prints uses it, because a secret in the argument list shows in `ps` to every user of the machine (the shell history still keeps the printed line). The role defaults to `worker`; `--role` is a deprecated alias for `--as`; the home refuses a machine whose role is not the one the token was made for, without spending the token. |
| `xcom pair --via-ssh HOST [--install] [same flags]` | Makes a token and runs `xcom join` on HOST over ssh, the secret on its stdin so that it never shows in a process list. The address in the join is the one HOST's sshd saw this machine connect from (`SSH_CONNECTION`), unless `--advertise` says otherwise. `--install` first pushes this xcom to HOST, checked by sha256 as the ssh worker path does; HOST must run this machine's operating system and architecture. ssh uses xcom's pinned `known_hosts` (`xcom doctor HOST`), or the master named by `XCOM_SSH_CONTROL_PATH`: the host-key check is the second lock. |

**Protocol.** ALPN `xcom-join/1`, exporter label `EXPORTER-xcom-join`: a pairing client cannot talk to an offer, and a join client cannot use a pairing window (tested: `a_pairing_client_cannot_talk_to_an_offer_and_a_join_client_cannot_use_a_window`). A session socket's ALPN is `xcom/5`, as before.

```
worker (initiator, xcom join)                       home (acceptor, xcom pair --token)
  TLS 1.3, raw keys. The worker admits only HOME-ID; the home admits any key.
  Join{version, role, name, proof}            ->
                                              <-    Joined{name}  or  Refused{reason}
  proof = HMAC-SHA256(secret, "xcom join v1 proof" || K_worker || K_home || exporter)
```

`K` is the 44-byte SubjectPublicKeyInfo as the handshake showed it. The secret is 16 bytes from the system's random source, shown as 32 hex digits. The home checks the proof with a constant-time comparison (`ring::hmac::verify`). The whole decision (spent, expired, too many failures, proof, version, role, name, trust-store plan) is one critical section, and the first accepted proof spends the token inside it.

**The secret is never written to disk.** It lives in the memory of `xcom pair --token`, which prints it once. The brief allowed a hash at rest; nothing here needs one, because a token does not outlive its process. Closing the command kills the token.

**Trust store.** Each side records how and when the entry was made as a comment line, `#made ID how SECONDS`, with `how` one of `code`, `token`, `ssh`, `manual`. An older xcom, which skips comments, still reads a store that a newer one wrote; a newer xcom reads an older store and shows `-` for the entries that have no record (tested: `an_old_trust_file_loads_lists_without_a_record_and_keeps_its_lines_when_one_is_added`). A `#made` line that does not read is ignored, because it grants nothing. Pairing the same entry again keeps how it was first made. The worker records the home as `token` also when `--via-ssh` delivered the join: it cannot tell.

| Attack | Why it fails or is caught |
|---|---|
| Read the join line on the network | The line crosses whatever channel the person chooses: that channel must be confidential for the token's life. With `--via-ssh` it is ssh, and the secret is on stdin. Whoever reads it within the life can join once, as the role the token names. This is the cost of the design. |
| Answer the worker's dial with another machine | The worker admits only the key whose ID is in the line, so it refuses before it sends a proof (tested: `a_wrong_home_id_in_the_join_line_makes_the_worker_refuse_before_it_sends_the_secret`). |
| Relay between a worker and the home with its own keys | Each leg has other keys and another exporter, so the proof the worker made does not verify at the home (tested: `a_relay_that_substitutes_its_own_key_fails_the_binding_and_burns_no_token`, which also shows the attempt costs one of three failures and does not spend the token). A worker that pins the home never reaches the relay at all. |
| Replay a proof on another session | The exporter differs (tested: `a_proof_made_for_one_session_is_refused_on_another`). |
| Use a token twice | The first success spends it under one lock (tested: `the_first_proof_spends_the_token_and_the_second_is_refused`) and closes the listener (tested: `a_spent_token_is_refused_because_the_listener_is_gone`). |
| Use a token late | Checked when the proof arrives, and the listener closes at the life (tested: `an_expired_token_is_refused_even_with_the_right_proof`, `an_expired_token_is_refused_and_the_listener_is_closed`). |
| Guess the secret | 128 bits, and three wrong proofs close the listener (tested: `the_third_wrong_secret_closes_the_listener_to_the_right_one`). |
| Close the offer by connecting and saying nothing | A connection that sends no proof is not counted (tested: `a_connection_that_proves_nothing_is_not_counted_as_a_wrong_secret`). |
| Join as a role the token was not made for | Refused after the proof, and the token is kept, so a typo costs nothing (tested: `a_token_for_a_worker_is_not_spent_by_a_machine_that_joins_as_a_home`). |
| Race two machines to one token | Handshakes run side by side, but the proof is checked and the token spent in one critical section, so one machine wins and the rest are told the token is used (tested: `of_four_machines_that_join_at_once_with_the_secret_exactly_one_is_paired`). |
| Hold the offer with idle connections | The offer takes up to 8 handshakes at once and 4 from one address, closes a connection that has sent nothing in 2 s, and at a limit closes the oldest silent one for the newcomer. Idle connections count nothing against the token (tested: `a_silent_stranger_does_not_keep_the_holder_of_the_secret_out`: the machine with the secret was refused for the whole life of the token, 414 tries in the reviewer's run, before; it joins after). |

**What it does not stop.** Anyone who can send three wrong proofs can close the listener: a denial of service, answered by making another token. Anyone who reads the join line before its owner uses it can pair as the role it names. The proof was not made to resist an attacker who holds the worker's key; that attacker is the worker. A machine whose operating system is under the attacker's control is out of scope, as everywhere here.

**Half-pairing.** The home stores the worker, then sends `Joined`. If that reply is lost, the home trusts a worker that stored nothing, and the token is spent. `xcom trust list` shows the truth and `xcom trust remove` undoes it; make another token.

**Known gap.** `--via-ssh` from a machine that cannot pin the worker's host key (`xcom doctor` runs on Linux) needs `XCOM_SSH_CONTROL_PATH` to name a master that already passed ssh's host-key check.

### Discovery

mDNS and DNS-SD ([RFC 6762](https://www.rfc-editor.org/rfc/rfc6762), [RFC 6763](https://www.rfc-editor.org/rfc/rfc6763)) through `mdns-sd` 0.21.7 with default features off: one daemon thread, no async runtime. Records carry IPv4 addresses only. A remembered or declared address ([Workers found by discovery](#workers-found-by-discovery)) can be a host name, an IPv4 or an IPv6 address.

**What is advertised.** Service type `_xcom._tcp`. The SRV record gives the port and the A records the addresses. The TXT record holds exactly these keys (`txt_of` in `src/mdns.rs`, tested to hold no `/` and no user name):

| Key | Value |
|---|---|
| `v` | The frame protocol version, `5` |
| `id` | The full device ID |
| `name` | A short name: the host name's first label, lower case, at most 32 characters |
| `mode` | `serve` or `pair` |
| `arch` | `std::env::consts::ARCH`, so home can refuse a worker of another architecture before it connects |
| `role` | Pairing windows only: the role the window pairs as |

The brief for this feature named the device ID, a short name and the version. `mode` and `arch` are additions: `mode` keeps a pairing window from being taken for a worker, and `arch` replaces a field the worker source would otherwise supply.

**Never advertised.** Paths, user names, the key, the trust store and the list of paired devices. The host name in the SRV record is `xcom-<7 characters of the ID>.local.`, not the machine's host name.

**Who advertises.**

| Who | When | Port | Address |
|---|---|---|---|
| `xcom serve` | When it listens on an address other than loopback, unless `--no-mdns` | Its listen port | The listen address if one was named; else all addresses of the machine, kept current |
| `xcom pair --accept` | While the window is open, unless `--no-mdns` | Its listen port | As above |

The record is withdrawn (a goodbye packet) when the window closes or the pairing ends. A process that is killed, Ctrl-C included, sends no goodbye: other machines keep the record until its TTL runs out, a connection to it is refused, and `xcom pair` says so and names the address to use.

**What a finder believes.** A record is a hint. A finder drops a record with a missing or malformed key, a `name` that is not a device name, an `arch` that is not 1 to 32 ASCII letters, digits, `-`, `_` or `.`, a port below 1024, or no usable address (unspecified, multicast, broadcast, link-local and, except in tests, loopback). The text of a dropped record is never shown. The charset keeps a terminal escape sequence or a newline in a TXT value from reaching the screen (tested: `a_record_whose_arch_or_name_holds_control_characters_is_dropped`, `a_record_with_a_terminal_escape_in_it_never_reaches_the_terminal`); as a second wall, `one_line` and the worker table drop every control character from any text that came from another machine, a worker's own error text included. It connects only to a found address to pair (a person chose it) or to use a paired worker, and a connection to a worker is pinned to the device ID that the trust store holds, so an attacker that points a record at itself fails the handshake before this machine sends its own key.

### Workers found by discovery

`xcom run --workers auto` takes every paired worker and tries it at three sources of addresses: where it last passed the pinned handshake (`seen`), where its owner declared it (`xcom trust set NAME --address`), and where mDNS announces it now. mDNS is one source of three, not a requirement. `auto` must stand alone (`--workers auto,loopback` is an error). With no `--workers` and no source, a run does the same, but only when the trust store holds a device with the role `worker`; a machine that has paired no worker does not search, so it pays nothing and behaves as it did. `xcom workers` with no source lists the same.

1. The trust store names the wanted devices: those with the role `worker`, and the addresses declared for each.
2. mDNS runs for 2 s. It ends early only when every paired worker has answered a pinned handshake at the address it last passed one at, and a record announces that address again (then it listens 0.4 s more). A record alone does not end it: anyone can announce an old address, and a worker that moved would then never be looked for. If the handshake at the remembered address fails, the note is dropped and the search listens the whole time (tested: `a_forged_record_naming_the_old_spot_does_not_end_the_search_for_a_moved_worker`; it found nothing against the earlier version). Without a note it cannot tell a forged record that answered first from the real one that is late, so it listens the whole time too (tested: `a_real_record_that_arrives_late_is_still_found_when_a_forged_one_answered_first`).
3. A record is matched by its device ID, and only a record with `mode=serve` counts. The worker's name is the one the owner gave when pairing, not the name it advertises.
4. A device ID is public: every record of a device carries it, so anyone on the LAN can announce a record with a real worker's ID and any port, address or architecture. Nothing a record says is believed beyond "try this address and port". Each address of each record is its own candidate, with the port and architecture of its own record, so one record cannot lend its port to another's address (tested: `each_address_of_each_record_is_its_own_candidate_and_records_lend_each_other_nothing`). A record whose architecture is not this machine's is passed over, not counted against the worker.
5. The order of the tries is not the attacker's to choose. Neither the address nor the instance name decides it, because an attacker picks both: a forged record at 10.0.0.1 sorts below a real one at 192.0.2.41 (this was a defect of the first version, which sorted by address and cut the list at 8; `more_forged_records_than_the_tries_whose_addresses_sort_below_the_real_one_do_not_stop_it` failed against it, after 84 s). The order is: (a) the address and port the worker last passed the pinned handshake at, whether or not a record announces it. Only a handshake the pinned key signed writes it, so it is not an attacker's to choose. It comes before any grouping or cut and no cap applies to it, so a crowd of forged records that list the real address among their own cannot evict it (tested: `forged_records_that_list_the_real_address_cannot_evict_the_remembered_one`; a version that grouped records by their lowest address failed it). Until this release a remembered address was tried only when a record announced it again, so a worker on a network with no multicast was never found (`with_no_mdns_a_paired_worker_is_found_at_its_remembered_spot` failed against that version with `not found on the network (mDNS)`). (b) The declared addresses, in the order the owner gave, at most 8. The owner wrote them, and no cap on announced records applies to them (tested: `with_no_record_a_worker_is_tried_where_it_was_last_reached_then_where_it_was_declared`, `a_declared_address_that_is_also_announced_is_tried_once_before_the_records`). (c) The announced addresses, grouped by address: at most 4 tries (distinct ports) from one address and at most 8 addresses from one record, the groups shuffled for each run, and the first try of each group before the second of any (tested: `the_cap_is_what_the_budget_can_try_and_one_address_gets_a_few_records`, `one_address_announcing_two_hundred_records_does_not_stop_the_real_worker`). The address that passed is kept in `seen` in the state directory, a small JSON file that only a handshake signed by the pinned key writes and that only orders the tries: damaged, stale or missing, it costs a few connections (`src/seen.rs`). It holds a host name, an IPv4 or an IPv6 address, and a port; a file written when it held only IPv4 addresses loads unchanged (tested: `a_file_written_when_spots_were_ipv4_only_loads`). A name is resolved at each connection, and the connect time is taken at the first of its addresses that answers, in the order the TLS dial tries them, so a name that resolves to IPv6 first and a worker that listens on IPv4 only still meet (tested: `with_no_mdns_a_paired_worker_is_found_at_a_declared_host_name`, which failed with `nothing answers on port N at localhost` when only the first address was timed).
6. The tries run 16 at a time, each with 3 s for the connection and the handshake, and the whole worker has 8 s (`src/discover/tries.rs`). The first candidate that passes the pinned handshake and the probe session is the worker, and ends the search at once. The pinned key decides which record was genuine, and a forged one fails the handshake before this machine sends its own key (tested: `a_forged_record_with_a_real_id_and_a_dead_port_does_not_stop_the_real_worker`, `a_forged_record_with_another_architecture_does_not_fail_the_real_worker`). A worker none of whose candidates pass gets one verdict, the first failure's, with the count, and says when it gave up after 8 s (tested: `a_flood_with_no_real_worker_ends_at_the_time_budget_and_says_so`). No more than 48 addresses are kept for one worker: 16 at a time, in the 3 rounds of 3 s that fit in 8 s.
7. The admission cache is not used for these candidates, in either direction: it is keyed by name, and one forged address must not be able to fail, or pass, the real worker for as long as the cache keeps it (tested: `a_failure_caused_by_a_forged_record_is_not_remembered_for_the_real_worker`). The probe costs one TLS session each run.
8. An advertiser that is not a paired worker is never a candidate and never receives a connection (tested through the binary: `a_paired_worker_found_by_mdns_is_admitted_and_an_unpaired_advertiser_is_never_called`). A paired worker with no remembered or declared address that no record announces gets one line, `NAME: not found on the network: no address is remembered or declared for it and mDNS announces none; left out`, with the command that declares one, and the run goes on without it. A worker whose every try fails gets the first failure, as above.

**What a flood of forged records still does (a limitation of v1).** With the last good address answering, announced or not, nothing: it is tried first. The same holds for a declared address, which comes next. Without it (a first run, or a worker that moved), the budget allows about 48 tries against listeners that accept and stay silent, so the real address is among them with a chance of about 48 in the number of announced addresses, and an address that the attacker also announces with other ports keeps only 4 tries, which the real one may not be among. Only the remembered and the declared addresses are exempt from every cap, and the default port 7620 is exempt from the per-address cap. A pairing by address notes that address and port as the remembered one (tested: `junk_ports_on_the_real_address_cannot_push_out_the_default_port`). A worker that changed both its address and its port while under active forgery is not found: accepted for v1. A source is an address as announced: the library does not see who sent a packet, so an attacker who announces many different addresses looks like many sources. An attacker with many distinct addresses or machines on the LAN can therefore keep a run from finding a worker it has never reached, and one who blocks multicast finds nothing at all. That is denial of service, not trust, and v1 does not defend against it. The fallback is to name the worker: `xcom trust set NAME --address HOST[:PORT]`, `xcom pair HOST`, or `--workers tls:HOST:PORT`. The run goes on without the worker, at home, and says why. It is listed in [OPEN-ISSUES.md](OPEN-ISSUES.md), issue 28.

**A paired worker that moves** is found again by its ID, whatever its address (tested over mDNS on one box: `over_mdns_a_device_that_changes_its_ip_address_is_found_at_the_new_one`, from 127.0.0.1 to 127.0.0.2; and `a_device_that_moved_to_a_new_address_is_still_found_by_its_id`). When two records for one ID are both live, each address is a candidate and the first that passes the pinned handshake wins.

**What it costs.** A run on a machine with a paired worker waits 2 s for mDNS the first time, and about 0.4 s once it has reached each worker at an address that is announced again. On a network with no multicast the search listens the whole 2 s on every run, then tries the remembered and declared addresses (measured on one box with the remembered address on loopback and no announcement: the mDNS thread ended 2.0 s after start, in every run). Ending the search once each worker has passed the handshake at its remembered address, announced or not, would remove those 2 s; it is not built.

### Over a VPN

xcom works over any IP network: LAN, Tailscale, WireGuard, other VPNs. Discovery by mDNS is LAN-only. Over a VPN, pair by address (or `--via-ssh`), and auto reuses that address.

| Step | Command | What is recorded on the home |
|---|---|---|
| On the worker, open a window on its VPN address | `xcom pair --accept --listen 192.0.2.10:7620` | Nothing yet |
| On the home, pair by that address (a name works too) | `xcom pair 192.0.2.10:7620`, or `xcom pair lab-2.example.net:7620` | The address, both remembered (`seen`) and declared (trust store) |
| Or pair over ssh | `xcom pair --via-ssh lab-2` | The address the worker joined from, remembered, at port 7620 |
| On the worker, serve on its VPN address | `xcom serve --listen 192.0.2.10:7620` | |
| On the home, run | `xcom run --workers auto -- cargo build` | `seen` follows the last address that passed |
| Change or add addresses later | `xcom trust set lab-2 --address lab-2.example.net --address 192.0.2.10:7620` | The declared list, replaced |

**Why declared as well as remembered.** `seen` follows the last handshake. A laptop that later finds the worker on a LAN by mDNS would replace the VPN address there, and back on the VPN it would have only the LAN address left. A declared address stays until `xcom trust set` changes it. A name such as a Tailscale MagicDNS name (`lab-2.tailnet.example`) is resolved at each run, so it survives a change of the worker's address.

**Why this is safe.** Every address, from any of the three sources, is only a place to try. The connection is pinned to the paired device's key, so a wrong or hostile address fails the handshake before this machine sends its own key, and the next address is tried (tested: `a_declared_address_that_answers_with_another_key_is_refused_and_the_worker_is_found_at_the_next`). Declared addresses live in the trust store as `#addr ID HOST:PORT` comment lines: an older xcom skips them, a line that does not read is ignored, and removing the device removes them (tested in `src/trust.rs`, `address_tests`).

**Not built.** A source that reads the tailnet's peers from `tailscale status --json`.

### What was and was not shown

Shown on one box, with real TLS and real processes: the pairing, the relay attacks, the limits, the walls between sockets, the mDNS records, forged records and the discovery by ID. Shown across two boxes, over a tailnet with an explicit address: a pairing of workstation-b (100.64.0.73, accepting) and workstation-a (100.64.0.58, connecting) from fresh state directories, then `xcom doctor` and M1 over TLS with the pairing just made, by `bench/pair_proof.py` on 2026-11-16. That script stands in for the two people: it compares the two codes and answers `y` only if they are equal. Shown across the same two boxes over the tailnet with no mDNS on either side (`--no-mdns` on the pairing window and on `xcom serve`): `--workers auto` admitted the worker at the address recorded by the pairing, and M1 with `M1_WORKER=auto` placed 5 of 9 processes on it; then, with only its Tailscale MagicDNS name declared and `seen` emptied, the same at the name. By `bench/vpn_auto_proof.py` on 2026-11-16 UTC; the output, with the tailnet name replaced, is `bench/data/vpn/20261116/proof.txt`. Not shown across two boxes: mDNS. The cluster boxes' LAN firewall drops everything but ssh and the tailnet carries no multicast. On the box that ran the tests a looped multicast packet on the LAN interface reached a listener on port 5353 and did not reach one on port 35399 (measured with a Python script), so the tests use loopback with a private port. A cross-box mDNS proof needs a ruling on UDP 5353 between the cluster boxes.
