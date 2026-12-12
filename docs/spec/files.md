# File protocol

A placed process reads and writes files at the same absolute paths it would use at home. The worker answers its file calls from a view of home's files. The view asks home through the file frames in this document.

A file frame travels inside frame tag 11 (`File`, [frames.md](frames.md)) on the stream between the broker and one agent. File frames never travel on the stub socket. The two roles here are the **worker** (the agent's file client) and **home** (the broker's file service).

Source of the layouts: `src/fs/wire.rs`. Source of home's behavior: `src/broker/files/`. Source of the worker's behavior: `src/fs/`.

## Model

**Paths.** A path is `bytes`. It is absolute, with `/` as separator. It has no empty component, no `.` and no `..`. A worker that sends any other path is hostile ("Read scope", kind `bad_path`). Without the read scope check, home answers it with errno `EINVAL` (`src/broker/files/exports.rs::locate`, `src/broker/files/exports.rs::is_normal`).

**Export roots.** Home exports a set of directory trees. Each has a class (`src/broker/files/exports.rs::ExportClass`).

| Class | Worker may read | Worker may change | Lease on its directories |
|---|---|---|---|
| Writable | Yes | Yes | `Watched` |
| ReadOnly | Yes | No. Errno `EROFS`. | `Watched` |
| Static | Yes | No. Errno `EROFS`. | `Static` |

Home classifies every path from a worker as **Inside** a root, **Above** a root (on the way to one), or **Outside**. The longest matching root wins (`src/broker/files/exports.rs::Place`, `src/broker/files/exports.rs::locate`).

- Inside: home serves the file or directory, if the root exports it ("What a run exports").
- Above: home shows a synthetic directory. Its listing has one entry for each next path component towards a root. The lease is `Static`. A worker cannot change it (`src/broker/files/mod.rs::FileService::list_above`, `src/broker/files/mod.rs::FileService::root_attr`, `src/broker/files/apply.rs::FileService::parent`).
- Outside: a request from a worker that names it makes the worker hostile ("Read scope", kind `outside_roots`). A path that home makes itself, such as the name in an `Invalidate`, is never Outside.

**Entries.** The protocol shows two kinds of entry: regular file and directory. Home leaves out symlinks, devices, sockets and pipes. Listings skip them. `Stat` answers `ENOENT` for them, and `Get` answers `ELOOP` (tests at `src/broker/files/mod.rs`). Home resolves every worker path under the root's descriptor with no symlink followed ([rules.md](rules.md), rule 7, `src/broker/files/exports.rs::Exports::open_beneath`, `src/broker/files/exports.rs::Export::fd`, `src/broker/files/mod.rs::FileService::read_listing`, `src/broker/files/mod.rs::FileService::list_above`, `src/broker/files/mod.rs::FileService::stat_path`, `src/broker/files/mod.rs::FileService::serve_stat`).

**Modes.** `mode` holds the permission bits only (`0o777`). Home masks setuid, setgid and sticky when it reports a mode (`src/broker/files/mod.rs::attr_of`, `src/broker/files/mod.rs::is_racy`).

**Request ids.** A request has a `req` (`u64`). The reply to a request carries the same `req`. The worker allocates `req` from 1 and MUST NOT reuse a `req` of a request that is open (`src/fs/client.rs::Client::new`, `src/fs/client.rs::Client::call`). Replies to different requests can interleave on the stream. Home answers reads on separate threads (`src/broker/files/mod.rs::FileService::serve_read`, `src/broker/files/mod.rs::FileService::drain_before_spawn`).

**Notices.** `Invalidate` and `PutFailed` have no `req`. Home sends them without a request.

**Reserved name.** A name that starts with `.xcom-put-` belongs to home. Home hides it from listings and invalidations. Home refuses to create it for a worker with errno `EPERM` (`src/broker/files/apply.rs::PUT_TEMP_PREFIX`, `src/broker/files/apply.rs::is_put_temp`, `src/broker/files/apply.rs::FileService::parent`, `src/broker/files/mod.rs::FileService::read_listing`). See issue 23 in [OPEN-ISSUES.md](OPEN-ISSUES.md).

### Read scope

A worker reads and changes home's files only for a run that has work on that worker now. The unit is the run, not the process. A worker hosts all of its processes and can read their memory, so a scope for each process inside one worker would protect nothing ([security.md](security.md), "A worker reads only while it runs work"). Source: `src/broker/files/admit.rs`, `src/broker/core.rs` (`admit_file`), `src/broker/scope.rs` (`live_runs`).

A **run** is the processes of one command and the roots they read ([security.md](security.md), "What a run exports"). A run is **live** on worker W while at least one of its processes is live on W ([lifecycle.md](lifecycle.md), "Frames from a worker", "Scope"). A process is live from just before its `Spawn` is sent until home reads its `Exit` or `Error`, reruns it, or ends its route.

Home MUST check each file request from a worker in this order, when it reads the request from the stream, before it acts on any part of it:

1. The process checks of [lifecycle.md](lifecycle.md), "Frames from a worker": the direction, and the `writer` of `Create`, `Mkdir` and `Put`.
2. Each path of the request (`path`, or `from` and `to` of `Rename`). A path that is not normal makes the worker hostile with kind `bad_path`. A path that is Outside every root of the live runs makes it hostile with kind `outside_roots`. A path that is Inside a root or Above one passes.
   Then the limits: a `Dir`, `Get`, `Stat` or `Roots` while 256 reads are in flight makes the worker hostile with kind `too_many_reads`, and a `Put` while 64 puts are unfinished makes it hostile with kind `too_many_puts`. Home answers reads on 16 threads and queues the rest, so a worker that stops reading its stream costs home 16 threads and a bounded queue, not a thread for each request.
