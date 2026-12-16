#!/bin/sh
# Clean install probe: installs one published Workspace release through a released `winter` launcher into fresh
# homes, checks the cached entry against the verified archive before any launch, then exercises the installed
# binary directly and through the launcher's dispatch route.
#
#   scripts/release-install.sh <absolute-winter-path> <version> <target> <verified-archive> [--rehearsal-repo <R>]
#
# Success prints the record on stdout and exits 0. The first failure exits 1 with one line on stderr naming the
# target, version, failed step and observed result. The scratch tree is removed on either exit.

set -u

OFFICIAL_REPOSITORY=c5xlabs/winter-workspace
SYSTEM_PATH=/usr/bin:/bin:/usr/sbin:/sbin
CATALOG='{"services":["workspace/probe-compose","workspace/probe-docker","workspace/probe-tmux"]}'

usage() {
    echo "usage: release-install.sh <absolute-winter-path> <version> <target> <verified-archive> [--rehearsal-repo <owner/repo>]" >&2
    exit 2
}

[ "$#" -eq 4 ] || [ "$#" -eq 6 ] || usage
winter=$1
version=$2
target=$3
archive=$4
rehearsal=
if [ "$#" -eq 6 ]; then
    [ "$5" = --rehearsal-repo ] || usage
    rehearsal=$6
fi

root=
cleanup() {
    if [ -n "$root" ]; then
        rm -rf "$root"
    fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

fail() {
    step=$1
    shift
    printf 'release-install: %s %s: %s: %s\n' "$target" "$version" "$step" "$*" >&2
    exit 1
}

# The first line of a file, for a diagnostic.
first_line() {
    if [ -s "$1" ]; then
        sed -n '1p' "$1"
    else
        echo '(empty)'
    fi
}

# Whether a directory holds any entry other than directories.
holds_files() {
    [ -d "$1" ] && [ -n "$(find "$1" ! -type d | sed -n '1p')" ]
}

case $version in
    '' | *[!0-9A-Za-z.+-]*) fail arguments "invalid version '$version'" ;;
esac
case $target in
    '' | *[!0-9A-Za-z_-]*) fail arguments "invalid target '$target'" ;;
esac
case $winter in
    /*) ;;
    *) fail arguments "the winter path must be absolute" ;;
esac
[ -f "$winter" ] && [ -x "$winter" ] || fail arguments "$winter is not an executable file"
if [ -n "$rehearsal" ]; then
    printf '%s\n' "$rehearsal" | grep -Eqx '[A-Za-z0-9]([A-Za-z0-9-]*[A-Za-z0-9])?/[A-Za-z0-9._-]+' ||
        fail arguments "invalid rehearsal repository"
    rehearsal=$(printf '%s' "$rehearsal" | tr 'A-Z' 'a-z')
    case $rehearsal in
        */. | */..) fail arguments "invalid rehearsal repository" ;;
    esac
fi
[ -f "$archive" ] && [ ! -h "$archive" ] || fail arguments "$archive is not a regular file"
archive=$(cd "$(dirname "$archive")" && pwd -P)/$(basename "$archive")

if command -v sha256sum >/dev/null 2>&1; then
    digest=$(sha256sum "$archive" | cut -c1-64)
else
    digest=$(shasum -a 256 "$archive" | cut -c1-64)
fi

