#!/usr/bin/env python3
"""Two-box proof that `--workers auto` finds a worker over a VPN, with no mDNS,
from a third machine that only drives ssh.

    bench/vpn_auto_proof.py WORKER_SSH HOME_SSH ADDR PORT XCOM_REL REPO_REL [DNS_NAME]

ADDR is the worker's VPN address as the home reaches it. XCOM_REL is a built
xcom under $HOME on both boxes; REPO_REL is this repository under $HOME on the
home. DNS_NAME, if given, is a name that resolves to the worker on the home
(a Tailscale MagicDNS name, for example).

With fresh XCOM_STATE_DIRs on both boxes:
  1. pairs by explicit address, with no mDNS on either side;
  2. checks that the home recorded the address: declared in the trust store
     and remembered in seen;
  3. starts `xcom serve --listen ADDR:PORT --no-mdns` on the worker, so no
     record of it exists anywhere;
  4. on the home, `xcom workers --json` must admit the worker at ADDR, and
     `M1_WORKER=auto bench/m1_loopback.sh` must place units on it;
  5. with DNS_NAME: declares only the name, empties seen, and repeats 4 at
     the name;
  6. stops the worker's serve and checks the port is closed.
Prints PASS or FAIL for each step; exits 1 if any fails.
"""
import json
import re
import sys
import time
from dataclasses import dataclass

from pair_proof import Remote, report, ssh
import pair_proof


@dataclass
class Boxes:
    """The two boxes, their fresh state, and the paths on them."""
    worker: str
    home: str
    xcom: str
    repo: str
    worker_env: str
    home_env: str

    def on_home(self, args, timeout=900):
        return ssh(self.home, f"{self.home_env} {self.xcom} {args}", timeout=timeout)


def m1_auto(boxes, worker_name):
    code, out, err = ssh(boxes.home, f"cd {boxes.repo} && {boxes.home_env} M1_WORKER=auto "
                                     f"nice -n 10 bench/m1_loopback.sh", timeout=1800)
    print(out.rstrip(), flush=True)
    if code != 0:
        print(err.rstrip()[-2000:], flush=True)
    work = re.search(r"== work directory (\S+)", out)
    if not work:
        return code, 0
    _, log, _ = ssh(boxes.home, f"cat {work.group(1)}/ws.jsonl")
    lines = [json.loads(l) for l in log.splitlines() if l.strip()]
    placed = sum(1 for l in lines if l.get("placement") == "remote"
                 and l.get("worker") == worker_name and not l.get("rerun"))
    return code, placed


def pair(boxes, at):
    window = Remote(boxes.worker, f"{boxes.worker_env} {boxes.xcom} pair --accept --role worker "
                                  f"--listen {at} --no-mdns --window 90 --json")
    try:
        window.event("waiting")
        dialer = Remote(boxes.home, f"{boxes.home_env} {boxes.xcom} pair {at} --json")
        on_worker, on_home = window.event("code"), dialer.event("code")
        same = on_worker["code"] == on_home["code"]
        report(same, "paired by explicit address, codes equal", f"{on_worker['code']} / {on_home['code']}")
        answer = "y" if same else "n"
        window.answer(answer)
        dialer.answer(answer)
        paired = dialer.event("paired")
        report((window.finish(), dialer.finish()) == (0, 0), "both pair commands exit 0")
        return paired["name"]
    finally:
        if window.proc.poll() is None:
            window.proc.kill()


def prove_auto(boxes, found):
    """`found` is (worker name, the address it must be admitted at, the source)."""
    name, expected, source = found
    _, out, err = boxes.on_home("workers --json", timeout=60)
    try:
        listed = json.loads(out)["workers"]
    except (ValueError, KeyError):
        listed = [{"state": "no output", "reason": err.strip()}]
    row = next((w for w in listed if w.get("name") == name), listed[0] if listed else {})
    report(row.get("state") == "admitted" and row.get("address") == expected,
           f"auto admits {name} at its {source}", f"{row.get('state')} at {row.get('address')}: {row.get('reason')}")
    code, placed = m1_auto(boxes, name)
    report(code == 0 and placed >= 1, f"M1 with --workers auto placed units on {name} via its {source}",
           f"exit {code}, {placed} processes finished remotely")


def check_recorded(boxes, name, at, seen_path):
    _, out, _ = boxes.on_home("trust list --json")
    declared = [d["addresses"] for d in json.loads(out)["devices"] if d["name"] == name]
    report(declared == [[at]], "the home declared the pairing address", str(declared))
    _, seen, _ = ssh(boxes.home, f"cat {seen_path}")
    report(at.rsplit(":", 1)[0] in seen, "the home remembered the pairing address", seen.strip())
    _, table, _ = boxes.on_home("trust list")
    print(f"-- trust list on the home:\n{table.rstrip()}", flush=True)


def main():
    if len(sys.argv) < 7:
        print(__doc__)
        return 2
    worker, home, addr, port, xcom_rel, repo_rel = sys.argv[1:7]
    dns_name = sys.argv[7] if len(sys.argv) > 7 else None
    at = f"{addr}:{port}"
    base = f"$HOME/xcom-bench/vpn/{time.strftime('%Y%m%d-%H%M%S')}"
    for box, state in ((worker, f"{base}/state-worker"), (home, f"{base}/state-home")):
        ssh(box, f"mkdir -p {state} && chmod 700 {state}")
    env = lambda who: f"XCOM_STATE_DIR={base}/state-{who} XCOM_WORKER_SOURCE="
    boxes = Boxes(worker, home, f"$HOME/{xcom_rel}", f"$HOME/{repo_rel}", env("worker"), env("home"))

    name = pair(boxes, at)
    check_recorded(boxes, name, at, f"{base}/state-home/seen")
    pid_file = f"{base}/serve.pid"
    ssh(worker, f"{boxes.worker_env} nohup {boxes.xcom} serve --listen {at} --no-mdns "
                f">{base}/serve.out 2>{base}/serve.err </dev/null & echo $! >{pid_file}")
    time.sleep(1.5)
    try:
        prove_auto(boxes, (name, addr, "remembered and declared address"))
        if dns_name:
            boxes.on_home(f"trust set {name} --address {dns_name}:{port} && : >{base}/state-home/seen")
            _, out, _ = boxes.on_home("trust list --json")
            report(f"{dns_name}:{port}" in out, "only the name is declared, and seen is emptied")
            prove_auto(boxes, (name, dns_name, "declared name"))
    finally:
        ssh(worker, f"kill $(cat {pid_file}) 2>/dev/null; sleep 0.5")
        _, out, _ = ssh(worker, f"ss -ltnH 'sport = :{port}' | wc -l")
        report(out.strip() == "0", "the worker's serve is stopped", f"{out.strip()} listeners on {port}")
    return 1 if pair_proof.failed else 0


if __name__ == "__main__":
    sys.exit(main())
