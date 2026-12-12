# Open issues

These are places where the code looks wrong or unclear for a public protocol. The spec describes the code as it is. Nothing here was changed in the code, except an entry marked **Closed**, which names the commit that changed it.

Each entry gives the place in the source, the problem, and why it matters to a second implementation. The numbers are used by the other files of the spec.

**1. The frame limit is not checked when a frame is written.**
- Source: `crates/xcom-proto/src/frame.rs::encode` (encode), `src/broker/files/mod.rs::FileService::read_listing`, `src/broker/files/mod.rs::FileService::list_above` (listing).
- Problem: The reader rejects `len` above 64 MiB (`crates/xcom-proto/src/frame.rs::read_frame`). The writer builds any size and casts it to `u32`. A directory with enough entries makes a `Listing` above the limit. The agent's reader then sees a stream error and the agent shuts down. The broker loses the worker with `agent_exit`.
- Matters because: A second implementation cannot tell from the code which side must split a large reply. The wire has no way to split a `Listing`.

**2. Several fields have no bound except the frame limit.**
- Source: `crates/xcom-proto/src/frame.rs::Decoder::byte_list`, `crates/xcom-proto/src/frame.rs::Decoder::string_map` (list counts), `crates/xcom-proto/src/file.rs::FileFrame` (`Put.len`), `crates/xcom-proto/src/file.rs::FileFrame` and `src/broker/files/mod.rs::FileService::send_content`, `src/broker/files/mod.rs::FileService::send_chunks` (`Get`).
- Problem: `argv`, `env`, `fingerprints` and `entries` are bounded only by 64 MiB per frame. `Put.len` and the size in `Content` are `u64`. `Get` returns the whole file with no range. A worker can tell home to write a file of any size to a writable root, up to the disk. A file larger than the worker's cache (`src/fs/worker.rs::CACHE_MAX_VAR`, `src/fs/worker.rs::CACHE_MAX_DEFAULT`) has no defined result.
- Matters because: Limits are part of interoperability. A public protocol needs stated maxima and a ranged read.
- v6: Every list and map gets a stated maximum count, and a receiver MUST fail at once on a count that the rest of the body cannot hold (count times the smallest item size). v5 already forbids sizing memory from a count ([framing.md](framing.md), `list<T>`); the maximum is the part that needs the new version. `Hello` announces the limits.

**3. The frame limit is a private constant.**
- Source: `crates/xcom-proto/src/frame.rs::MAX_FRAME_LEN`.
- Problem: `Hello` does not announce it. A peer that wants a larger or smaller limit cannot say so.

**4. `Hello` ties the protocol to the Rust toolchain.**
- Source: `src/broker/workers.rs::check_hello`, `src/fingerprint.rs::TOOLS`, `src/eligibility.rs::assess`.
- Problem: The broker refuses any worker whose `Hello` has no `rustc` entry equal to home's. The tool list (`rustc`, `cc`, `clang`, `mold`) is fixed in the agent. The spec says "unmodified process", but the reference places only `rustc`.
- Matters because: A broker for another kind of process cannot use `Hello` as it is.

**5. The version handshake runs in one direction.**
- Source: `src/agent.rs::serve_stdio_with`, `src/broker/workers.rs::check_hello`, `src/stub.rs::ask_placement`.
- Problem: Only the agent sends `Hello`. The agent never learns the broker's version. The stub socket has no version at all, because both ends are one executable (`src/broker/mod.rs::Session::command_env`). A different stub binary against a different broker is not detected.

**6. `Placement.jobserver` and `Rerun.jobserver` are GNU make strings with a home path.**
- Source: `crates/xcom-proto/src/frame.rs::Frame`, `src/jobserver.rs::makeflags`, `src/jobserver.rs::rewrite_env`.
- Problem: The value is `MAKEFLAGS` text such as `-j --jobserver-auth=fifo:/path`. The path is on home. The agent rewrites `CARGO_MAKEFLAGS`, `MAKEFLAGS` and `MFLAGS` in every process it starts.
- Matters because: A tool that does not use a make jobserver gets variables it did not ask for. The field carries a local path.

**7. `reason` strings have no list.**
- Source: `src/placement.rs::decide`, `src/eligibility.rs::Ineligible`, `src/broker/workers.rs::LossReason::as_str`, `src/broker/workers.rs::WorkerLink`, `src/broker/core.rs::Broker::clean_up_before_rerun`.
- Problem: `Placement.reason` and `Rerun.reason` are free text. Some values have a pattern (`crate_type_*`, `fingerprint_mismatch_*`). The stub ignores them. They are in the log format.
- Matters because: A program cannot depend on them. Either list them, or mark them as free text.

