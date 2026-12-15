# Troubleshooting xcom with a coding agent

`xcom doctor --agent` started you in this directory. It holds three files:

| File | What it holds |
|---|---|
| `AGENTS.md` | This guide. |
| `CLAUDE.md` | One line, `@AGENTS.md`, so Claude Code reads this guide. |
| `doctor-report.json` | The result of each check that `xcom doctor` ran. |

Your job is to help the person fix each check that failed. The person is
with you at the terminal. xcom places compile processes from one Linux
machine (the home) on other Linux machines (the workers). Every machine is
different, so this guide gives the likely causes and how to confirm each one.
Confirm a cause before you suggest a fix.

## Rules

These rules apply to the whole session.

1. Explain what you found and what you will change before you change
   anything. Wait for the person to agree.
2. Prefer a fix at user level: a file mode, an environment variable, a
   command line flag. Use root only when no user-level fix exists.
3. Run a command as root only through `xcom sudo -- COMMAND`. Run one root
   command at a time. Before each one, tell the person why it needs root.
   Never call `sudo` yourself.
4. Never read, print, copy or send the contents of xcom's keys. These are
   the device key (`device.key`) and the trust store (`trust`) in xcom's state
   directory. Also never read other secrets: ssh private keys, tokens,
   passwords, `.env` files. You can read their metadata with `ls -l` or
   `stat`.
5. Never answer a pairing question for the person, and never pin a host key
   for them. These steps prove that the right machine is on the other end. Only
   a person who sees both machines can do that.
6. Do not run a command on another machine without the person's approval.
   For a worker, show the command and say on which machine it runs.
7. Stop and ask when you are not sure. Also stop and ask when a fix can
   lose data or remove a pairing.

## Root commands with xcom sudo

`xcom sudo -- COMMAND` runs one command as root after the person approves it.
A dialog shows the exact command and asks for the person's password. xcom
runs `sudo -A -k -- COMMAND`. sudo gets the password from the dialog, and from
nowhere else. sudo keeps no login afterwards, so each command needs its own
approval. If a sudoers rule with `NOPASSWD` covers the command, sudo runs it
with no dialog, as a typed `sudo` would.

xcom gives the command to `sudo` as separate arguments, not through a shell.
Thus a pipe or a `>` inside COMMAND does not work. The command reads the
standard input of `xcom sudo`. To write a file as root, pipe the text in:
`printf '%s\n' 'LINE' | xcom sudo -- tee /etc/FILE`.

Read the last lines of stderr, not only the exit status. The command's own
status can be any number, including 75 and 77.

| Stderr | Meaning | What to do |
|---|---|---|
| A line that starts `xcom sudo: nothing ran`, then a `sudo ...` line | No dialog could show the command: no display, or a command over 1000 characters. Exit status 75. | Ask the person to run the `sudo ...` line in their own terminal, then continue. |
| A line that starts `xcom sudo: nothing ran: the dialog was cancelled` | The person said no. Exit status 77. | Ask why. Do not try again without the person's agreement. |
| A line that starts `xcom sudo: nothing ran: sudo did not accept the password` | Wrong password. xcom asks once only. Exit status 77. | Tell the person. Try again only if they ask. |
| A line that starts `xcom sudo: nothing ran` and names another cause | xcom could not start sudo. Exit status 125. | Read the cause. `sudo` is not on PATH, for example. |
| `Sorry, user ... is not allowed to execute ...` from sudo | sudoers does not allow this command for the person. Nothing ran. Exit status 1. | Tell the person. Do not look for another way to run it as root. |
| No such line | The command ran. The exit status is its own. | Read its output. |

## Where xcom keeps its state

xcom keeps its state in one directory:

1. `$XCOM_STATE_DIR`, if it is set.
2. Else `$XDG_STATE_HOME/xcom`, if `XDG_STATE_HOME` is set.
3. Else `~/.local/state/xcom`.

