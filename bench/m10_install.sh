#!/usr/bin/env bash
# Put the M10 scripts on a box: bench/m10_install.sh BOX   (from mac-laptop)
# The kernel binary and gamesim tree: bench/m10_seed.sh BOX (from the warehouse; bench/m10_inputs.sh builds and stores them).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
box=$1
. "$here/m10_lib.sh"
root=$(root_of "$box")
for f in m10_unit.sh m10_pool.sh m10_payload.sh m10_gamesim_unit.sh m10_idle.sh m10_patch_interp.py m7_foreign_watch.py; do
    ssh -o LogLevel=ERROR "$(ssh_target_of "$box")" "mkdir -p $root/bin $root/out && cat > $root/bin/$f && chmod +x $root/bin/$f" <"$here/$f"
done
echo "$box: scripts in $root/bin"