**8. `Error` has two meanings and no error code.**
- Source: `src/agent.rs::Agent::start`, `src/broker/core.rs::Broker::on_worker_lost`, `src/broker/core.rs::Broker::queue_rerun`, `src/broker/core.rs::Broker::nothing_left_on`, `src/stub.rs::relay`.
- Problem: From the agent it means "could not start, run it at home". To the stub it means "failed, do not retry". Only text tells the cases apart. A program cannot react to a cause.

**9. The same tag or field means different things by direction.**
- Source: `src/stub.rs::spawn_request` and `src/broker/core.rs::Broker::start_remote` (`Spawn.id` is 0 from the stub, real from the broker), `src/broker/core.rs::Broker::on_stub_ended` (`Signal.id` ignored from the stub), `crates/xcom-proto/src/file.rs::FileFrame`, `crates/xcom-proto/src/file.rs::FileFrame::reply_to` (`Chunk` goes both ways), `src/agent.rs::serve_frames` (`Heartbeat` from the broker is ignored).
- Problem: The decoder does not check direction. A reader must know the direction to read a frame.

**10. Signal numbers and exit codes use the operating system's numbers.**
- Source: `src/agent.rs::exit_status_of`, `src/stub.rs::relay`, `src/signals.rs::reraise`, `src/signals.rs::send_group`.
- Problem: `Exit` with kind 1 and `Signal.signo` carry raw signal numbers. A number can mean another signal on another operating system or architecture. An exit with neither a code nor a signal is sent as code -1, which no other rule defines.
- Matters because: The wire needs symbolic names, or a stated numbering (Linux).

**11. `errno` values are the sender's numbers.**
- Source: `crates/xcom-proto/src/file.rs::FileFrame`, `src/broker/files/mod.rs`, `src/fs/client.rs::Call::next`.
- Problem: Home sends its raw `errno`. The worker returns the same number to its own kernel. Numbers differ between operating systems (for example `EAGAIN`). The protocol also gives a few values a special meaning (`EAGAIN` means "ask again", `EROFS` means "read-only") with no list in the code.

**12. Some fields depend on a wall clock.**
- Source: `src/broker/files/mod.rs::COALESCE`, `src/broker/files/mod.rs::FileService::send_chunks`, `src/broker/files/mod.rs::io_errno` (`racy`), `crates/xcom-proto/src/file.rs::Validator` (`Validator`).
- Problem: `racy` is true when the file's ctime is less than 20 ms before home's current time. It compares a time stamped by the file system with home's clock. If the two clocks differ (a network file system, a clock jump), the answer is wrong. `Validator` times are home's `stat` values in nanoseconds since the Unix epoch. A file system with coarse times needs the racy rule to be safe. The other timings in the protocol are durations and need no shared clock.

**13. The reference implementation runs only on Linux.**
- Source: `src/lib.rs`, `src/broker/files/exports.rs::Exports::open_beneath`, `src/broker/files/exports.rs::Export::fd` (`openat2`), `src/peer.rs::PeerProcess::of`, `src/peer.rs::PeerProcess::pid` (pidfd), `src/agent.rs::die_with` (`PR_SET_PDEATHSIG`), `src/broker/files/apply.rs::set_attr` (`/proc/self/fd`), inotify and FUSE.
- Problem: The wire has Linux habits: `errno` numbering, mode bits, `/`-rooted byte paths, `nice`. The spec does not say how a non-Linux home or worker maps them.

**14. `Heartbeat` numbers come from a probe of the reference implementation.**
- Source: `crates/xcom-proto/src/frame.rs::Frame`, `src/agent.rs::Agent::beat`, `src/capacity.rs`.
- Problem: `speed_milli` is "millions of spin iterations per CPU second" of a loop in the reference code. Two implementations with different loops cannot compare their numbers. `capacity_milli` depends on the same probe.

