"""Exercise the benchmark arms with a local stand-in for cpu-scope and xcom."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


RUNNER = Path(__file__).with_name("spread_overhead_emulate.sh")


class LateJoinArms(unittest.TestCase):
    def sample(self, arm, delay, joined_early=False):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            payload = root / "m10/bin/m10_payload.sh"
            payload.parent.mkdir(parents=True)
            payload.write_text("""#!/bin/bash
set -e
first=$(eval "$M10_POOL_SOURCE")
for i in $(seq 50); do
    last=$(eval "$M10_POOL_SOURCE")
    [[ $last == *'"pending":false'* ]] && break
    sleep 0.05
done
dir=$M10_ROOT/out/$4
mkdir -p "$dir"
: >"$dir/xcom.jsonl"
: >"$dir/stderr.txt"
printf '{"first":%s,"last":%s}\\n' "$first" "$last"
""")
            payload.chmod(0o700)
            definitions, marker, _ = RUNNER.read_text().partition('\ndone_dirs=""')
            self.assertTrue(marker)
            harness = r'''
d=$1
set -- "$d/out" 1 test
host-registry() { echo 127.0.0.1; }
mktemp() { mkdir "$d/cm"; echo "$d/cm"; }
'''
            harness += definitions + r'''
D=$d/state
M=$d/m10
done_dirs=""
box() {
    shift
    case "$*" in
        *' id --json') echo '{"device_id":"test"}' ;;
        *' trust add '*) ;;
        *) bash -c "$*" ;;
    esac
}
put() { cat >"$2"; }
worker_up() { :; }
worker_down() { :; }
cpu-scope() { sleep "$TEST_HOLD_DELAY"; shift 2; "$@"; }
export -f cpu-scope
setup || exit 1
if [ "$TEST_JOINED_EARLY" = 1 ]; then
    touch "$D/joined.t-ovh-r1-late"
fi
arm 1 late all "$TEST_ARM"
'''
            subprocess.run(
                ["bash", "-c", harness, "test", tmp],
                check=True, capture_output=True, text=True, timeout=10,
                env={
                    **os.environ,
                    "TMPDIR": tmp,
                    "TEST_ARM": arm,
                    "TEST_HOLD_DELAY": str(delay),
                    "TEST_JOINED_EARLY": str(int(joined_early)),
                },
            )
            return json.loads((root / "out/r1.late.json").read_text())

    def test_late_join_timer_starts_at_the_first_source_read(self):
        for arm in ("p0.2", "c0.2"):
            with self.subTest(arm=arm):
                sample = self.sample(arm, delay=0.6)
                self.assertIs(sample["first"]["pending"], True)
                self.assertIs(sample["last"]["pending"], False)
                self.assertIs(sample["first_source_pending"], True)
                self.assertIs(sample["valid"], True)

    def test_a_final_first_source_read_invalidates_the_sample(self):
        sample = self.sample("c0.2", delay=0, joined_early=True)
        self.assertIs(sample["first"]["pending"], False)
        self.assertIs(sample["first_source_pending"], False)
        self.assertIs(sample["valid"], False)


if __name__ == "__main__":
    unittest.main()
