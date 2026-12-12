#!/usr/bin/env bash
# M4b: the xcomfs write path. Run on the home box from the repository root,
# with a forwarded ssh agent (from mac-laptop: ssh -A workstation-b):
#   bench/m4b_write.sh WORKER_IP
# Every remote process runs in the closed namespace of the M2 findings (bench/m2_namespace.sh),
# with the sources (read-only exports) and the output tree (writable) bound
# from the xcomfs mount at home's paths. Checks, one PASS or FAIL line each:
#   1   memchr rlib byte-identical to home's plain compile; nothing else left in its
#       output directory; no read of an output file crossed back to the worker
#   2   mold-linked binary byte-identical; mold's shared writable mapping seen in strace
#   2b  a file written through a shared mapping after its last close, then renamed, is whole at home
#   3   symlink, hard link, fifo, device node, setuid and setgid attempts fail, writes
#       to the sources fail with EROFS, and the home tree is unchanged
#   4   ordering, 50 times: when home reads a remote process's "done" line on stderr,
#       the file written before it is complete at home
#   5   tax: 10 interleaved pairs, memchr compile placed (xcomfs) and local (worker
#       disk, same namespace). Pass bar: median ratio 1.15. A miss prints TAX MISS
#       with a breakdown and does not fail the run (both boxes carry foreign load)
#   6   2000 files written into one directory (by a remote process, and by home),
#       then lookups and a listing from a second remote process: home requests stay small
#   7   a put home cannot apply (its directory made unwritable while the file is open)
#       ends the writer with the session-lost error, and the session places nothing more
# MEASURE lines go to stdout and ~/xcom-bench/m4b/m4b-measure.tsv; per-run tax rows to
# ~/xcom-bench/m4b/tax.tsv. Exits 0 when checks 1-4, 6 and 7 pass. Safe to rerun.
set -uo pipefail