**15. A worker can address a process of another worker.** **Closed** in commit `b34e532`.
- Source, before the fix: `dispatch`, `on_stats`, `end_route` and `rerun_at_home` in `src/broker/core.rs`.
- Problem: The broker looked up the route by `id` alone. It did not check that the frame came from the worker that runs that process. A malicious worker could send `Started`, `Stdout`, `Stderr`, `Exit`, `Error` or `Stats` for any id, name any id as the `writer` of a file it made, and send frames that only a stub or the broker sends.
- Fix: The broker scopes every id to the worker it placed the process on, refuses frames in the wrong direction, and loses a worker that breaks either rule with `protocol_violation` ([lifecycle.md](lifecycle.md), "Frames from a worker"; `src/broker/scope.rs`). The 17 hostile cases in [scenarios.md](scenarios.md) fail on the commit before and pass on it.

**16. Text from a worker is printed unfiltered.**
- Source: `src/broker/core.rs::Broker::on_worker_lost`, `src/stub.rs::relay`, `src/stub.rs::fail`.
- Problem: `Error.message` is printed to the terminal of the user. Control characters in it reach the terminal.
- Also: a `string` may hold NUL and every other control character, and the codec accepts them ([framing.md](framing.md), `string`). v6: say that a field shown to a person is escaped by the receiver, or limit these fields to printable text.

**17. Home has no liveness check for the agent's silence, and the agent has none for the broker.**
- Source: `src/agent.rs::serve_frames`, `src/ssh.rs::trust_options`, `src/tls.rs` (`set_liveness`).
- Problem: The agent ignores `Heartbeat` from the broker. It ends only when the stream ends. The only check in that direction is the keepalive of the transport. With ssh it is about 15 s (the ssh options). Over TLS both ends set TCP keepalive (probes after 10 s idle, every 5 s, 4 times) and `TCP_USER_TIMEOUT` of 30 s on Linux, so a home that vanished ends the session, and frees the agent and the slot, within about 30 s. Before, a worker kept the session until a write failed, about 15 minutes. The options are not a check of the agent: a peer whose kernel still answers but whose process is stuck is not seen from this side.

**18. A non-exclusive `Create` also returns a directory.**
- Source: `src/broker/files/apply.rs::create` (comment), `src/broker/files/apply.rs::create`, `src/broker/files/apply.rs::open_entry`.
- Problem: The comment says an existing regular file is taken as it is. The code accepts any file or directory at that name and replies with its attributes.

**19. A signal before the pid exists keeps only the last signal.**
- Source: `src/agent.rs::Agent::signal`, `src/agent.rs::Agent::record_pid`.
- Problem: Two signals before the exec leave one. Order and count are lost.

**20. A placed process has no stdin.**
- Source: `src/agent.rs::Agent::spawn_child`, `src/eligibility.rs::check_plain_args`.
- Problem: The agent gives the process `/dev/null`. The protocol has no stdin frame. The reference refuses to place a process that reads stdin from an argument. This limits what "unmodified process" can mean.

**21. An agent has no limit on work and does not reject a repeated `id`.**
- Source: `src/agent.rs::Agent::start`.
- Problem: Each `Spawn` starts a thread. A second `Spawn` with the same `id` replaces the first slot. A malicious home can use up threads or confuse the state of the agent.

**22. A `Static` lease is a promise home cannot check.**
- Source: `src/broker/files/exports.rs::ExportClass`, `src/broker/files/mod.rs::FileService::read_listing`, `src/fs/lease.rs::LeaseTable::install`.
- Problem: Home sends no `Invalidate` for a `Static` directory. If it changes during the session, the worker serves stale listings until the session ends.

**23. The name prefix `.xcom-put-` is reserved but not announced.**
- Source: `src/broker/files/apply.rs::PUT_TEMP_PREFIX`, `src/broker/files/apply.rs::is_put_temp`, `src/broker/files/apply.rs::FileService::parent`, `src/broker/files/mod.rs::FileService::read_listing`.
- Problem: A user file with that prefix is hidden from listings and cannot be created by a worker. Nothing in the protocol states this.

**24. The stub keeps all forwarded output in memory.**
- Source: `src/stub.rs::relay`, `src/rerun.rs::Forwarded`.
- Problem: The stub must compare a rerun against everything it forwarded. A process with a lot of output makes the stub grow without a limit.

**25. A writer of process 0 cannot be written.**
- Source: `crates/xcom-proto/src/file.rs::Encoder::writer`, `crates/xcom-proto/src/file.rs::Decoder::writer` (encoder and decoder of `writer`).
- Problem: `writer` is a `u64` where 0 means no process. The type `Option<ProcId>` has the value `Some(0)`, and the encoder writes it as 0. The decoder reads 0 as `None`. The value changes on a round trip, with no error on either side. Process ids start at 1 in the reference broker, so it never happens there. The test is `writer_some_zero_is_written_as_none_and_read_back_as_none` in `crates/xcom-proto/tests/edges.rs`.
- Matters because: A second broker that numbers processes from 0 loses its first process in the journal of rule 6 without a message.
- v6: Write an option with a presence byte (`u8` 0 or 1, then the value), as `SetAttr.mode` already does with `has_mode`, or state that 0 is not a process id and make the encoder refuse it.