3. The runs live on W. If none is live, home MUST NOT act on the request. It answers `Dir`, `Get`, `Stat`, `Roots`, `Create`, `Mkdir`, `Rename`, `Unlink`, `Rmdir` and `SetAttr` with `Failed`, errno `EACCES`. It answers `Put` with `PutFailed`, errno `EACCES`, which ends the worker's file session as any failed put does ([rules.md](rules.md), rule 6). A `Chunk` belongs to the put that it continues and is not checked again. A `Chunk` of a refused put is dropped.

The check sees the scope as the frames before the request left it. A request that follows the `Exit` of the worker's last live process on the stream finds no live run, even if the stub has not yet received that exit.

**A refusal is not a violation.** An honest agent can send a request when no run is live on it. Its file threads and the lanes of its processes write the stream independently, so a request from the last moments of a process can follow that process's `Exit`. Also, any program of the worker's account can touch the view between processes. The `EACCES` reply gives the worker nothing of home, and that is the protection. Home MUST NOT lose the worker for it.

**An escape is a violation.** The worker's view builds every path from names that home listed under the roots (`src/fs/nodes.rs`, `join`). The kernel gives it no `.` or `..` name, and the view refuses a change outside a Writable root before it asks (`src/fs/shared.rs`, `ensure_writable`). So an honest worker never names a path that is not normal or that is Outside. Home MUST treat one as the hostile frames of [lifecycle.md](lifecycle.md), "Frames from a worker": record it, read nothing more from the worker, and lose it with `protocol_violation`.

**A symlink is refused, not a violation.** Home opens every path beneath its root's descriptor and follows no link (rule 7). A path that meets a link gets `ELOOP`, and nothing outside the root is read. Home can replace a file with a link after it listed the directory, so an honest worker can ask for such a path.

**Before the first `Spawn`.** An honest worker sends no file request before its first process. The view asks for `Roots` only before its first change, and asks for a listing, a stat or content only for a call that a program makes in the view. Home therefore needs no exception for a handshake or a warm-up.

**Several runs.** The reference broker serves one run, so the roots of the live runs are the roots of that run, and `RootList` lists them. A home that serves several runs on one worker MUST take the roots of step 2 and the `RootList` reply from the runs live on W only. The wire does not change for this.

### What a run exports

A ReadOnly root serves a list of files, not the directory. Home takes the list once, when the run starts, and does not change it during the run. A file made or tracked later is not in it. Source: `src/broker/roots.rs`, `src/broker/files/served.rs`, `src/broker/gitfiles.rs`. [security.md](security.md), "What a run exports", has the roots and the reason for each.

| ReadOnly root | Files it serves |
|---|---|
| The git top level | The files that `git ls-files --recurse-submodules` lists there. |
| A path dependency of the build, outside the git top level | The files that its own repository tracks below its directory. Every file below it if it is in no repository. |
| The working directory, when it is in no repository | Every file below it. |

A Static or Writable root serves every file in it. The rules below are for ReadOnly roots.

1. **`.git` is never served.** Home MUST NOT list, stat or read an entry named `.git`, or anything below one, at any depth. `--export-file` does not change this.
2. **Untracked and ignored files are not served.** The flag `--export-untracked` of `xcom run` adds the files that git neither tracks nor ignores (`git ls-files --others --exclude-standard`). An ignored file is served only if the user names it.
3. **Secret-shaped files are not served.** A file whose name matches one of `.env*`, `*.pem`, `*.key`, `id_*` and `credentials*`, in any case, is refused. This holds for a tracked file and for a file that `--export-untracked` adds. The exception is a file that the user names with `--export-file PATH`, which `xcom run` takes more than once. A name is one file, not a pattern, and a named file is served even if it is untracked or ignored.
4. **A listing names only what is served.** `Dir` omits every entry that is not served. A listing that omitted one MUST carry lease `None`, so that the worker asks about each name it looks up, and home sees each request for a withheld name. A directory that leads to another export is listed with that export in it.
5. **A withheld path gets the reply of a missing path.** A path is **withheld** when home holds an entry there, or on the way there, that the root does not serve. `Dir`, `Stat` and `Get` of a withheld path get `Failed` with `ENOENT`, byte for byte the reply to a path that does not exist. Home MUST NOT answer with an errno that only an existing entry gives, such as `ENOTDIR`, `ELOOP` or `EACCES`. A change of a path in a ReadOnly root still gets `EROFS`.
6. **A change to a name that is not served is not sent by name.** `Invalidate` names only served entries. A removal is named only where a served entry could have been, so it does not name a withheld file either. For a change to an entry that is not served, home sends one `Invalidate` for the directory, with an empty `name` and `now` `Unknown`, so that the worker lists it again.

