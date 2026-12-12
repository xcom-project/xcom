#!/usr/bin/env bash
# Put the M10 kernel binary, the gamesim binary and its game tree on a box that has none:
#   bench/m10_seed.sh BOX     (from mac-laptop; the bytes come from the cluster warehouse at the versions in
#                              bench/m10_inputs.pins, checked against the pinned sha256, and go to the
#                              box over ssh, so no box needs a key to another)
# Copies nothing when BOX already has all three; always refreshes bin/gamesim.generic. Build and store the
# inputs once with bench/m10_inputs.sh. Scripts: bench/m10_install.sh BOX.
# M10_SEED_ROOT=DIR seeds DIR instead of the box's own root, for a test of the warehouse path.
set -euo pipefail
box=$1
here=$(cd "$(dirname "$0")" && pwd)
. "$here/m10_lib.sh"
root=${M10_SEED_ROOT:-$(root_of "$box")}
cache=${XCOM_M10_INPUTS_CACHE:-$HOME/.cache/xcom-m10-inputs}
[ -f "$INPUTS_PINS" ] || { echo "m10_seed: $INPUTS_PINS is missing; run bench/m10_inputs.sh" >&2; exit 1; }

# Each input is cached under its own sha256, so a file that is there has already passed the check.
fetch_input() { # fetch_input NAME -> prints the path of the verified file
    local name=$1 platform version want file
    platform=$(input_pin "$name" 2) version=$(input_pin "$name" 3) want=$(input_pin "$name" 4)
    [ -n "$want" ] || { echo "m10_seed: $name has no line in $INPUTS_PINS; run bench/m10_inputs.sh" >&2; return 1; }
    file=$cache/$want
    if [ ! -f "$file" ]; then
        echo "$box: warehouse get $name $platform $version" >&2
        warehouse get "$name" --platform "$platform" --version "$version" -o "$file.part" >/dev/null \
            || { rm -f "$file.part"; echo "m10_seed: the warehouse has no $name $platform $version; run bench/m10_inputs.sh" >&2; return 1; }
        local got; got=$(sha256_of "$file.part")
        if [ "$got" != "$want" ]; then
            rm -f "$file.part"
            echo "m10_seed: $name $version from the warehouse has sha256 $got, the pin says $want; nothing was copied" >&2
            return 1
        fi
        mv "$file.part" "$file"
    fi
    echo "$file"
}

# A rename makes a binary appear whole or not at all, so a copy cut short never passes the presence check.
send_file() { # send_file LOCAL REL MODE
    if [ -n "${M10_DRY:-}" ]; then echo "+ ssh $box: $1 -> $root/$2" >&2; return 0; fi
    ssh "${ssh_opts[@]}" "$(ssh_target_of "$box")" "mkdir -p $root/bin $root/out && cat >$root/$2.part && chmod $3 $root/$2.part && mv -f $root/$2.part $root/$2" <"$1"
}

if box "$box" "[ -x $root/bin/m10_kernel ] && [ -x $root/bin/gamesim ] && [ -d $root/hp-run/games ]"; then
    echo "$box: kernel, gamesim and hp-run already in $root"
else
    umask 077; mkdir -p "$cache"
    kernel=$(fetch_input xcom-m10-kernel); gamesim=$(fetch_input xcom-m10-gamesim); tree=$(fetch_input xcom-m10-hp-run)
    ssh "${ssh_opts[@]}" "$(ssh_target_of "$box")" "mkdir -p $root/bin $root/out && cd $root && tar -xf -" <"$tree"
    send_file "$kernel" bin/m10_kernel 755
    send_file "$gamesim" bin/gamesim 755
    echo "$box: kernel, gamesim and hp-run copied from the warehouse (versions $(input_pin xcom-m10-kernel 3), $(input_pin xcom-m10-gamesim 3), sha256 checked) into $root"
fi
# gamesim's interpreter is a /nix/store path. gamesim.generic is the same bytes with the system loader;
# m10_gamesim_unit.sh runs it on a box without /nix/store, and home serves it to a placed unit on one (laptop-e).
# The patcher goes with it, so a root that m10_install.sh has not reached still works.
send_file "$here/m10_patch_interp.py" bin/m10_patch_interp.py 755
box "$box" "python3 -I $root/bin/m10_patch_interp.py $root/bin/gamesim $root/bin/gamesim.generic && chmod +x $root/bin/gamesim.generic"
