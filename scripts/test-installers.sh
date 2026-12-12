#!/bin/sh
# Tests install.sh against real release downloads.
#
#   mise run installer-check
#
# The one thing faked is GitHub's release *listing*, through a `curl` shim that answers
# api.github.com/repos/perfectra1n/gea/releases* from a fixture and passes everything else
# to the real curl. That is what lets a test decide what "the latest release" is, which is
# the situation this file exists for: v0.2.3 and v0.2.4 were released from the fjo
# repository, so this repository's newest release was older than gea's newest release
# until the first one published from here. Archives and checksums are downloaded for
# real, so this needs the network.
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
REAL_CURL=$(command -v curl) || { echo "need curl" >&2; exit 1; }
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT INT TERM
mkdir -p "$T/bin"
export REAL_CURL

cat > "$T/bin/curl" <<'SHIM'
#!/bin/sh
for a in "$@"; do
    case "$a" in https://*) printf '%s\n' "$a" >> "$CURL_LOG" ;; esac
done
for a in "$@"; do
    case "$a" in
        https://api.github.com/repos/perfectra1n/gea/releases*)
            # A missing fixture stands for the API refusing the request (403, rate limit).
            [ -f "$FIXTURE" ] || exit 22
            cat "$FIXTURE"; exit 0 ;;
    esac
done
exec "$REAL_CURL" "$@"
SHIM
chmod +x "$T/bin/curl"

# release TAG DRAFT PRERELEASE: one release, in the field order api.github.com uses
# (tag_name, draft, prerelease).
release() {
    printf '  {\n    "url": "https://api.github.com/repos/perfectra1n/gea/releases/1",\n'
    printf '    "tag_name": "%s",\n    "target_commitish": "main",\n    "name": "%s",\n' "$1" "$1"
    printf '    "draft": %s,\n    "immutable": false,\n    "prerelease": %s,\n' "$2" "$3"
    printf '    "created_at": "2026-11-10T01:39:15Z"\n  }'
}
# This repository before its first release after v0.2.4: the newest one here is v0.2.2.
{ printf '[\n'; release v0.2.2 false false; printf ',\n'; release v0.2.1 false false
  printf '\n]\n'; } > "$T/before.json"
# After it: a draft and a prerelease sit above the newest published release.
{ printf '[\n'; release v0.2.6 true false; printf ',\n'; release v0.2.6-rc.1 false true
  printf ',\n'; release v0.2.5 false false; printf ',\n'; release v0.2.2 false false
  printf '\n]\n'; } > "$T/after.json"

fails=0
n=0
# run NAME FIXTURE [VAR=value ...]  -> leaves $out, $log, $dir, $rc
run() {
    name=$1; fixture=$2; shift 2
    n=$((n + 1))
    dir="$T/install-$n"; log="$T/curl-$n.log"; out="$T/out-$n.txt"
    : > "$log"
    rc=0
    env PATH="$T/bin:$PATH" CURL_LOG="$log" FIXTURE="$T/$fixture" HOME="$T/home-$n" \
        GEA_INSTALL_DIR="$dir" GEA_NO_COMPLETIONS=1 \
        "$@" "${RUN_SHELL:-sh}" "$ROOT/install.sh" > "$out" 2>&1 || rc=$?
}
ok()   { printf 'ok    %s\n' "$name"; }
fail() { printf 'FAIL  %s: %s\n' "$name" "$1"; sed 's/^/      | /' "$out"; fails=$((fails + 1)); }
expect_version() {
    got=$("$dir/gea" --version 2>/dev/null || true)
    # `--version` prints e.g. "gea 0.2.4 (Gitea API 28.4.0)".
    case "$rc:$got" in
        "0:gea $1 "*) ok ;;
        *) fail "wanted 'gea $1 (...)', got '$got' (exit $rc)" ;;
    esac
}
# expect_requested REPO TAG VERSION: the archive was asked for at that repository and tag.
# The target is whatever the installer said it picked for this machine.
expect_requested() {
    target=$(sed -n 's/^gea: installing v[^ ]* for //p' "$out")
    url="https://github.com/$1/releases/download/$2/gea-$3-$target.tar.gz"
    if [ -n "$target" ] && grep -qxF "$url" "$log"; then ok; else fail "never requested $url"; fi
}

run "latest is v0.2.4, from the fjo repository, while this repository's newest release is v0.2.2" before.json
expect_version 0.2.4
expect_requested perfectra1n/fjo gea-v0.2.4 v0.2.4

# v0.2.5 may not exist yet, in which case the install fails; what is asserted is where it looked.
run "latest is this repository's newest published release once it is past v0.2.4" after.json
expect_requested perfectra1n/gea v0.2.5 v0.2.5

run "GEA_VERSION=v0.2.2 installs from this repository" before.json GEA_VERSION=v0.2.2
expect_version 0.2.2
expect_requested perfectra1n/gea v0.2.2 v0.2.2

run "GEA_VERSION=v0.2.3 installs from the fjo repository" after.json GEA_VERSION=v0.2.3
expect_version 0.2.3
expect_requested perfectra1n/fjo gea-v0.2.3 v0.2.3

run "GEA_VERSION accepts the fjo repository's tag spelling, gea-v0.2.4" after.json GEA_VERSION=gea-v0.2.4
expect_version 0.2.4
expect_requested perfectra1n/fjo gea-v0.2.4 v0.2.4

# `curl ... | bash` is how many people run an installer, and bash outside POSIX mode does
# not carry `set -e` into a command substitution. A failed listing must stop the install
# there too, and must never be mistaken for "nothing newer here" and install v0.2.4.
expect_refused() {
    if [ "$rc" -ne 0 ] && [ ! -e "$dir/gea" ] && grep -q 'could not list the releases' "$out"; then
        ok
    else
        fail "wanted a refusal naming the release listing, got exit $rc"
    fi
}
if command -v bash >/dev/null 2>&1; then
    RUN_SHELL=bash
    run "a failed release listing stops the install under bash" api-down.json
    expect_refused
    unset RUN_SHELL
fi
run "a failed release listing stops the install under sh" api-down.json
expect_refused

if [ "$fails" -ne 0 ]; then
    printf '%s installer test(s) failed\n' "$fails"
    exit 1
fi
printf 'all installer tests passed\n'