**A directory between two exports.** Withholding and the read-only class attach to a path, not to a directory. A worker that could rename a directory that lies between a Writable root and a ReadOnly or Static root below it would find the same files under the Writable root's name, where every file is served and written. So home MUST refuse every change of an entry that is, or holds, the path of another export that is not a plain Writable root (a root of another class, or one that serves a list). `Create`, `Mkdir`, `Rename` (either path), `Unlink`, `Rmdir` and `SetAttr` get `Failed` with `EBUSY`, as a mount point does. Home also MUST NOT export a Writable root that holds such a root: the reference leaves it out and runs the processes that write there at home. A Writable root inside another Writable root is allowed. Tested: `a_directory_above_a_read_only_export_cannot_be_renamed_to_open_it`, `a_directory_above_another_export_takes_no_change_at_all`, `a_writable_root_that_holds_a_read_only_one_is_left_out`.

**The worker knows nothing of withholding.** It passes `ENOENT` to the process that asked, as for any missing file. That process can go on, and can end with output that differs from a run at home: a build script that tests whether a file exists, or a compile that treats a missing optional file as absent. So home acts on its own record. A read names no process, so when home withholds a path from worker W, it **taints** every process of the run that is live on W as the read comes off W's stream. The asker is among them, because a process is live from before its `Spawn` until its end comes off the stream, and its end follows the reply. A process placed after the read is not tainted.

Home taints the processes before it sends the reply. The broker then drops every `Stdout` and `Stderr` of a tainted process that comes off the stream after the taint, and does not forward its `Exit` or `Error`. It runs the process again at home with the reason `unexported_path` ([lifecycle.md](lifecycle.md), "Rerun procedure"). Output that came off the stream before the taint was written before the reply, so the rerun writes the same bytes first. The run goes on, and its output is the output of a run at home. A request that no placed process made gets `EACCES`.

**What this does not hide.** A worker cannot tell a withheld name from a missing one by any reply. It can learn less. A listing with lease `None` says that its directory holds an entry that is not served, and an `Invalidate` with an empty `name` says that such an entry changed. Neither names the entry. A rerun at home removes and rewrites the files the tainted process made, and the `Invalidate` frames for those files tell the worker that one of its processes ran again. A worker that spends a process on a guess can learn one bit from that.

## Frame list

| Tag | Name | Direction | Reply |
|---|---|---|---|
| 1 | `Dir` | worker to home | `Listing` or `Failed` |
| 2 | `Get` | worker to home | `Content`, then `Chunk` frames, or `Failed` |
| 3 | `Listing` | home to worker | Reply to `Dir` |
| 4 | `Content` | home to worker | First reply to `Get` |
| 5 | `Chunk` | both ways | Content bytes or put bytes |
| 6 | `Failed` | home to worker | Error reply to any request |
| 7 | `Invalidate` | home to worker | A notice |
| 8 | `Stat` | worker to home | `Attrs` or `Failed` |
| 9 | `Roots` | worker to home | `RootList` |
| 10 | `Create` | worker to home | `Attrs` or `Failed` |
| 11 | `Mkdir` | worker to home | `Attrs` or `Failed` |
| 12 | `Rename` | worker to home | `Attrs` or `Failed` |
| 13 | `Unlink` | worker to home | `Done` or `Failed` |
| 14 | `Rmdir` | worker to home | `Done` or `Failed` |
| 15 | `SetAttr` | worker to home | `Attrs` or `Failed` |
| 16 | `Put` | worker to home | None. `PutFailed` on failure. |
| 17 | `Attrs` | home to worker | Reply |
| 18 | `Done` | home to worker | Reply |
| 19 | `RootList` | home to worker | Reply to `Roots` |
| 20 | `PutFailed` | home to worker | A notice |

Tags: `crates/xcom-proto/src/file.rs::tag`. The set of replies: `crates/xcom-proto/src/file.rs::FileFrame`.

## Composite types

**`Validator`** is what home's own `stat` says about a file. The worker serves cached content only while home reports the same validator (`crates/xcom-proto/src/file.rs::Validator`).

| Order | Field | Type |
|---|---|---|
| 1 | `ino` | `u64` |
| 2 | `size` | `u64` |
| 3 | `mtime_ns` | `i64` |
| 4 | `ctime_ns` | `i64` |

Times are nanoseconds since the Unix epoch on home's clock (`src/broker/files/mod.rs::coarse`, `src/broker/files/mod.rs::is_racy`). `mtime_ns` and `ctime_ns` are `i64` in the data model and a `u64` of the same bits on the wire (`crates/xcom-proto/src/file.rs::encode_attr`, `crates/xcom-proto/src/file.rs::decode_attr`). See issue 12.

**`Attr`** is 41 bytes. It has two shapes: a flat layout on the wire and a nested value in the data model. The reference type holds `kind`, `mode`, `nlink` and a `validator` (`crates/xcom-proto/src/file.rs::Attr`). The encoder writes the three fields and then the four fields of the `Validator`, with no marker between them (`crates/xcom-proto/src/file.rs::encode_attr`). The decoder reads them back in the same order (`crates/xcom-proto/src/file.rs::decode_attr`). The vector files use the nested shape ([vectors.md](vectors.md)), and this spec writes `attr.validator.size` for the size.

| Wire order | Field | Group | Type | Meaning |
|---|---|---|---|---|
| 1 | `kind` | `attr` | `u8` | 0 file, 1 directory |
| 2 | `mode` | `attr` | `u32` | Permission bits |
| 3 | `nlink` | `attr` | `u32` | Link count at home |
| 4 | `ino` | `attr.validator` | `u64` | Validator |
| 5 | `size` | `attr.validator` | `u64` | Validator |
| 6 | `mtime_ns` | `attr.validator` | `i64` | Validator. Written as a `u64` in two's complement. |
| 7 | `ctime_ns` | `attr.validator` | `i64` | Validator. Written as a `u64` in two's complement. |