checkout=$(cd "$(dirname "$0")/.." && pwd -P)
root=$(mktemp -d "${TMPDIR:-/tmp}/winter-workspace-install.XXXXXX") || fail scratch "cannot create a temporary root"
root=$(cd "$root" && pwd -P)
case "$root/" in
    "$checkout"/*) fail scratch "the temporary root $root is inside the checkout" ;;
esac

project=$root/project
home=$root/home
config=$root/config
base=$root/cache
scratch=$root/tmp
reference=$root/reference
seen=$root/seen
mkdir "$project" "$home" "$config" "$base" "$scratch" "$reference" "$seen" || fail scratch "cannot create the homes"

# Runs a child with only the probe's homes, the system PATH and the locale. `cache` is its XDG_CACHE_HOME; any
# further `KEY=value` words before the command are added for that child alone.
cache=$base
run() {
    (cd "$project" && exec env -i HOME="$home" XDG_CONFIG_HOME="$config" XDG_CACHE_HOME="$cache" \
        TMPDIR="$scratch" PATH="$SYSTEM_PATH" LANG=C LC_ALL=C "$@")
}

# The executable the verified archive holds: the reference for the installed bytes.
tar -xJf "$archive" -C "$reference" 2>"$seen/tar" || fail reference "cannot extract $archive: $(first_line "$seen/tar")"
expected=$reference/winter-workspace-$target/winter-workspace
[ -f "$expected" ] && [ ! -h "$expected" ] || fail reference "the archive holds no regular winter-workspace-$target/winter-workspace"

# The launcher: its version for the record, and whether it manages versions (and so takes --offline).
run "$winter" --version >"$seen/out" 2>"$seen/err" || fail launcher-version "exit $?: $(first_line "$seen/err")"
launcher=$(first_line "$seen/out")
run "$winter" --help >"$seen/out" 2>"$seen/err" || fail launcher-help "exit $?: $(first_line "$seen/err")"
if grep -q -- '--offline' "$seen/out"; then
    route="$winter --offline workspace"
    set -- --offline workspace
else
    route="$winter workspace"
    set -- workspace
fi

printf '[versions]\nworkspace = "%s"\n' "$version" >"$project/.winterrc"
cp "$project/.winterrc" "$seen/winterrc"

# The install: a fresh fetch from exactly one repository.
if [ -n "$rehearsal" ]; then
    repository=$rehearsal
    run WINTER_WORKSPACE_RELEASE_REPO="$rehearsal" "$winter" install workspace "$version" >"$seen/out" 2>"$seen/err"
else
    repository=$OFFICIAL_REPOSITORY
    run "$winter" install workspace "$version" >"$seen/out" 2>"$seen/err"
fi
status=$?
[ "$status" -eq 0 ] || fail install "exit $status: $(first_line "$seen/out"); $(first_line "$seen/err")"
printf 'workspace %s fetched\n' "$version" >"$seen/fetched"
cmp -s "$seen/out" "$seen/fetched" || fail install "expected 'workspace $version fetched', saw '$(first_line "$seen/out")'"

entry_home=$base
if [ -n "$rehearsal" ]; then
    entry_home=$base/winter/rehearsals/$rehearsal
    line="winter: workspace rehearsal from $rehearsal; XDG_CACHE_HOME=$entry_home"
    grep -Fqx -- "$line" "$seen/err" ||
        fail rehearsal-home "expected '$line', saw '$(grep '^winter: workspace rehearsal' "$seen/err" | sed -n '1p')'"
    ! holds_files "$base/winter/versions" || fail rehearsal-cache "the rehearsal wrote to the ordinary cache"
fi

# The cached entry, checked before either launch.
entry=$entry_home/winter/versions/workspace/$version/$target
installed=$entry/winter-workspace
[ -f "$installed" ] && [ ! -h "$installed" ] && [ -x "$installed" ] ||
    fail entry "$installed is not an executable regular file"
cmp -s "$installed" "$expected" || fail entry "the installed executable differs from the verified archive"
manifest=$entry/component.toml
[ -f "$manifest" ] && [ ! -h "$manifest" ] || fail manifest "$manifest is not a regular file"
printf '%s\n' 'executable = "winter-workspace"' 'handoff = 1' "role = \"workspace\"" \
    "target = \"$target\"" "version = \"$version\"" >"$seen/manifest"
grep -v '^[[:space:]]*$' "$manifest" | LC_ALL=C sort | cmp -s - "$seen/manifest" ||
    fail manifest "the installed manifest does not identify workspace $version $target, handoff 1, winter-workspace"

# Launches, from the entry's home, with no repository override.
cache=$entry_home
printf 'winter-workspace %s\n' "$version" >"$seen/version"

# Checks `--help` and `--version` of one route: the words of its command.
check_identity() {
    name=$1
    shift
    run "$@" --help >"$seen/out" 2>"$seen/err" || fail "$name-help" "exit $?: $(first_line "$seen/err")"
    grep -qw context "$seen/out" || fail "$name-help" "the help lists no context command"
    run "$@" --version >"$seen/out" 2>"$seen/err" || fail "$name-version" "exit $?: $(first_line "$seen/err")"
    cmp -s "$seen/out" "$seen/version" ||
        fail "$name-version" "expected 'winter-workspace $version', saw '$(first_line "$seen/out")'"
}

check_identity direct "$installed"
check_identity routed "$winter" "$@"

run "$winter" "$@" context --json >"$seen/out" 2>"$seen/err" || fail routed-context "exit $?: $(first_line "$seen/err")"
[ "$(wc -l <"$seen/out")" -le 1 ] &&
    grep -q '^{.*}$' "$seen/out" &&
    grep -q '"id":"root"' "$seen/out" &&
    grep -q '"title":"[^"]' "$seen/out" &&
    grep -q '"text":"[^"]' "$seen/out" ||
    fail routed-context "expected the root context with a title and text, saw '$(first_line "$seen/out" | cut -c1-120)'"

mkdir -p "$project/.winter/config/service-docker" "$project/.winter/config/service-process-compose" \
    "$project/.winter/config/service-tmux" || fail catalog "cannot write the fixture"
: >"$project/.winter/config.toml"
printf "[[service]]\nname = 'probe-docker'\nscope = 'workspace'\n" >"$project/.winter/config/service-docker/config.toml"
printf "[[service]]\nname = 'probe-compose'\nscope = 'workspace'\ncmd = 'true'\n" \
    >"$project/.winter/config/service-process-compose/config.toml"
printf "[[service]]\nname = 'probe-tmux'\ntarget = '0.0'\nscope = 'workspace'\ncmd = 'true'\n" \
    >"$project/.winter/config/service-tmux/config.toml"
printf '%s\n' "$CATALOG" >"$seen/catalog"
run "$winter" "$@" service catalog >"$seen/out" 2>"$seen/err" || fail routed-catalog "exit $?: $(first_line "$seen/err")"
cmp -s "$seen/out" "$seen/catalog" || fail routed-catalog "expected $CATALOG, saw '$(first_line "$seen/out")'"
[ ! -s "$seen/err" ] || fail routed-catalog "warned: $(first_line "$seen/err")"

# What the run must have left alone.
cmp -s "$project/.winterrc" "$seen/winterrc" || fail selection "project/.winterrc changed"
! holds_files "$config" || fail user-default "the run wrote under XDG_CONFIG_HOME: $(find "$config" ! -type d | sed -n '1p')"
if [ -n "$rehearsal" ]; then
    ! holds_files "$base/winter/versions" || fail rehearsal-cache "the rehearsal wrote to the ordinary cache"
fi

printf 'repository=%s\n' "$repository"
printf 'tag=v%s\n' "$version"
printf 'commit=%s\n' "${GITHUB_SHA:-}"
printf 'target=%s\n' "$target"
printf 'archive_sha256=%s\n' "$digest"
printf 'launcher=%s\n' "$launcher"
printf 'route=%s\n' "$route"
printf 'direct=pass\n'
printf 'routed=pass\n'
