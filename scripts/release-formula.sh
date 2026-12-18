#!/bin/sh
# Formula check: proves the generated winter-workspace.rb in a throwaway Homebrew tap, from the staged assets of the
# release under check. The formula is judged as generated first: each download must be this repository's archive at this
# tag, with the digest of the staged file. Only then are its URLs pointed at the staged files, its checksums untouched,
# to upgrade an installed fixture 0.0.1, run the result and uninstall it.
#
#   scripts/release-formula.sh <assets-directory> <tag>
#
# <assets-directory> holds winter-workspace.rb and the archive of every target. GITHUB_REPOSITORY names the repository.
# Runs only in GitHub Actions, since it changes the Homebrew installation on PATH. The first failure exits 1 with one
# last line on stderr, `release-formula: <repository> <tag>: <step>: <detail>`. The scratch tree is removed on either
# exit; the runner is disposable, so a failed run leaves the tap and the package in Homebrew.

set -u

TARGETS='aarch64-apple-darwin aarch64-unknown-linux-musl x86_64-apple-darwin x86_64-unknown-linux-musl'
PACKAGE=winter-workspace
TAP=local/throwaway

[ "$#" -eq 2 ] || {
    echo "usage: release-formula.sh <assets-directory> <tag>" >&2
    exit 2
}
assets=$1
tag=$2
repository=${GITHUB_REPOSITORY:-}

work=
cleanup() {
    if [ -n "$work" ]; then
        rm -rf "$work"
    fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

fail() {
    step=$1
    shift
    printf 'release-formula: %s %s: %s: %s\n' "${repository:-(no repository)}" "$tag" "$step" "$*" >&2
    exit 1
}

[ "${CI:-}" = true ] && [ "${GITHUB_ACTIONS:-}" = true ] ||
    fail refused "this is not a GitHub Actions runner; the check changes the Homebrew installation it runs under"
printf '%s\n' "$repository" | grep -Eqx '[A-Za-z0-9-]+/[A-Za-z0-9._-]+' ||
    fail arguments "GITHUB_REPOSITORY is not owner/repo"
printf '%s\n' "$tag" | grep -Eqx 'v[0-9]+\.[0-9]+\.[0-9]+(-rc\.[1-9][0-9]*)?' ||
    fail arguments "the tag is not vX.Y.Z or vX.Y.Z-rc.N"
version=${tag#v}
[ -d "$assets" ] || fail arguments "no directory at $assets"
assets=$(cd "$assets" && pwd -P) || fail arguments "cannot enter $1"
formula=$assets/$PACKAGE.rb
fixture=$(cd "$(dirname "$0")/release-formula-fixture" && pwd -P) || fail arguments "the fixture is missing"

work=$(mktemp -d "${TMPDIR:-/tmp}/winter-workspace-formula.XXXXXX") || fail scratch "cannot create a temporary root"
mkdir "$work/project" "$work/homebrew" "$work/cache" || fail scratch "cannot create the homes"

# The staged release: the digest of every target's archive, one `<archive> <digest>` line each.
[ -f "$formula" ] && [ ! -h "$formula" ] || fail staged "$PACKAGE.rb is not a regular file in $assets"
for target in $TARGETS; do
    archive=$PACKAGE-$target.tar.xz
    [ -f "$assets/$archive" ] && [ ! -h "$assets/$archive" ] ||
        fail staged "$archive is not a regular file in $assets"
    if command -v sha256sum >/dev/null 2>&1; then
        digest=$(sha256sum <"$assets/$archive" | cut -c1-64)
    else
        digest=$(shasum -a 256 <"$assets/$archive" | cut -c1-64)
    fi
    [ "${#digest}" -eq 64 ] || fail staged "cannot take the SHA-256 of $archive"
    printf '%s %s\n' "$archive" "$digest" >>"$work/staged"
done

# The formula as generated, before anything is rewritten: it downloads each staged archive once, from this repository
# at this tag, with its digest on the next line, and nothing else. GitHub ignores the case of a repository's name.
fault=$(awk -v host=https://github.com/ -v repository="$repository" -v tag="$tag" -v version="$version" '
    function fault(detail) { if (!found) print detail; found = 1; exit }
    function value(line) {
        sub(/^[ \t]*[a-z0-9]+ "/, "", line)
        sub(/"[ \t]*$/, "", line)
        return line
    }
    BEGIN {
        path = "/releases/download/" tag "/"
        base = host repository path
        start = length(host repository)
    }
    FNR == NR { digest[$1] = $2; order[++count] = $1; next }
    archive != "" {
        if ($0 !~ /^[ \t]*sha256 "[^"]*"[ \t]*$/) fault("no sha256 follows the url of " archive)
        if (value($0) != digest[archive])
            fault("the SHA-256 of the staged " archive " is " digest[archive] " but the formula says " value($0))
        archive = ""
        next
    }
    /^[ \t]*url "[^"]*"[ \t]*$/ {
        url = value($0)
        name = substr(url, length(base) + 1)
        if (tolower(substr(url, 1, start)) != tolower(host repository) ||
            substr(url, start + 1, length(path)) != path || !(name in digest))
            fault(url " is not a staged archive under " base)
        if (named[name]++) fault("it names " name " more than once")
        archive = name
        next
    }
    /^[ \t]*version "[^"]*"[ \t]*$/ {
        if (value($0) != version) fault("its version is " value($0) ", not " version)
        versions++
        next
    }
    /^[ \t]*(desc|homepage) "[^"]*"[ \t]*$/ { next }
    /^[ \t]*(url|sha256|version|mirror|head|resource|patch|bottle|depends_on)([^A-Za-z0-9_]|$)/ || /:\/\// {
        fault("line " FNR " is not one the check can judge: " $0)
    }
    END {
        if (found) exit
        if (archive != "") fault("no sha256 follows the url of " archive)
        for (i = 1; i <= count; i++) if (!(order[i] in named)) fault("it does not name " order[i])
        if (versions != 1) fault("it does not state one version")
    }
