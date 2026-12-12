"""Check that the grant profile fails a broken issuer where it should.

Usage: python3 -I conformance/grant/check_broken_issuer.py --xcom PATH

Runs run_profile.py against broken_issuer.py on three scenarios. The control,
`its_home_is_admitted`, must pass. `a_stranger_is_refused` and
`another_grants_home_is_refused` must fail. Prints one line and exits 0 if so.
"""

import argparse
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
SCENARIOS = os.path.join(HERE, "..", "scenarios", "grant")
CONTROL = "its_home_is_admitted"
MUST_FAIL = ["a_stranger_is_refused", "another_grants_home_is_refused"]


def main(argv):
    parser = argparse.ArgumentParser()
    parser.add_argument("--xcom", required=True)
    args = parser.parse_args(argv)
    command = [
        sys.executable, "-I", os.path.join(HERE, "run_profile.py"),
        "--issuer", f"{sys.executable} -I {os.path.join(HERE, 'broken_issuer.py')}",
        "--xcom", args.xcom, SCENARIOS,
    ]
    for name in [CONTROL] + MUST_FAIL:
        command += ["--only", name]
    done = subprocess.run(command, capture_output=True, text=True)
    print(done.stdout, end="")
    passed = {l.split()[1].rstrip(":") for l in done.stdout.splitlines() if l.startswith("PASS ")}
    failed = {l.split()[1].rstrip(":") for l in done.stdout.splitlines() if l.startswith("FAIL ")}
    if passed == {CONTROL} and failed == set(MUST_FAIL):
        print("the broken issuer fails exactly the two stranger cases")
        return 0
    print(f"expected only {MUST_FAIL} to fail; passed {sorted(passed)}, failed {sorted(failed)}")
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