**26. The decoder accepts several forms that no sender writes.**
- Source: `crates/xcom-proto/src/file.rs::decode_change`, `crates/xcom-proto/src/file.rs::decode_change`, `crates/xcom-proto/src/file.rs::decode_reply`, `crates/xcom-proto/src/file.rs::decode_roots` (`bool`), `crates/xcom-proto/src/file.rs::decode_set_attr` and `crates/xcom-proto/src/file.rs::decode_time` (`SetAttr`), `crates/xcom-proto/src/frame.rs::Decoder::string_map` (`map`).
- Problem: A `bool` of 2 reads as true. A `SetAttr` with `has_mode` 0 and a `mode`, or with `Keep` and a time value, reads as the canonical frame. A `map` with keys out of order, or a repeated key, is accepted, and the last value wins. Two byte strings can therefore decode to one frame. Vectors: `negative/bool_of_2`, `negative/set_attr_mode_without_has_mode`, `negative/set_attr_value_with_keep_or_now`, `negative/map_unsorted_keys`, `negative/map_duplicate_key`.
- Matters because: A filter that reads a frame one way and a receiver that reads it another way can be made to disagree. In v5 the frames come from a trusted peer, so no attack follows today.
- v6: A receiver MUST fail on a `bool` above 1, on a non-zero ignored value, on a key out of order and on a repeated key. The change is safe only with a version bump, because v5 receivers accept what v5 senders do not write.

**27. Error text is free, and the order of the decoder's checks shows.**
- Source: `crates/xcom-proto/src/frame.rs::read_frame` (body read before the tag), `crates/xcom-proto/src/file.rs::decode` and `crates/xcom-proto/src/file.rs::decode_reply` (unknown file tag after `req`), `crates/xcom-proto/src/frame.rs::Decoder::take` (one text for a short body and a bad length).
- Problem: The error is an `io::Error` with a text. A program cannot tell an unknown tag from a truncated field without parsing the text. The decoder reads a whole body of up to 64 MiB before it finds an unknown tag. It finds an unknown file tag only after it has read the 8-byte `req`, so the same fault gives `unknown file frame tag N` or `frame body truncated` by the length of the frame. [framing.md](framing.md) allows a receiver to differ on both points, and the vectors name only the category.
- Matters because: A log reader and a test harness cannot rely on the text. The cost of the early read is bounded by the frame limit.
- v6: A numeric error code in the stream error, and a rule that the tag is checked before the body is read.

**28. A crowd of forged mDNS records can keep a run from finding a worker it has not reached before.**
- Source: `src/discover/auto.rs` (`order_tries`, `find`), `src/discover/tries.rs` (`AT_ONCE`, `SETUP`, `BUDGET`).
- Problem: A device ID is public, so anyone on the LAN can announce records that carry a paired worker's ID. Each is tried with a real handshake, 16 at a time, 3 s each, 8 s in all, which is about 48 tries. Tries are capped at 4 for each announced address (the address that last passed the handshake is exempt), but the library cannot see the sender of a packet, so an attacker who announces many addresses looks like many sources. If the real address is neither the last one that passed the handshake nor a declared one, it can fall outside the 48.
- Matters because: `xcom run --workers auto` then runs without that worker, at home, and says why. No trust is given away: every candidate is pinned to the paired key.
- Closed cheaply: `xcom pair` notes the address and port it connected to in `seen` (so a just-paired worker has a remembered spot), and the default port 7620 is exempt from the per-address cap. The remembered address is tried whether or not a record announces it, and the addresses an owner declares (`xcom trust set NAME --address`, or `xcom pair HOST`) come next; no flood can push either out.
- Accepted for v1: A worker that changed both its address and its port while under active forgery is not found. An attacker with many distinct addresses on the LAN is out of scope. Declare the worker: `xcom trust set NAME --address HOST[:PORT]`, or use `--workers tls:HOST:PORT`.
- v6: Take the sender address from the packet, which `mdns-sd` does not give, and cap by it; or probe with a cheaper first step than a full handshake.