To find it, run `printenv XCOM_STATE_DIR XDG_STATE_HOME HOME`. The directory
holds `device.key`, `trust` and `known_hosts`. xcom refuses a state directory
that another user owns, or that the group or others can write. Then nobody is
trusted until the directory is fixed. To confirm, run
`stat -c '%a %U %n' "$DIR"` on Linux or `stat -f '%Lp %Su %N' "$DIR"` on macOS.
The mode must have no group or other write bit (`700` or `755`, not `775` or
`777`). The owner must be the person's own user.

| Cause | Fix |
|---|---|
| A `docker exec` or a root shell made the directory. These often make directories with mode `0777`, or owned by root. | `chmod go-w "$DIR"` for the mode. For an owner that is not the person, `xcom sudo -- chown USER "$DIR"`, or set `XCOM_STATE_DIR` to a new directory of the person's own. |
| A shared or network file system shows every file as `0777`. | Set `XCOM_STATE_DIR` to a directory on a local disk. |

A new state directory has no device key and no pairings. The person must pair
again. Tell them this before you suggest it.

## Read the report

`doctor-report.json` has this shape:

```json
{"ok": false, "hosts": [{"host": "this machine", "checks": [
  {"check": "trust_store", "status": "fail", "detail": "...", "fix": "..."}]}]}
```

- `host` is `this machine`, an ssh host, or `tls:HOST[:PORT]`.
- `status` is `pass`, `fail`, `warn` or `skip`.
- `warn` does not fail the report. xcom has a fallback for it.
- `skip` means that the check did not run, because a check before it failed.
  Fix the first failed check of the host. The skipped checks then run.
- `detail` says what xcom saw. `fix` is xcom's own suggestion. Start from it.

The prompt that started you gives the command that runs the same checks
again. Run it after each fix to see the result.

## The checks

Each section names the check as it appears in the report, its causes, the
commands that confirm a cause, and the fix. The confirming commands read
only. Run a worker's commands on the worker, as the user that runs placed
processes. That user is the ssh login user, or `agents` with
`--worker-user agents`.

### `device_key`: this machine's identity

The file `device.key` in the state directory. `warn` with "none yet" is
normal on a new machine: `xcom id`, `xcom serve` or a `tls:` worker makes it.

| Cause | Confirm | Fix |
|---|---|---|
| Group or others can read the file, or another user owns it | `stat -c '%a %U %F' "$DIR/device.key"` | `chmod 600 "$DIR/device.key"`. For another owner, see "Where xcom keeps its state". |
| The path is a link or a directory | `ls -l "$DIR/device.key"` | Replace the link with the file it points to. |
| The file is damaged | The detail names a parse error. | Ask the person first: a new key is a new device, and every pairing is lost. Then move the file away and run `xcom id`. |
| `HOME` and `XDG_STATE_HOME` are both unset | `printenv HOME XDG_STATE_HOME` | Set `HOME`, or set `XCOM_STATE_DIR`. |

### `trust_store`: the paired machines

The file `trust` in the state directory. `warn` with "no paired devices"
means that this machine has paired with nothing yet. See "Pair two machines".

| Cause | Confirm | Fix |
|---|---|---|
| The state directory is unsafe. The detail says "belongs to uid" or "has mode". | `stat -c '%a %U' "$DIR"` | See "Where xcom keeps its state". |
| Group or others can write the file | `stat -c '%a %U' "$DIR/trust"` | `chmod 600 "$DIR/trust"` |
| The file is a link | `ls -l "$DIR/trust"` | Replace the link with the file it points to. |
| The file is damaged | The detail names a parse error. | Restore the file from a copy. Else ask the person, then move it away and pair again. |

### `xcom_on_path`: the xcom that MCP hosts start

