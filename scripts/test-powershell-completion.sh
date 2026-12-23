#!/bin/sh
# Runs scripts/powershell-completion.ps1 in a real PowerShell, against a gea built from this tree.
#
#   mise run powershell-completion-check
#
# PowerShell completion is the one shell whose registration script gea writes itself, and the
# one where getting it wrong runs what is on the user's line, so it is driven here through
# TabExpansion2 rather than trusted from reading. Needs Docker. The container has no network:
# every value the checks complete comes from a configuration the script writes.
#
# GEA_BIN names a gea binary to test instead of building one. A binary built on the host must
# run in the image, whose glibc is 2.39 (ubuntu-24.04), and name the usual loader: one built
# under Nix names a loader in /nix/store, which the image does not have, so pass a copy with
# `patchelf --set-interpreter /lib64/ld-linux-x86-64.so.2 --remove-rpath` as GEA_BIN.
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# PowerShell 7.5 on ubuntu-24.04, whose glibc runs a binary built on CI.
IMAGE="mcr.microsoft.com/powershell:7.5-ubuntu-24.04@sha256:042240d57ec9e47e511033b92625a8d95875ee5860af3015992c248b58a8be81"

# The container is named so it is removed whatever ends the run: the end, a timeout, or a
# Ctrl-C or kill, which would otherwise leave it running and the shared itest lock held.
name="gea-pwsh-check-$$"
messages=
cleanup() {
    docker rm -f "$name" >/dev/null 2>&1 || true
    rm -f "$messages"
}
trap cleanup EXIT
trap 'cleanup; trap - EXIT; exit 130' INT
trap 'cleanup; trap - EXIT; exit 143' TERM

if [ -z "${GEA_BIN:-}" ]; then
    # Where cargo put it, as cargo says: CARGO_TARGET_DIR, build.target-dir in a config, a build
    # target's own directory all move it, so the path is not guessed.
    # Captured to a file, not piped, so a failed build stops here rather than leaving an old
    # binary to be found; the build's own diagnostics still reach the terminal.
    messages=$(mktemp)
    (cd "$ROOT" && cargo build --locked -p gea --message-format=json-render-diagnostics) \
        > "$messages" || { echo "error: cargo build failed" >&2; exit 1; }
    GEA_BIN=$(grep '"reason":"compiler-artifact"' "$messages" | grep '"kind":\["bin"\]' \
        | grep '"name":"gea"' | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -n 1)
    [ -n "$GEA_BIN" ] || { echo "error: cargo named no gea binary" >&2; exit 1; }
fi
[ -x "$GEA_BIN" ] || { echo "error: $GEA_BIN is not an executable gea" >&2; exit 1; }
# docker takes a relative mount source for a volume's name, so the path is made absolute.
case "$GEA_BIN" in
    /*) ;;
    *) GEA_BIN="$(cd "$(dirname "$GEA_BIN")" && pwd)/$(basename "$GEA_BIN")" ;;
esac

set -- docker run --rm --name "$name" --network none \
    -v "$GEA_BIN:/usr/local/bin/gea:ro" \
    -v "$ROOT/scripts/powershell-completion.ps1:/opt/gea/powershell-completion.ps1:ro" \
    "$IMAGE" pwsh -NoProfile -NonInteractive -File /opt/gea/powershell-completion.ps1
# A hard limit, so a check that hangs fails instead of holding the shared itest lock: GNU
# timeout, as `gtimeout` where coreutils is installed under that name (macOS), else none.
# --foreground leaves docker in the script's process group rather than one of timeout's own.
if command -v timeout >/dev/null 2>&1; then
    limit=timeout
elif command -v gtimeout >/dev/null 2>&1; then
    limit=gtimeout
else
    limit=
    echo "warning: no timeout or gtimeout on PATH; the PowerShell check runs without a limit" >&2
fi
if [ -n "$limit" ]; then
    set -- "$limit" --foreground --kill-after=10 "${PWSH_CHECK_TIMEOUT:-600}" "$@"
fi
# Run in the background and waited on: a shell runs a trap only once its foreground command
# ends, and pwsh in the container keeps running through the SIGINT docker passes it, so a
# Ctrl-C would wait for it. A `wait` is cut short by a trapped signal, whose trap then removes
# the container, which ends docker too.
"$@" &
status=0
wait "$!" || status=$?
exit "$status"
