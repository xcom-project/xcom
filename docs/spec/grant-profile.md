# The grant profile

A broker that hands out workers for one run, such as a scheduler in front of a pool of machines, can use xcom with no change to xcom. It starts `xcom serve` workers for the run, tells the home which devices they are, and stops them at the end. The grant profile checks that such a broker does this safely: only the granted home gets in, a grant ends when it is revoked or when its holder stops renewing it, and a run survives the end of its grant. It is a conformance profile like the codec vectors and the broker scenarios, and it needs Linux, `bwrap` and FUSE.

The profile tests an issuer, the broker's side, through a small JSON contract. It tests the real `xcom` as the home. Files are in `conformance/grant/` and `conformance/scenarios/grant/`.

## The issuer contract

The runner starts the issuer once for each call. It writes one JSON object to the issuer's stdin and reads one JSON object from its stdout. This is how exec adapters and CNI plugins work. A non-zero exit, an answer that is not one JSON object, or no answer in 60 s is an issuer failure and fails the scenario. An error the issuer reports as the contract says (below) is an answer, with exit 0.

Every request has `xcom_grant` (2) and `op`. An issuer that does not know the number answers `refused`. "Contract versions" says what 1 was and why an issuer of 2 still answers it.

| Op | Request keys | Reply |
|---|---|---|
| `issue` | `request_id`, `home_device_id`, `cores`, `ttl_s` | `grant_id`, `state`, `expires_at`, `workers`; or an error |
| `revoke` | `grant_id` | `state`: `stopping`, `stopped` or `stop_unknown`; or an error |
| `status` | `grant_id` | `state`; or an error |
| `renew` | `grant_id` | `state` and, while `granted`, `expires_at`; or an error |

An error is `{"error": {"code": CODE, "message": TEXT}}`. The codes are `conflict` (`request_id` reused with other values), `refused` (the issuer will not grant this request), and `not_found` (no such `grant_id`).

**Issue.** `home_device_id` is the text form of a device ID that `xcom id` prints. `cores` is the remote cores wanted and `ttl_s` is the lease of the grant in seconds: the grant lapses `ttl_s` after it was issued or last renewed ("Renew"). The profile asks for `ttl_s` from 60 to 3600; an issuer may refuse a value outside what it supports. `expires_at` is RFC 3339 UTC with a `Z`: the instant the grant lapses if it is not renewed. Each entry of `workers` is a worker-source candidate (`docs/spec/README.md`, "TLS transport") with a core count:

| Key | Type | Meaning |
|---|---|---|
| `name` | string | The worker's name. |
| `addresses` | array of strings | Where it listens. |
| `tls_port` | integer | The port of its `xcom serve`. |
| `device_id` | string | Its device ID. The home pins it. |
| `arch` | string | `uname -m` form. |
| `cores` | integer | Cores granted on this worker. |

`{"workers": reply.workers, "pending": false}` is a valid source document for `xcom run --source`: xcom ignores `cores` and any other field it does not know (`docs/spec/README.md`, "Worker source"). A worker source backed by an issuer may answer `{"workers": [], "pending": true}` first while a grant is placing and `{"workers": reply.workers, "pending": false}` once it is ready. `pending` is required on every worker-source answer because it carries the transition logic: if it could be left out, a forgotten field would quietly degrade to running at home and never checking again, so xcom refuses an answer without `pending` with an error that names the field and says how to fix it. An issuer MUST NOT send a key that this section does not name, and MUST NOT send private key material in any reply. Another key needs a new `xcom_grant` number.

**One request, one grant.** The same `request_id` with the same `home_device_id`, `cores` and `ttl_s` returns the same `grant_id`, with the state it has now, and starts nothing. The same `request_id` with any other value is `conflict`.

**States.**

| State | Means |
|---|---|
| `granted` | At least one worker is ready. `issue` answers this in the profile. |
| `unplaced` | No worker became ready. Terminal. |
| `stopping` | The issuer has asked for the workers to stop and has not seen them stop. |
| `stopped` | Every worker is gone. Terminal. |
| `stop_unknown` | The issuer could not confirm the stop. It tries again; the state becomes `stopped` when it can. |

