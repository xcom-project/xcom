#!/usr/bin/env python3
"""The one table of M10's boxes and pool series. Python and the shell scripts both read it.

    m10_boxes.py shell     # shell text for `eval`: ALL_BOXES, ESSENTIAL_BOXES, root_of, slots_of, ssh_target_of, is_essential

A box is a row of BOXES, in the order it joins the curve. A series is a row of SERIES: its members
(home first) and its N, which is 4 times the members' threads (plan, "Workloads"), unless it says
`n_as` (a control that runs at another series' N so the two share one round and their ratios compare
at the same N). `control_for` names the series a control belongs to: no partner, no control.
Dropping a box removes every series that has it as a member and every control whose partner went.
"""
import sys

N_PER_THREAD = 4
SRV, VAR = "/work/xcom-m10", "/var/tmp/xcom-m10"

# essential: the run ends without it (home and the first worker); any other box is left out when it fails.
# ssh: where mac-laptop connects to the box, when the name in ~/.ssh/config is not the path that works.
BOXES = {
    "workstation-a": {"threads": 12, "root": SRV, "essential": True},
    "workstation-b": {"threads": 16, "root": SRV, "essential": True},
    "workstation-c": {"threads": 32, "root": SRV, "essential": False},
    "laptop-d": {"threads": 8, "root": VAR, "essential": False},
    # laptop-e is reached over the LAN: the tailnet policy opens only :7620 to it, not :22 (the maintainer,
    # 2026-11-17). The address is the first one scripts/xcom-cluster-source lists, which the masters use; a test
    # checks they agree.
    "laptop-e": {"threads": 4, "root": VAR, "essential": False, "ssh": "user@192.0.2.205"},
}

# The scaling curve adds one box at a time, fastest first; the contrast shows whether a slow box
# helps or hurts: workstation-a+workstation-b+laptop-e against workstation-a+workstation-b at the same N.
_ROWS = [
    ("pool2", ["workstation-a", "workstation-b"], {}),
    ("pool3", ["workstation-a", "workstation-b", "workstation-c"], {}),
    ("pool4", ["workstation-a", "workstation-b", "workstation-c", "laptop-d"], {}),
    ("pool5", ["workstation-a", "workstation-b", "workstation-c", "laptop-d", "laptop-e"], {}),
    ("pool3t", ["workstation-a", "workstation-b", "laptop-e"], {}),
    ("pool2x", ["workstation-a", "workstation-b"], {"n_as": "pool3t", "control_for": "pool3t"}),
    # The 4-box point without laptop-d, for a night when laptop-d's hold does not come (another
    # session's timing lease on 2026-11-17): pool3 + laptop-e.
    ("pool4b", ["workstation-a", "workstation-b", "workstation-c", "laptop-e"], {}),
]


def threads_of(members):
    return sum(BOXES[m]["threads"] for m in members)


def _build():
    rows = {name: {"members": members, **extra} for name, members, extra in _ROWS}
    for name, row in rows.items():
        row["n"] = N_PER_THREAD * threads_of(rows[row.get("n_as", name)]["members"])
    return rows


SERIES = _build()


def series_without(without):
    """Series still runnable when the boxes in `without` are out, in table order."""
    kept = [s for s, row in SERIES.items() if not set(row["members"]) & set(without)]
    return [s for s in kept if SERIES[s].get("control_for", s) in kept]


def groups(without):
    """Group name (g + N) -> series that share its round, for the boxes still in."""
    result = {}
    for s in series_without(without):
        result.setdefault(f"g{SERIES[s]['n']}", []).append(s)
    return result


def shell():
    boxes = " ".join(BOXES)
    essential = " ".join(b for b, row in BOXES.items() if row["essential"])
    roots = "".join(f"{b}) echo {row['root']} ;; " for b, row in BOXES.items())
    slots = "".join(f"{b}) echo {row['threads']} ;; " for b, row in BOXES.items())
    targets = "".join(f"{b}) echo {row['ssh']} ;; " for b, row in BOXES.items() if "ssh" in row)
    return "\n".join([
        f'ALL_BOXES="{boxes}"',
        f'ESSENTIAL_BOXES="{essential}"',
        f"root_of() {{ case $1 in {roots}*) return 1 ;; esac; }}",
        f"slots_of() {{ case $1 in {slots}*) return 1 ;; esac; }}",
        f"ssh_target_of() {{ case $1 in {targets}*) echo $1 ;; esac; }}",
        'is_essential() { case " $ESSENTIAL_BOXES " in *" $1 "*) return 0 ;; *) return 1 ;; esac; }',
    ])


if __name__ == "__main__":
    if sys.argv[1:] == ["shell"]:
        print(shell())
    else:
        sys.exit(__doc__)
