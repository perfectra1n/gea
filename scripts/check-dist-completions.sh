#!/bin/sh
# Fails unless the PowerShell completion script FILE calls the bare `gea` found on PATH.
#
#   sh scripts/check-dist-completions.sh dist/completions/gea.powershell
#
# `gea completion powershell` writes into its script the program it was run as, so a gea run
# by its path names that path (in base64). The release archives' scripts must name none: a path
# from the build machine means nothing on a user's. `mise run dist-completions` runs this.
set -eu
file="$1"
if ! grep -q "^ *\$program = 'gea'\$" "$file" || grep -q "FromBase64String" "$file"; then
    echo "error: $file calls a program by its path, not the bare gea on PATH" >&2
    exit 1
fi