The two time fields are `i64` in the data model, as in the `Validator` table above. The earlier text of this spec typed them `u64`, which is the type of the bytes and not of the value. The decoder casts the `u64` to `i64` (`crates/xcom-proto/src/file.rs::decode_attr`), so a value of `0xffffffffffffffff` reads as -1.

Example (file, mode `0o644`, `nlink` 1, `ino` 42, `size` 3, `mtime_ns` 1700000000123456789, `ctime_ns` -5):

```
00 a4 01 00 00 01 00 00 00 2a 00 00 00 00 00 00 00 03 00 00 00 00 00 00 00 15 cd 85 3d fe 9c 97 17 fb ff ff ff ff ff ff ff
```

**`Lease`** is a `u8`: 0 `None`, 1 `Watched`, 2 `Static`. It states what home promises about a directory.

| Value | Promise |
|---|---|
| `Watched` | Home sends an `Invalidate` for every later change to the directory. |
| `Static` | The directory does not change during the session. The export configuration states this. Home does not check it. |
| `None` | No promise. The worker MUST ask home again on each call. |

(`crates/xcom-proto/src/file.rs::Lease`, `src/fs/lease.rs::ttl`.) See issue 22.

**`Entry`**: `name` (`bytes`), then `Attr`.

**`Listing`**: `lease` (`u8`), then `list<Entry>`.

**`Now`** is a `u8` code. Code 2 adds an `Attr`. Code 0 `Unknown`: ask again. Code 1 `Gone`: the name does not exist. Code 2 `Is`: the name has this `Attr` (`crates/xcom-proto/src/file.rs::encode_now`).

**`SetTime`** is a `u8` code and then a `u64` that is always present. Code 0 `Keep`: leave the time as it is. Code 1 `Now`: set it to home's current time. Code 2 `At`: set it to the `i64` nanoseconds since the Unix epoch. For codes 0 and 1 the sender writes 0 in the `u64`. The receiver reads the `u64` before it checks the code (`crates/xcom-proto/src/file.rs::encode_time`, `crates/xcom-proto/src/file.rs::decode_time`).

**`Root`**: `path` (`bytes`), then `writable` (`bool`).

**`writer`** is the process id of the placed process that caused the change. 0 means unknown. Home keeps it for its journal ([rules.md](rules.md), rule 6). The wire has no way to say "process 0": the reference encoder writes `Some(0)` as 0, and the decoder reads 0 as none, so the value does not survive a round trip. A sender MUST NOT write a writer of 0 for a process, because home would treat the process as unknown (`crates/xcom-proto/src/file.rs::Encoder::writer`, `crates/xcom-proto/src/file.rs::Decoder::writer`, [framing.md](framing.md), issue 25).

---

## 1 `Dir`

