# Conformance vectors

The directory `crates/xcom-proto/vectors/` holds the golden vectors of protocol version 5. A vector is a frame, or a stream of bytes, with the result a conforming codec gives for it. This file defines the format. A codec in any language can read the files with this file alone.

The Rust codec writes the files (`cargo run -p xcom-proto --example gen_vectors [DIR]`) and a test fails if the bytes change (`crates/xcom-proto/tests/vectors.rs`). The Python codec in `conformance/py/` reads them without the Rust source ([conformance/README.md](../../conformance/README.md)).

## Layout

| Directory | Holds | One file per |
|---|---|---|
| `frame/` | Positive vectors for the frames of [frames.md](frames.md), except `File` | Frame, named as the frame (`Hello.json`) |
| `file/` | Positive vectors for the file frames of [files.md](files.md) | File frame (`Dir.json`) |
| `negative/` | Input that a receiver rejects, and odd input that it accepts | Case |
| `generated/` | The same as `negative/`, for input too large to commit | Case |

## JSON values

Every file is one UTF-8 JSON object ([RFC 8259](https://www.rfc-editor.org/rfc/rfc8259)). A reader MUST ignore keys it does not know. The value of a field follows from its wire type:

| Wire type | JSON form |
|---|---|
| `u8`, `u32`, `i32`, `u64`, `i64` | A number with no fraction or exponent. See "Large numbers". |
| `bool` | `true` or `false` |
| `bytes` | A string of lowercase hex, two digits for each byte, with no space and no prefix. `""` is the empty value. |
| `string` | A JSON string that holds the text itself, not hex. A character that JSON cannot show is escaped (`"a\u0000b"` is `a`, NUL, `b`). The wire bytes are the UTF-8 of the text. |
| `list<T>` | An array of the items |
| `pair<A,B>` | An array of two items. `Spawn.env` is an array of `[key, value]`, each a hex string. |
| `map<string,string>` | An object. The order of the keys has no meaning. A file never repeats a key. |
| `writer` | `null` for no process (wire value 0), or a number of 1 or more |
| Option (`SetAttr.mode`) | `null` for none (`has_mode` 0), or a number |
| Enumeration | The variant name as a string: `"Remote"`, `"Watched"`, `"File"`, `"Keep"`, `"Gone"` |
| Variant with data | An object with one key, the variant name: `{"Code": -1}`, `{"Signal": 15}`, `{"At": -3}`, `{"Is": <attr>}` |

`null` appears in two places only: a missing `writer` and a missing `SetAttr.mode`. No other field is ever `null`.

### Records

A record is an object keyed by field name. Names are those of the field tables in [frames.md](frames.md) and [files.md](files.md), with these rules:

- **`Attr`** is nested: `{"kind", "mode", "nlink", "validator"}`, and `validator` is the object `{"ino", "size", "mtime_ns", "ctime_ns"}`. The wire layout is flat ([files.md](files.md), `Attr`). The nesting is a property of the vector format and of the data model, not of the bytes.
- **`Stats`** nests two objects: `{"id", "stats", "times"}`. `stats` holds `put_bytes`, `put_us`, `home_requests`, `home_wait_us`, `cold_misses` and `cold_miss_us`. `times` holds `run_us` and `flush_us`. The wire is eight `u64` in a row after `id`.
- **`Exit.status`** is `{"Code": n}` or `{"Signal": n}`, with `n` an `i32`.
- **`SetAttr`** has no `has_mode`. `mode` is `null` when `has_mode` is 0.
- **`SetTime`** (`atime`, `mtime`) is `"Keep"`, `"Now"` or `{"At": n}` with `n` an `i64`. The `u64` that the wire carries with `Keep` and `Now` is 0 in every positive vector.
- **`Now`** (`Invalidate.now`) is `"Unknown"`, `"Gone"` or `{"Is": <attr>}`.
- **`Listing.entries`** is an array of `{"name", "attr"}`. **`RootList.roots`** is an array of `{"path", "writable"}`.
- **`Rename`** has the keys `from` and `to`.

### Large numbers

A `u64` is a plain JSON integer up to 18446744073709551615, and an `i64` goes down to -9223372036854775808. The files contain such values on purpose: `Started.start_us`, `Stderr.id`, `Stats.cold_miss_us` and `Put.writer`, and `mtime_ns` 1700000000123456789.

**A JavaScript parser loses precision above 2^53 (9007199254740992).** `JSON.parse` reads every number as an IEEE 754 double, so `18446744073709551615` becomes `18446744073709552000` and the vector then fails to match its hex. A reader in JavaScript MUST NOT read these files with `JSON.parse`. It MUST read each integer token as text or as a `BigInt` (a reviver that uses `context.source`, or a parser such as `json-bigint`). The same holds for any language that reads JSON numbers as doubles. The reference readers (Rust `serde_json`, Python `json`) keep 64-bit integers exact.

The numbers are not strings, so that a reader that handles them correctly needs no adapter, and so that the files stay readable.

## Positive vectors: `frame/` and `file/`

```json
{
  "frame": "Exit",
  "cases": [
    { "fields": { "id": 7, "status": { "Code": -1 } },
      "hex": "0e00000006070000000000000000ffffffff" }
  ]
}
```

| Key | Value |
|---|---|
| `frame` | The frame's name. For a file frame it is `"File"`. |
| `file` | Only when `frame` is `"File"`: the name of the file frame (`"Dir"`) |
| `cases` | A non-empty array. The order has no meaning. |
| `cases[].fields` | The fields of the frame, as above |
| `cases[].hex` | The whole frame as `bytes` hex: the `len` prefix, the tag, the file tag if any, and the body |

A codec passes a case if both hold:

1. Decoding `hex` gives a frame equal to `fields`.
2. Encoding `fields` gives `hex`, byte for byte.

Every positive vector is in canonical form: maps are in ascending key order, a `bool` is 0 or 1, and the unused values of `SetAttr` are 0. A frame whose value cannot survive a round trip has no positive vector. The `Some(0)` writer is one ([framing.md](framing.md), `writer`).

## Negative vectors: `negative/` and `generated/`

```json
{
  "name": "unknown_frame_tag",
  "outcome": "reject",
  "reason": "unknown_frame_tag",
  "why": "Frame tag 15 is not assigned.",
  "hex": "090000000f0000000000000000"
}
```

| Key | Value |
|---|---|
| `name` | The file name without `.json` |
| `why` | One sentence that says what the input does |
| `outcome` | `"reject"` or `"accept"` |
| `reason` | Only for `reject`: a category from the table below |
| `frame`, `file`, `fields` | Only for `accept`: the frame the receiver reads, as in a positive vector |
| `hex` | The input, as `bytes` hex |
| `segments` | Instead of `hex`, for input too large to commit. See "Generated vectors". |

**The input is a byte stream.** A test feeds all of it to a receiver and then reports the end of the stream. The stream is complete: no more bytes come.

**`reject`.** The receiver MUST report a stream error, while it reads the input or when it learns that the stream has ended. It MUST NOT return a frame for the input.

**`accept`.** The receiver MUST read exactly one frame equal to `fields`, and the stream MUST end cleanly after it. The test does not encode `fields` again, because the input is not in canonical form and the encoder is not required to give it back. These vectors are in `negative/` because a careless receiver rejects them. They are the odd input that [framing.md](framing.md) and [files.md](files.md) say a receiver MUST accept.

### Reject reasons

`reason` names the category of the one rule the input breaks. Each vector breaks one rule, so every conforming receiver finds the same fault. The check is on the category and never on the error text ([framing.md](framing.md), "Error text").

| `reason` | Rule broken |
|---|---|
| `end_of_stream_in_frame` | The stream ends inside the `len` prefix or inside the body |
| `length_out_of_range` | `len` is 0 or above 67108864 |
| `unknown_frame_tag` | The tag is not 1 to 14 |
| `unknown_file_tag` | The file tag is not 1 to 20 |
| `truncated_field` | A field, a count or a length runs past the end of the body |
| `trailing_bytes` | A byte remains after the last field |
| `not_utf8` | A `string` is not valid UTF-8 |
| `unknown_enum_code` | An enumeration code is not in its table |

### Generated vectors

The frame at the limit has a 64 MiB body, so its hex is 128 MiB of text. A file in `generated/` replaces `hex` with `segments`, an array that a reader joins in order:

| Segment | Bytes |
|---|---|
| `{"hex": "<bytes>"}` | The bytes in the string |
| `{"repeat": {"byte": "<2 hex digits>", "count": n}}` | The byte, `n` times |

In an `accept` vector, a `bytes` field of `fields` MAY be `{"repeat": {"byte": "00", "count": n}}` in place of a hex string, with the same meaning. A reader that builds the input holds about 64 MiB in memory and MAY stream it instead. There are two vectors:

| Vector | Input | Outcome |
|---|---|---|
| `frame_at_limit` | A `Stdout` frame with `len` 67108864 (the limit) | `accept` |
| `frame_over_limit` | A `Stdout` frame with `len` 67108865, with its whole body | `reject`, `length_out_of_range` |

The second shows that a receiver rejects at the `len` prefix. It has the body, and a receiver MUST NOT read it. The vector `negative/length_over_limit` is the same input without the body.

A generator rule for a new large case: put it in `generated/` and write the input as a short `hex` head and one `repeat`. Do not commit a hex string longer than 1 MiB.
