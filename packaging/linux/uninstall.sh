#!/bin/sh
# Run the installed CLI so it can verify and remove its own installation.
set -eu

case ${HOME:-} in
    /*) ;;
    *) echo "HOME must be an absolute path." >&2; exit 1 ;;
esac
prefix="$HOME/.local/lib/broscribe"
cli="$prefix/broscribe"
if [ -f "$cli" ] && [ ! -L "$cli" ] && [ -x "$cli" ]; then
    exec "$cli" uninstall "$@"
fi
printf '%s\n' "Expected a regular executable at $cli. For a portable installation, run its broscribe uninstall command." >&2
exit 1
