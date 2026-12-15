# xcom for Claude

xcom runs a command on this machine and places its long, independent
processes, such as the compiler runs of a big cargo build, test shards or a
parameter sweep, on other machines that you have paired with it. The command's
exit status and output stay the same as when it runs at home.

This plugin lets Claude use xcom. It does not contain xcom itself.

## Before you install

1. Install the `xcom` program on the machine where Claude runs. The project page
   has a one-line installer for Linux and macOS:
   https://xcom-project.github.io/xcom/ . `cargo install xcom-cli` builds it
   from source.
2. Pair at least one Linux worker: `xcom pair` (the project page shows how).
3. Run `xcom doctor`. It checks this machine and names the fix for each problem.

Runs need Linux at home as well as on the workers. On macOS, Claude can check
the setup (`doctor`) and list paired machines (`machines`), but the run tools
answer that they need Linux. There is no Windows build.

## Install the plugin

**Claude Code** (terminal, IDE, or the desktop app's Code tab): run
`/plugin directory` and install xcom from the directory (Claude Code 2.1.287 or
later), or add this repository as a marketplace:

```
/plugin marketplace add xcom-project/xcom
/plugin install xcom@xcom
```

**Claude Desktop**: open the plugins page (Customize, then Plugins), find xcom in the directory
and install it. The tools work in Cowork and in the Code tab, where the app
starts the plugin's server on your computer. Plain chat loads only the skill,
because chat does not start local servers.

## What the plugin contains

- **A skill** that tells Claude when xcom fits a job (many separate processes,
  each well over about 0.25 s, and more than one paired machine), when it does
  not, and how to read a run.
- **An MCP server.** `scripts/xcom-mcp.sh` starts `xcom mcp`. It looks for
  `xcom` on `PATH`, then in `~/.cargo/bin`, `~/.local/bin`, `/opt/homebrew/bin`
  and `/usr/local/bin`, because the desktop app does not always pass on your
  shell's `PATH`. Its tools are `run`, `status`, `events`, `output`, `cancel`,
  `runs`, `machines` and `doctor`.
- **A hook** that asks you before every `run` call, because `run` starts a
  command on this machine with your privileges.

## If the xcom tools do not appear

- In `/mcp` (Claude Code) or the plugin's page (Claude Desktop), the server
  shows as failed when `xcom` is not installed. Its message says where to get
  it. Install xcom, then restart Claude.
- Run `xcom doctor` in a terminal, or ask Claude to call the `doctor` tool. It
  checks the device key, the paired workers, that the `xcom` on `PATH` is the
  one installed, and, on Linux, bwrap and FUSE.

## What runs, and where data goes

The plugin runs only `scripts/xcom-mcp.sh`, which starts `xcom mcp`, and the
hook's `printf`. When you approve a `run`, xcom starts the command here, and
sends its placed processes, with the files they read, to the workers you
paired, over ssh or over TLS with each worker's pinned device key. To find
paired workers it also sends mDNS queries on your local network. It sends
nothing to any other destination, and a device that you have not paired is
never used.

The source, the protocol and the security notes for the MCP server
(`docs/mcp.md`) are at https://github.com/xcom-project/xcom. Licence: MIT OR
Apache-2.0.
