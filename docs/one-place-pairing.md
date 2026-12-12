# Pairing from one place

Status: built: `xcom pair --token`,
`xcom join`, `xcom pair --via-ssh [--install]` and `xcom trust list` with
how and when. The built flow and its threat model are in
`spec/security.md`, "Joining with a token". The install-script `--join`
below is not built.

Going to each machine to read or type a code is a chore. Today
`xcom pair --accept` must run on the worker, and a person must compare the
code on the worker's screen. That is awkward on a headless box.

## Recommendation

The default is a **join token made on the home**. `xcom pair --via-ssh HOST`
uses the same mechanism and delivers the token automatically when the home
can already ssh to the worker. Numeric comparison stays as the manual path,
for two machines that share no channel at all.

Pairing a worker then takes one of these:

- with ssh: one command on the home, `xcom pair --via-ssh HOST`;
- without ssh: one pasted command on the worker, typically in the same
  terminal session that installs xcom.

Nobody reads a code on the worker.

## How the join token works

1. On the home, `xcom pair --token [--for 10m]` prints one line:
   `printf '%s\n' <secret> | xcom join <home-address> <home-device-id> -`.
   The secret is 128 random bits and is valid for one use within the time
   limit. It goes in on stdin, so it is not in any argument list.
2. The user runs that line on the worker. It can be pasted, run over ssh by
   `--via-ssh`, or passed to the installer as
   `install.sh --join <home-address> <home-device-id> <secret>`.
3. The worker dials the home over TLS and pins the home's key to the
   device ID in the line. The home accepts an unknown key on this
   connection only if the worker proves it knows the secret. The proof is
   `HMAC(secret, both SPKIs || TLS exporter)`, so it cannot be relayed to
   another session.
4. Each side stores the other with its role. The token is spent and the
   home closes the listener.

The established systems do the same. kubeadm's
`join --discovery-token-ca-cert-hash`, Docker swarm's join tokens and
Tailscale auth keys all carry a secret plus the server's key hash through a
channel the operator already trusts. This list is from memory and was not
re-checked for this note.

## The candidates compared

| Flow | MITM protection | Cost | Verdict |
|---|---|---|---|
| (a) `--via-ssh HOST`, keys exchanged over an authenticated ssh channel | Yes, as strong as ssh's host-key check of the worker. With an unverified first connection (TOFU) it is only as strong as that first check | Needs sshd and a key on the worker. Many developers' second machine, a Mac with Remote Login off for example, has neither | **Default when ssh exists.** It is the join token delivered over ssh |
| (b) Window opened at install, code checked on the home only | **No.** Nobody compares on the worker side, so a LAN attacker can dial the open window first and become the worker's paired home. That pairing lets it run code on the worker. "Shut on first success" makes the user's own attempt fail visibly, but only after the attacker is already in | Lowest friction | Reject as specified. With the install printing a secret that the user types on the home, it becomes the join token reversed, and the person must still read the worker once |
| (c) QR or code shown on the home, typed nowhere | **No.** Without a second channel nothing authenticates either side. A QR code helps only if the worker scans it, and a headless box has no camera | Lowest friction | Reject |
| (d) Join token from the home, run once on the worker | Yes. The worker pins the home by the ID in the line, and the home pins the worker by the proof of the secret. A relayed or substituted connection fails the HMAC binding | One paste on the worker, or none with `--via-ssh`. The token must travel confidentially: anyone who reads it within its lifetime can pair once | **Default** |
| Numeric comparison (built today) | Yes, as long as both screens are compared | A person must see both screens | **Manual path** for two machines with no shared channel |

## What the token flow must guarantee

| Guarantee | How |
|---|---|
| The token works once | It is spent on first success |
| The token expires | 10 minutes by default |
| A wrong secret does not grant a retry | Three failed proofs close the listener |
| The home's acceptance is narrow | The home accepts the unknown key only on the connection that proves the secret |
| A pairing can be audited | `xcom trust list` shows how each entry was made (`token`, `ssh`, `code`) and when |

## Cost to build

| Change | Size |
|---|---|
| A one-use token listener on the home | Reuses the pairing window and TLS code. About one day |
| `xcom join` on the worker | About one day |
| `--via-ssh` | Runs `xcom join` on the worker over ssh. It optionally pushes the binary first, which xcom's ssh path can already do, checked by sha256 |
| Install-script `--join` | Small |
| Tests | MITM relay, a replayed proof, a spent token, an expired token, and the failure limit, each failing first |