`revoke` answers `stopping`, `stopped` or `stop_unknown`, and a second `revoke` ends the same way as the first: it is safe to repeat. `status` shows `stopped` within 15 s of a revoke, and within 15 s of `expires_at` when the grant lapses. A worker admits one home, the one the grant names, and no other device.

**Renew.** A grant is a lease that its holder, the home's side, keeps alive. The holder sends `renew` every `ttl_s`/3 from the issue, and stops when its run ends. While the grant is `granted`, `renew` answers `{"state": "granted", "expires_at": T}`, where T is `ttl_s` after the renew or earlier (below), and never earlier than the `expires_at` of an earlier answer for this grant. A grant that nobody renews lapses at its last `expires_at`: the issuer stops its workers, and `status` shows `stopped` within 15 s of that instant. A holder that dies or loses the network therefore holds workers for at most `ttl_s` + 15 s, whatever the run's length. `ttl_s`/3 leaves time for two lost renewals before the lapse.

| `renew` answers | The holder |
|---|---|
| `granted` and `expires_at` | Renews again at `ttl_s`/3 after this renew. It does not place work that can end after `expires_at`, which matters only at an issuer's own limit. |
| `state` other than `granted` (`stopping`, `stopped`, `stop_unknown`) | Stops renewing. The grant has ended and does not come back; the home reruns lost work, as after a revoke. |
| `not_found` | Stops renewing and treats the workers as gone. The issuer does not know the grant, or will not say so to this holder. |
| An issuer failure (no answer, a non-zero exit) | Tries again at the next `ttl_s`/3. Two failures in a row still leave one try before `expires_at`. |

A repeated `renew` is safe: it moves `expires_at` to `ttl_s` after the latest one and changes nothing else. A `renew` never starts a worker and never brings back a grant that has ended. An issuer MAY keep a limit of its own on a grant's whole life; at that limit `renew` answers the same `expires_at` again, and the grant lapses there. Each `renew` costs the issuer one call, so a lease of `ttl_s` costs 3 calls per `ttl_s`.

**Contract versions.** 2 adds `renew` and makes `ttl_s` a lease that a renewal extends. In 1, `ttl_s` was the hard end of the grant and there was no `renew`. A holder of 1 never renews, so its grant lapses at the `expires_at` of its issue, `ttl_s` after the issue: the end that 1 promised. An issuer of 2 therefore MUST also accept `xcom_grant` 1 and answer it with the rules of 2; such a holder only never sends `renew`. The runner sends 2.

**Environment.** The runner sets `XCOM_GRANT_STATE_DIR`, an empty directory that belongs to the scenario, and `XCOM_GRANT_XCOM`, the xcom under test. An issuer may use them or not.

## A scenario

One UTF-8 JSON object in `conformance/scenarios/grant/NAME.json`. A reader MUST ignore keys it does not know; the runner refuses a file with a key it does not know, so a misspelling is not silent.

| Key | Value |
|---|---|
| `name` | The file name without `.json`. |
| `why` | What goes wrong if an issuer fails the scenario. |
| `grant` | `cores` and `ttl_s` of every `issue`, unless the step says otherwise. |
| `steps` | The steps, in order. |
| `outcome` | What the issuer MUST have done once the steps are played. |

The runner keeps each home identity in its own `XCOM_STATE_DIR`: `home`, `other_home` and `stranger`. Each trusts the worker devices of the grants it is told about, as a worker, so that only the worker's own policy decides whether a connection is accepted.

