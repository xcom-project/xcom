#!/bin/sh
# Checks `xcom sudo` against a real sudo: a debian:stable-slim container with
# sudo, a user with a password and a normal sudoers entry, and a fake zenity
# on PATH that answers with a password and records what it was shown.
#
# Usage: scripts/sudo-real-check.sh XCOM
#   XCOM is a static Linux xcom, such as
#   target/x86_64-unknown-linux-musl/release/xcom. Needs docker.
# Prints one line per check and exits 0 only when every check passes.
set -eu

[ "$#" -eq 1 ] && [ -f "$1" ] || { echo "usage: $0 XCOM" >&2; exit 2; }
xcom=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
image=${SUDO_CHECK_IMAGE:-debian:stable-slim}

docker run --rm -i --network bridge \
    -v "$xcom:/usr/local/bin/xcom:ro" "$image" sh -s <<'INNER'
set -eu
apt-get update -qq >/dev/null && apt-get install -y -qq sudo zsh >/dev/null 2>&1
echo "sudo: $(sudo -V | head -1)"
useradd -m tester
echo 'tester:Pa55 w0rd' | chpasswd
echo 'tester ALL=(ALL:ALL) ALL' > /etc/sudoers.d/tester
echo 'tester ALL=(root) NOPASSWD: /usr/bin/touch /root/nopasswd' >> /etc/sudoers.d/tester
chmod 440 /etc/sudoers.d/tester

rec=/home/tester/rec
mkdir -p /fake "$rec"
chown tester "$rec"
cat > /fake/zenity <<'ZENITY'
#!/bin/sh
rec=/home/tester/rec
n=$(( $(cat "$rec/count" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$rec/count"
for a in "$@"; do printf '%s\n' "$a"; done > "$rec/shown.$n"
[ -s "$rec/answer" ] || exit 1
cat "$rec/answer"
ZENITY
chmod 755 /fake/zenity

failed=0
# check DESCRIPTION CONDITION: CONDITION is shell text, run with eval.
check() {
    if eval "$2"; then echo "PASS  $1"; else echo "FAIL  $1"; failed=1; fi
}
path=/fake:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
as_tester() { runuser -u tester -- env PATH=$path DISPLAY=:0 "$@"; }
as_tester_no_display() { runuser -u tester -- env -u DISPLAY PATH=$path "$@"; }
answer() { printf '%s\n' "$1" > "$rec/answer"; }
count() { cat "$rec/count" 2>/dev/null || echo 0; }

echo "== approved: xcom sudo -- id -u"
answer 'Pa55 w0rd'
out=$(as_tester xcom sudo -- id -u 2>/tmp/err) && code=0 || code=$?
echo "stdout: $out | exit: $code | stderr: $(cat /tmp/err)"
check "one approved command runs as root (id -u prints 0)" '[ "$out" = 0 ] && [ "$code" = 0 ]'
check "the dialog was asked once" '[ "$(count)" = 1 ]'
check "the dialog showed the exact command" 'grep -qx "id -u" "$rec/shown.1"'
echo "dialog argv: $(tr '\n' '|' < "$rec/shown.1")"

echo "== again, right after"
out=$(as_tester xcom sudo -- id -u 2>/tmp/err) && code=0 || code=$?
echo "stdout: $out | exit: $code | stderr: $(cat /tmp/err)"
check "a second xcom sudo asks again (dialog called twice)" '[ "$out" = 0 ] && [ "$(count)" = 2 ]'

echo "== the command's stdin and environment"
as_tester xcom sudo -- sh -c 'cat > /root/stdin.empty; env > /root/env.txt' </dev/null 2>/tmp/err || true
printf 'piped\n' | as_tester xcom sudo -- sh -c 'cat > /root/stdin.piped' 2>/tmp/err || true
check "with stdin /dev/null the command reads nothing" '[ -f /root/stdin.empty ] && [ ! -s /root/stdin.empty ]'
check "a piped stdin reaches the command as given" '[ "$(cat /root/stdin.piped)" = piped ]'
check "the password is in neither the command's stdin nor its environment" '! grep -q Pa55 /root/stdin.empty /root/stdin.piped /root/env.txt'

echo "== wrong password"
answer 'wrong'
before=$(count)
as_tester xcom sudo -- touch /root/wrong 2>/tmp/err && code=0 || code=$?
echo "exit: $code | stderr: $(tr '\n' ' ' < /tmp/err)"
check "a wrong password runs nothing (exit 77)" '[ ! -e /root/wrong ] && [ "$code" = 77 ]'
check "it says nothing ran" 'grep -q "^xcom sudo: nothing ran: sudo did not accept the password" /tmp/err'
check "a wrong password is not asked again" '[ "$(count)" = $((before + 1)) ]'

echo "== cancelled"
: > "$rec/answer"
as_tester xcom sudo -- touch /root/cancelled 2>/tmp/err && code=0 || code=$?
echo "exit: $code | stderr: $(tr '\n' ' ' < /tmp/err)"
check "a cancelled dialog runs nothing (exit 77)" '[ ! -e /root/cancelled ] && [ "$code" = 77 ] && grep -q "^xcom sudo: nothing ran: the dialog was cancelled" /tmp/err'

echo "== no DISPLAY"
answer 'Pa55 w0rd'
before=$(count)
as_tester_no_display xcom sudo -- touch /root/nodisplay 2>/tmp/err && code=0 || code=$?
echo "exit: $code | stderr: $(tr '\n' ' ' < /tmp/err)"
check "with no DISPLAY nothing runs (exit 75)" '[ ! -e /root/nodisplay ] && [ "$code" = 75 ]'
check "it prints the sudo line" 'grep -qx "  sudo touch /root/nodisplay" /tmp/err'
check "no dialog was shown" '[ "$(count)" = "$before" ]'

echo "== NOPASSWD rule"
before=$(count)
as_tester xcom sudo -- /usr/bin/touch /root/nopasswd 2>/tmp/err && code=0 || code=$?
echo "exit: $code | stderr: $(cat /tmp/err)"
check "a NOPASSWD rule runs the command with no dialog" '[ -e /root/nopasswd ] && [ "$(count)" = "$before" ]'

# The line is for a person to paste into an interactive shell; src/shell.rs
# promises bash, zsh and ksh. dash has no $'...' and is not one of them.
echo "== the printed line, read back by bash and zsh"
word=$(printf 'a\342\200\256b')
as_tester_no_display xcom sudo -- echo "$word" 2>/tmp/err || true
line=$(sed -n 's/^  sudo //p' /tmp/err)
echo "printed: sudo $line"
for shell in bash zsh; do
    got=$($shell -c "set -- $line; printf '%s' \"\$2\"" | od -An -tx1 | tr -d ' \n')
    echo "$shell reads the word as bytes: $got"
    check "$shell reads the printed word back as the same bytes" '[ "$got" = 61e280ae62 ]'
done

[ "$failed" = 0 ] && echo "ALL PASS" || { echo "SOME FAILED"; exit 1; }
INNER
