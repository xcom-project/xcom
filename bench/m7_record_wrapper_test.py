"""Tests for bench/m7_record_wrapper.py and bench/m7_record_cargo.sh.

usage: python3 -I bench/m7_record_wrapper_test.py     (or bench/m7_sim.py --self-test)

The wrapper runs against synthetic programs written to a temp dir that stand in
for rustc. The CPU and demand tests need /proc/PID/schedstat and are skipped
elsewhere; run them on Linux.
"""
import json
import os
import signal
import stat
import subprocess
import sys
import tempfile
import unittest

BENCH = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH)

import m7_record_wrapper as rw  # noqa: E402

WRAPPER = os.path.join(BENCH, "m7_record_wrapper.py")
CARGO_SHIM = os.path.join(BENCH, "m7_record_cargo.sh")
LINUX = os.path.exists("/proc/self/schedstat")

# A "rustc" that echoes stdin to stdout, writes to stderr, and exits with the
# code in FAKE_EXIT (or kills itself with FAKE_KILL).
ECHO = r'''
import os, signal, sys
sys.stdout.write("out:" + sys.stdin.read())
sys.stderr.write('{"$message_type":"artifact","artifact":"x.rmeta"}\n')
sys.stderr.write("argv:" + "|".join(sys.argv[1:]) + "\n")
sys.stderr.write("env:" + os.environ.get("FAKE_ENV", "") + "\n")
if os.environ.get("FAKE_KILL"):
    os.kill(os.getpid(), signal.SIGKILL)
sys.exit(int(os.environ.get("FAKE_EXIT", "0")))
'''

# Two threads that each burn BURN_S of CPU in hashlib, which drops the GIL.
BURNER = r'''
import hashlib, sys, threading, time
BURN_S = float(sys.argv[1])
def burn():
    buf = b"x" * (1 << 20)
    end = time.thread_time() + BURN_S
    while time.thread_time() < end:
        hashlib.sha256(buf).digest()
threads = [threading.Thread(target=burn) for _ in range(2)]
for t in threads: t.start()
for t in threads: t.join()
'''

UNIT_ARGS = ["--crate-name", "demo", "--crate-type", "lib", "--out-dir", "OUT", "--cfg", 'feature="b"',
             "--cfg", 'feature="a"', "-C", "opt-level=3", "-C", "metadata=abc123"]