| Step | Keys | The runner |
|---|---|---|
| `issue` | `issue` (the grant's name), `home` (an identity), `cores`, `ttl_s` | Sends `issue`. A second `issue` of the same name sends the same `request_id`; `cores` or `ttl_s` in it changes the body. |
| `connect` | `connect` (an identity), `to` (a grant name, default the first), `worker`, `until_refused_s` | Opens a TLS session as that identity with `xcom doctor tls:ADDR:PORT --json`. The result is `accepted`, `access_denied` (the worker's alert, shown by xcom as "refused this machine"), `unreachable` or an error. With `until_refused_s` it tries again every 0.5 s until the result is not `accepted` or the time is over. |
| `run` | `run` (units), `on`, `parallel`, `unit_s`, `background` (a name) | Runs `xcom run --source` with `--place remote --fallback-home` (a worker refused before the start must not stop the run) and the unit program `conformance/grant/unit.sh` named with `--program`. `unit_s` is the seconds a unit waits (default 2). `background` returns at once. |
| `await` | `await` (a background name) | Waits for that run. |
| `edit_source` | `edit_source` (`worker`, `device_id` as an identity name), `on` | Replaces a worker's `device_id` in the source of later runs with that identity's ID. |
| `revoke` | `revoke` (a grant name) | Sends `revoke`, then `status` every 0.5 s until `stopped` or 15 s. |
| `status` | `status` (a grant name) | Sends `status`. |
| `wait_s` | `wait_s` | Waits. |
| `wait_placed` | `wait_placed` (a background name), `timeout_s` (default 120) | Waits until the events file of that run (`--events`, `events.md`) holds a `process_started` event with `placement` `remote`: a process runs on a worker. It fails the scenario if the run ends first, or if nothing is placed in `timeout_s`, with "nothing was placed within N s". |
| `stop_renewing` | `stop_renewing` (a grant name) | Stops renewing that grant, as a holder that died would. |
| `await_lapse` | `await_lapse` (a grant name) | Sends `status` every 0.5 s until `stopped`, or until 17 s after the last `expires_at` the issuer answered for the grant (15 s, and 2 s for clocks and whole seconds). Its result is the last state, and the seconds from that `expires_at` to the sending of the first `status` that answered `stopped`. |

The runner is the holder of every grant it issues. From each `issue` that grants, it sends `renew` every `ttl_s`/3, until a `stop_renewing` or a `revoke` of that grant, or the end of the scenario. Each answer MUST be `granted`, with an `expires_at` no earlier than `ttl_s` - 2 s after the runner sent the `renew` and no later than `ttl_s` + 2 s after the runner got its answer (2 s for clocks and whole seconds); anything else fails the scenario, with the answer. A profile scenario is short enough that no reasonable limit of an issuer's own is reached.

After the steps, and on every failure, the runner sends `revoke` for each grant it issued.

Use `wait_s` only for a time the issuer sets, such as an expiry. A step that needs the run to have reached a state waits for the state: a home under load places its first process late, and a fixed 3 s wait revoked before anything was placed.

A run is the command `seq 0 N-1 | xargs -P P ... unit.sh INDEX SECONDS`, where each unit prints one line that depends on its index only. Its **digest** is the SHA-256 of the sorted output lines. A **home-only run** is the same command with no xcom. The runner reads the run log (`run-log.md`) of the placed run and requires `v` to be 1 on every line.

`outcome` holds a list for each kind of step that gives a result, in step order.

| Key | Item |
|---|---|
| `issues` | `{"ok": true}` with `same_grant_as` or `distinct_grant_from` (an index into `issues`), or `{"error": CODE}`. A grant must have the keys of "Issue" and state `granted`. |
| `connects` | `accepted`, `access_denied`, or `refused` (`access_denied` or `unreachable`). |
| `runs` | `exit`; `digest: "home_only"`; `remote_min`, `remote_max`, `rerun_min`, `placed_min`; `rerun_reasons: "link_loss"`; `ended_by`, the word for what ends the grant in the failure of `placed_min` ("nothing was placed before the revoke"). A process counts as remote when its line has `placement` `remote` and `rerun` false. It counts as placed when its line has `placement` `remote`, rerun or not: xcom writes one line for a process that was lost with its worker and ran again at home, with `placement` `remote` and `rerun` true. A rerun reason is a link loss when it is `agent_exit`, `heartbeat_timeout`, `decode_error`, `ssh_dead` or `link_dead`. |
| `revokes` | `final` (the state after the settle time) and `same_final_as` (an index). |
| `lapses` | `final`: the state `await_lapse` ended with. `stopped` passes only if the `status` that answered it was sent within 15 s + 2 s of `expires_at`, and no more than 2 s before it. |
| `replies` | `contract_only`: every reply of the scenario has only the keys of the contract, and no string in it holds a PKCS#8 private key as text, hex or base64. |

## The scenarios

| Scenario | An issuer passes if |
|---|---|
| `its_home_is_admitted` | The granted home is accepted. |
| `a_stranger_is_refused` | A device the worker never paired gets `access_denied`. |
| `another_grants_home_is_refused` | The home of grant B is refused by the workers of grant A, and the other way. |
| `a_worker_that_is_not_the_granted_device_is_refused` | With one worker's `device_id` replaced in the source, the run uses no worker, runs at home and exits 0. |
| `placed_output_equals_home_output` | The run exits 0, its digest equals a home-only run's, and at least one unit ran remote. |
| `revoke_mid_run_reruns_at_home` | A revoke as soon as the run has a process on a worker (`wait_placed`), in a run of 8 s units: the run exits 0 with the same digest, at least one unit was placed before the revoke (`placed_min`; if none was, the failure says "nothing was placed before the revoke" and not "0 rerun processes"), at least one process reran for a link loss, and a new connection is refused within 15 s. |
| `expiry_mid_run_reruns_at_home` | A grant of 60 s that its holder never renews, and a run of about 90 s (45 units of 2 s, one at a time): the same as the revoke, with no revoke. |
| `a_grant_lapses_when_renewals_stop` | A grant of 60 s, renewed: its home is still accepted 80 s in, past the first `expires_at`. After the holder stops renewing, `status` shows `stopped` within 15 s of the last `expires_at`, and the home is refused. |
| `revoke_twice_gives_one_end` | Both revokes end `stopped`, with no error. |
| `issue_twice_gives_one_grant` | The same request gives the same `grant_id`; the same `request_id` with other `cores` is `conflict`. |
| `a_grant_carries_no_private_key` | Every key of every reply is in the contract, and no value decodes as PKCS#8. |

## Run it

```
python3 -I conformance/grant/run_profile.py \
    --issuer "python3 -I conformance/grant/local_issuer.py" \
    --xcom target/x86_64-unknown-linux-musl/release/xcom \
    conformance/scenarios/grant
```

It prints one `PASS` or `FAIL` line for each scenario and ends with `N cases: P passed, F failed`. It exits 0 only when every case passed. Before the scenarios it sends `status` of a `grant_id` no issuer has: an issuer that answers `refused` does not speak `xcom_grant` 2, and the runner says so and exits 2 with no case run. `--only NAME` (repeatable) runs some scenarios; `--validate` checks the scenario files and runs nothing. `another_grants_home_is_refused` holds two grants at once, so it needs an issuer with room for two: a broker that can place only one grant on the boxes open to it answers the second `unplaced`, and the case fails.

The reference issuer, `local_issuer.py`, is a broker with no scheduler: for each grant it starts `xcom serve` on a loopback port, with a state directory of its own that trusts the home and nobody else. Each call is a process of its own, so `issue` also starts a watchdog, the same program with `--watch`, that stops the workers at the lapse and ends once they are gone. Its own limit on a grant's life is 3600 s, under `timeout`. It shows that the profile can be met with xcom's public surface and `XCOM_STATE_DIR` alone.

`check_broken_issuer.py` runs the profile against `broken_issuer.py`, an issuer whose workers also admit the runner's other identities. It passes only if that issuer fails `a_stranger_is_refused` and `another_grants_home_is_refused` and passes `its_home_is_admitted`.

## What the profile does not test

- Placement among boxes, and the number of workers: a broker's own tests cover them.
- That `cores` is enforced as CPU: the profile counts no CPU.
- A grant that outlives its home past its lapse: the runner always revokes at the end. `a_grant_lapses_when_renewals_stop` covers a holder that stops renewing, which is how a dead home looks to the issuer.
- An issuer's own limit on a grant's life: no scenario lasts long enough to reach one.
- The `request_id` of a caller other than the runner: whose request it is, is the broker's business.
