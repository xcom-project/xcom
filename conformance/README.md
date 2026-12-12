# xcom conformance suite

This suite checks that an implementation of the xcom wire codec (protocol version 5) agrees with the golden vectors in `crates/xcom-proto/vectors/`. The first implementation is `py/xcom_wire.py`. A person wrote it from `docs/spec/*.md` and the vector files only, with no access to the Rust source. It shows that the spec alone is enough to build a compatible codec. The negative and generated vector runner in `py/check_vectors.py` was added later by someone who had the Rust source. The codec itself was not changed for it.

## What it checks

| Check | Command | Result |
|---|---|---|
| Vectors | `python3 -I conformance/py/check_vectors.py crates/xcom-proto/vectors` | For each case in `frame/` and `file/`: decode the hex and compare with the fields. Encode the fields and compare with the hex. For each case in `negative/` and `generated/`: feed the input and check that the receiver rejects it, or accepts it as the file says. Then run the negative tests. |
| Spec examples | `python3 -I conformance/py/check_spec_examples.py docs/spec` | Decodes every hex block and every primitive example in the spec. Compares each with the values in the prose beside it. |
| Citations | `python3 -I conformance/py/check_citations.py .` | For each source citation in the documents (a file and an item, or a file and a line range): the file exists, the item is defined in it, and a line range lies inside it. Ends with `N citations: P ok, F bad`. |
| Scenario inputs | `python3 -I conformance/py/check_scenarios.py conformance/scenarios/broker` | For each frame step of each broker scenario: decode the hex and compare with the fields, then encode the fields and compare with the hex. Ends with `N steps: P passed, F failed`. |

The broker scenarios in `scenarios/broker/` check behaviour, not the codec: a worker that forges frames, and what a broker MUST do about it. [docs/spec/scenarios.md](../docs/spec/scenarios.md) defines the format. The Python check covers only their inputs. The reference broker runs them with `cargo nextest run -E 'test(/broker::scenario::/)'`, and another broker needs a harness of its own.

The first two commands print one `PASS` or `FAIL` line for each case and a summary line. They exit 0 only if every case passes. `check_vectors.py` ends with `N cases: P passed, F failed`. On a failed encode it gives the first differing byte offset.

The negative tests (`py/negative_tests.py`) cover the receiver rules that the spec states as MUST:

- The stream ends cleanly only at a frame boundary.
- `len` of 0 or above 64 MiB is a stream error. The receiver rejects it before it waits for the body.
- An unknown frame tag or file frame tag is a stream error.
- A field past the end of the body, trailing bytes, a `string` that is not UTF-8 and an unknown enumeration code are stream errors.
- A non-zero `bool` is true.
- A receiver gives the same result for any split of the bytes.
- No read is allowed after a stream error.
- A sender does not write a frame above the limit.

## The grant profile

The grant profile checks a broker that hands out `xcom serve` workers for one run (an issuer), with the real `xcom` as the home. It is defined in [docs/spec/grant-profile.md](../docs/spec/grant-profile.md). The runner, the reference issuer and a deliberately broken one are in `grant/`; the 11 scenarios are in `scenarios/grant/`. It needs Linux, `bwrap` and FUSE.

| Check | Command | Result |
|---|---|---|
| The profile | `python3 -I conformance/grant/run_profile.py --issuer "python3 -I conformance/grant/local_issuer.py" --xcom PATH conformance/scenarios/grant` | One `PASS` or `FAIL` line for each scenario, then `N cases: P passed, F failed`. About 5 minutes: the expiry scenario waits out a 60 s grant, and the lapse scenario renews one for 80 s and then waits out its lease. |
| A broken issuer fails it | `python3 -I conformance/grant/check_broken_issuer.py --xcom PATH` | Exits 0 when the broken issuer fails exactly `a_stranger_is_refused` and `another_grants_home_is_refused`. |
| Scenario files | `python3 -I conformance/grant/run_profile.py --validate` | Needs no xcom and no Linux. |
| The run checks | `python3 -I conformance/grant/run_profile_test.py` | Needs no xcom and no Linux. |

## Vector file format

The format is part of the spec: [docs/spec/vectors.md](../docs/spec/vectors.md). It defines the JSON for every field type, the nested `Attr` and `Stats`, `null` for a missing writer or mode, and the negative and generated vectors. It also warns that a JavaScript parser loses precision above 2^53, so an implementation in JavaScript has to read the 64-bit integers as text or as `BigInt`.

## Plug in another implementation

Another implementation reads the same files. It needs two parts: a codec, and an adapter that turns the JSON fields of the vector format into its own values. In `py/check_vectors.py` the adapter is `frame_from_vector`. For each positive case an implementation passes if both of these hold:

1. `decode(hex)` equals the adapted fields.
2. `encode(adapted fields)` equals `hex` byte for byte.

An implementation in another language can print the same `PASS`/`FAIL` lines and the same summary line, so one runner can compare them. To add a case, add it to `crates/xcom-proto/tests/support/cases.rs` (positive) or `negative.rs` (negative and generated) and regenerate the files. Every implementation then checks it.