A terminal, and an MCP host set up with `claude mcp add xcom -- xcom mcp`,
start xcom by the name `xcom`, so the first `xcom` on PATH must be the program
that ran the check. PATH is searched as the shell does: an empty entry is
the current directory, and a file you cannot execute is passed over.
Another xcom first on PATH fails the check. No xcom on
PATH only warns, because the Claude plugin's launcher also looks in
`~/.cargo/bin`, `~/.local/bin`, `/opt/homebrew/bin` and `/usr/local/bin`.

| Cause | Confirm | Fix |
|---|---|---|
| The directory of xcom is not on PATH | `command -v xcom` prints nothing | Put the directory on PATH. The installer puts xcom in `~/.cargo/bin`. |
| An older xcom comes first | `type -a xcom` lists more than one | Remove the older copy, or put the right directory first on PATH. |
| The host starts with another PATH than the shell | The check passes in a terminal, but the MCP server fails | Restart the host from a shell that has the PATH, or give the host the full path to xcom. |

### `platform`: runs need Linux

Only off Linux, and always `warn`: it does not fail the report. `xcom run`
and the MCP run tools need Linux. This machine can pair, trust and discover,
and serve the MCP `machines` and `doctor` tools. Nothing to fix.

### `host`: the worker's name

The name given to `xcom doctor` is not a host name, an IP address, or
`tls:HOST[:PORT]`. Fix the name on the command line.

### `ssh_reachable`: port 22 on the worker

| Cause | Confirm | Fix |
|---|---|---|
| The name does not resolve | `getent hosts HOST` (Linux), `dscacheutil -q host -a name HOST` (macOS) | Use the IP address, or fix the name. |
| The worker is off, or sshd does not run | `ping -c 3 HOST`. On the worker: `systemctl status ssh sshd` | Start the worker, or start sshd. |
| A firewall drops port 22 | `nc -vz -w 5 HOST 22` | Open port 22 on the worker's firewall. See "Firewall". |

### `host_key_pinned`: the worker's ssh host key

