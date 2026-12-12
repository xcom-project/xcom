# Versioning

## What exists today (protocol 5)

The protocol has one version number. It is `PROTOCOL_VERSION`, a `u32` with the value 5 (`crates/xcom-proto/src/frame.rs::PROTOCOL_VERSION`).

| Fact | Detail | Source |
|---|---|---|
| Where the version is sent | The `version` field of `Hello`, the first frame the agent sends. | `src/agent.rs::serve_stdio_with` |
| Who checks it | Only the broker. It requires equality. | `src/broker/workers.rs::check_hello` |
| What the agent does | Nothing. Home sends no `Hello`, so the agent has nothing to compare. | `src/agent.rs::serve_frames` |
| Version on the stub socket | None. The stub and the broker are the same executable. The broker sets `RUSTC_WRAPPER` to its own path. | `src/broker/mod.rs::Session::command_env` |
| What the broker does on a mismatch | It refuses the worker, prints `speaks protocol X, home speaks Y`, ends the agent and, for a worker from a worker source, voids its cached admission. | `src/broker/workers.rs::void_admission`, `src/broker/workers.rs::check_hello` |
| Unknown tag | A stream error. The receiver cannot go on. | `crates/xcom-proto/src/frame.rs::decode_body`, `src/broker/core.rs::Broker::route_worker_frames`, `src/broker/core.rs::Broker::watch_home_capacity` |
| Extra bytes after the last field | A stream error. | `crates/xcom-proto/src/frame.rs::decode` |

Two facts decide how change works today.

1. A decoder rejects a frame that carries extra bytes. So a new field at the end of a frame breaks every old peer.
2. A decoder rejects a tag it does not know. So a new frame breaks every old peer that receives it.

Every change to a layout or to the set of frames therefore needs a new `PROTOCOL_VERSION`. A peer of another version cannot join. The code does not hold the history of versions 1 to 4, and this spec does not describe them.

**Rule for protocol 5.** A conforming peer MUST send `version` 5 in `Hello`. A broker MUST refuse a `Hello` with another version before it uses any other field of the frame. The frame can fail to decode first if the other version changed its layout. In that case the broker reports a stream error instead of a version error (`src/broker/workers.rs::check_hello`).

---

## PROPOSED for v6: version range, refusal and extension

Nothing in this part is implemented. It is a design for the next version.

### Goals

- A peer can say which versions it speaks, and two peers pick the highest version they share.
- A peer that gets a frame it does not know refuses it in a defined way.
- A new frame can be added without a new version, and without breaking a peer that does not know it.

### 1 Hello carries a range

`Hello` keeps tag 1. The first three fields keep their position and type. Two fields are added at the end.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `version` | `u32` | The highest version the sender speaks. For v5 it is the one version. |
| 2 | `fingerprints` | `map<string,string>` | Unchanged. |
| 3 | `threads` | `u32` | Unchanged. |
| 4 | `min_version` | `u32` | NEW. The lowest version the sender speaks. |
| 5 | `features` | `list<string>` | NEW. Names of optional behaviors the sender supports. |

`Hello` is the one frame that a receiver reads at both lengths. A v6 receiver MUST accept a `Hello` that ends after `threads`. It then reads `min_version` as equal to `version` and `features` as empty. Every other frame keeps the rule of trailing bytes ([framing.md](framing.md)).

### 2 Home answers with Accept

The broker sends a new frame `Accept` (tag 15, broker to agent) directly after it accepts the `Hello`. No other frame comes first.

| Order | Field | Type | Meaning |
|---|---|---|---|
| 1 | `version` | `u32` | The version both peers will use. |
| 2 | `features` | `list<string>` | The features both peers support. |

The broker picks the highest `v` such that `max(min_version of both) <= v <= min(version of both)`. The features are the names in both lists. If no `v` exists, the broker sends `Error` with `id` 0 and the text `no common version: agent MIN..MAX, home MIN..MAX`, closes the stream and leaves the worker out. An agent MUST check that `Accept.version` is in its own range. If it is not, the agent ends.

Rule: the broker MUST NOT send `Accept` to an agent whose `Hello` has no `min_version`. A v5 agent treats tag 15 as an unknown tag and shuts down (`src/agent.rs::serve_frames`). The broker then speaks v5 if 5 is in its own range.

### 3 Tag classes and refusal

Tags split into two classes in both tag spaces (the frame tags and the file frame tags).

| Class | Tags | Meaning |
|---|---|---|
| Core | 1 to 127 | The receiver must understand the frame. |
| Skippable | 128 to 255 | The receiver can ignore the frame with no harm. |

Rules for a receiver:

1. A receiver MUST refuse a frame with an unknown core tag. It sends `Error` with `id` 0 and the text `unknown frame tag N`, then closes the stream. It MAY skip the send if the stream is already broken.
2. A receiver MUST skip a frame with an unknown skippable tag. It reads `len` bytes, does not read the fields, and does not act on them. This is safe because `len` gives the end of the frame, also for a file frame inside frame tag 11.
3. The text of the refusal is for people. A program does not parse it.

`Error` with `id` 0 is harmless to a v5 broker: no process has `id` 0, because ids start at 1 (`src/broker/core.rs::Broker::wait_for_log`, `src/broker/core.rs::Broker::forward`, `src/broker/core.rs::Broker::clean_up_before_rerun`).

### 4 Adding a frame without breaking an old peer

1. Choose the next unused tag in the right class. Never reuse or renumber a tag.
2. Choose a feature name, for example `stdin`. Add it to the frame's entry in [frames.md](frames.md) and to the list of known features.
3. Advertise the feature in `Hello.features`.
4. Send the new frame only to a peer whose features, in `Accept`, include the name. A peer that does not know the feature never receives the frame.
5. Pick the class. Use core if ignoring the frame would give wrong results. Use skippable if ignoring it is safe. A skippable frame is still gated by its feature, so that no bytes are wasted.
6. Never change the fields of an existing frame, and never add a field at its end. To change a layout, add a new frame with a new tag. Keep the old frame until `min_version` rises above the version that needs it.
7. Add a test vector for the new frame to the conformance suite.

Example, a skippable frame (hypothetical). A frame `Note` has tag 128 and one `string` field. It carries a diagnostic text from the broker to the agent. Its feature is `note`. A v6 agent that lists `note` can show it. A v6 agent without `note` never gets it. If a broker sends it by mistake, the agent skips it.

Example, a core frame (hypothetical). A frame `StdinData` has tag 16. A process cannot run correctly without its stdin, so the frame is core. Its feature is `stdin`. A broker sends it only if `Accept.features` lists `stdin`. It sends it for a process only when the worker supports the feature, so the broker can choose to run the process at home otherwise.

### 5 When the version number changes

Raise `version` when behavior changes in a way that features cannot express. Examples: a changed layout of an existing frame, or a new rule in the state machines that an old peer would break. Raise `min_version` only when a release stops supporting an old version.

### Cost

- A v5 broker cannot read a v6 `Hello`. It reports `trailing bytes after frame`, then leaves the worker out (`crates/xcom-proto/src/frame.rs::decode`, `src/broker/workers.rs::check_hello`). A v6 agent against a v5 home needs an operator setting that makes it send a v5 `Hello`.
- A v5 agent works with a v6 broker only at version 5, because the agent speaks first and cannot learn the broker's range.
- Each new frame needs its feature name and a test vector. This is the price of a defined way to add frames.
- The stub socket is not covered. See issue 5 in [OPEN-ISSUES.md](OPEN-ISSUES.md).
