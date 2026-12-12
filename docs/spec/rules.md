# Design rules

The other files of this spec cite five design rules by number: 1, 4, 5, 6 and 7. This file states each one. The numbers are stable, so the gaps (2 and 3) are left as they are: no other file cites them.

A rule here is the reason behind several MUSTs. The MUSTs themselves are in the file that cites the rule. A rule that is marked **Wire** shows up in the bytes. A rule that is marked **Policy** shapes what the reference implementation does and does not bind another one.

## Rule 1: a file is at home before anyone outside its writer can learn of it

Class: Wire. Cited by [files.md](files.md) (`Put`), [frames.md](frames.md) (output frames).

A placed process writes files on the worker. The worker keeps a closed file as **pending** and sends it home in full before anything outside the writing process can observe that the file exists. The worker puts a pending file before the first of these events:

- A frame from the writer leaves the worker: `Stdout`, `Stderr`, `Stats`, `Exit` or `Error`.
- Another process looks up or opens the file by name.
- The file is renamed.
- 2 seconds pass after the writer closed it.
- Pending bytes exceed 1 GiB.

A listing that the worker gives to another process leaves a pending file out. A file that the writer removes while it is pending never crosses to home. A file whose writer is unknown goes home when it closes. Create, rename, unlink and mkdir are one synchronous round trip each.

Reason: a build tool starts a dependent step when the writer prints a message that names an output file. Without the rule the dependent step could look for a file that home does not have yet. The rule costs one put before each output frame of a writer that has pending files. It keeps short-lived temporary files off the link. A temporary file that is still alive when its writer sends a frame does cross, and the rule accepts that cost.

## Rule 4: home grants leases and revokes them

Class: Wire. Cited by [files.md](files.md) (`Invalidate`).

Home adds a change watch to a directory, then sends the listing with attributes. Until home sends a change, the worker answers every lookup, stat, listing and miss in that directory with no round trip. That promise is a **lease**. Before each `Spawn` frame, home puts every pending `Invalidate` on the stream, so a new process sees every earlier change.

The worker fetches file content whole on first open and keeps it while the validator matches. The validator is the inode number, the size, the modification time and the change time, in nanoseconds, from home's own `stat`. A directory with no lease is checked at home on every call. That is correct and slow.

Reason: one ordered stream carries both the notices and the replies, so a notice cannot overtake the reply it follows. The model resembles the callbacks and whole-file caching of the Andrew File System. That likeness was recalled from the literature, not checked.

## Rule 5: capacity is measured, and a process runs at the niceness of its stub

Class: Wire for the two numbers, Policy for how the broker uses them. Cited by [frames.md](frames.md) (`Heartbeat`).

A machine has as many slots as threads. Its **capacity** is the number of thread-equivalents that xcom's processes get on it, at the niceness they run at. The agent reports it as `capacity_milli`, in thousandths of a thread. A capacity is measured and never worked out from load: when the running processes wait for the CPU, it is the thread-equivalents they received. Otherwise it is the larger of the slot count and the result of the last probe.

The agent runs a placed process at the niceness the stub had at home (`Spawn.nice`), so the services of the machine can stay at niceness 0.

How the broker turns capacity and speed into a placement is a policy of the reference implementation. It is not in the protocol ([README.md](README.md), "Scope").

## Rule 6: rerun only on a lost worker, and clean up after it

Class: Wire for the frames, Policy for the journal. Cited by [files.md](files.md) (`writer`, `PutFailed`), [lifecycle.md](lifecycle.md) (rerun).

A failed put counts as a lost worker. Home keeps a journal of each placed process's creates, puts and mkdirs, keyed by the `writer` field of the requests. When a worker is lost:

1. Home removes what the process created since its last forwarded frame, if the file is unchanged.
2. The stub runs the process again at home with its own arguments and environment, as a home placement.
3. After the rerun exits, home removes every file the lost process created that the rerun did not write again.

An unlink, or a rename over an older file, is not undone. The rerun repeats it. A rerun takes no slot at home, so a lost worker can push home over its count by that worker's processes in flight, once.

A process that was live on a worker when home withheld a path from that worker is handled the same way when it ends, with the worker still live. Its output after the withheld read is dropped, not forwarded ([lifecycle.md](lifecycle.md), "Rerun procedure").

Reason: output that already reached the user cannot be taken back, so the rerun is only safe when the first run's effects can be cleaned.

## Rule 7: home never follows a link a worker made

Class: Wire and Policy. Cited by [files.md](files.md) (entries), [security.md](security.md).

The protocol has no symlink, hard link or device operation, and home masks the setuid and setgid bits. Workers write only to build and output directories, and sources are read-only to them. Home resolves every worker path under the descriptor of an export root with an operation that refuses to leave the root and refuses links (`openat2` with `RESOLVE_BENEATH` on Linux).

Reason: a worker is not trusted with the shape of home's tree. A link it could make would turn a write inside a root into a write anywhere home's account can write. The rule closes every path except one: home still loads code that a worker built ([security.md](security.md)).
