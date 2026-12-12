# Framing and primitive encodings

All integers are little-endian. All sizes are in bytes. Hex examples show one byte as two digits.

## Streams

A stream is a reliable, ordered byte stream. The sender writes frames one after another. The receiver reads them in the same order. A frame has no padding and no checksum. The transport protects the bytes ([security.md](security.md)).

The two ends of a stream are in the roles of [README.md](README.md). Stream order carries meaning. For example, home sends an invalidation before a spawn so that the new process sees every earlier change ([files.md](files.md)).

## Frame layout

```
len: u32 LE | tag: u8 | body
```

`len` counts the tag and the body. It does not count itself (`src/protocol.rs`, `crates/xcom-proto/src/frame.rs::encode`).

| Field | Size | Rule |
|---|---|---|
| `len` | 4 | MUST be at least 1 and at most 67108864 (64 MiB, `64 << 20`). A receiver MUST treat any other value as a corrupt stream. (`crates/xcom-proto/src/frame.rs::MAX_FRAME_LEN`, `crates/xcom-proto/src/frame.rs::read_frame`) |
| `tag` | 1 | The frame type. Values are in [frames.md](frames.md). |
| `body` | `len - 1` | The fields of the frame, in the order given in [frames.md](frames.md). |

### Sender rules

- A sender MUST write a frame so that no other frame interleaves with it. The reference implementation builds the whole frame in memory and writes it with one `write_all` under a lock (`crates/xcom-proto/src/frame.rs::write_frame`, `src/sink.rs::FrameSink::send`).
- A sender MUST NOT send a frame with `len` above 67108864. The reference implementation does not check this when it writes (`crates/xcom-proto/src/frame.rs::encode`). See issue 1 in [OPEN-ISSUES.md](OPEN-ISSUES.md).
- A sender that closes its end of the stream signals the end of the session. The receiver sees end of stream (`src/sink.rs::FrameSink`).

### Receiver rules

1. Read 4 bytes. If the stream ends before the first byte, the stream has ended cleanly at a frame boundary. If it ends after one to three bytes, the stream is broken (`crates/xcom-proto/src/frame.rs::read_frame`, `crates/xcom-proto/src/frame.rs::read_exact_or_eof`).
2. Check `len` against the limits above. Do this before you allocate memory for the body (`crates/xcom-proto/src/frame.rs::read_frame`).
3. Read exactly `len` bytes. A short read repeats until the bytes arrive. A stream that ends inside the body is broken (`crates/xcom-proto/src/frame.rs::read_frame`).
4. Read the tag. A tag that no frame uses is an error: `unknown frame tag N`, with N in decimal (`crates/xcom-proto/src/frame.rs::decode_body`).
5. Read the fields. A field that runs past the end of the body is an error: `frame body truncated` (`crates/xcom-proto/src/frame.rs::Decoder::take`).
6. After the last field, no byte may remain. Extra bytes are an error: `trailing bytes after frame` (`crates/xcom-proto/src/frame.rs::decode`).

Every error in steps 2 to 6 is `InvalidData`. The reference implementation treats it as a corrupt stream. [lifecycle.md](lifecycle.md) says what each role does next.

### Order of the checks

The reference receiver reads all `len` bytes (step 3) before it looks at the tag (step 4). Given a frame with an unknown tag and a 60 MiB body, it reads the 60 MiB first and then fails (`crates/xcom-proto/src/frame.rs::read_frame`; pinned by `an_unknown_tag_is_found_only_after_the_whole_body_is_read` in `crates/xcom-proto/tests/edges.rs`).

A receiver MAY fail on an unknown frame tag as soon as it has read the tag byte, without reading the rest of the body. The result is the same: a stream error, after which the receiver reads nothing more. Only the point at which the receiver gives up differs, and the sender cannot tell. For the same reason, when one frame holds two faults (for example an unknown tag and a stream that ends inside the body), a receiver MAY report either. A conforming receiver MUST report some stream error for it.

The length check of step 2 is different. A receiver MUST make it before it reads or allocates any body byte, because it is the only defence against a length that no sender writes.

