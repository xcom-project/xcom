#!/usr/bin/env python3
"""Two-box proof of pairing by code over an explicit address, from a third
machine that only drives ssh.

    bench/pair_proof.py WORKER_SSH HOME_SSH ADDR PORT [XCOM_REL]

WORKER_SSH and HOME_SSH are ssh names of the two boxes. ADDR is the worker's
address as the home reaches it (a tailnet address when the LAN passes no
multicast). Both boxes hold a built xcom at ~/XCOM_REL (default
xcom-dev/xcom-checkout/target/x86_64-unknown-linux-musl/release/xcom) and the
repository at ~/xcom-dev/xcom-checkout.

It uses fresh state directories, so neither box has met the other:
  1. `xcom pair --accept --role worker --listen ADDR:PORT --json` on the
     worker and `xcom pair ADDR:PORT --json` on the home;
  2. compares the two codes (this script stands in for the two people) and
     answers y on both only if they are equal;
  3. starts `xcom serve` on the worker with the new pairing;
  4. runs `M1_WORKER=tls:ADDR:PORT bench/m1_loopback.sh` on the home;
  5. stops the worker's serve and every pairing process.
Prints PASS or FAIL for each step; exits 1 if any fails.
"""
import json
import subprocess
import sys
import threading
import queue
import time

DEFAULT_XCOM = "xcom-dev/xcom-checkout/target/x86_64-unknown-linux-musl/release/xcom"
failed = False


def report(ok, name, detail=""):
    global failed
    failed = failed or not ok
    print(("PASS " if ok else "FAIL ") + name + (f" ({detail})" if detail else ""), flush=True)


class Remote:
    """One ssh command whose stdout lines are JSON events."""

    def __init__(self, box, command):
        self.box = box
        self.proc = subprocess.Popen(
            ["ssh", "-o", "BatchMode=yes", box, command],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        self.lines = queue.Queue()
        threading.Thread(target=self._pump, daemon=True).start()

    def _pump(self):
        for line in self.proc.stdout:
            self.lines.put(line)
        self.lines.put(None)

    def event(self, kind, timeout=30):
        end = time.time() + timeout
        while time.time() < end:
            try:
                line = self.lines.get(timeout=max(0.1, end - time.time()))
            except queue.Empty:
                break
            if line is None:
                break
            try:
                value = json.loads(line)
            except ValueError:
                continue
            if value.get("event") == kind:
                return value
        raise RuntimeError(f"{self.box}: no '{kind}' event; stderr: {self.stderr()}")

    def answer(self, text):
        self.proc.stdin.write(text + "\n")
        self.proc.stdin.flush()

    def stderr(self):
        try:
            self.proc.wait(timeout=1)
            return self.proc.stderr.read()
        except subprocess.TimeoutExpired:
            return "(still running)"

    def finish(self, timeout=30):
        self.proc.stdin.close()
        return self.proc.wait(timeout=timeout)


def ssh(box, command, timeout=900):
    done = subprocess.run(["ssh", "-o", "BatchMode=yes", box, command], capture_output=True,
                          text=True, timeout=timeout)
    return done.returncode, done.stdout, done.stderr


def main():
    if len(sys.argv) < 5:
        print(__doc__)
        return 2
    worker, home, addr, port = sys.argv[1:5]
    xcom_rel = sys.argv[5] if len(sys.argv) > 5 else DEFAULT_XCOM
    xcom = f"$HOME/{xcom_rel}"
    run = time.strftime("%Y%m%d-%H%M%S")
    base = f"$HOME/xcom-bench/pair/{run}"
    states = {worker: f"{base}/state-worker", home: f"{base}/state-home"}
    for box, state in states.items():
        code, _, err = ssh(box, f"mkdir -p {state} && chmod 700 {state}")
        if code != 0:
            report(False, f"state directory on {box}", err.strip())
            return 1
    env = lambda box: f"XDG_STATE_HOME={states[box]}"

    window = Remote(worker, f"{env(worker)} {xcom} pair --accept --role worker "
                            f"--listen {addr}:{port} --window 90 --json")
    try:
        waiting = window.event("waiting")
        report(True, "worker opened a pairing window",
               f"{waiting['listen']}, device {waiting['device_id'][:7]}, {waiting['window_secs']} s")
        dialer = Remote(home, f"{env(home)} {xcom} pair {addr}:{port} --json")
        on_worker = window.event("code")
        on_home = dialer.event("code")
        same = on_worker["code"] == on_home["code"]
        report(same, "both screens show one code", f"{on_worker['code']} / {on_home['code']}")
        if not same:
            window.answer("n")
            dialer.answer("n")
            return 1
        window.answer("y")
        dialer.answer("y")
        paired_worker = window.event("paired")
        paired_home = dialer.event("paired")
        codes = (window.finish(), dialer.finish())
        report(codes == (0, 0), "both commands exit 0", str(codes))
        report(paired_home["roles"] == ["worker"] and paired_worker["roles"] == ["home"],
               "each side stored the other with the opposite role",
               f"home stored {paired_home['name']} as {paired_home['roles']}, "
               f"worker stored {paired_worker['name']} as {paired_worker['roles']}")
    except Exception as e:  # noqa: BLE001
        report(False, "pairing", str(e))
        return 1
    finally:
        for r in (window,):
            if r.proc.poll() is None:
                r.proc.kill()

    for box in (worker, home):
        _, out, _ = ssh(box, f"{env(box)} {xcom} trust list")
        print(f"-- trust list on {box}:\n{out.rstrip()}", flush=True)

    pid_file = f"{base}/serve.pid"
    code, _, err = ssh(worker, f"{env(worker)} nohup {xcom} serve --listen {addr}:{port} --no-mdns "
                               f">{base}/serve.out 2>{base}/serve.err </dev/null & echo $! >{pid_file}")
    time.sleep(1.5)
    try:
        code, out, err = ssh(home, f"{env(home)} {xcom} doctor tls:{addr}:{port}")
        report(code == 0, f"xcom doctor tls:{addr}:{port} from the home", out.strip().splitlines()[-1] if out.strip() else err.strip())
        code, out, err = ssh(
            home,
            f"cd $HOME/xcom-dev/xcom-checkout && M1_WORKER=tls:{addr}:{port} M1_STATE={states[home]} "
            f"nice -n 10 bench/m1_loopback.sh",
        )
        print(out.rstrip(), flush=True)
        report(code == 0, "M1 over TLS with the pairing just made", f"exit {code}")
        if code != 0:
            print(err.rstrip(), flush=True)
    finally:
        ssh(worker, f"kill $(cat {pid_file}) 2>/dev/null; sleep 0.5; ss -ltn | grep -c ':{port} ' || true")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
