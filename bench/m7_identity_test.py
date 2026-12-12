"""Tests for bench/m7_identity.py, the cmp check of the M7 pool arm.

usage: python3 -I bench/m7_identity_test.py
"""
import contextlib
import io
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import m7_identity as identity  # noqa: E402

OUTPUT = "release/build/blake3-bd3ba01425c5f7a3/output"
XCOM = "/home/user/xcom-bench/m7/xcom-target/x86_64-unknown-linux-musl/release/xcom"
# Lines of blake3's build-script output, cc 1.2.56, from a plain build and an
# `xcom run` build of the same crate at the same path (cmpdiag, 2026-11-13).
PLAIN = [
    "HOST_CC = None",
    "CC = None",
    "cargo:rerun-if-env-changed=CC_ENABLE_DEBUG_OUTPUT",
    "RUSTC_WRAPPER = None",
    "CRATE_CC_NO_DEFAULTS = None",
    "OPT_LEVEL = Some(3)",
    "cargo:rustc-cfg=blake3_avx512_ffi",
]


def under_xcom(lines):
    return [f"RUSTC_WRAPPER = Some({XCOM})" if l == "RUSTC_WRAPPER = None" else l for l in lines]


class Check(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.exempt = os.path.join(self.tmp.name, "exempt.txt")
        self.write_exempt("")

    def tearDown(self):
        self.tmp.cleanup()

    def write_exempt(self, text):
        with open(self.exempt, "w") as f:
            f.write(text)

    def tree(self, name, files):
        root = os.path.join(self.tmp.name, name)
        for rel, lines in files.items():
            os.makedirs(os.path.dirname(os.path.join(root, rel)), exist_ok=True)
            with open(os.path.join(root, rel), "w") as f:
                f.write("\n".join(lines) + "\n")
        return root

    def same(self, a_files, b_files):
        a, b = self.tree("a", a_files), self.tree("b", b_files)
        with contextlib.redirect_stdout(io.StringIO()):
            return identity.check([a, b], self.exempt) == 0

    def test_the_wrapper_echo_in_a_build_script_output_matches(self):
        self.assertTrue(self.same({OUTPUT: PLAIN}, {OUTPUT: under_xcom(PLAIN)}))

    def test_the_wrapper_echo_matches_in_sorted_lines_form(self):
        self.write_exempt(f"sorted-lines ./{OUTPUT}\n")
        self.assertTrue(self.same({OUTPUT: PLAIN}, {OUTPUT: under_xcom(PLAIN)[::-1]}))

    def test_any_other_differing_line_still_fails(self):
        changed = [l.replace("Some(3)", "Some(2)") for l in under_xcom(PLAIN)]
        self.assertFalse(self.same({OUTPUT: PLAIN}, {OUTPUT: changed}))

    def test_an_extra_wrapper_line_still_fails(self):
        self.assertFalse(self.same({OUTPUT: PLAIN}, {OUTPUT: under_xcom(PLAIN) + [f"RUSTC_WRAPPER = Some({XCOM})"]}))

    def test_the_wrapper_echo_outside_a_build_script_output_still_fails(self):
        out_dir_file = "release/build/blake3-bd3ba01425c5f7a3/out/flags.txt"
        self.assertFalse(self.same({out_dir_file: PLAIN}, {out_dir_file: under_xcom(PLAIN)}))


if __name__ == "__main__":
    unittest.main()