**A `File` frame with `len` 1.** Frame tag 11 with no body has no file tag. The reference receiver fails with `frame body truncated`, because the file tag is the first field of the body (`crates/xcom-proto/src/file.rs::decode`; vector `negative/file_frame_without_file_tag`).

**Unknown file tag.** The reference receiver reads the file tag, then the 8-byte `req`, and only then finds that the tag is unknown (`crates/xcom-proto/src/file.rs::decode`, `crates/xcom-proto/src/file.rs::decode_reply`). A frame `0b 63` with nothing after the file tag therefore fails with `frame body truncated`, and `0b 63` followed by 8 bytes fails with `unknown file frame tag 99`. Both are stream errors. A receiver MAY report the unknown tag at once. v6: a receiver checks the frame tag and the file tag before it reads more of the body. See issue 27 in [OPEN-ISSUES.md](OPEN-ISSUES.md).

## Primitive encodings

| Name | Wire form | Example value | Example bytes |
|---|---|---|---|
| `u8` | 1 byte | 7 | `07` |
| `u32` | 4 bytes | `0x12345678` | `78 56 34 12` |
| `i32` | 4 bytes, two's complement | -2 | `fe ff ff ff` |
| `u64` | 8 bytes | `0x0102030405060708` | `08 07 06 05 04 03 02 01` |
| `i64` | 8 bytes, two's complement, written as `u64` | -5 | `fb ff ff ff ff ff ff ff` |
| `bool` | `u8`: 0 or 1 | true | `01` |
| `bytes` | `u32` length, then the raw bytes | `61 62 63` | `03 00 00 00 61 62 63` |
| `string` | `bytes` that hold UTF-8 | `"abc"` | `03 00 00 00 61 62 63` |
| `list<T>` | `u32` count, then each item | two `bytes` items, `a` and `bc` | `02 00 00 00 01 00 00 00 61 02 00 00 00 62 63` |
| `pair<A,B>` | `A`, then `B` | `K`, `v` | `01 00 00 00 4b 01 00 00 00 76` |
| `map<string,string>` | `u32` count, then each key and value | `cc` to `c` | `01 00 00 00 02 00 00 00 63 63 01 00 00 00 63` |
| `writer` | `u64`. 0 means no process. | none | `00 00 00 00 00 00 00 00` |

Sources: `crates/xcom-proto/src/frame.rs::Encoder` (encoder), `crates/xcom-proto/src/frame.rs::Decoder` (decoder), `crates/xcom-proto/src/file.rs::Encoder::writer`, `crates/xcom-proto/src/frame.rs::Decoder` (`writer`). The vectors in `crates/xcom-proto/vectors/` pin the bytes of every example ([vectors.md](vectors.md)).

### Notes on each primitive

**Integers.** `i32` and `i64` use two's complement. A file time is an `i64` written as `u64` (`crates/xcom-proto/src/file.rs::encode_attr`, `crates/xcom-proto/src/file.rs::encode_time`). The reader casts the `u64` back to `i64`.

**`bool`.** A sender MUST write 0 or 1. A receiver MUST read any non-zero value as true, and MUST NOT treat it as an error (`crates/xcom-proto/src/file.rs::decode_change`, `crates/xcom-proto/src/file.rs::decode_reply`, `crates/xcom-proto/src/file.rs::decode_roots`; vectors `negative/bool_of_2` and `negative/bool_of_128`). v6: a `bool` above 1 SHOULD be a stream error. See issue 26.

**`bytes`.** The bytes have no encoding. Paths, arguments, environment entries and process output use `bytes` because the operating system does not require UTF-8 for them (`src/protocol.rs`, `crates/xcom-proto/src/frame.rs::Spawn`). An empty `bytes` value is `00 00 00 00`. A length that runs past the end of the body is `frame body truncated`.

