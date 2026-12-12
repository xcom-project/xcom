#!/usr/bin/env bash
# Identity controls for M7, on the home box from the repository root:
#   bench/m7_identity_pair.sh pair  WORKER_IP NAME   cold build on both boxes at once
#   bench/m7_identity_pair.sh again NAME             one more cold build at home
#   bench/m7_identity_pair.sh sets  WORKER_IP NAME [NAME2]
# Each build runs bench/m7_together.sh at ~/xcom-bench/m7/arm, the path every
# M7 arm builds at, then moves to ~/xcom-bench/m7/NAME and writes a sha256
# manifest per project there. `sets` writes bench/data/m7/PROJECT-exempt.txt:
# the files that differ between home's NAME and the worker's NAME, joined with
# those that differ between home's NAME and home's NAME2 when given. These are
# the files the pool arm's cmp check leaves out. Deletes nothing.
# `pair` and `sets` reach the worker over ssh many times, so run them in the
# foreground of an `ssh -A` session that stays open: a forwarded agent dies
# with the session that forwarded it.
set -uo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
# M7_PROJECTS, M7_ROOT, M7_SRC and M7_EXEMPT_DIR move the run to another
# workload (bench/m7b_prep.sh); M7 itself sets none of them. XCOM_SSH_CONTROL_PATH
# sends every ssh and scp to the worker over that master.
read -r -a projects <<<"${M7_PROJECTS:-nushell rust-analyzer tracker}"
m7=${M7_ROOT:-$HOME/xcom-bench/m7}
exempt_dir=${M7_EXEMPT_DIR:-$repo/bench/data/m7}
arm_root=$m7/arm
ssh_opts=(-o BatchMode=yes)
[ -n "${XCOM_SSH_CONTROL_PATH:-}" ] && ssh_opts+=(-o ControlPath="$XCOM_SSH_CONTROL_PATH")
remote_env="${M7_SRC:+M7_SRC=$M7_SRC }${M7_ROOT:+M7_ROOT=$M7_ROOT}"
usage() { sed -n 2,5p "$0" >&2; exit 2; }

manifests() { # manifests DIR: run on the box that holds DIR
    local p
    for p in "${projects[@]}"; do
        nice -n 10 python3 -I "$repo/bench/m7_identity.py" manifest "$1/$p" "$1/$p.manifest" || return 1
    done
}

build_here() { # build_here NAME
    local dest=$m7/$1
    [ -e "$dest" ] && { echo "$dest exists" >&2; return 2; }
    "$repo/bench/m7_together.sh" "$arm_root" "${projects[@]}" >"$arm_root.json" 2>"$arm_root.err"
    local code=$?
    mv "$arm_root" "$dest" && mv "$arm_root.json" "$dest/together.json" && mv "$arm_root.err" "$dest/together.err"
    manifests "$dest" && return $code
}

build_there() { # build_there WORKER NAME: same steps on the worker, scripts sent over ssh
    local w=$1 dest="$m7/$2"
    ssh "${ssh_opts[@]}" "$w" "test ! -e $dest" || { echo "$dest exists on $w" >&2; return 2; }
    ssh "${ssh_opts[@]}" "$w" "$remote_env bash -s -- $arm_root ${projects[*]} >$arm_root.json 2>$arm_root.err" <"$repo/bench/m7_together.sh"
    local code=$?
    ssh "${ssh_opts[@]}" "$w" "mv $arm_root $dest && mv $arm_root.json $dest/together.json && mv $arm_root.err $dest/together.err" || return 1
    local p
    for p in "${projects[@]}"; do
        ssh "${ssh_opts[@]}" "$w" "nice -n 10 python3 -I - manifest $dest/$p $dest/$p.manifest" <"$repo/bench/m7_identity.py" || return 1
    done
    return $code
}

sets() { # sets WORKER NAME [NAME2]
    local w=$1 name=$2 again=${3:-} p tmp
    tmp=$(mktemp -d "$m7/sets-XXXXXX")
    for p in "${projects[@]}"; do
        scp -q "${ssh_opts[@]}" "$w:$m7/$name/$p.manifest" "$tmp/$p.worker.manifest" || return 1
        python3 -I "$repo/bench/m7_identity.py" compare "$m7/$name/$p.manifest" \
            "$tmp/$p.worker.manifest" "$tmp/$p.cross.txt" | sed "s/^{/{\"project\": \"$p\", \"pair\": \"cross-box\", /"
        : >"$tmp/$p.same.txt"
        if [ -n "$again" ]; then
            python3 -I "$repo/bench/m7_identity.py" compare "$m7/$name/$p.manifest" \
                "$m7/$again/$p.manifest" "$tmp/$p.same.txt" | sed "s/^{/{\"project\": \"$p\", \"pair\": \"same-box\", /"
        fi
        sort -u "$tmp/$p.cross.txt" "$tmp/$p.same.txt" >"$exempt_dir/$p-exempt.txt"
    done
}

case "${1:-}" in
    pair)
        [ $# -eq 3 ] || usage
        build_here "$3" & home=$!
        build_there "$2" "$3" & away=$!
        wait "$home"; h=$?; wait "$away"; a=$?
        echo "home exit $h, worker exit $a"
        [ "$h" -eq 0 ] && [ "$a" -eq 0 ] ;;
    again)
        [ $# -eq 2 ] || usage
        build_here "$2" ;;
    sets)
        [ $# -ge 3 ] || usage
        sets "$2" "$3" "${4:-}" ;;
    *) usage ;;
esac
