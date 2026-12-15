#!/bin/sh
# Start xcom's MCP server for the plugin. Claude Desktop starts a plugin's server
# with the app's own PATH, which can lack the folder the xcom installer used, so
# the usual install folders are tried after PATH.
for xcom in "$(command -v xcom)" ~/.cargo/bin/xcom ~/.local/bin/xcom /opt/homebrew/bin/xcom /usr/local/bin/xcom; do
    [ -n "$xcom" ] && [ -x "$xcom" ] && exec "$xcom" mcp
done
echo "xcom: the xcom plugin needs the xcom program, and it is not on PATH or in ~/.cargo/bin." >&2
echo "Install it from https://xcom-project.github.io/xcom/, restart Claude, then run: xcom doctor" >&2
exit 127
