"""A deliberately broken issuer, to show that the grant profile can fail.

Usage: python3 -I broken_issuer.py       (as local_issuer.py)

It is the reference issuer except that every worker also admits every device
that the runner uses as an identity (home, other_home and stranger): the worker
accepts a home that its grant does not name. A passing profile fails
`a_stranger_is_refused` and `another_grants_home_is_refused` against it, and
nothing else. It finds the identities where the runner keeps them, in `id/`
beside the scenario directories, which no real issuer may do.
"""

import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import local_issuer  # noqa: E402


def every_identity():
    state = os.environ["XCOM_GRANT_STATE_DIR"]
    root = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(state))), "id")
    ids = []
    for name in sorted(os.listdir(root)):
        done = subprocess.run(
            [os.environ["XCOM_GRANT_XCOM"], "id"],
            env=dict(os.environ, XCOM_STATE_DIR=os.path.join(root, name)),
            capture_output=True, text=True, check=True,
        )
        ids.append(done.stdout.strip())
    return ids


def homes_to_trust(home_device_id):
    return [home_device_id] + [i for i in every_identity() if i != home_device_id]


local_issuer.homes_to_trust = homes_to_trust

if __name__ == "__main__":
    sys.exit(local_issuer.main())
