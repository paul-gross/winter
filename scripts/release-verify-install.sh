#!/bin/sh
# Clean install check of one target of a published release, run after the release's public assets were verified.
#
#   scripts/release-verify-install.sh <target> <tag> <archive-sha256>
#
# <archive-sha256> is the digest `cargo dev release verify` gave for the target's archive. The script downloads the
# `winter` launcher dev-tools.env pins and the target's public archive, and checks both digests before it unpacks or
# runs anything. Then scripts/release-install.sh installs the release through that launcher. GITHUB_REPOSITORY names the
# repository of the release; any but the official one is a rehearsal. The result is added to the run summary in
# GITHUB_STEP_SUMMARY. The first failure exits 1 with one line on stderr,
# `release-verify: install: <repository> <tag>: <target>: <detail>`, or the probe's own.

set -u

OFFICIAL_REPOSITORY=c5xlabs/winter-workspace
LAUNCHER_REPOSITORY=c5xlabs/winter

[ "$#" -eq 3 ] || {
    echo "usage: release-verify-install.sh <target> <tag> <archive-sha256>" >&2
    exit 2
}
target=$1
tag=$2
digest=$3
repository=$(printf '%s' "${GITHUB_REPOSITORY:-}" | tr 'A-Z' 'a-z')
scripts=$(cd "$(dirname "$0")" && pwd -P)
pins=$scripts/../dev-tools.env

work=
cleanup() {
    if [ -n "$work" ]; then
        rm -rf "$work"
    fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# Adds the result and the text of file $2 to the run summary.
summarize() {
    [ -n "${GITHUB_STEP_SUMMARY:-}" ] || return 0
    {
        printf '### Clean install: %s: %s\n\n```text\n' "$target" "$1"
        cat "$2"
        printf '```\n\n'
    } >>"$GITHUB_STEP_SUMMARY"
}

fail() {
    line="release-verify: install: ${repository:-(no repository)} $tag: $target: $*"
    printf '%s\n' "$line" >&2
    if [ -n "$work" ]; then
        printf '%s\ncommit=%s\n' "$line" "${GITHUB_SHA:-}" >"$work/failure"
        summarize failed "$work/failure"
    fi
    exit 1
}

work=$(mktemp -d "${TMPDIR:-/tmp}/winter-workspace-verify.XXXXXX") || fail "cannot create a temporary directory"

printf '%s\n' "$repository" | grep -Eqx '[a-z0-9-]+/[a-z0-9._-]+' || fail "GITHUB_REPOSITORY is not owner/repo"
printf '%s\n' "$tag" | grep -Eqx 'v[0-9]+\.[0-9]+\.[0-9]+(-rc\.[1-9][0-9]*)?' || fail "the tag is not vX.Y.Z or vX.Y.Z-rc.N"
case $target in
    aarch64-apple-darwin | aarch64-unknown-linux-musl | x86_64-apple-darwin | x86_64-unknown-linux-musl) ;;
    *) fail "not a release target" ;;
esac

# The value of one pin: parsed, never sourced.
pin() {
    sed -n "s/^$1=//p" "$pins"
}

# Downloads $1 to file $2, with no credentials or user configuration.
download() {
    curl --disable --fail --silent --show-error --location --proto =https --proto-redir =https --retry 3 \
        --connect-timeout 30 --max-time 300 --output "$2" "$1" 2>"$work/curl" ||
        fail "cannot download $1: $(sed -n '1p' "$work/curl")"
}

# Requires the SHA-256 of file $1 to be $2, which $3 gives.
require_digest() {
    printf '%s\n' "$2" | grep -Eqx '[0-9a-f]{64}' || fail "no SHA-256 digest from $3"
    if command -v sha256sum >/dev/null 2>&1; then
        found=$(sha256sum <"$1" | cut -c1-64)
    else
        found=$(shasum -a 256 <"$1" | cut -c1-64)
    fi
    [ "$found" = "$2" ] || fail "the SHA-256 of $(basename "$1") is $found, not $2 from $3"
}

version=$(pin WINTER_VERSION)
printf '%s\n' "$version" | grep -Eqx '[0-9]+\.[0-9]+\.[0-9]+' || fail "dev-tools.env pins no released winter version"
launcher=winter-$target.tar.xz
download "https://github.com/$LAUNCHER_REPOSITORY/releases/download/v$version/$launcher" "$work/$launcher"
require_digest "$work/$launcher" "$(pin "WINTER_SHA256_$(printf '%s' "$target" | tr 'a-z-' 'A-Z_')")" dev-tools.env

archive=winter-workspace-$target.tar.xz
download "https://github.com/$repository/releases/download/$tag/$archive" "$work/$archive"
require_digest "$work/$archive" "$digest" "the verified release"

mkdir "$work/launcher" || fail "cannot create a temporary directory"
tar -xJf "$work/$launcher" -C "$work/launcher" 2>"$work/tar" || fail "cannot extract $launcher: $(sed -n '1p' "$work/tar")"
winter=$work/launcher/winter-$target/winter

set -- "$winter" "${tag#v}" "$target" "$work/$archive"
[ "$repository" = "$OFFICIAL_REPOSITORY" ] || set -- "$@" --rehearsal-repo "$repository"
if "$scripts/release-install.sh" "$@" >"$work/record" 2>"$work/error"; then
    cat "$work/record"
    summarize passed "$work/record"
else
    cat "$work/error" >&2
    printf 'repository=%s\ntag=%s\ncommit=%s\n' "$repository" "$tag" "${GITHUB_SHA:-}" >>"$work/error"
    summarize failed "$work/error"
    exit 1
fi
