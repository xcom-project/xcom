"""Threads this box gives to work at nice 10, measured, not announced.

usage: python3 -I m7_offer.py [SECONDS]

The xcom agent offers available_parallelism(), which ignores foreign load.
This starts one nice-10 busy loop per hardware thread for SECONDS (default
2) and divides the CPU seconds they got by the wall time. On a loaded box
the loops compete with foreign work exactly as a placed rustc at nice 10
would, so the quotient is the offer the design's "No spare capacity" row
means. Prints one JSON line: {"nproc": N, "offered_threads": X, "secs": S}.
"""
import json
import os
import sys
import time


def spin(secs):
    os.nice(10)
    end = time.monotonic() + secs
    while time.monotonic() < end:
        pass
    os._exit(0)


def main(argv):
    secs = float(argv[0]) if argv else 2.0
    n = os.cpu_count()
    before = os.times()
    t0 = time.monotonic()
    for _ in range(n):
        if os.fork() == 0:
            spin(secs)
    for _ in range(n):
        os.wait()
    wall = time.monotonic() - t0
    after = os.times()
    cpu = (after.children_user - before.children_user
           + after.children_system - before.children_system)
    print(json.dumps({"nproc": n, "offered_threads": round(cpu / wall, 2), "secs": secs}))


if __name__ == "__main__":
    main(sys.argv[1:])
