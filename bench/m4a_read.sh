#!/usr/bin/env bash
# M4a: the xcomfs read path. Run on the home box from the repository root:
#   bench/m4a_read.sh WORKER_IP     worker over ssh, as `agents` (from mac-laptop: ssh -A workstation-b)
#   bench/m4a_read.sh loopback      both sides on this box, as this user
# Checks, one PASS or FAIL line each; exits 0 only if every check passes:
#   1  a home write is seen by the next remote process, same-size rewrites in one second included
#   1a-1c  the negative controls: each broken variant must fail check 1
#   1d the same check with no lease at all (every call asked at home) passes
#   2  orphan: after the link dies, the mount is gone and an orphan's reads fail
#   3  second-pass stat median is 20 us or less over 1000 files in a leased directory
#   4  home requests for a warm rustc compile of a small crate (bound 50 until M0 gives N)
#   5  symlinks in an export are left out, never followed (rule 7)
#   6  writes fail with EROFS
# MEASURE lines carry the numbers and the load at the time; they also go to
# ~/xcom-bench/m4a/m4a-measure.tsv. Safe to rerun: fixed paths, cleanup before and after.
set -uo pipefail

[[ $# -eq 1 ]] || { echo "usage: $0 WORKER_IP|loopback" >&2; exit 2; }
W=$1
repo=$(cd "$(dirname "$0")/.." && pwd)
BENCH=$HOME/xcom-bench/m4a
PROJ=$BENCH/proj
RUN=$BENCH/run
SOCK=$RUN/sock
REQLOG=$RUN/requests.tsv
FAILS=0
SPID=

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=3 -o ControlPath=none)
# workstation-b has no host key for the worker's LAN IP; M2 pinned it here.
[[ -f $HOME/xcom-bench/m2/known_hosts ]] && SSH_OPTS+=(-o UserKnownHostsFile="$HOME/xcom-bench/m2/known_hosts")

if [[ $W == loopback ]]; then
  WD=$RUN/worker
  X_WORKER=$repo/target/x86_64-unknown-linux-musl/release/xcom
  WORKER_HOME=$HOME
else
  WD=/tmp/xcom-m4a-agents
  X_WORKER=/tmp/xcom-m4a-bin/xcom
  WORKER_HOME=/home/agents
fi
X=$repo/target/x86_64-unknown-linux-musl/release/xcom
MNT=$WD/view
V=$MNT   # home path P is at $V$P on the worker

q() { printf '%q ' "$@"; }
# Run argv on the worker as the worker user, outside xcom.
wrun() {
  if [[ $W == loopback ]]; then "$@"; else ssh "${SSH_OPTS[@]}" -T "$W" -- "$(q sudo -n -u agents "$@")"; fi
}
# Run argv as a placed process: stub, session, spawn frame, worker agent.
xexec() { (cd /tmp && XCOM_SOCK=$SOCK "$X" exec "$@"); }
log() { echo "m4a: $*" >&2; }
load_of() {
  if [[ $1 == home || $W == loopback ]]; then cut -d' ' -f1 /proc/loadavg
  else ssh "${SSH_OPTS[@]}" "$W" cat /proc/loadavg | cut -d' ' -f1; fi
}
measure() {
  local line="$1 $2 (load home $(load_of home)/$(nproc), worker $(load_of worker))"
  echo "MEASURE $line" >&3
  printf '%s\t%s\t%s\n' "$1" "$2" "$(date -Is)" >>"$BENCH/m4a-measure.tsv"
}
check() {
  local id=$1 desc=$2 out; shift 2
  if out=$("$@" 2>&1); then
    echo "PASS $id $desc${out:+ ($(tail -n 1 <<<"$out"))}"
  else
    echo "FAIL $id $desc: $(tail -n 4 <<<"$out" | tr '\n' ' ')"
    FAILS=$((FAILS + 1))
  fi
}
# Passes when the check it wraps fails: a negative control.
must_fail() {
  local out
  if out=$("$@" 2>&1); then echo "the broken variant passed: $out"; return 1; fi
  echo "fails as it must: $(tail -n 1 <<<"$out")"
}

# ---------- setup and cleanup ----------
# Each pattern starts with a bracket, so it never matches the command line
# of the shell, sudo or pgrep that carries it.
WORKER_CLEAN='m=$1
pkill -f "[x]com-m4a-orphan" 2>/dev/null
pkill -f "[f]s-worker --stdio --mount $m" 2>/dev/null
sleep 0.2
grep -q " $m fuse" /proc/self/mounts && fusermount3 -uz "$m"
exit 0'

stop_session() {
  [[ -n $SPID ]] || return 0
  kill -TERM "$SPID" 2>/dev/null
  wait "$SPID" 2>/dev/null
  SPID=
  wrun sh -c "$WORKER_CLEAN" sh "$MNT" >/dev/null 2>&1
}

cleanup() {
  stop_session
  wrun sh -c "$WORKER_CLEAN" sh "$MNT" >/dev/null 2>&1
}
trap cleanup EXIT

build_and_push() {
  (cd "$repo" && nice -n 10 cargo build --release --target x86_64-unknown-linux-musl) >&2 || return 1
  [[ $W == loopback ]] && return 0
  ssh "${SSH_OPTS[@]}" "$W" 'mkdir -p -m 755 /tmp/xcom-m4a-bin && cat >/tmp/xcom-m4a-bin/xcom.new &&
    chmod 755 /tmp/xcom-m4a-bin/xcom.new && mv /tmp/xcom-m4a-bin/xcom.new /tmp/xcom-m4a-bin/xcom' <"$X"
}

make_tree() {
  rm -rf "$PROJ" "$RUN"
  mkdir -p "$PROJ"/{coh,many,sym,crate/dep/src,crate/app/src,crate/out} "$RUN"
  local i
  for i in $(seq -f '%04g' 0 999); do printf 'x%.0s' {1..64} >"$PROJ/many/f$i"; done
  echo regular >"$PROJ/sym/regular"
  ln -s /etc/passwd "$PROJ/sym/escape"
  ln -s regular "$PROJ/sym/inside"
  ln -s / "$PROJ/sym/rootdir"
  cat >"$PROJ/crate/dep/src/lib.rs" <<'RS'
pub fn twice(x: u32) -> u32 { x * 2 }
RS
  cat >"$PROJ/crate/app/src/lib.rs" <<'RS'
mod a;
mod b;
pub fn run() -> u32 { a::one() + b::two() }
RS
  echo 'pub fn one() -> u32 { dep::twice(1) }' >"$PROJ/crate/app/src/a.rs"
  echo 'pub fn two() -> u32 { dep::twice(2) }' >"$PROJ/crate/app/src/b.rs"
  rustc --edition 2021 --crate-name dep --crate-type rlib "$PROJ/crate/dep/src/lib.rs" \
    --out-dir "$PROJ/crate/out" || return 1
}

# start_session [FAULTS]: a fresh worker and mount for each variant.
start_session() {
  stop_session
  rm -f "$SOCK"
  local faults=()
  [[ -n ${1:-} ]] && faults=(--fault "$1")
  local worker
  if [[ $W == loopback ]]; then
    worker=("$X_WORKER" fs-worker --stdio --mount "$MNT")
  else
    wrun mkdir -p -m 700 "$WD"
    worker=(ssh "${SSH_OPTS[@]}" -T "$W" -- "$(q sudo -n -u agents "$X_WORKER" fs-worker --stdio --mount "$MNT")")
  fi
  # Read-only: the read path is under test here; bench/m4b_write.sh covers writes.
  "$X" fs-session --export "$PROJ:ro" --socket "$SOCK" --log "$REQLOG" "${faults[@]}" -- "${worker[@]}" &
  SPID=$!
  local _
  for _ in $(seq 300); do [[ -S $SOCK ]] && return 0; sleep 0.1; done
  echo "session did not come up" >&2
  return 1
}

# ---------- checks ----------
# M2 check 5 on xcomfs, in two parts that the controls also run alone.
check_stale() { check_miss && check_rewrites; }

# A remote miss, then the same name created at home: the next process sees it.
check_miss() {
  local late=$PROJ/coh/late-$RANDOM got
  xexec test ! -e "$V$late" || { echo "late file exists early"; return 1; }
  echo late >"$late"
  got=$(xexec cat "$V$late" 2>&1) && [[ $got == late ]] || { echo "negative entry cached: '$got'"; return 1; }
}

# Eight same-size rewrites of one file at home, each read by a new remote process.
check_rewrites() {
  local f=$PROJ/coh/f got i t0 t1 gap maxgap=0
  printf 'v0-00000' >"$f"
  got=$(xexec cat "$V$f") && [[ $got == v0-00000 ]] || { echo "first read: '$got'"; return 1; }
  t0=$EPOCHREALTIME
  for i in 1 2 3 4 5 6 7 8; do
    printf 'v%d-%05d' "$i" $((RANDOM % 100000)) >"$f"
    got=$(xexec cat "$V$f")
    [[ $got == "$(cat "$f")" ]] || { echo "stale read at $i: '$got' vs '$(cat "$f")'"; return 1; }
    t1=$EPOCHREALTIME
    gap=$(awk -v a="$t0" -v b="$t1" 'BEGIN{printf "%.3f", b-a}')
    awk -v g="$gap" -v m="$maxgap" 'BEGIN{exit !(g>m)}' && maxgap=$gap
    t0=$t1
  done
  awk -v m="$maxgap" 'BEGIN{exit !(m<1)}' || { echo "rewrites were $maxgap s apart, not within one second"; return 1; }
  echo "8 same-size rewrites, at most ${maxgap}s apart, each read fresh"
}

check_erofs() {
  local out
  out=$(xexec sh -c 'echo x >"$1"' sh "$V$PROJ/coh/new" 2>&1) && { echo "write succeeded"; return 1; }
  grep -q 'Read-only file system' <<<"$out" || { echo "unexpected error: $out"; return 1; }
  [[ ! -e $PROJ/coh/new ]] || { echo "file reached home"; return 1; }
  echo "EROFS"
}

check_symlinks() {
  local listing
  listing=$(xexec ls -A "$V$PROJ/sym") || return 1
  [[ $listing == regular ]] || { echo "listing shows links: $(tr '\n' ' ' <<<"$listing")"; return 1; }
  for link in escape inside rootdir rootdir/etc/passwd; do
    ! xexec cat "$V$PROJ/sym/$link" >/dev/null 2>&1 || { echo "$link was followed"; return 1; }
  done
  [[ $(xexec cat "$V$PROJ/sym/regular") == regular ]] || { echo "regular file unreadable"; return 1; }
  echo "links left out; escape, inside, rootdir refused"
}

PY_STAT='
import os, sys, time, statistics as st
names = [os.path.join(sys.argv[1], "f%04d" % i) for i in range(1000)]
def p90(v): v = sorted(v); return v[int(0.9 * (len(v) - 1))]
def lat():
    t = []
    for n in names:
        a = time.perf_counter_ns(); os.stat(n); t.append(time.perf_counter_ns() - a)
    return "%.1f %.1f" % (st.median(t) / 1e3, p90(t) / 1e3)
print("first", lat())
print("second", lat())
'

check_stat() {
  local out first second
  out=$(xexec python3 -c "$PY_STAT" "$V$PROJ/many") || { echo "$out"; return 1; }
  first=$(awk '$1=="first"{print $2" "$3}' <<<"$out")
  second=$(awk '$1=="second"{print $2" "$3}' <<<"$out")
  measure stat_first_pass_median_p90_us "${first// //}"
  measure stat_second_pass_median_p90_us "${second// //}"
  awk -v m="${second%% *}" 'BEGIN{exit !(m<=20)}' || { echo "second-pass median ${second%% *} us > 20"; return 1; }
  echo "second pass median/p90 ${second// //} us, first ${first// //} us"
}

requests() { sleep 0.3; grep -cE '^(dir|get)' "$REQLOG" 2>/dev/null || echo 0; }

check_requests() {
  local out=$WD/out before cold warm
  local compile=(env HOME="$WORKER_HOME" rustc --edition 2021 --crate-name app --crate-type lib
    -L "dependency=$V$PROJ/crate/out" --extern "dep=$V$PROJ/crate/out/libdep.rlib"
    "$V$PROJ/crate/app/src/lib.rs" --out-dir "$out")
  wrun mkdir -p "$out"
  before=$(requests)
  xexec "${compile[@]}" || { echo "cold compile failed"; return 1; }
  cold=$(( $(requests) - before ))
  before=$(requests)
  xexec "${compile[@]}" || { echo "warm compile failed"; return 1; }
  warm=$(( $(requests) - before ))
  measure rustc_small_crate_home_requests_cold "$cold"
  measure rustc_small_crate_home_requests_warm "$warm"
  (( warm <= 50 )) || { echo "warm compile made $warm home requests"; return 1; }
  echo "home requests: cold $cold, warm $warm"
}

# Rule 3 for xcomfs: an orphan that outlives the agent loses the mount
# when the link dies (the ssh connection; in loopback, the worker process).
check_orphan() {
  local f=$PROJ/coh/f link n lines
  local loop=': xcom-m4a-orphan; while :; do if cat "$0" >/dev/null 2>&1; then echo ok; else echo fail; fi; sleep 0.2; done'
  xexec sh -c 'setsid -f sh -c "$0" "$1" >"$2" 2>&1 </dev/null' "$loop" "$V$f" "$WD/orphan.log" ||
    { echo "orphan did not start"; return 1; }
  for n in $(seq 50); do
    lines=$(wrun sh -c 'grep -c ok "$1" 2>/dev/null' sh "$WD/orphan.log")
    [[ ${lines:-0} -ge 3 ]] && break
    sleep 0.2
  done
  [[ ${lines:-0} -ge 3 ]] || { echo "orphan never read"; return 1; }
  link=$(pgrep -P "$SPID" | head -n 1)
  [[ -n $link ]] || { echo "no link process under the session"; return 1; }
  kill -9 "$link"
  wait "$SPID" 2>/dev/null
  SPID=
  sleep 3
  # Over ssh the worker sees end of stream and unmounts. A killed loopback
  # worker leaves the mount listed but dead (ENOTCONN); the read below decides.
  if [[ $W != loopback ]]; then
    ! wrun grep -q " $MNT fuse" /proc/self/mounts || { echo "mount still listed"; return 1; }
  fi
  ! wrun pgrep -f "[f]s-worker --stdio --mount $MNT" >/dev/null || { echo "fs-worker still running"; return 1; }
  ! wrun cat "$V$f" >/dev/null 2>&1 || { echo "file still readable through the mount"; return 1; }
  [[ $(wrun tail -n 1 "$WD/orphan.log") == fail ]] || { echo "orphan still reads"; return 1; }
  echo "link pid $link killed: mount gone, worker exited, orphan reads fail"
}

# ---------- main ----------
exec 3>&1   # MEASURE lines reach stdout even from inside a check
mkdir -p "$BENCH"
: >"$BENCH/m4a-measure.tsv"
log "worker $W; home $(hostname), load $(load_of home) on $(nproc) threads"
cleanup
build_and_push || { echo "FAIL 0 build and push"; exit 1; }
make_tree || { echo "FAIL 0 home tree"; exit 1; }
measure load_at_start "home $(load_of home), worker $(load_of worker)"

start_session || { echo "FAIL 0 session start"; exit 1; }
check 3 "second-pass stat median <= 20 us over 1000 files, leased" check_stat
check 1 "home writes seen by the next remote process, same-size rewrites in 1 s" check_stale
check 6 "writes fail with EROFS" check_erofs
check 5 "symlinks left out and never followed (rule 7)" check_symlinks
check 4 "home requests for a warm rustc compile of a small crate" check_requests

# Home's service time per request, over the default session above.
for op in dir get; do
  measure "home_${op}_requests_count_median_p90_us" "$(awk -v op=$op '$1==op{print $2}' "$REQLOG" | sort -n |
    awk '{v[NR]=$1} END {if (NR) printf "%d/%d/%d", NR, v[int((NR+1)/2)], v[int(0.9*(NR-1))+1]; else print "0"}')"
done

start_session no-invalidate &&
  check 1a "control: no invalidation, rewrites" must_fail check_rewrites &&
  check 1a "control: no invalidation, miss" must_fail check_miss
start_session no-drain &&
  check 1b "control: no drain before spawn, rewrites" must_fail check_rewrites &&
  check 1b "control: no drain before spawn, miss" must_fail check_miss
start_session no-lease,coarse-validator && check 1c "control: no lease, 1 s validator, rewrites" must_fail check_rewrites
start_session no-lease && check 1d "no lease, ns validator: every call at home" check_stale

start_session && check 2 "orphan: link killed, mount gone, orphan reads fail" check_orphan

measure load_at_end "home $(load_of home), worker $(load_of worker)"
[[ $FAILS -eq 0 ]] && echo "m4a: all checks pass" || echo "m4a: $FAILS check(s) failed"
exit $(( FAILS > 0 ))