Worker to home. Fields: `req` (`u64`), `path` (`bytes`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

List the directory at `path`. Home replies `Listing`, or `Failed` with an errno (`src/broker/files/mod.rs::FileService::serve_dir`, `src/broker/files/mod.rs::FileService::list_inside`).

Home's rules:
1. Home MUST leave out `.`, `..`, symlinks, special files and reserved names from `entries` (`src/broker/files/mod.rs::FileService::read_listing`, `src/broker/files/mod.rs::FileService::list_above`).
2. For a directory in a Writable or ReadOnly root, home adds an inotify watch before it lists. Watch, listing and reply happen under the lock that the drain takes. So a change either shows in the listing, or its `Invalidate` follows the listing on the stream (`src/broker/files/mod.rs`, `src/broker/files/mod.rs::FileService::list_inside`, `src/broker/files/mod.rs::FileService::unwatched_lease`).
3. If home cannot add the watch, it replies with lease `None` (`src/broker/files/mod.rs::FileService::list_inside`, `src/broker/files/mod.rs::FileService::unwatched_lease`).
4. For a directory in a Static root, or above a root, the lease is `Static` and home adds no watch (`src/broker/files/mod.rs::FileService::read_listing`).
5. In a ReadOnly root, home leaves out the entries that the root does not serve, and replies with lease `None` if it left one out ("What a run exports"). A withheld directory gets `Failed` with `ENOENT`, as a missing one does.

Worker's rules:
- With lease `Watched` or `Static`, the worker MAY answer lookup, stat, listing and "no such name" from the listing with no request.
- With lease `None`, the worker MUST ask home on each call. After it listed a directory once, the worker MAY ask for one name at a time with `Stat` (`src/fs/lease.rs::LeaseTable::install`, `src/fs/shared.rs::Shared::find`).

Example (`req` 1, `/w`):

```
10 00 00 00 0b 01 01 00 00 00 00 00 00 00 02 00 00 00 2f 77
```

## 2 `Get`

Worker to home. Fields: `req` (`u64`), `path` (`bytes`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

Send the whole content of the file at `path`. There is no range. Home replies with one `Content`, then `Chunk` frames, or with `Failed` (`src/broker/files/mod.rs::FileService::send_content`, `src/broker/files/mod.rs::FileService::send_chunks`).

Example (`req` 2, `/w/a`):

```
12 00 00 00 0b 02 02 00 00 00 00 00 00 00 04 00 00 00 2f 77 2f 61
```

## 3 `Listing`

Home to worker. Fields: `req` (`u64`), `lease` (`u8`), `entries` (`list<Entry>`). Source: `crates/xcom-proto/src/file.rs::FileFrame`, `crates/xcom-proto/src/file.rs::encode_reply`, `crates/xcom-proto/src/file.rs::decode_reply`.

The reply to `Dir`. A listing with lease `None` removes any older lease the worker holds for the directory (`src/fs/lease.rs::LeaseTable::install`). The whole listing is one frame, so it MUST fit in the frame limit. See issue 1.

Example (`req` 3, lease `Watched`, one entry `a.rs`):

```
40 00 00 00 0b 03 03 00 00 00 00 00 00 00 01 01 00 00 00 04 00 00 00 61 2e 72 73 00 a4 01 00 00 01 00 00 00 2a 00 00 00 00 00 00 00 03 00 00 00 00 00 00 00 15 cd 85 3d fe 9c 97 17 fb ff ff ff ff ff ff ff
```

## 4 `Content`

Home to worker. Fields: `req` (`u64`), `attr` (`Attr`), `racy` (`bool`). Source: `crates/xcom-proto/src/file.rs::FileFrame`, `crates/xcom-proto/src/file.rs::encode_reply`.

The first reply to `Get`. `attr.validator.size` bytes follow in `Chunk` frames with the same `req`. A file of size 0 has no chunk.

Home's rules (`src/broker/files/mod.rs::FileService::send_content`, `src/broker/files/mod.rs::FileService::send_chunks`):
1. Home opens the file under the root with no symlink. A directory gives `EISDIR`. A path above every root gives `EISDIR`. A path outside gives `ENOENT`.
2. Home sends `Content` before any content byte. It reads the file in pieces of at most 262144 bytes (`CHUNK`, `crates/xcom-proto/src/file.rs::CHUNK`).
3. After the last chunk, home reads the attributes again. If the number of bytes sent differs from `size`, or if `attr` changed, home sends `Failed` with errno `EAGAIN`. The worker then drops what it received.
4. `racy` is true when the file's ctime is less than 20 ms before home's current time. Then a later write could leave the validator unchanged on a coarse clock. The worker MAY use racy content for the current session only, and MUST NOT keep it for later sessions (`src/broker/files/mod.rs::RACY_WINDOW`, `src/broker/files/mod.rs::COALESCE`, `src/broker/files/mod.rs::io_errno`, `src/fs/content.rs`). See issue 12.

Worker's rules (`src/fs/shared.rs::Shared::content`, `src/fs/shared.rs::Shared::fetch`, `src/fs/shared.rs::receive`):
- The worker reads chunks until it has `size` bytes. A frame that is not a `Chunk` gives `EIO`.
- On `EAGAIN` the worker asks again. The reference worker tries three times, then reports `EIO` (`src/fs/shared.rs::GET_ATTEMPTS`, `src/fs/shared.rs::Shared::content`).
- The worker MUST keep cached content only under the validator it arrived with.

Example (`req` 5, an `Attr` with `size` 3, `racy` true):

```
34 00 00 00 0b 04 05 00 00 00 00 00 00 00 00 a4 01 00 00 01 00 00 00 2a 00 00 00 00 00 00 00 03 00 00 00 00 00 00 00 15 cd 85 3d fe 9c 97 17 fb ff ff ff ff ff ff ff 01
```

## 5 `Chunk`

Both ways. Fields: `req` (`u64`), `bytes` (`bytes`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

| Direction | Meaning |
|---|---|
| Home to worker | Content bytes for a `Get`, after `Content`. |
| Worker to home | Content bytes for a `Put`, after `Put`. |

The `req` links the chunk to its `Get` or `Put`. Frames of other requests can come between chunks of one request. Chunks of one request arrive in order. A sender SHOULD send chunks of at most 262144 bytes. A receiver MUST accept a chunk of any size that fits in the frame limit. The worker drops a chunk whose `req` has no open request (`src/fs/client.rs::Client::deliver`). Home drops a chunk of a put that already failed (`src/broker/files/apply.rs::FileService::put_chunk`). See issue 9.

Example (`req` 5, `abc`):

```
11 00 00 00 0b 05 05 00 00 00 00 00 00 00 03 00 00 00 61 62 63
```

## 6 `Failed`

Home to worker. Fields: `req` (`u64`), `errno` (`i32`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

The request failed. After a `Content`, `Failed` aborts the transfer. The errno values that the protocol uses are in the table at the end of this file. See issue 11.

Example (`req` 6, errno 2):

```
0e 00 00 00 0b 06 06 00 00 00 00 00 00 00 02 00 00 00
```

## 7 `Invalidate`

Home to worker. Fields: `dir` (`bytes`), `name` (`bytes`), `now` (`Now`). Source: `crates/xcom-proto/src/file.rs::FileFrame`, `crates/xcom-proto/src/file.rs::encode_notice`.

The entry `name` in directory `dir` changed. An empty `name` means the directory itself and every entry in it. For an empty `name`, `now` is `Unknown` (`src/broker/files/mod.rs::FileService::now_of`, `src/broker/files/mod.rs::FileService::quiet`).

Home's rules:
1. Home MUST send every pending `Invalidate` onto the stream before it sends a `Spawn` frame to the agent. A new process then sees every change that home made earlier ([rules.md](rules.md), rule 4, `src/broker/core.rs::Broker::send_spawn`, `src/broker/core.rs::Broker::relay_signals`, `src/broker/files/mod.rs::FileService::start_background_drain`).
2. Home takes the attributes in `now` from a `stat` made after the change, under the lock that orders it against replies (`src/broker/files/mod.rs::FileService::send_changes`, `src/broker/files/mod.rs::FileService::now_of`).
3. Home does not send an `Invalidate` for a change that the same worker made through a file frame. The worker knows about it. Other workers' services still see the change (`src/broker/files/apply.rs`).
4. Home SHOULD wait a short time after the first event before it drains, so that a burst of writes becomes one set of notices. The reference implementation waits 100 ms. Correctness does not depend on this wait (`src/broker/files/mod.rs::COALESCE`, `src/broker/files/mod.rs::Faults`).

Worker's rules (`src/fs/worker.rs::FsExtension::invalidate`, `src/fs/invalidator.rs`):
1. The worker MUST update its lease table before it handles the next frame.
2. The worker MUST drop cached content and kernel caches for the changed names.
3. The worker MUST NOT start a process whose `Spawn` came after an `Invalidate` until the worker has applied that `Invalidate` to its view (`src/fs/worker.rs::FsExtension::spawn_gate`).
4. If the worker holds a clean copy of a file it wrote, the `Invalidate` removes the copy. A copy with writes that home has not received stays, and its put at close wins (`src/fs/worker.rs::FsExtension::drop_own_copy`).

Example (`dir` `/w`, `name` `a`, `now` `Gone`):

```
0e 00 00 00 0b 07 02 00 00 00 2f 77 01 00 00 00 61 01
```

## 8 `Stat`

Worker to home. Fields: `req` (`u64`), `path` (`bytes`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

Get the attributes of one name. Home replies `Attrs` with lease `None`, or `Failed`. It takes the answer under the drain lock, so it is ordered against `Invalidate` (`src/broker/files/mod.rs::FileService::serve_stat`, `src/broker/files/mod.rs::FileService::serve_roots`). A symlink or special file gives `ENOENT`.

Example (`req` 7, `/w/a`):

```
12 00 00 00 0b 08 07 00 00 00 00 00 00 00 04 00 00 00 2f 77 2f 61
```

## 9 `Roots`

Worker to home. Field: `req` (`u64`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

Get the export roots. Home replies `RootList` (`src/broker/files/mod.rs::FileService::serve_get`), or `Failed` with `EACCES` while no run is live on the worker ("Read scope"). The worker asks once and keeps the answer. A refused answer is not kept. It uses the answer to refuse a change early with `EROFS` (`src/fs/shared.rs::Shared::ensure_writable`, `src/fs/shared.rs::Shared::roots`). Home enforces the same rule.

Example (`req` 8):

```
0a 00 00 00 0b 09 08 00 00 00 00 00 00 00
```

## 10 `Create`

Worker to home. Fields: `req` (`u64`), `path` (`bytes`), `mode` (`u32`), `exclusive` (`bool`), `writer` (`writer`). Source: `crates/xcom-proto/src/file.rs::FileFrame`, `crates/xcom-proto/src/file.rs::encode_change`.

Create a regular file. Home replies `Attrs` with lease `None`, or `Failed`.

- Home creates the file with the permission bits `mode & 0o777`. It sets them again, so home's umask does not change them (`src/broker/files/apply.rs::create`).
- With `exclusive` true, an existing name gives `EEXIST`. With `exclusive` false, an existing entry is returned as it is (`src/broker/files/apply.rs::create`). See issue 18.
- The parent directory MUST be in a Writable root, and the path MUST be inside the same root. Otherwise the errno is `EROFS`, `EBUSY` or `ENOENT` (`src/broker/files/apply.rs::FileService::parent`).
- The path MUST NOT be, or hold, the path of another export that is not a plain Writable root. Otherwise the errno is `EBUSY`. See "A directory between two exports".

Example (`req` 9, `/w/n`, mode `0o644`, exclusive, `writer` 3):

```
1f 00 00 00 0b 0a 09 00 00 00 00 00 00 00 04 00 00 00 2f 77 2f 6e a4 01 00 00 01 03 00 00 00 00 00 00 00
```

## 11 `Mkdir`

Worker to home. Fields: `req` (`u64`), `path` (`bytes`), `mode` (`u32`), `writer` (`writer`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

Create a directory. Home replies `Attrs`. The `lease` in the reply is `Watched` when home could watch the new directory and found it empty. Otherwise it is `None` (`src/broker/files/apply.rs::FileService::mkdir`, `src/broker/files/apply.rs::FileService::lease_new_dir`). A worker that gets `Watched` knows the directory is empty.

Example (`req` 10, `/w/d`, mode `0o755`, `writer` 0):

```
1e 00 00 00 0b 0b 0a 00 00 00 00 00 00 00 04 00 00 00 2f 77 2f 64 ed 01 00 00 00 00 00 00 00 00 00 00
```

## 12 `Rename`

Worker to home. Fields: `req` (`u64`), `from` (`bytes`), `to` (`bytes`), `noreplace` (`bool`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

Move an entry. Home replies `Attrs` for the moved entry, with lease `None`. With `noreplace` true, home fails if `to` exists (`src/broker/files/apply.rs::rename`). An export root cannot be moved or replaced (`src/broker/files/apply.rs::FileService::parent`).

Example (`req` 11, `/w/a` to `/w/b`, `noreplace`):

```
1b 00 00 00 0b 0c 0b 00 00 00 00 00 00 00 04 00 00 00 2f 77 2f 61 04 00 00 00 2f 77 2f 62 01
```

## 13 `Unlink` and 14 `Rmdir`

Worker to home. Fields: `req` (`u64`), `path` (`bytes`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

Remove a file (`Unlink`) or an empty directory (`Rmdir`). Home replies `Done`, or `Failed` with the errno of the operating system (`src/broker/files/apply.rs::remove`).

Example (`Unlink`, `req` 12, `/w/a`):

```
12 00 00 00 0b 0d 0c 00 00 00 00 00 00 00 04 00 00 00 2f 77 2f 61
```

Example (`Rmdir`, `req` 13, `/w/d`):

```
12 00 00 00 0b 0e 0d 00 00 00 00 00 00 00 04 00 00 00 2f 77 2f 64
```

## 15 `SetAttr`

Worker to home. Fields: `req` (`u64`), `path` (`bytes`), `has_mode` (`bool`), `mode` (`u32`), `atime` (`SetTime`), `mtime` (`SetTime`). Source: `crates/xcom-proto/src/file.rs::FileFrame`, `crates/xcom-proto/src/file.rs::encode_change`, `crates/xcom-proto/src/file.rs::decode_set_attr`.

Change the mode or the times. The `mode` field is always present. A sender writes 0 in it when `has_mode` is false. Home replies `Attrs` with lease `None`, or `Failed`.

**Non-canonical forms.** The wire can hold values that the canonical form never uses. A sender MUST write the canonical form. A receiver MUST NOT fail on the others, and MUST read them like this (`crates/xcom-proto/src/file.rs::decode_set_attr`, `crates/xcom-proto/src/file.rs::decode_time`):

| Wire | Reading |
|---|---|
| `has_mode` 0 and `mode` not 0 | No mode change. The `mode` value is dropped. |
| `has_mode` not 0 | A mode change to `mode`, including `mode` 0. |
| `atime` or `mtime` code `Keep` or `Now` and the `u64` not 0 | `Keep` or `Now`. The `u64` is dropped. |

The decoder reads `mode` and both time values whatever the flag or code says, and it checks the time code afterwards, so a frame with an unknown time code fails as `unknown time code N`. The consequence is that two different byte strings decode to one `SetAttr`, and a receiver that re-encodes a frame it has read does not give back the bytes it was sent. Tested: `a_set_attr_with_a_non_canonical_mode_or_time_value_reads_as_the_canonical_one` in `crates/xcom-proto/tests/edges.rs`; vectors `negative/set_attr_mode_without_has_mode`, `negative/has_mode_of_2` and `negative/set_attr_value_with_keep_or_now`. A `has_mode` of 2 is the second row of the table: `bool` reads any non-zero byte as true ([framing.md](framing.md)). v6: a receiver SHOULD fail on these. See issue 26.

- A `mode` with the setuid or setgid bit gives `EPERM`. Home drops the sticky bit (`src/broker/files/apply.rs::set_attr`).
- `SetTime::Now` means home's current time, not the worker's (`src/broker/files/apply.rs::timespec`).

Example (`req` 14, `/w/a`, mode `0o755`, `atime` `Now`, `mtime` `At` -3):

```
29 00 00 00 0b 0f 0e 00 00 00 00 00 00 00 04 00 00 00 2f 77 2f 61 01 ed 01 00 00 01 00 00 00 00 00 00 00 00 02 fd ff ff ff ff ff ff ff
```

## 16 `Put`

Worker to home. Fields: `req` (`u64`), `path` (`bytes`), `mode` (`u32`), `len` (`u64`), `writer` (`writer`). Source: `crates/xcom-proto/src/file.rs::FileFrame`, `crates/xcom-proto/src/file.rs::encode_change`.

Send the content of a file that a placed process wrote and closed. `len` bytes follow in `Chunk` frames with the same `req`. A successful put has no reply.

Worker's rules ([rules.md](rules.md), rule 1, `src/fs/shared.rs`, `src/fs/client.rs::Client::put`):
1. A file the process writes stays on the worker, as pending, until something outside its writer could learn of it.
2. The worker MUST complete the put of a pending file on the stream before the first of these events:
   - A frame of the writer's process leaves the worker (`Stdout`, `Stderr`, `Stats`, `Exit` or `Error`).
   - Another process looks up or opens the file by name. A listing leaves a pending file out for other processes.
   - The file is renamed.
   - 2 seconds pass since the writer closed it (`PENDING_FOR`).
   - Pending bytes exceed 1 GiB (`PENDING_BYTES`).
3. A file that the writer removes while it is pending never crosses.
4. A file with an unknown writer goes home when it closes.
5. The worker sends `Put` and then all its chunks. Frames of other requests MAY come between them (`src/fs/client.rs::Client::put`).
6. If the worker cannot read the file in the middle of a put, it ends the session. Home would wait for chunks that cannot come (`src/fs/client.rs::Client::put`, `src/fs/client.rs::Client::abandon`).

Home's rules (`src/broker/files/apply.rs::FileService::receive_put`, `src/broker/files/apply.rs::FileService::put_failed`):
1. Home MUST apply the put before it reads the next frame. So the writer's following output and exit reach home after the file.
2. Home writes the bytes to a temporary file in the target directory. The name is `.xcom-put-<pid>-<req>`. When all `len` bytes have arrived, home sets the permission bits `mode & 0o777` and renames the temporary file over `path`. A reader at home never sees a partial file.
3. A put with `len` 0 completes at once, with no chunk.
4. If the chunks hold more bytes than `len`, the put fails with `EIO`. If they hold fewer, the put stays open until the worker's stream ends. Home then drops it and removes the temporary file (`src/broker/core.rs::Broker::watch_home_capacity`, `src/broker/files/apply.rs::FileService::abort_puts`).
5. Home does not reply when a put succeeds.
6. If a put fails for any reason, home MUST send `PutFailed`, remove the temporary file, and treat the worker as lost ([lifecycle.md](lifecycle.md)).

Example (`req` 16, `/w/o`, mode `0o600`, `len` 3, `writer` 3):

```
26 00 00 00 0b 10 10 00 00 00 00 00 00 00 04 00 00 00 2f 77 2f 6f 80 01 00 00 03 00 00 00 00 00 00 00 03 00 00 00 00 00 00 00
```

## 17 `Attrs`

Home to worker. Fields: `req` (`u64`), `attr` (`Attr`), `lease` (`u8`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

The reply to `Stat`, `Create`, `Mkdir`, `Rename` and `SetAttr`. `lease` is a promise about a new directory. It is `None` for every request except `Mkdir`. The worker updates its lease table from the reply before it passes the reply on (`src/fs/worker.rs::FsExtension::on_reply`).

Example (`req` 17, the `Attr` above, lease `Watched`):

```
34 00 00 00 0b 11 11 00 00 00 00 00 00 00 00 a4 01 00 00 01 00 00 00 2a 00 00 00 00 00 00 00 03 00 00 00 00 00 00 00 15 cd 85 3d fe 9c 97 17 fb ff ff ff ff ff ff ff 01
```

## 18 `Done`

Home to worker. Field: `req` (`u64`). Source: `crates/xcom-proto/src/file.rs::FileFrame`. The reply to `Unlink` and `Rmdir`.

Example (`req` 18):

```
0a 00 00 00 0b 12 12 00 00 00 00 00 00 00
```

## 19 `RootList`

Home to worker. Fields: `req` (`u64`), `roots` (`list<Root>`). Source: `crates/xcom-proto/src/file.rs::FileFrame`, `crates/xcom-proto/src/file.rs::encode_roots`.

The reply to `Roots`. `writable` is true for a Writable root only.

Example (`req` 19, `/w` writable):

```
15 00 00 00 0b 13 13 00 00 00 00 00 00 00 01 00 00 00 02 00 00 00 2f 77 01
```

## 20 `PutFailed`

Home to worker. Fields: `path` (`bytes`), `errno` (`i32`). Source: `crates/xcom-proto/src/file.rs::FileFrame`.

Home could not apply a put. The session is lost ([rules.md](rules.md), rule 6). The worker MUST close its file client: every waiting call and every later file call fails with `EIO`. The worker logs the failure and goes on until its stream ends (`src/fs/worker.rs::FsExtension::on_frame`, `src/fs/client.rs::Client::close`).

Example (`/w/o`, errno 28):

```
0e 00 00 00 0b 14 04 00 00 00 2f 77 2f 6f 1c 00 00 00
```

---

## Errno values

`errno` is the number of an error of the operating system. These values have a meaning in the protocol. Other values come from home's operating system and pass through. See issue 11.

| Errno | Meaning in the protocol | Source |
|---|---|---|
| `ENOENT` | The name does not exist. Also: a symlink or special file (`Stat`), and a withheld path ("What a run exports"). | `src/broker/files/mod.rs::FileService::list_inside`, `src/broker/files/mod.rs::FileService::stat_path`, `src/broker/files/mod.rs::FileService::serve_stat` |
| `EINVAL` | A frame that home does not take. (A path that is not normal is a violation, "Read scope".) | `src/broker/files/exports.rs::locate`, `src/broker/files/apply.rs::FileService::change` |
| `EACCES` | No run is live on the worker ("Read scope"). The worker may ask again once a process of the run is placed on it. | `src/broker/files/admit.rs` |
| `EISDIR` | `Get` of a directory. | `src/broker/files/mod.rs::FileService::send_content`, `src/broker/files/mod.rs::FileService::send_chunks` |
| `EROFS` | A change in a ReadOnly or Static root, or at or above a root. | `src/broker/files/apply.rs::FileService::parent`, `src/broker/files/apply.rs::FileService::ensure_writable` |
| `EBUSY` | The path has no parent, its parent is in another root, or the path is or holds another export that is not a plain Writable root ("A directory between two exports"). | `src/broker/files/apply.rs::FileService::parent`, `src/broker/files/apply.rs`, `ensure_not_between_exports` |
| `EPERM` | A reserved name, a setuid or setgid mode, or an entry that is not a file or directory. | `src/broker/files/apply.rs::FileService::parent`, `src/broker/files/apply.rs::set_attr` |
| `EAGAIN` | The file changed while home read it. Ask again. | `src/broker/files/mod.rs::FileService::send_chunks` |
| `ELOOP`, `EXDEV` | The path crossed a symlink, or left the root. | `src/broker/files/exports.rs::Exports::open_beneath` |
| `EIO` | A general failure. The worker also uses it when the stream is gone. A put with the wrong length. | `src/fs/client.rs::Client::close`, `src/broker/files/apply.rs::FileService::finish_put` |
| `EEXIST` | An exclusive `Create` of an existing name. | `src/broker/files/apply.rs::create` |