[[ $# -eq 1 ]] || { echo "usage: $0 WORKER_IP" >&2; exit 2; }
W=$1
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BENCH=$HOME/xcom-bench/m4b
PROJ=$BENCH/proj
REF=$BENCH/ref
RUN=$BENCH/run
SOCK=$RUN/sock
REQLOG=$RUN/requests.tsv
TAX=$BENCH/tax.tsv
FAILS=0
SPID=
CRATE_SRC=$(ls -d "$HOME"/.cargo/registry/src/*/memchr-2.8.3 | head -n1)
HOME_UID=$(id -u)
HOME_GID=$(id -g)
HOME_HOST=$(hostname)

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=3 -o ControlPath=none)
# workstation-b has no host key for the worker's LAN IP; M2 pinned it here.
[[ -f $HOME/xcom-bench/m2/known_hosts ]] && SSH_OPTS+=(-o UserKnownHostsFile="$HOME/xcom-bench/m2/known_hosts")

WD=/tmp/xcom-m4b-agents
X_WORKER=/tmp/xcom-m4b-bin/xcom
X=$repo/target/x86_64-unknown-linux-musl/release/xcom
MNT=$WD/view
V=$MNT   # home path P is at $V$P on the worker

LIB_CMD=(rustc --crate-name x --crate-type lib --edition 2021 --cap-lints allow -C opt-level=3
  "$PROJ/src/lib.rs" -o "$PROJ/out/lib/libx.rlib")
BIN_CMD=(rustc --crate-name hello --crate-type bin --edition 2021 -C opt-level=3
  -C linker=clang -C link-arg=-fuse-ld=mold --extern x="$PROJ/out/lib/libx.rlib"
  "$PROJ/bin/main.rs" -o "$PROJ/out/bin/hello")
# Wall time of "$@" inside the namespace, in seconds, on stdout.
TIMER='s=$EPOCHREALTIME; "$@" >/dev/null || exit 1; e=$EPOCHREALTIME; awk -v a="$s" -v b="$e" "BEGIN{printf \"%.3f\\n\", b-a}"'

q() { printf '%q ' "$@"; }
# Run argv on the worker as the worker user, outside xcom.
wrun() { ssh "${SSH_OPTS[@]}" -T "$W" -- "$(q sudo -n -u agents "$@")"; }
# Run argv as a placed process: stub, session, spawn frame, worker agent.
xexec() { (cd /tmp && XCOM_SOCK=$SOCK "$X" exec "$@"); }
# A placed process in the closed namespace, with the project from xcomfs ...
placed() { xexec "${NS[@]}" --bind "$V$PROJ" "$PROJ" -- "$@"; }
# ... or from a copy on the worker's own disk.
local_ns() { xexec "${NS[@]}" --bind "$WD/local" "$PROJ" -- "$@"; }
log() { echo "m4b: $*" >&2; }
now() { echo "$EPOCHREALTIME"; }
elapsed() { awk -v a="$1" -v b="$2" 'BEGIN{printf "%.3f", b-a}'; }
load_of() {
  if [[ $1 == home ]]; then cut -d' ' -f1 /proc/loadavg
  else ssh "${SSH_OPTS[@]}" "$W" cat /proc/loadavg | cut -d' ' -f1; fi
}
measure() {
  echo "MEASURE $1 $2" >&3
  printf '%s\t%s\t%s\n' "$1" "$2" "$(date -Is)" >>"$BENCH/m4b-measure.tsv"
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
# Request log lines so far; the session logs each request when it is done.
reqs_now() { sleep 0.3; wc -l <"$REQLOG"; }
# Requests logged after line $1: "N requests (op:count ...), home Xus, in B, out B".
reqs_since() {
  tail -n "+$(($1 + 1))" "$REQLOG" | awk -F'\t' '
    { n++; op[$1]++; us += $2; if ($1 == "get") gin += $3; if ($1 == "put") pout += $3 }
    END { for (o in op) ops = ops sprintf(" %s:%d", o, op[o]);
          printf "%d requests (%s ), home %dus, in %d B, out %d B\n", n, ops, us, gin, pout }'
}

# ---------- setup and cleanup ----------
# Each pattern starts with a bracket, so it never matches the command line
# of the shell, sudo or pgrep that carries it.
WORKER_CLEAN='m=$1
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
  ssh "${SSH_OPTS[@]}" "$W" 'mkdir -p -m 755 /tmp/xcom-m4b-bin && cat >/tmp/xcom-m4b-bin/xcom.new &&
    chmod 755 /tmp/xcom-m4b-bin/xcom.new && mv /tmp/xcom-m4b-bin/xcom.new /tmp/xcom-m4b-bin/xcom' <"$X"
}

# The closed namespace of the M2 findings (bench/m2_namespace.sh); the project bind is added per run.
build_ns() {
  local w_sys w_sh w_env
  read -r w_sys w_sh w_env < <(wrun sh -c 'echo $(readlink /run/current-system) $(readlink -f /bin/sh) $(readlink -f /usr/bin/env)')
  [[ -n $w_env ]] || return 1
  NS=(nice -n 10 bwrap --unshare-user --uid "$HOME_UID" --gid "$HOME_GID"
    --unshare-pid --unshare-net --unshare-uts --unshare-ipc --unshare-cgroup-try
    --hostname "$HOME_HOST" --die-with-parent
    --dev /dev --proc /proc --tmpfs /tmp --ro-bind /nix /nix
    --symlink "$w_sys" /run/current-system --symlink "$w_sh" /bin/sh --symlink "$w_env" /usr/bin/env
    --ro-bind /etc/passwd /etc/passwd --ro-bind /etc/group /etc/group
    --ro-bind /home/agents/.rustup "$HOME/.rustup"
    --clearenv --setenv HOME "$HOME" --setenv USER "$USER" --setenv LANG C.UTF-8
    --setenv PATH /run/current-system/sw/bin --chdir "$PROJ")
}

# Sources, the binary's main, an output tree, and home's own build of both
# artefacts at the same paths.
make_tree() {
  rm -rf "$PROJ" "$REF" "$RUN"
  mkdir -p "$PROJ"/{src,bin} "$PROJ"/out/{lib,bin,mmap,rule7,order,deps,home2k} "$REF" "$RUN"
  cp -r "$CRATE_SRC"/src/. "$PROJ"/src/
  printf 'fn main() { println!("{:?}", x::memchr(b%s, b"xyz")); }\n' "'z'" >"$PROJ"/bin/main.rs
  echo keep >"$PROJ"/out/rule7/f
  (cd "$PROJ" && nice -n 10 "${LIB_CMD[@]}" && nice -n 10 "${BIN_CMD[@]}") || return 1
  cp "$PROJ"/out/lib/libx.rlib "$PROJ"/out/bin/hello "$REF"/
  rm -f "$PROJ"/out/lib/* "$PROJ"/out/bin/*
}

start_session() {
  stop_session
  rm -f "$SOCK"
  wrun mkdir -p -m 700 "$WD"
  local worker=(ssh "${SSH_OPTS[@]}" -T "$W" -- "$(q sudo -n -u agents "$X_WORKER" fs-worker --stdio --mount "$MNT")")
  "$X" fs-session --export "$PROJ/src:ro" --export "$PROJ/bin:ro" --export "$PROJ/out" \
    --socket "$SOCK" --log "$REQLOG" -- "${worker[@]}" &
  SPID=$!
  local _
  for _ in $(seq 300); do [[ -S $SOCK ]] && return 0; sleep 0.1; done
  echo "session did not come up" >&2
  return 1
}

# ---------- checks ----------
check_lib() {
  local before left gets
  rm -f "$PROJ"/out/lib/*
  before=$(reqs_now)
  placed "${LIB_CMD[@]}" || { echo "remote compile failed"; return 1; }
  cmp "$REF/libx.rlib" "$PROJ/out/lib/libx.rlib" || return 1
  left=$(ls -A "$PROJ/out/lib" | tr '\n' ' ')
  [[ $left == "libx.rlib " ]] || { echo "stray files at home: $left"; return 1; }
  gets=$(tail -n "+$((before + 1))" "$REQLOG" | awk -F'\t' -v o="$PROJ/out/" '$1 == "get" && index($4, o) == 1' | wc -l)
  measure m4b_lib_compile_requests "$(reqs_since "$before")"
  (( gets == 0 )) || { echo "$gets reads of output files crossed back"; return 1; }
  echo "$(stat -c %s "$PROJ/out/lib/libx.rlib") bytes identical; out/lib holds only libx.rlib; 0 output reads from home"
}

check_mold() {
  local maps left
  rm -f "$PROJ"/out/bin/*
  placed "${BIN_CMD[@]}" || { echo "remote link failed"; return 1; }
  cmp "$REF/hello" "$PROJ/out/bin/hello" || return 1
  left=$(ls -A "$PROJ/out/bin" | tr '\n' ' ')
  [[ $left == "hello " ]] || { echo "stray files at home: $left"; return 1; }
  [[ $("$PROJ"/out/bin/hello) == "Some(2)" ]] || { echo "hello prints the wrong thing"; return 1; }
  # The same link again under strace: mold maps its output shared and writable.
  rm -f "$PROJ"/out/bin/*
  maps=$(placed sh -c 'strace -f -qq -e trace=mmap "$@" 2>&1 >/dev/null | grep -c "PROT_READ|PROT_WRITE, MAP_SHARED,"' sh "${BIN_CMD[@]}")
  cmp "$REF/hello" "$PROJ/out/bin/hello" || { echo "second link differs"; return 1; }
  (( ${maps:-0} >= 1 )) || { echo "no shared writable mapping seen in strace"; return 1; }
  echo "$(stat -c %s "$PROJ/out/bin/hello") bytes identical twice; $maps shared writable mapping(s) in the link"
}

PY_MMAP='
import hashlib, mmap, os, sys
path = sys.argv[1]; temp = path + ".tmp"; size = 3_000_000
data = (bytes(range(251)) * (size // 251 + 1))[:size]
fd = os.open(temp, os.O_RDWR | os.O_CREAT | os.O_EXCL, 0o644)
os.ftruncate(fd, size)
m = mmap.mmap(fd, size, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
os.close(fd)   # the last close comes before any write through the mapping
m[:] = data
m.close()      # munmap
os.rename(temp, path)
print(hashlib.sha256(data).hexdigest())
'

check_mmap_after_close() {
  local want got left
  want=$(placed python3 -c "$PY_MMAP" "$PROJ/out/mmap/m") || { echo "remote writer failed"; return 1; }
  got=$(sha256sum <"$PROJ/out/mmap/m" | cut -d' ' -f1)
  [[ $got == "$want" ]] || { echo "home holds $got, the mapping wrote $want"; return 1; }
  left=$(ls -A "$PROJ/out/mmap" | tr '\n' ' ')
  [[ $left == "m " ]] || { echo "stray files at home: $left"; return 1; }
  echo "3000000 bytes written after close through the mapping arrived whole"
}

snapshot() {
  find "$PROJ/out/rule7" "$PROJ/src" "$PROJ/bin" -printf '%p %y %m %s %i %T@ %C@\n' | sort | sha256sum
}

RULE7_SCRIPT='d=$1; s=$2
ln -s f "$d/sl" 2>/dev/null && echo "symlink made"
ln "$d/f" "$d/hl" 2>/dev/null && echo "hard link made"
mkfifo "$d/fifo" 2>/dev/null && echo "fifo made"
mknod "$d/null" c 1 3 2>/dev/null && echo "device node made"
chmod u+s "$d/f" 2>/dev/null && echo "setuid set"
chmod g+s "$d/f" 2>/dev/null && echo "setgid set"
(echo x >"$s/new.rs") 2>&1 | grep -q "Read-only file system" || echo "source create not EROFS"
(echo x >>"$s/lib.rs") 2>&1 | grep -q "Read-only file system" || echo "source write not EROFS"
(mkdir "$s/d") 2>&1 | grep -q "Read-only file system" || echo "source mkdir not EROFS"
echo checked'

check_rule7() {
  local before after out
  before=$(snapshot)
  out=$(placed sh -c "$RULE7_SCRIPT" sh "$PROJ/out/rule7" "$PROJ/src")
  [[ $out == checked ]] || { echo "$out" | tr '\n' ';'; return 1; }
  after=$(snapshot)
  [[ $before == "$after" ]] || { echo "home tree changed"; return 1; }
  echo "symlink, hard link, fifo, device, setuid, setgid refused; sources EROFS; home unchanged"
}

ORDER_SCRIPT='d=$1; i=0
while [ $i -lt 50 ]; do
  i=$((i + 1)); n=$(( (i % 3 + 1) * 700000 + i ))
  h=$(head -c $n /dev/urandom | tee "$d/f$i" | sha256sum | cut -d" " -f1)
  echo "done $i $h" >&2
done'

check_order() {
  local tag i h got ok=0 bad=0 first=
  while read -r tag i h; do
    [[ $tag == done ]] || continue
    got=$(sha256sum <"$PROJ/out/order/f$i" 2>/dev/null | cut -d' ' -f1)
    if [[ $got == "$h" ]]; then ok=$((ok + 1)); else bad=$((bad + 1)); first=${first:-$i}; fi
  done < <(placed sh -c "$ORDER_SCRIPT" sh "$PROJ/out/order" 2>&1 >/dev/null)
  measure m4b_order_complete_at_done "$ok of 50"
  (( ok == 50 && bad == 0 )) || { echo "$ok of 50 complete; first incomplete: f$first"; return 1; }
  echo "50 of 50 files (0.7 to 2.1 MB) complete at home when their done line was read"
}

# The write comes after "ready": the shell closes a duplicate of fd 3 after
# the builtin printf, and that close already puts the file.
FAIL_SCRIPT='f=$1; exec 3>"$f"; echo ready >&2; sleep 3; printf x >&3; exec 3>&-; echo closed >&2; sleep 1'

# Home makes the file's directory unwritable while the writer holds it
# open, so the put at its next close fails: the process ends with the
# error, and the session is gone.
check_put_failed() {
  local d=$PROJ/out/fail line said=
  mkdir -p "$d"
  placed true || { echo "session not usable before the check"; return 1; }
  while IFS= read -r line; do
    [[ $line == ready ]] && chmod 555 "$d"
    said+="$line;"
  done < <(placed sh -c "$FAIL_SCRIPT" sh "$d/held" 2>&1; echo "exit $?")
  chmod 755 "$d"
  grep -q "session is lost" <<<"$said" || { echo "no session-lost error: $said"; return 1; }
  grep -q "exit 0" <<<"$said" && { echo "the writer exited 0: $said"; return 1; }
  local _
  for _ in $(seq 100); do kill -0 "$SPID" 2>/dev/null || break; sleep 0.1; done
  ! kill -0 "$SPID" 2>/dev/null || { echo "the session still runs"; return 1; }
  [[ $(ls -A "$d") == held ]] || { echo "home holds: $(ls -A "$d")"; return 1; }
  echo "writer ended with: $(grep -o 'home cannot apply[^;]*' <<<"$said" | head -n 1)"
}

check_bigdir() {
  local out before remote home_written i
  placed sh -c 'd=$1; i=0; while [ $i -lt 2000 ]; do i=$((i + 1)); echo $i >"$d/f$i"; done' sh "$PROJ/out/deps" ||
    { echo "remote writer failed"; return 1; }
  [[ $(ls "$PROJ/out/deps" | wc -l) == 2000 ]] || { echo "home has $(ls "$PROJ/out/deps" | wc -l) files"; return 1; }
  before=$(reqs_now)
  out=$(placed sh -c 'd=$1; test ! -e "$d/new-name" && test -e "$d/f1999" && cat "$d/f2000" && ls "$d" | wc -l' sh "$PROJ/out/deps")
  remote=$(reqs_since "$before")
  [[ $out == $'2000\n2000' ]] || { echo "second process saw: $out"; return 1; }
  placed ls "$PROJ/out/home2k" >/dev/null || return 1
  for i in $(seq 2000); do echo "$i" >"$PROJ/out/home2k/f$i"; done
  before=$(reqs_now)
  out=$(placed sh -c 'd=$1; test ! -e "$d/new-name" && cat "$d/f1999" && ls "$d" | wc -l' sh "$PROJ/out/home2k")
  home_written=$(reqs_since "$before")
  [[ $out == $'1999\n2000' ]] || { echo "second process saw: $out"; return 1; }
  measure m4b_bigdir_worker_written_lookup_requests "$remote"
  measure m4b_bigdir_home_written_lookup_requests "$home_written"
  (( ${remote%% *} <= 10 && ${home_written%% *} <= 10 )) ||
    { echo "too many requests: worker-written $remote; home-written $home_written"; return 1; }
  echo "requests for the lookups and listing: ${remote%% *} after 2000 remote writes, ${home_written%% *} after 2000 home writes"
}

# Placed (xcomfs) and local (worker disk) compiles of memchr, interleaved.
# The order alternates per pair: in an A/B of two builds on the loaded
# worker, the build always run second measured 1.081 times the other, and
# 0.932 times it once the order alternated.
# Rows: pair, kind, inside s, end-to-end s, home load, worker load, requests.
run_tax() {
  local pair kind s e inside before row order
  printf 'pair\tkind\tinside_s\te2e_s\tload_home\tload_worker\trequests\n' >"$TAX"
  wrun sh -c 'rm -rf "$1" && mkdir -p "$1/out/lib" && cp -r "$2/src" "$2/bin" "$1/"' sh "$WD/local" "$V$PROJ" || return 1
  # One unrecorded run each: the first placed run fetches the sources.
  placed "${LIB_CMD[@]}" || return 1
  local_ns "${LIB_CMD[@]}" || return 1
  for pair in $(seq 1 10); do
    order="placed local"
    (( pair % 2 == 0 )) && order="local placed"
    for kind in $order; do
      before=$(reqs_now)
      s=$(now)
      if [[ $kind == placed ]]; then inside=$(placed bash -c "$TIMER" t "${LIB_CMD[@]}")
      else inside=$(local_ns bash -c "$TIMER" t "${LIB_CMD[@]}"); fi || return 1
      e=$(now)
      row="$pair\t$kind\t$inside\t$(elapsed "$s" "$e")\t$(load_of home)\t$(load_of worker)\t$(reqs_since "$before")"
      printf "$row\n" >>"$TAX"
    done
  done
  cmp "$REF/libx.rlib" "$PROJ/out/lib/libx.rlib" || { echo "placed tax runs built a different rlib"; return 1; }
}

# Median and p90 (nearest rank) of the per-pair ratio placed/local.
tax_summary() {
  awk -F'\t' 'NR > 1 { t[$1, $2] = $3; e[$1, $2] = $4; if ($1 > n) n = $1 }
    END { for (i = 1; i <= n; i++) { r[i] = t[i, "placed"] / t[i, "local"]; s[i] = e[i, "placed"] - t[i, "placed"] }
          asort(r); asort(s)
          printf "median %.3f p90 %.3f (ratios", r[int((n + 1) / 2)], r[int(0.9 * n + 0.999)]
          for (i = 1; i <= n; i++) printf " %.3f", r[i]
          printf "); placed start overhead median %.3f s\n", s[int((n + 1) / 2)] }' "$TAX"
}

tax_breakdown() {
  awk -F'\t' 'NR > 1 { k = $2; ti[k] = ti[k] " " $3; lh[k] = lh[k] " " $5; lw[k] = lw[k] " " $6 }
    NR > 1 && $2 == "placed" { print "  placed pair " $1 ": inside " $3 " s, e2e " $4 " s, " $7 }
    END { for (k in ti) print "  " k " inside s:" ti[k] "; load home:" lh[k] "; load worker:" lw[k] }' "$TAX"
}

# ---------- main ----------
main() {
  exec 3>&1   # MEASURE lines reach stdout even from inside a check
  mkdir -p "$BENCH"
  : >"$BENCH/m4b-measure.tsv"
  log "worker $W; home $(hostname), load $(load_of home) on $(nproc) threads"
  [[ -n $CRATE_SRC ]] || { echo "FAIL 0 memchr-2.8.3 is not in ~/.cargo/registry"; exit 1; }
  cleanup
  build_and_push || { echo "FAIL 0 build and push"; exit 1; }
  build_ns || { echo "FAIL 0 cannot read the worker's system paths"; exit 1; }
  make_tree || { echo "FAIL 0 home tree and reference build"; exit 1; }
  measure load_at_start "home $(load_of home)/$(nproc), worker $(load_of worker)"
  start_session || { echo "FAIL 0 session start"; exit 1; }

  check 1 "memchr rlib on xcomfs in the closed namespace: identical, no stray files, no output read back" check_lib
  check 2 "mold-linked binary identical (shared writable mapping)" check_mold
  check 2b "writes through a mapping after the last close reach home" check_mmap_after_close
  check 3 "rule 7: links, nodes, setuid refused; sources EROFS; home unchanged" check_rule7
  check 4 "ordering: file complete at home when its writer's next stderr line arrives (50x)" check_order
  check 6 "2000 files in one directory: few home requests for a later lookup" check_bigdir

  if run_tax; then
    summary=$(tax_summary)
    measure m4b_tax_ratio "$summary"
    median=$(awk '{print $2}' <<<"$summary")
    if awk -v m="$median" 'BEGIN{exit !(m <= 1.15)}'; then
      echo "PASS 5 tax: $summary"
    else
      echo "TAX MISS 5 tax: $summary; bar is median 1.15"
      echo "TAX MISS breakdown (requests per placed run from the home log):"
      tax_breakdown
    fi
  else
    echo "FAIL 5 tax runs did not complete"
    FAILS=$((FAILS + 1))
  fi

  for op in dir get stat create mkdir rename unlink rmdir setattr put; do
    measure "home_${op}_count_median_p90_us" "$(awk -v op=$op '$1==op{print $2}' "$REQLOG" | sort -n |
      awk '{v[NR]=$1} END {if (NR) printf "%d/%d/%d", NR, v[int((NR+1)/2)], v[int(0.9*(NR-1))+1]; else print "0"}')"
  done
  # Last: it ends the session.
  check 7 "a put home cannot apply loses the session with an error (rule 6)" check_put_failed
  measure load_at_end "home $(load_of home), worker $(load_of worker)"
  [[ $FAILS -eq 0 ]] && echo "m4b: checks 1-4, 6 and 7 pass" || echo "m4b: $FAILS check(s) failed"
  exit $(( FAILS > 0 ))
}

# Sourced by a bench experiment, the file only defines its functions.
[[ ${BASH_SOURCE[0]} == "$0" ]] && main
