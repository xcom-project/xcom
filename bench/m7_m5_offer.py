"""The offer src/offer.rs would read on this box now, with nothing of ours running.

usage: python3 -I m7_m5_offer.py [READINGS]

Same formula as src/offer.rs: hardware threads less the threads busy over a
one-second window (idle and iowait left out), rounded, at least 1. With no
xcom process tree, all busy time is foreign. Prints one JSON line:
  {"nproc", "offers": [...], "median"}
Compare with bench/m7_offer.py, which measures what nice-10 work really gets.
"""
import json
import os
import statistics
import sys
import time


def cpu():
    fields = [int(x) for x in open("/proc/stat").readline().split()[1:9]]
    total = sum(fields)
    return total, total - fields[3] - fields[4]


def reading(threads):
    t0, b0 = cpu()
    time.sleep(1.0)
    t1, b1 = cpu()
    foreign = (b1 - b0) * threads / (t1 - t0)
    return int(min(max(round(threads - foreign), 1), threads))


def main(argv):
    n = os.cpu_count()
    offers = [reading(n) for _ in range(int(argv[0]) if argv else 5)]
    print(json.dumps({"nproc": n, "offers": offers, "median": statistics.median(offers)}))


if __name__ == "__main__":
    main(sys.argv[1:])