class Fixture(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.record = os.path.join(self.dir.name, "units.jsonl")

    def program(self, name, source):
        path = os.path.join(self.dir.name, name)
        with open(path, "w") as f:
            f.write(source)
        return path

    def wrap(self, script, args, **env):
        """Run the wrapper around `python script args`; returns the CompletedProcess."""
        full_env = {**os.environ, rw.RECORD_ENV: self.record, "CARGO_PKG_NAME": "demo-pkg",
                    "CARGO_PKG_VERSION": "1.2.3", **{k: str(v) for k, v in env.items()}}
        return subprocess.run([sys.executable, "-IS", WRAPPER, sys.executable, "-I", script, *args],
                              input="in-data", capture_output=True, text=True, env=full_env)

    def records(self):
        with open(self.record) as f:
            return [json.loads(line) for line in f if line.strip()]


class UnitParsing(unittest.TestCase):
    def test_a_compile_has_a_key_that_matches_the_unit_graph(self):
        unit = rw.unit_of(UNIT_ARGS, {"CARGO_PKG_NAME": "demo-pkg", "CARGO_PKG_VERSION": "1.2.3",
                                      "CARGO_TARGET_DIR": "/t/proj"})
        self.assertEqual(unit["key"], "demo-pkg 1.2.3 lib a,b o3")
        self.assertEqual((unit["class"], unit["metadata"], unit["target_dir"]), ("lib", "abc123", "/t/proj"))

    def test_the_target_dir_falls_back_to_the_out_dir(self):
        self.assertEqual(rw.unit_of(UNIT_ARGS, {})["target_dir"], "OUT")

    def test_the_package_falls_back_to_the_crate_name(self):
        self.assertEqual(rw.unit_of(UNIT_ARGS, {})["pkg"], "demo")

    def test_a_build_script_compile_is_class_bs(self):
        args = ["--crate-name", "build_script_build", "--crate-type", "bin", "--out-dir", "O"]
        self.assertEqual(rw.unit_of(args, {})["class"], "bs")

    def test_a_bin_and_a_proc_macro(self):
        self.assertEqual(rw.unit_of(["--crate-name", "x", "--crate-type", "bin", "--out-dir", "O"], {})["class"], "bin")
        self.assertEqual(rw.unit_of(["--crate-name", "x", "--crate-type", "proc-macro", "--out-dir", "O"], {})["class"],
                         "lib")

    def test_the_default_opt_level_is_zero(self):
        self.assertTrue(rw.unit_of(["--crate-name", "x", "--out-dir", "O"], {})["key"].endswith(" o0"))

    def test_long_options_may_use_equals_and_short_ones_may_be_joined(self):
        args = ["--crate-name=x", "--out-dir=O", "-Copt-level=s", "--cfg=feature=\"z\""]
        self.assertEqual(rw.unit_of(args, {})["key"], "x  lib z os")

    def test_probes_compile_nothing(self):
        self.assertIsNone(rw.unit_of(["-vV"], {}))
        self.assertIsNone(rw.unit_of(["--crate-name", "___", "--print=file-names", "-"], {}))
        self.assertIsNone(rw.unit_of(["--crate-name", "x", "--print=cfg"], {}))

    def test_the_key_is_the_loaders_key(self):
        import m7_sim
        timings_unit = {"name": "demo-pkg", "version": "1.2.3", "target": "", "features": ["b", "a"]}
        unit = rw.unit_of(UNIT_ARGS, {"CARGO_PKG_NAME": "demo-pkg", "CARGO_PKG_VERSION": "1.2.3"})
        self.assertEqual(unit["key"], m7_sim.unit_key(timings_unit, "3"))


class Passthrough(Fixture):
    def test_stdin_stdout_stderr_and_argv_pass_through(self):
        done = self.wrap(self.program("echo.py", ECHO), UNIT_ARGS[:2] + ["--out-dir", "OUT"], FAKE_ENV="kept")
        self.assertEqual(done.stdout, "out:in-data")
        self.assertEqual(done.stderr.splitlines()[0], '{"$message_type":"artifact","artifact":"x.rmeta"}')
        self.assertEqual(done.stderr.splitlines()[1], "argv:--crate-name|demo|--out-dir|OUT")
        self.assertEqual(done.stderr.splitlines()[2], "env:kept")
        self.assertEqual(len(done.stderr.splitlines()), 3)

    def test_the_exit_code_passes_through(self):
        for code in (0, 1, 101):
            done = self.wrap(self.program("echo.py", ECHO), UNIT_ARGS, FAKE_EXIT=code)
            self.assertEqual(done.returncode, code)
            self.assertEqual(self.records()[-1]["exit"], code)

    def test_a_signal_death_passes_through(self):
        done = self.wrap(self.program("echo.py", ECHO), UNIT_ARGS, FAKE_KILL=1)
        self.assertEqual(done.returncode, -signal.SIGKILL)
        self.assertEqual(self.records()[-1]["exit"], -signal.SIGKILL)

    def test_a_probe_is_passed_through_and_not_recorded(self):
        done = self.wrap(self.program("echo.py", ECHO), ["-vV"])
        self.assertEqual((done.returncode, done.stdout), (0, "out:in-data"))
        self.assertFalse(os.path.exists(self.record))

    def test_nothing_is_recorded_without_the_record_file(self):
        script = self.program("echo.py", ECHO)
        env = {k: v for k, v in os.environ.items() if k != rw.RECORD_ENV}
        done = subprocess.run([sys.executable, "-IS", WRAPPER, sys.executable, "-I", script, *UNIT_ARGS],
                              input="x", capture_output=True, text=True, env=env)
        self.assertEqual((done.returncode, done.stdout), (0, "out:x"))
        self.assertFalse(os.path.exists(self.record))

    def test_a_record_that_cannot_be_written_does_not_fail_the_build(self):
        done = self.wrap(self.program("echo.py", ECHO), UNIT_ARGS, M7_RECORD_FILE="/nonexistent-dir/units.jsonl")
        self.assertEqual(done.returncode, 0)
        self.assertIn("cannot append", done.stderr)

    def test_one_line_per_compile_with_its_fields(self):
        self.wrap(self.program("echo.py", ECHO), UNIT_ARGS)
        self.wrap(self.program("echo.py", ECHO), UNIT_ARGS)
        rows = self.records()
        self.assertEqual(len(rows), 2)
        for field in ("key", "crate", "crate_type", "out_dir", "target_dir", "wall_s", "cpu_s", "demand", "start",
                      "end", "wrapper_cpu_s", "exit", "class", "features", "opt_level", "metadata"):
            self.assertIn(field, rows[0])
        self.assertEqual((rows[0]["crate"], rows[0]["crate_type"], rows[0]["key"]),
                         ("demo", ["lib"], "demo-pkg 1.2.3 lib a,b o3"))
        self.assertGreaterEqual(rows[0]["end"], rows[0]["start"])


@unittest.skipUnless(LINUX, "needs /proc/PID/task/*/schedstat")
class CpuAndDemand(Fixture):
    BURN_S = 0.6

    def burn(self):
        self.wrap(self.program("burner.py", BURNER), [str(self.BURN_S)] + UNIT_ARGS)
        return self.records()[-1]

    def test_cpu_is_user_plus_system_of_both_threads(self):
        row = self.burn()
        # 2 threads x 0.6 s, plus interpreter start-up: under 1.6 s.
        self.assertGreaterEqual(row["cpu_s"], 2 * self.BURN_S * 0.95)
        self.assertLess(row["cpu_s"], 2 * self.BURN_S + 0.5)

    def test_demand_is_two_threads(self):
        row = self.burn()
        self.assertGreater(row["demand"], 1.6)
        self.assertLess(row["demand"], 2.3)

    def test_wall_is_about_one_thread_of_burn(self):
        row = self.burn()
        self.assertGreaterEqual(row["wall_s"], self.BURN_S)
        self.assertLess(row["wall_s"], self.BURN_S + 0.6)

    def test_demand_is_never_below_cpu_over_wall(self):
        row = self.burn()
        self.assertGreaterEqual(row["demand"], row["cpu_s"] / row["wall_s"] - 1e-9)

    def test_the_wrapper_reports_its_own_cpu_apart(self):
        row = self.burn()
        self.assertGreater(row["wrapper_cpu_s"], 0.0)
        self.assertLess(row["wrapper_cpu_s"], 0.5)

    def test_children_cpu_counts_in_the_unit(self):
        child = self.program("child.py", "import time\nt=time.process_time()\n"
                             "while time.process_time()-t<0.4: pass\n")
        parent = self.program("parent.py", f"import subprocess, sys\nsubprocess.run([sys.executable, '-I', {child!r}])\n")
        self.wrap(parent, UNIT_ARGS)
        self.assertGreaterEqual(self.records()[-1]["cpu_s"], 0.38)


@unittest.skipUnless(LINUX, "needs /proc/PID/stat and bash 5")
class CargoShim(Fixture):
    def shim_dir(self, fake_cargo_body):
        shim = os.path.join(self.dir.name, "shim")
        real = os.path.join(self.dir.name, "real")
        os.makedirs(shim)
        os.makedirs(real)
        os.symlink(CARGO_SHIM, os.path.join(shim, "cargo"))
        path = os.path.join(real, "cargo")
        with open(path, "w") as f:
            f.write("#!/bin/sh\n" + fake_cargo_body)
        os.chmod(path, os.stat(path).st_mode | stat.S_IXUSR)
        return shim, real

    def run_shim(self, body, extra_env=None):
        shim, real = self.shim_dir(body)
        build_file = os.path.join(self.dir.name, "builds.jsonl")
        env = {**os.environ, "PATH": f"{shim}:{real}:{os.environ['PATH']}", "M7_BUILD_FILE": build_file,
               "CARGO_TARGET_DIR": "/t/proj", **(extra_env or {})}
        done = subprocess.run([os.path.join(shim, "cargo"), "build", "--flag"], capture_output=True, text=True, env=env)
        return done, build_file

    def test_the_exit_code_and_streams_pass_through(self):
        done, _ = self.run_shim('echo "args:$*"; echo err >&2; exit 7\n')
        self.assertEqual((done.returncode, done.stdout, done.stderr), (7, "args:build --flag\n", "err\n"))

    def test_cpu_counts_every_descendant_the_cargo_reaped(self):
        burn = ("python3 -c 'import time; t=time.process_time()\n"
                "while time.process_time()-t<0.5: pass' &\n"
                "python3 -c 'import time; t=time.process_time()\n"
                "while time.process_time()-t<0.5: pass'\nwait\n")
        done, build_file = self.run_shim(burn)
        self.assertEqual(done.returncode, 0)
        with open(build_file) as f:
            row = json.loads(f.read())
        self.assertEqual((row["target_dir"], row["exit"]), ("/t/proj", 0))
        self.assertGreaterEqual(row["cpu_s"], 0.9)
        self.assertLess(row["cpu_s"], 3.0)

    def test_without_a_build_file_it_only_runs_cargo(self):
        shim, real = self.shim_dir("echo ran\n")
        env = {k: v for k, v in os.environ.items() if k != "M7_BUILD_FILE"}
        env["PATH"] = f"{shim}:{real}:{env['PATH']}"
        done = subprocess.run([os.path.join(shim, "cargo")], capture_output=True, text=True, env=env)
        self.assertEqual((done.returncode, done.stdout), (0, "ran\n"))


if __name__ == "__main__":
    unittest.main()