' "$work/staged" "$formula") || fail formula "cannot read $formula"
[ -z "$fault" ] || fail formula "$fault"

# Homebrew, with its downloads and the version cache of the launcher in homes of this run.
export HOMEBREW_NO_AUTO_UPDATE=1
# Set, it makes brew clone all of homebrew/core.
unset HOMEBREW_NO_INSTALL_FROM_API
export HOMEBREW_CACHE="$work/homebrew"
export XDG_CACHE_HOME="$work/cache"
command -v brew >/dev/null 2>&1 || fail homebrew "brew is not on PATH"
prefix=$(brew --prefix) && [ -n "$prefix" ] || fail homebrew "brew --prefix failed"
installed=$prefix/bin/$PACKAGE
[ ! -e "$installed" ] && [ ! -h "$installed" ] || fail refused "$installed is already installed"

# What the launcher would have cached. Homebrew must leave it alone throughout.
versions=$XDG_CACHE_HOME/winter/versions/workspace
marker=$versions/$version/marker
mkdir -p "$versions/$version" || fail marker "cannot create $versions"
echo "cached $version" >"$marker" || fail marker "cannot write $marker"

# Puts formula $1 into the tap with each url replaced by the file of the same name in directory $2.
place() {
    DIRECTORY=$2 awk '
        /^[ \t]*url "/ {
            indent = $0
            sub(/url ".*/, "", indent)
            name = $0
            sub(/.*\//, "", name)
            print indent "url \"file://" ENVIRON["DIRECTORY"] "/" name
            next
        }
        { print }
    ' "$1" >"$tap_directory/Formula/$PACKAGE.rb"
}

# Checks that the installed executable reports version $2, failing step $1. It runs in an empty directory.
check_version() {
    seen=$(cd "$work/project" && "$installed" --version 2>&1) || fail "$1" "$PACKAGE --version failed: $seen"
    [ "$seen" = "$PACKAGE $2" ] || fail "$1" "expected '$PACKAGE $2', saw '$seen'"
}

brew tap-new --no-git "$TAP" >&2 || fail tap "brew tap-new $TAP failed"
tap_directory=$(brew --repository "$TAP") && [ -n "$tap_directory" ] || fail tap "brew --repository $TAP failed"
mkdir -p "$tap_directory/Formula" || fail tap "cannot write $tap_directory"

place "$fixture/$PACKAGE.rb" "$fixture" || fail install "cannot write the fixture formula"
brew install "$TAP/$PACKAGE" >&2 || fail install "brew install $TAP/$PACKAGE failed on the fixture 0.0.1"
check_version install 0.0.1

place "$formula" "$assets" || fail upgrade "cannot write the formula"
brew upgrade "$TAP/$PACKAGE" >&2 || fail upgrade "brew upgrade $TAP/$PACKAGE failed"

help=$(cd "$work/project" && "$installed" --help 2>&1) || fail help "$PACKAGE --help failed: $help"
printf '%s\n' "$help" | grep -qw context || fail help "the help lists no context command"
check_version version "$version"

# --force removes every version: a runner that sets HOMEBREW_NO_INSTALL_CLEANUP still holds the fixture.
brew uninstall --force "$TAP/$PACKAGE" >&2 || fail uninstall "brew uninstall $TAP/$PACKAGE failed"
[ ! -e "$installed" ] && [ ! -h "$installed" ] || fail uninstall "$installed remains"
[ -f "$marker" ] && [ "$(cat "$marker")" = "cached $version" ] ||
    fail marker "Homebrew removed or changed the version cache marker $marker"
[ "$(find "$versions" ! -type d)" = "$marker" ] || fail marker "Homebrew wrote to the version cache $versions"

brew untap "$TAP" >&2 || fail untap "brew untap $TAP failed"
[ ! -e "$tap_directory" ] || fail untap "$tap_directory remains"

printf 'release-formula: %s %s: ok\n' "$repository" "$tag"
