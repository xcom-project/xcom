#!/usr/bin/env bash
# M2: confined sftp export, sshfs over the one ssh connection, closed namespace.
# Run on the home box: bench/m2_namespace.sh WORKER_IP
#   WORKER_USER=agents|self  user that mounts and runs on the worker (default agents)
#   M2_MEASURE=1|0           run the measurements in check 7 (default 1)
#   M2_MUT_OPTS=OPTS         sshfs options for the mutable root (negative controls)
# Prints PASS/FAIL per check and MEASURE lines; exits 0 only if every check passes.
# Measurements also go to ~/xcom-bench/m2/m2-measure.tsv.
set -euo pipefail

usage() { echo "usage: $0 WORKER_IP  (env WORKER_USER=agents|self, M2_MEASURE=1|0)" >&2; exit 2; }
[[ $# -eq 1 ]] || usage
W=$1
WORKER_USER=${WORKER_USER:-agents}
MEASURE=${M2_MEASURE:-1}
[[ $WORKER_USER == agents || $WORKER_USER == self ]] || usage

BENCH=$HOME/xcom-bench/m2
PROJ=$BENCH/proj   # mutable root, exported read-write
IMM=$BENCH/imm     # immutable root, exported read-only
OUTSIDE=$BENCH/outside
REF=$BENCH/ref
HOME_HOST=$(hostname)
HOME_UID=$(id -u)
HOME_GID=$(id -g)
HOME_RUSTUP=${RUSTUP_HOME:-$HOME/.rustup}
CRATE_SRC=$(ls -d "$HOME"/.cargo/registry/src/*/memchr-2.8.3 | head -n1)
RUN=$(mktemp -d "${TMPDIR:-/tmp}/xcom-m2.XXXXXX")
CTL=$RUN/ctl

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)
# A host key pinned for the bench wins over ~/.ssh/known_hosts (workstation-b has no entry for the worker IP).
[[ -f $BENCH/known_hosts ]] && SSH_OPTS+=(-o UserKnownHostsFile="$BENCH/known_hosts")

if [[ $WORKER_USER == agents ]]; then AS=(sudo -n -u agents); else AS=(); fi

MUT_OPTS=${M2_MUT_OPTS:-dir_cache=no,attr_timeout=0,entry_timeout=0,negative_timeout=0,sshfs_sync}
IMM_OPTS=ro,kernel_cache,attr_timeout=3600,entry_timeout=3600,negative_timeout=0,dcache_timeout=3600
[[ $WORKER_USER == agents ]] && { MUT_OPTS+=,idmap=user; IMM_OPTS+=,idmap=user; }

FAILS=0
MASTER_UP=0

q() { printf '%q ' "$@"; }
# Run argv on the worker as the login user, over the master connection only.
wsh() { ssh "${SSH_OPTS[@]}" -o ControlMaster=no -S "$CTL" -T "$W" -- "$(q "$@")"; }
# Run argv on the worker as the worker user.
was() { wsh "${AS[@]}" "$@"; }
# Fresh connection, for cleanup after the master is gone.
wfresh() { ssh "${SSH_OPTS[@]}" -o ControlPath=none -T "$W" -- "$(q "${AS[@]}" "$@")"; }
log() { echo "m2: $*" >&2; }

check() {
  local id=$1 desc=$2 out; shift 2
  if out=$("$@" 2>&1); then
    echo "PASS $id $desc"
  else
    echo "FAIL $id $desc: $(tail -n 4 <<<"$out" | tr '\n' ' ')"
    FAILS=$((FAILS + 1))
  fi
}
measure() { echo "MEASURE $*"; printf '%s\t%s\t%s\n' "$1" "$2" "$3" >>"$BENCH/m2-measure.tsv"; }

# ---------- worker-side cleanup: same script before the run and on exit ----------
WORKER_CLEAN='wd=$1
pkill -f "xcom-m2-writer $wd" 2>/dev/null
for m in "$wd"/mut "$wd"/imm; do
  grep -q " $m fuse" /proc/self/mounts && fusermount3 -uz "$m"
done
exit 0'

cleanup() {
  set +e
  if [[ -n ${WD:-} ]]; then
    wfresh sh -c "$WORKER_CLEAN" sh "$WD" >/dev/null 2>&1
  fi
  [[ $MASTER_UP == 1 ]] && ssh -S "$CTL" -O exit "$W" >/dev/null 2>&1
  local j; for j in $(jobs -p); do kill "$j" 2>/dev/null; done
  rm -f "$RUN"/* 2>/dev/null; rmdir "$RUN" 2>/dev/null
}
trap cleanup EXIT

# ---------- home side: fixtures ----------
make_fixtures() {
  mkdir -p "$PROJ"/{src,bin,out,coh,kill,many} "$IMM"/many "$OUTSIDE" "$REF"
  cp -r "$CRATE_SRC"/src/. "$PROJ"/src/
  mkdir -p "$IMM"/src; cp -r "$CRATE_SRC"/src/. "$IMM"/src/
  printf 'fn main() { println!("{:?}", x::memchr(b%s, b"xyz")); }\n' "'z'" >"$PROJ"/bin/main.rs
  echo "not exported" >"$OUTSIDE"/s.txt
  ln -sfn "$OUTSIDE"/s.txt "$PROJ"/escape
  rm -f "$PROJ"/out/* "$PROJ"/coh/* "$PROJ"/kill/*
  local d
  for d in "$PROJ" "$IMM"; do
    if [[ $(ls "$d"/many | wc -l) -ne 1000 ]]; then
      for i in $(seq -f %04g 0 999); do head -c 4096 /dev/urandom >"$d/many/f$i"; done
    fi
    [[ -f $d/big.bin && $(stat -c %s "$d"/big.bin) -eq 209715200 ]] ||
      head -c 209715200 /dev/urandom >"$d"/big.bin
  done
}

# ---------- home side: confined sftp-server ----------
SFTP=$(readlink -f "$(dirname "$(readlink -f "$(command -v ssh)")")/../libexec/sftp-server")
SFTP_PKG=${SFTP%/libexec/sftp-server}
mapfile -t SFTP_CLOSURE < <(nix-store -qR "$SFTP_PKG")

# Write an executable that starts sftp-server in a bwrap that holds only its own
# store closure and the given roots. Mode rw binds the roots writable; ro binds
# them read-only and adds sftp-server -R.
write_sftp_launcher() {
  local file=$1 mode=$2; shift 2
  local a=(bwrap --unshare-all --die-with-parent --new-session --dev /dev --tmpfs /tmp)
  local p r
  for p in "${SFTP_CLOSURE[@]}"; do a+=(--ro-bind "$p" "$p"); done
  # sftp-server exits without a user entry for its uid; give it only that one line.
  a+=(--ro-bind "$RUN/passwd" /etc/passwd)
  for r in "$@"; do
    if [[ $mode == rw ]]; then a+=(--bind "$r" "$r"); else a+=(--ro-bind "$r" "$r"); fi
  done
  a+=(--chdir / -- "$SFTP" -e -l ERROR)
  [[ $mode == ro ]] && a+=(-R)
  printf '#!/bin/sh\nexec %s\n' "$(q "${a[@]}")" >"$file"
  chmod 700 "$file"
}

# ---------- connection and mounts ----------
open_master() {
  ssh "${SSH_OPTS[@]}" -M -S "$CTL" -o ControlPersist=no -fN "$W"
  MASTER_UP=1
}
master_pid() { ssh -S "$CTL" -O check "$W" 2>&1 | sed -n 's/.*pid=\([0-9]*\).*/\1/p'; }

# Wire a confined sftp-server to `sshfs -o passive` on the worker through two
# FIFOs. The ssh side opens the up FIFO first so neither open blocks forever.
mount_class() {
  local name=$1 opts=$2 launcher=$3
  mkfifo "$RUN/$name.up" "$RUN/$name.down"
  "$launcher" <"$RUN/$name.up" >"$RUN/$name.down" 2>>"$RUN/$name.sftp.log" &
  wsh "${AS[@]}" "$SSHFS" -f -o "passive,$opts" "home:/" "$WD/$name" \
    >"$RUN/$name.up" <"$RUN/$name.down" 2>>"$RUN/$name.sshfs.log" &
  local i
  for i in $(seq 50); do
    wsh grep -q " $WD/$name fuse.sshfs " /proc/self/mounts && return 0
    sleep 0.2
  done
  log "mount $name did not appear: $(cat "$RUN/$name.sshfs.log" "$RUN/$name.sftp.log")"
  return 1
}

# ---------- closed namespace argv ----------
build_ns() {
  NS_BASE=(bwrap --unshare-user --uid "$HOME_UID" --gid "$HOME_GID"
    --unshare-pid --unshare-net --unshare-uts --unshare-ipc --unshare-cgroup-try
    --hostname "$HOME_HOST"
    --dev /dev --proc /proc --tmpfs /tmp
    --ro-bind /nix /nix
    --symlink "$W_SYS" /run/current-system
    --symlink "$W_SH" /bin/sh
    --symlink "$W_ENV" /usr/bin/env
    --ro-bind /etc/passwd /etc/passwd --ro-bind /etc/group /etc/group
    --ro-bind "$W_RUSTUP" "$HOME_RUSTUP"
    --ro-bind "$WD/imm$IMM" "$IMM"
    --clearenv --setenv HOME "$HOME" --setenv USER "$USER" --setenv LANG C.UTF-8
    --setenv PATH /run/current-system/sw/bin
    --chdir "$PROJ")
  NS=(nice -n 10 "${NS_BASE[@]}" --die-with-parent --bind "$WD/mut$PROJ" "$PROJ")
  NS_LOCAL=(nice -n 10 "${NS_BASE[@]}" --die-with-parent --bind "$WD/local" "$PROJ")
}
ns() { was "${NS[@]}" -- "$@"; }

# ---------- checks ----------
sftp_batch() { sftp -q -b - -D "$1" 2>&1; }

check_confined_export() {
  local out
  out=$(echo "get $PROJ/src/lib.rs $RUN/got.rs" | sftp_batch "$RUN/sftp-mut") || { echo "lib.rs not served: $out"; return 1; }
  ! echo "get $OUTSIDE/s.txt $RUN/leak" | sftp_batch "$RUN/sftp-mut" >/dev/null || { echo "outside file readable"; return 1; }
  ! echo "get $PROJ/escape $RUN/leak" | sftp_batch "$RUN/sftp-mut" >/dev/null || { echo "symlink escape readable"; return 1; }
  ! echo "get $HOME/.ssh/known_hosts $RUN/leak" | sftp_batch "$RUN/sftp-mut" >/dev/null || { echo "~/.ssh readable"; return 1; }
  ! echo "get /etc/hosts $RUN/leak" | sftp_batch "$RUN/sftp-mut" >/dev/null || { echo "/etc readable"; return 1; }
  ! echo "put $RUN/got.rs $IMM/new.rs" | sftp_batch "$RUN/sftp-imm" >/dev/null || { echo "ro root writable"; return 1; }
  [[ ! -e $RUN/leak && ! -e $IMM/new.rs ]] || { echo "leak file exists"; return 1; }
  # Same view from the worker side, through the mounts.
  was sh -c 'test -r "$1$2/src/lib.rs" && ! test -e "$1$3/s.txt" && ! test -e "$1$4/.ssh" && ! test -e "$1/etc/hosts" && ! touch "$5$6/new.rs" 2>/dev/null' \
    sh "$WD/mut" "$PROJ" "$OUTSIDE" "$HOME" "$WD/imm" "$IMM" || { echo "worker view wrong"; return 1; }
}

check_one_connection() {
  local mpid pids p n
  mpid=$(master_pid); [[ -n $mpid ]] || { echo "no master"; return 1; }
  pids=$(pgrep -u "$USER" -f -- "$CTL" || true)
  for p in $pids; do
    n=$(ss -tnpH state established dst "$W" 2>/dev/null | grep -c "pid=$p," || true)
    if [[ $p == "$mpid" ]]; then
      [[ $n -eq 1 ]] || { echo "master holds $n TCP connections"; return 1; }
    else
      [[ $n -eq 0 ]] || { echo "ssh pid $p opened its own TCP connection"; return 1; }
    fi
  done
  wsh grep -q " $WD/mut fuse.sshfs " /proc/self/mounts || { echo "mut not mounted"; return 1; }
  wsh grep -q " $WD/imm fuse.sshfs " /proc/self/mounts || { echo "imm not mounted"; return 1; }
}

check_worker_user() {
  local want owner h0 h1
  want=$([[ $WORKER_USER == agents ]] && echo agents || echo "$USER")
  owner=$(wsh sh -c 'ps -o user= -p $(pgrep -f "^$1 .* $2/mut\$") | sort -u' sh "$SSHFS" "$WD")
  [[ $owner == "$want" ]] || { echo "sshfs runs as '$owner', want $want"; return 1; }
  head -c 10M /dev/urandom >"$RUN/rnd"
  h0=$(sha256sum <"$RUN/rnd" | cut -d' ' -f1)
  h1=$(was cat <"$RUN/rnd" | sha256sum | cut -d' ' -f1)
  [[ $h0 == "$h1" ]] || { echo "home->worker->home stdio mangled"; return 1; }
  h1=$(was sh -c 'sha256sum | cut -d" " -f1' <"$RUN/rnd")
  [[ $h0 == "$h1" ]] || { echo "home->worker stdio mangled"; return 1; }
  h0=$(was sh -c 'head -c 10M /dev/urandom >"$1/rnd" && sha256sum <"$1/rnd" | cut -d" " -f1' sh "$WD")
  h1=$(was cat "$WD/rnd" | sha256sum | cut -d' ' -f1)
  [[ $h0 == "$h1" ]] || { echo "worker->home stdout mangled"; return 1; }
  h1=$(was sh -c 'cat "$1/rnd" >&2' sh "$WD" 2>&1 >/dev/null | sha256sum | cut -d' ' -f1)
  [[ $h0 == "$h1" ]] || { echo "worker->home stderr mangled"; return 1; }
  # Under sudo the child's stdio are the caller's 0600 pipes, so reopening
  # /dev/stdout fails. A pipe the worker user creates itself is reopenable.
  [[ $(was sh -c 'sh -c "echo ok >/dev/stdout" | cat') == ok ]] || { echo "/dev/stdout on own pipe failed"; return 1; }
}

check_closed_ns() {
  local out
  out=$(ns sh -c '
    echo "uid=$(id -u) gid=$(id -g) host=$(uname -n)"
    (exec 3<>/dev/tcp/$1/22) 2>/dev/null && echo NET_OPEN
    echo "ifaces=$(tail -n +3 /proc/net/dev | cut -d: -f1 | tr -d " " | tr "\n" ,)"
    echo "home=$(ls -A "$HOME" | tr "\n" ,)"
    for p in "$HOME/.ssh" /home/agents /var /srv /etc/shadow /etc/ssh "$2"; do test -e "$p" && echo "VISIBLE $p"; done
    rustc -vV | sed -n "s/^commit-hash: /rustc=/p"
  ' sh "$W" "$OUTSIDE")
  echo "$out"
  grep -qx "uid=$HOME_UID gid=$HOME_GID host=$HOME_HOST" <<<"$out" || { echo "identity wrong"; return 1; }
  ! grep -q NET_OPEN <<<"$out" || { echo "network reachable"; return 1; }
  grep -qx "ifaces=lo," <<<"$out" || { echo "interfaces beyond lo"; return 1; }
  grep -qx "home=.rustup,xcom-bench," <<<"$out" || { echo "home dir shows more than binds"; return 1; }
  ! grep -q VISIBLE <<<"$out" || { echo "path outside binds visible"; return 1; }
  grep -qx "rustc=$(rustc -vV | sed -n 's/^commit-hash: //p')" <<<"$out" || { echo "rustc fingerprint differs"; return 1; }
}

check_coherence() {
  local f=$PROJ/coh/f i got miss=$PROJ/coh/late
  # A miss looked up remotely must not be cached as a negative entry.
  ns test ! -e "$miss" || { echo "late file exists early"; return 1; }
  echo late >"$miss"
  got=$(ns cat "$miss") && [[ $got == late ]] || { echo "negative entry cached"; return 1; }
  # Same-size rewrites within one second: the next remote process sees each one.
  for i in 1 2 3 4 5 6 7 8; do
    echo "v$i-$RANDOM$RANDOM" | head -c 8 >"$f"
    got=$(ns cat "$f")
    [[ $got == "$(cat "$f")" ]] || { echo "stale read at $i: '$got' vs '$(cat "$f")'"; return 1; }
  done
  # Remote write is at home while the process still runs, and after it exits.
  coproc WR { ns sh -c 'echo line1 >>coh/w; echo READY; read -r _; echo line2 >>coh/w; echo DONE'; }
  local line
  read -r -t 20 line <&"${WR[0]}" && [[ $line == READY ]] || { echo "writer did not start"; return 1; }
  [[ $(cat "$PROJ"/coh/w) == line1 ]] || { echo "write not at home while running"; return 1; }
  echo go >&"${WR[1]}"
  read -r -t 20 line <&"${WR[0]}" && [[ $line == DONE ]] || { echo "writer did not finish"; return 1; }
  wait "$WR_PID" 2>/dev/null || true
  [[ $(cat "$PROJ"/coh/w) == $'line1\nline2' ]] || { echo "write not at home after exit"; return 1; }
}

lib_cmd() { echo rustc --crate-name x --crate-type lib --edition 2021 --cap-lints allow -C opt-level=3 "$1" -o "$PROJ/out/libx.rlib"; }
read -ra LIB_CMD < <(lib_cmd "$PROJ/src/lib.rs")
read -ra IMM_LIB_CMD < <(lib_cmd "$IMM/src/lib.rs")
BIN_CMD=(rustc --crate-name hello --crate-type bin --edition 2021 -C opt-level=3
  -C linker=clang -C link-arg=-fuse-ld=mold --extern x="$PROJ/out/libx.rlib"
  "$PROJ/bin/main.rs" -o "$PROJ/out/hello")

check_compile() {
  rm -f "$PROJ"/out/* "$REF"/*
  (cd "$PROJ" && nice -n 10 "${LIB_CMD[@]}" && nice -n 10 "${BIN_CMD[@]}") || { echo "home compile failed"; return 1; }
  mv "$PROJ"/out/libx.rlib "$PROJ"/out/hello "$REF"/
  ns "${LIB_CMD[@]}" || { echo "remote lib compile failed"; return 1; }
  ns "${BIN_CMD[@]}" || { echo "remote link failed"; return 1; }
  cmp "$REF"/libx.rlib "$PROJ"/out/libx.rlib || return 1
  cmp "$REF"/hello "$PROJ"/out/hello || return 1
  [[ $(ns "$PROJ"/out/hello) == "Some(2)" && $("$REF"/hello) == "Some(2)" ]] || { echo "hello output wrong"; return 1; }
}

# Rule 3: an orphan writer on the worker loses the mount when the master dies.
check_kill_master() {
  local mpid n1 n2 wlog
  rm -f "$PROJ"/kill/*
  # No --die-with-parent: the writer is a true orphan that outlives the ssh channel.
  was sh -c 'exec "$@" >"$0" 2>&1 </dev/null' "$WD/writer.log" \
    setsid -f nice -n 10 "${NS_BASE[@]}" --bind "$WD/mut$PROJ" "$PROJ" -- \
    sh -c 'i=0; while :; do i=$((i+1)); if echo $i >>kill/out; then echo ok $i; else echo fail $i; fi; sleep 0.2; done' "xcom-m2-writer $WD"
  for _ in $(seq 50); do [[ $(wc -l <"$PROJ"/kill/out 2>/dev/null || echo 0) -ge 3 ]] && break; sleep 0.2; done
  [[ $(wc -l <"$PROJ"/kill/out) -ge 3 ]] || { echo "writer never wrote"; return 1; }
  mpid=$(master_pid)
  kill -9 "$mpid"
  MASTER_UP=0
  sleep 3
  n1=$(wc -l <"$PROJ"/kill/out); sleep 2; n2=$(wc -l <"$PROJ"/kill/out)
  [[ $n1 == "$n2" ]] || { echo "writes still reach home after master death ($n1 -> $n2)"; return 1; }
  wlog=$(wfresh sh -c 'tail -n 3 "$1"' sh "$WD/writer.log")
  grep -q '^fail' <<<"$wlog" || { echo "writer log shows no failed write: $wlog"; return 1; }
  ! wfresh sh -c 'echo x >"$1"' sh "$WD/mut$PROJ/kill/new" 2>/dev/null || { echo "new write into dead mount succeeded"; return 1; }
  [[ ! -e $PROJ/kill/new ]] || { echo "new write reached home"; return 1; }
  echo "master pid $mpid killed; home lines frozen at $n2; worker: $(tr '\n' ' ' <<<"$wlog")"
}

# ---------- measurements ----------
PY_FILEOPS='
import os, sys, time, statistics as st
root = sys.argv[1]
names = [os.path.join(root, "many", "f%04d" % i) for i in range(1000)]
def p90(v): v = sorted(v); return v[int(0.9 * (len(v) - 1))]
def lat(op):
    t = []
    for n in names:
        a = time.perf_counter_ns(); op(n); t.append(time.perf_counter_ns() - a)
    return "%.0f %.0f" % (st.median(t) / 1e3, p90(t) / 1e3)
def readsmall(n):
    fd = os.open(n, os.O_RDONLY); os.read(fd, 4096); os.close(fd)
print("stat_cold_us", lat(os.stat))
print("stat_warm_us", lat(os.stat))
print("open_read_4k_us", lat(readsmall))
for label in ("cold", "warm"):
    a = time.perf_counter(); n = 0
    with open(os.path.join(root, "big.bin"), "rb", buffering=0) as f:
        while True:
            b = f.read(1 << 20)
            if not b: break
            n += len(b)
    print("seq_read_%s_MBps" % label, "%.1f" % (n / (time.perf_counter() - a) / 1e6))
'

median() { sort -n | awk '{v[NR]=$1} END {print (NR%2 ? v[(NR+1)/2] : (v[NR/2]+v[NR/2+1])/2)}'; }
now() { echo "$EPOCHREALTIME"; }
elapsed() { awk -v a="$1" -v b="$2" 'BEGIN{printf "%.3f", b-a}'; }
# Time a command inside the namespace, from inside it (excludes ssh, sudo and bwrap start).
ns_time() { ns bash -c 's=$EPOCHREALTIME; "$@" || exit 1; e=$EPOCHREALTIME; awk -v a=$s -v b=$e "BEGIN{printf \"%.3f\", b-a}"' t "$@"; }

run_measurements() {
  local cls line key rest
  : >"$BENCH/m2-measure.tsv"
  measure load_home "$(cut -d' ' -f1-3 /proc/loadavg | tr ' ' /)" "1/5/15min"
  measure load_worker "$(wsh cut -d' ' -f1-3 /proc/loadavg | tr ' ' /)" "1/5/15min"
  for cls in mut imm; do
    local root=$PROJ; [[ $cls == imm ]] && root=$IMM
    while read -r key rest; do
      measure "${cls}_$key" "${rest// //}" "$([[ $key == *_us ]] && echo median/p90_us || echo MB/s)"
    done < <(ns python3 -c "$PY_FILEOPS" "$root")
  done
  # rustc lib compile, 5 interleaved rounds: home plain, remote over mut, remote with
  # source on imm, worker-local copy in the same namespace (the tax denominator).
  was sh -c 'mkdir -p "$1"/local/out "$1"/local/src && cp -r "$2"/src/. "$1"/local/src/' sh "$WD" "$WD/mut$PROJ"
  local -a t_home t_mut t_mut_e2e t_imm t_local
  local i s e
  for i in 1 2 3 4 5; do
    s=$(now); (cd "$PROJ" && nice -n 10 "${LIB_CMD[@]}"); e=$(now); t_home+=("$(elapsed "$s" "$e")")
    s=$(now); t_mut+=("$(ns_time "${LIB_CMD[@]}")"); e=$(now); t_mut_e2e+=("$(elapsed "$s" "$e")")
    t_imm+=("$(ns_time "${IMM_LIB_CMD[@]}")")
    t_local+=("$(was "${NS_LOCAL[@]}" -- bash -c 's=$EPOCHREALTIME; "$@" || exit 1; e=$EPOCHREALTIME; awk -v a=$s -v b=$e "BEGIN{printf \"%.3f\", b-a}"' t "${LIB_CMD[@]}")")
  done
  measure rustc_lib_home_plain "$(printf '%s\n' "${t_home[@]}" | median)" "s median of ${t_home[*]}"
  measure rustc_lib_remote_mut "$(printf '%s\n' "${t_mut[@]}" | median)" "s median of ${t_mut[*]}"
  measure rustc_lib_remote_mut_end_to_end "$(printf '%s\n' "${t_mut_e2e[@]}" | median)" "s median of ${t_mut_e2e[*]} (ssh+sudo+bwrap+rustc)"
  measure rustc_lib_remote_imm_src "$(printf '%s\n' "${t_imm[@]}" | median)" "s median of ${t_imm[*]}"
  measure rustc_lib_worker_local "$(printf '%s\n' "${t_local[@]}" | median)" "s median of ${t_local[*]}"
  s=$(now); dd if=/dev/zero bs=1M count=500 status=none | wsh sh -c 'cat >/dev/null'; e=$(now)
  measure ssh_channel_home_to_worker "$(awk -v t="$(elapsed "$s" "$e")" 'BEGIN{printf "%.1f", 524.288/t}')" "MB/s (500 MiB)"
  s=$(now); wsh sh -c 'head -c 524288000 /dev/zero' >/dev/null; e=$(now)
  measure ssh_channel_worker_to_home "$(awk -v t="$(elapsed "$s" "$e")" 'BEGIN{printf "%.1f", 524.288/t}')" "MB/s (500 MiB)"
}

# ---------- main ----------
log "fixtures under $BENCH"
make_fixtures
getent passwd "$HOME_UID" >"$RUN/passwd"
write_sftp_launcher "$RUN/sftp-mut" rw "$PROJ"
write_sftp_launcher "$RUN/sftp-imm" ro "$IMM"
open_master
read -r W_SYS W_SH W_ENV < <(wsh sh -c 'echo $(readlink /run/current-system) $(readlink -f /bin/sh) $(readlink -f /usr/bin/env)')
read -r W_HOME < <(was sh -c 'echo $HOME')
W_RUSTUP=$W_HOME/.rustup
WD=/tmp/xcom-m2-$(was id -un)
SSHFS=$(wsh nix build nixpkgs#sshfs --no-link --print-out-paths | grep -v -- -man$)/bin/sshfs
log "worker $W as $WORKER_USER, dir $WD, sshfs $SSHFS"
was sh -c "$WORKER_CLEAN" sh "$WD"
# fusermount3 needs write access to the mount point, so it cannot be made read-only.
# An unmounted point is empty: the bind sources under it are missing and bwrap fails.
was sh -c 'mkdir -p "$1/mut" "$1/imm" && chmod 700 "$1" "$1/mut" "$1/imm"' sh "$WD"
mount_class mut "$MUT_OPTS" "$RUN/sftp-mut"
mount_class imm "$IMM_OPTS" "$RUN/sftp-imm"
build_ns

check 1 "confined export: only exported roots visible, ro root read-only" check_confined_export
check 2a "one connection: both sshfs streams ride the ssh master, no new TCP" check_one_connection
check 3 "worker user $WORKER_USER: owns the FUSE mounts; 10 MB binary stdio intact both ways" check_worker_user
check 4 "closed namespace: uid/gid/hostname of home, no network, no worker files" check_closed_ns
check 5 "coherence: home writes seen by next remote process; remote writes at home while running" check_coherence
check 6 "real compile: rlib and mold-linked binary byte-identical to home" check_compile
if [[ $MEASURE == 1 ]]; then run_measurements; fi
check 2b "master killed: orphan writer on worker can no longer write home" check_kill_master

if [[ $FAILS -eq 0 ]]; then echo "ALL PASS"; else echo "$FAILS FAILED"; fi
[[ $FAILS -eq 0 ]]