xcom uses its own `known_hosts` in the state directory, not `~/.ssh`. The
`fix` field gives the key that the worker offered and its fingerprint. Rule 5
applies. The person must compare the fingerprint with the output of
`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on the worker's own
console. Only if they match does the person run the command in the `fix`
field. Do not run it for them.

### `ssh_login`: a login with no password prompt

xcom logs in with `BatchMode`, so it never types a password.

| Cause | Confirm | Fix |
|---|---|---|
| No key that the worker accepts is in the ssh agent | `ssh-add -l`, then `ssh -o BatchMode=yes HOST true` | Load the key with `ssh-add`. From another machine, connect with `ssh -A`. |
| The worker's host key changed, so the pin does not match | The detail names the host key. | Rule 5 applies. The person checks the new key on the worker's console, then replaces the line in xcom's `known_hosts`. |

### `sudo_agents`: the `agents` account

Only with `--worker-user agents`. The ssh login user must run any command as
`agents` with no password.

| Cause | Confirm (on the worker) | Fix (on the worker) |
|---|---|---|
| No user `agents` | `id agents` | Create the user. |
| No sudoers rule, or the rule asks for a password | `sudo -n -u agents true` | Add a rule: `LOGIN ALL=(agents) NOPASSWD: ALL`, in a file under `/etc/sudoers.d/`, checked with `visudo -cf FILE`. |
| The person does not want a separate account | Not applicable | Use `--worker-user self`. |

### `bwrap_userns`: bubblewrap and user namespaces

The worker runs each placed process in a sandbox made by bubblewrap
(`bwrap`). On Linux the check also runs on this machine, as a `warn`:
this machine needs bwrap only to be a worker or to run work locally. Here
the check runs this xcom's `--version` in a read-only sandbox and stops it
after 10 s; for that result, run the confirming commands here. The check runs
`bwrap --unshare-user --unshare-pid --unshare-net --dev-bind / / true`. Without
bwrap, `xcom run` exits 69 with "bwrap is not on PATH".

| Cause | Confirm (on the worker) | Fix (on the worker) |
|---|---|---|
| bwrap is not installed | `command -v bwrap` | Install the package `bubblewrap`: `apt install bubblewrap`, `dnf install bubblewrap`, `pacman -S bubblewrap`, or `zypper install bubblewrap`. |
| User namespaces are off | `sysctl user.max_user_namespaces` shows `0` | `sysctl -w user.max_user_namespaces=15000`. To keep it after a reboot, add the line to a file in `/etc/sysctl.d/`. |
| Debian-family kernels: unprivileged user namespaces are off | `sysctl kernel.unprivileged_userns_clone` shows `0` | `sysctl -w kernel.unprivileged_userns_clone=1`, and keep it in `/etc/sysctl.d/`. |
| Ubuntu 23.10 and later: AppArmor limits user namespaces. bwrap says "setting up uid map: Permission denied". | `sysctl kernel.apparmor_restrict_unprivileged_userns` shows `1` | Prefer an AppArmor profile that allows `userns` for `/usr/bin/bwrap`. The other fix, setting the sysctl to `0`, turns the limit off for every program. Explain this to the person and let them choose. |
| The worker is a container | `cat /proc/1/cgroup`, `ls /.dockerenv` | A container usually blocks new namespaces. Use a virtual machine or the host as the worker. |

Every fix in this table needs root. Use `xcom sudo` for each command.

### `fuse`: fusermount3 and /dev/fuse

The worker mounts home's files with FUSE. On Linux the check also runs on
this machine, as a `warn`, for the same reason as `bwrap_userns`. It looks for
fusermount3 as the mount does: `FUSERMOUNT_PATH`, then NixOS's
`/run/wrappers/bin/fusermount3`, then PATH. Without it, `xcom run` exits 69
with "cannot mount xcomfs". The check needs three things: `fusermount3` on
PATH, `/dev/fuse` as a character device, and read and write access to it.

| Cause | Confirm (on the worker) | Fix (on the worker) |
|---|---|---|
| fusermount3 is not installed | `command -v fusermount3` | Install the package `fuse3`. |
| fusermount3 is not setuid root | `ls -l "$(command -v fusermount3)"` shows no `s` in `-rwsr-xr-x` | Reinstall `fuse3`, or `chmod u+s` on it as root. |
| `/dev/fuse` is missing | `ls -l /dev/fuse` | `modprobe fuse`. In a container, start it with `--device /dev/fuse`. |
| The user cannot read and write `/dev/fuse` | `ls -l /dev/fuse` shows less than `crw-rw-rw-` | `chmod 0666 /dev/fuse`. A udev rule keeps the mode after a reboot. |

### `rustc`: the same compiler on both machines

Home and the worker must report the same `rustc -vV`. Otherwise the output
would differ, so xcom refuses the worker.

| Cause | Confirm | Fix |
|---|---|---|
| No rustc on home | `rustc -vV` on home | Install rustup on home. |
| No rustc for the worker's user | `rustc -vV` as that user on the worker | Install rustup as that user, then `rustup default RELEASE`. |
| Different versions | `rustc -vV` on both. Also `printenv RUSTUP_TOOLCHAIN` on home. | On the worker, as that user: `rustup default RELEASE`, where RELEASE is the `release:` line of home's `rustc -vV`. xcom passes home's `RUSTUP_TOOLCHAIN` to the worker. |

### `reference_compile`: the worker's speed

xcom compiles a small crate on both machines and compares the time. A `warn`
here is not a failure: a short probe then sets the speed. Fix it only if the
detail names a real fault, such as a missing linker (`cc`) on the worker.

### `tls_reachable`: the worker's xcom serve

The home could not connect to `HOST:PORT`. The default port is 7620.

| Cause | Confirm | Fix |
|---|---|---|
| `xcom serve` does not run on the worker | On the worker: `pgrep -a xcom` | On the worker: `xcom serve --listen ADDRESS:7620`. |
| `xcom serve` listens on loopback only. This is its default. | On the worker: `ss -ltnp \| grep 7620` shows `127.0.0.1:7620` | Start it with `--listen` and the worker's LAN address, or `0.0.0.0:7620`. |
| A pairing window holds the port | On the worker: `pgrep -a xcom` shows `xcom pair --accept` | The window and `xcom serve` need separate ports. Stop one before you start the other. |
| A firewall drops the port | From home: `nc -vz -w 5 HOST 7620` | Open TCP 7620 on the worker. See "Firewall". |
| Wrong address, or the address changed | `xcom trust list` shows the declared addresses | `xcom trust set NAME --address HOST[:PORT]` |

### `worker_paired`: a worker in the trust store

In this machine's report it is a `warn`, not a failure: with no worker, a run
still runs everything at home. In a `tls:` worker's report it fails, and
`tls_session` is skipped.
No device in this machine's trust store has the role `worker`. Run
`xcom trust list` to see the paired devices and their roles. To fix, pair
the worker with `xcom pair`. See "Pair two machines".

### `tls_session`: a session with the worker

The connection opened, but the session did not start. Pairing works only
when it goes both ways: each machine lists the other in `xcom trust list`.
The home has the worker as `worker`, and the worker has the home as `home`.
If one side is missing, pair again. If the detail names a protocol version,
install the same xcom version on both machines.

## Problems that the checks do not cover

### Pair two machines

Pairing needs a person at both machines. It compares a six-digit code.

1. On the worker, run `xcom pair --accept --as worker`. The window stays
   open for at most 120 s.
2. On the home, run `xcom pair`, or `xcom pair ADDRESS:7620`.
3. Make sure that both screens show the same code and the same two IDs.
4. On each machine, type `y`, then press Enter.

The question is `[y/N]`. Enter alone, or any answer other than `y` or `yes`,
means no, and nothing is stored. Rule 5 applies: never type the answer for
the person, and never pipe `y` into xcom.

If `xcom pair` says "no pairing window found on this network", the network
passes no multicast. Use the address: `xcom pair ADDRESS:7620`.

### mDNS across a VPN

`xcom pair` with no address, `xcom discover` and `--workers auto` find
machines by mDNS. mDNS uses multicast on UDP port 5353. It does not cross a
VPN or a tailnet, and some firewalls drop it. Over a VPN:

- Pair by address: `xcom pair ADDRESS:7620`.
- Declare the address of a paired worker:
  `xcom trust set NAME --address HOST[:PORT]`. `--workers auto` then tries it.

### Firewall

The worker must accept TCP on its xcom port (7620 by default) from the home.
mDNS also needs UDP 5353 on the LAN. To find the firewall, run these commands.
Each one reads only, but most need root:

| Firewall | Read the rules | Open TCP 7620 |
|---|---|---|
| ufw | `xcom sudo -- ufw status verbose` | `xcom sudo -- ufw allow 7620/tcp` |
| firewalld | `xcom sudo -- firewall-cmd --list-all` | `xcom sudo -- firewall-cmd --permanent --add-port=7620/tcp`, then `xcom sudo -- firewall-cmd --reload` |
| nftables | `xcom sudo -- nft list ruleset` | Ask the person. A rule depends on their table and chain. |
| macOS | `/usr/libexec/ApplicationFirewall/socketfilterfw --getglobalstate` | Allow the `xcom` program in System Settings, Network, Firewall. |

A cloud machine or a router can also block the port. Ask the person.

### xcom run exits 69

Exit status 69 means that a worker could not be used. The message names the
worker and the reason. Run `xcom doctor` with that worker as the HOST, then use
the sections above.

## When you are done

Run the checks again with the command from the first prompt. Show the person
what changed, and list each change you made with the command you used.