**`string`.** A receiver MUST reject a `string` that is not valid UTF-8 as [RFC 3629](https://www.rfc-editor.org/rfc/rfc3629) defines it. That rejects an overlong form (`c0 af`), a surrogate (`ed a0 80`), a value above U+10FFFF (`f4 90 80 80`) and a sequence cut short (`e2 82`). The reference receiver uses Rust's `String::from_utf8`, which is strict in this way. The error is `string is not UTF-8` (`crates/xcom-proto/src/frame.rs::Decoder::string`; vectors `negative/not_utf8_*`).

A valid `string` MAY hold NUL (U+0000). The reference codec accepts it and writes it back unchanged (vector `frame/Error.json`, message `a\u0000b`). A receiver MUST NOT reject a string for a NUL, a byte order mark (U+FEFF) or a non-character. A receiver that hands a string to a C interface or to a terminal decides for itself what to do with NUL and control characters. See issue 16. The sender and the receiver do not normalise the text (no NFC, no NFD). Free-text fields are `string`: `Error.message`, `Placement.reason`, `Placement.jobserver`, `Rerun.reason`, `Rerun.jobserver` and the keys and values of `Hello.fingerprints`.

**`list<T>`.** The count is the number of items, not bytes. A receiver reads items one at a time. It fails on the first item that does not fit in the body (`crates/xcom-proto/src/frame.rs::Decoder::byte_list`, `crates/xcom-proto/src/frame.rs::Decoder::byte_pairs`, `crates/xcom-proto/src/file.rs::decode_entries`, `crates/xcom-proto/src/file.rs::decode_roots`). See issue 2 in [OPEN-ISSUES.md](OPEN-ISSUES.md).

**Counts are untrusted.** A count is a `u32`, and a sender that is not conforming can write 4294967295 in four bytes. A receiver MUST NOT reserve memory, build a table or loop for work that the count alone asks for. It MUST bound memory by the bytes that have arrived in the body, which `len` limits to 64 MiB. A receiver MAY fail at once when the count times the smallest size of one item is larger than the bytes that remain in the body. The smallest sizes are 4 bytes for a `bytes` item, 8 for a `pair<bytes,bytes>` or a `map<string,string>` entry, 45 for a listing `Entry` (4-byte name length and a 41-byte `Attr`) and 5 for a `Root`. The reference decoder collects items one at a time and reserves nothing from the count, so a count of 4294967295 in a short body fails with `frame body truncated` (`crates/xcom-proto/src/frame.rs::Decoder::byte_list`, `crates/xcom-proto/src/frame.rs::Decoder::string_map`; test `a_huge_list_count_in_a_short_body_is_rejected_without_the_memory` in `crates/xcom-proto/tests/edges.rs`; vectors `negative/list_count_larger_than_body` and `negative/map_count_larger_than_body`). The same rule holds for the length of a `bytes` value: check it against the bytes that remain before you allocate (`crates/xcom-proto/src/frame.rs::Decoder::take`, `crates/xcom-proto/src/frame.rs::Decoder::bytes`).

**`map<string,string>`.** The reference implementation writes keys in ascending byte order because it holds the map in a `BTreeMap` (`crates/xcom-proto/src/frame.rs::encode_hello`). A sender SHOULD do the same, and MUST NOT repeat a key. A receiver MUST accept keys in any order. When a key repeats, the reference receiver keeps the last value: it collects the pairs into a `BTreeMap`, which replaces an earlier value (`crates/xcom-proto/src/frame.rs::Decoder::string_map`). Tested: `map_accepts_unsorted_keys_and_keeps_the_last_of_a_duplicate` in `crates/xcom-proto/tests/edges.rs`; vectors `negative/map_unsorted_keys` and `negative/map_duplicate_key`. The only map in v5 is `Hello.fingerprints`. The vector `frame/Hello` holds a map whose keys U+FF5E and U+1F980 sort one way by bytes and the other by UTF-16 code units: byte order puts U+FF5E first. A receiver SHOULD NOT depend on the last-wins rule. v6: a duplicate key SHOULD be a stream error, so that two receivers cannot read one frame two ways. See issue 26.

**`writer`.** An `Option<ProcId>`. A process id starts at 1, so 0 stands for "unknown process" (`crates/xcom-proto/src/file.rs::Encoder::writer`, `crates/xcom-proto/src/file.rs::Decoder::writer`). The wire cannot carry "the process with id 0". The reference encoder writes `Some(0)` as eight zero bytes, the same as `None`, and the decoder reads those bytes as `None`. A sender MUST NOT build a writer of 0, and a receiver MUST read the value 0 as "none". Tested: `writer_some_zero_is_written_as_none_and_read_back_as_none` in `crates/xcom-proto/tests/edges.rs`. A vector file cannot hold the case, because its fields would not survive a round trip. v6: an option gets a presence byte. See issue 25.

### Enumerations

An enumeration is a `u8` code. A receiver MUST reject a code that the table does not list, with the error shown. (`InvalidData`.) Vectors: `negative/unknown_place`, `unknown_exit_kind`, `unknown_file_kind`, `unknown_lease`, `unknown_invalidation_state` and `unknown_time_code`.

| Enumeration | Codes | Error text | Source |
|---|---|---|---|
| `Place` | 0 `Home`, 1 `Remote` | `unknown place N` | `crates/xcom-proto/src/frame.rs::encode_body`, `crates/xcom-proto/src/frame.rs::Decoder::place` |
| `ExitStatus` kind | 0 `Code`, 1 `Signal` | `unknown exit kind N` | `crates/xcom-proto/src/frame.rs::encode_exit_status`, `crates/xcom-proto/src/frame.rs::Decoder::exit_status` |
| `Kind` | 0 `File`, 1 `Dir` | `unknown file kind N` | `crates/xcom-proto/src/file.rs::encode_attr`, `crates/xcom-proto/src/file.rs::decode_attr` |
| `Lease` | 0 `None`, 1 `Watched`, 2 `Static` | `unknown lease N` | `crates/xcom-proto/src/file.rs::lease_code`, `crates/xcom-proto/src/file.rs::decode_lease` |
| `Now` | 0 `Unknown`, 1 `Gone`, 2 `Is` | `unknown invalidation state N` | `crates/xcom-proto/src/file.rs::encode_now`, `crates/xcom-proto/src/file.rs::decode_now` |
| `SetTime` | 0 `Keep`, 1 `Now`, 2 `At` | `unknown time code N` | `crates/xcom-proto/src/file.rs::encode_time`, `crates/xcom-proto/src/file.rs::decode_time` |

## Error text

Every stream error has a category and a text. The category is normative: a receiver MUST fail the stream in each case below. The text is for a person who reads a log. It is informative, and a peer MUST NOT parse it or branch on it. The reference code never does: the texts appear in no `match` or comparison in `src/` of this repository, and the tests that pin them are in `crates/xcom-proto/tests/`. A second implementation MAY word its errors in another way. The conformance vectors name the category (`reason`, [vectors.md](vectors.md)) and never the text.

| Category | Reference text | Source |
|---|---|---|
| Length out of range | `frame length N out of range`, N the `len` read, in decimal | `crates/xcom-proto/src/frame.rs::read_frame` |
| End of stream inside a frame | None of its own. It is the `UnexpectedEof` error of the reader. | `crates/xcom-proto/src/frame.rs::read_frame`, `crates/xcom-proto/src/frame.rs::read_exact_or_eof` |
| Unknown frame tag | `unknown frame tag N` | `crates/xcom-proto/src/frame.rs::decode_body` |
| Unknown file tag | `unknown file frame tag N` | `crates/xcom-proto/src/file.rs::decode_reply` |
| Field past the end of the body | `frame body truncated` | `crates/xcom-proto/src/frame.rs::Decoder::take` |
| Trailing bytes | `trailing bytes after frame` | `crates/xcom-proto/src/frame.rs::decode` |
| Not UTF-8 | `string is not UTF-8` | `crates/xcom-proto/src/frame.rs::Decoder::string` |
| Unknown enumeration code | The texts in the table above | |

N is decimal. This replaces the bare `unknown frame tag` that earlier text of this spec used for the same error. The reference `Decoder` does not tell the end of the body from a length that is too large: both are `frame body truncated`. See issue 27.

## Codec checks and receiver checks

A receiver makes two kinds of check, and they have different results.

**Codec checks** look at the bytes and nothing else. They are exactly the stream errors of [lifecycle.md](lifecycle.md): a length out of range, an end of stream inside a frame, an unknown tag, a field past the end of the body, trailing bytes, a `string` that is not UTF-8, and an unknown enumeration code. A failed codec check ends the session, because the receiver cannot find the next frame boundary. The codec makes no other check (`crates/xcom-proto/src/frame.rs::decode_body`, `crates/xcom-proto/src/file.rs::decode`, `crates/xcom-proto/src/file.rs::decode_reply`). In particular it does not look at what a value means.

**Receiver checks** look at the meaning of a well-formed frame in the state of one role. Their result is a reply or a log line, and the session goes on. Examples:

| Value that the codec accepts | Check that belongs to the receiver | Result |
|---|---|---|
| Direction of a frame | Whether this role takes this frame | Ignore and log ([frames.md](frames.md)) |
| `Hello.version` | Equal to the receiver's version | The broker refuses the worker ([lifecycle.md](lifecycle.md)) |
| `id` of a frame | Names a process that exists | Drop the frame ([lifecycle.md](lifecycle.md)) |
| `req` of a file frame | Names an open request | Drop the frame ([files.md](files.md)) |
| `path` | Absolute, normal, inside an export root | `Failed` with `EINVAL`, `ENOENT` or `EROFS` ([files.md](files.md)) |
| `mode` | Permission bits only | Home masks it, or `Failed` with `EPERM` ([files.md](files.md)) |
| `Put.len` against the chunks | The chunks add up to `len` | `PutFailed` ([files.md](files.md)) |
| Any `u32`, `u64` or `i32` (`nice`, `signo`, `errno`, `threads`) | In the range the role can use | Role specific |
| `Attr.nlink`, `Attr.mode`, `Validator` fields | Nothing: they are data | None |

A codec MUST NOT turn a receiver check into a stream error. A value that is well formed but wrong reaches the receiver as a value, and the receiver answers it with a reply that names the request. If a codec failed the stream for it, one bad request would end the session of every process on the link. A receiver check MUST NOT end the session unless [lifecycle.md](lifecycle.md) says so for that case.

A frame can fail both kinds of check. The codec check comes first, because the receiver sees values only after it has decoded the frame.

## Tag spaces

There are two tag spaces. Each starts at 1.

| Space | Where the tag is | Values in use |
|---|---|---|
| Frame tag | The byte after `len` | 1 to 14 |
| File frame tag | The first byte of the body of frame tag 11 (`File`) | 1 to 20 |

Tag 0 is not in use in either space. Values above the last one in use are not assigned. A receiver reports them as unknown. The file tag is the first field of the body of a `File` frame, so a `File` frame with `len` 1 is a truncated body (see "Order of the checks").

## Worked example

This frame reports that process 7 failed with the message `no`. The tag is 9 (`Error`).

```
0f 00 00 00 09 07 00 00 00 00 00 00 00 02 00 00 00 6e 6f
```

| Bytes | Field | Value |
|---|---|---|
| `0f 00 00 00` | `len` | 15 |
| `09` | `tag` | 9, `Error` |
| `07 00 00 00 00 00 00 00` | `id` (`u64`) | 7 |
| `02 00 00 00` | `message` length (`u32`) | 2 |
| `6e 6f` | `message` bytes | `no` |

The tag, `id`, length and message add up to 1 + 8 + 4 + 2 = 15 bytes. That is the value of `len`. The whole frame is 19 bytes.

## Partial reads

A pipe can hand over one byte at a time. A receiver MUST give the same result for any split of the bytes. The reference test reads every frame in chunks of 1, 2, 3, 5, 7, 64 and 4096 bytes and compares the results (`src/protocol.rs`).
