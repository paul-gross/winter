#!/usr/bin/env bash
# Installs the pinned release tools into .tools/bin: cargo-about, which `cargo dev notices` runs, and cargo-dist
# (as `dist`), which `cargo dev dist` runs.
# Each prebuilt download is checked against the digest dev-tools.env pins before it is unpacked or run.
# Requires network access. Writes only .tools/ inside the repository. The gates never need it.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo"

die() {
	echo "bootstrap-tools: $*" >&2
	exit 1
}

for tool in curl tar xz; do
	command -v "$tool" >/dev/null 2>&1 || die "missing prerequisite '$tool'"
done
if command -v sha256sum >/dev/null 2>&1; then
	sha256=(sha256sum)
elif command -v shasum >/dev/null 2>&1; then
	sha256=(shasum -a 256)
else
	die "missing prerequisite 'sha256sum' or 'shasum'"
fi

# Pins: parsed, never sourced. The WINTER_ ones are the launcher of scripts/release-verify-install.sh, not installed here.
keys=(CARGO_ABOUT_VERSION CARGO_ABOUT_SHA256_X86_64_UNKNOWN_LINUX_MUSL CARGO_ABOUT_SHA256_AARCH64_UNKNOWN_LINUX_MUSL
	CARGO_ABOUT_SHA256_X86_64_APPLE_DARWIN CARGO_ABOUT_SHA256_AARCH64_APPLE_DARWIN
	CARGO_DIST_VERSION CARGO_DIST_SHA256_X86_64_UNKNOWN_LINUX_MUSL CARGO_DIST_SHA256_AARCH64_UNKNOWN_LINUX_MUSL
	CARGO_DIST_SHA256_X86_64_APPLE_DARWIN CARGO_DIST_SHA256_AARCH64_APPLE_DARWIN
	WINTER_VERSION WINTER_SHA256_X86_64_UNKNOWN_LINUX_MUSL WINTER_SHA256_AARCH64_UNKNOWN_LINUX_MUSL
	WINTER_SHA256_X86_64_APPLE_DARWIN WINTER_SHA256_AARCH64_APPLE_DARWIN)
for key in "${keys[@]}"; do printf -v "$key" '%s' ""; done
while IFS= read -r line || [[ -n "$line" ]]; do
	[[ "$line" =~ ^[A-Z0-9_]+=[^[:space:]]+$ ]] || die "dev-tools.env: invalid line: $line"
	key="${line%%=*}"
	[[ " ${keys[*]} " == *" $key "* ]] || die "dev-tools.env: unknown key: $key"
	[[ -z "${!key}" ]] || die "dev-tools.env: duplicate key: $key"
	printf -v "$key" '%s' "${line#*=}"
done <dev-tools.env

case "$(uname -s)" in
Linux) os=unknown-linux-musl ;;
Darwin) os=apple-darwin ;;
*) die "unsupported OS: $(uname -s)" ;;
esac
case "$(uname -m)" in
x86_64 | amd64) arch=x86_64 ;;
arm64 | aarch64) arch=aarch64 ;;
*) die "unsupported architecture: $(uname -m)" ;;
esac
target="$arch-$os"

tools="$repo/.tools"
# The scratch directory of the tool being installed, removed however the script ends.
work=""
trap 'rm -rf "$work"' EXIT

# install_tool <name> <pin prefix> <binary name> <archive> <url> <path of the binary inside the archive> <expected --version output>
# Reuses only a binary whose bytes this script verified: the digest of its archive is recorded beside it.
install_tool() {
	local name="$1" prefix="$2" binary="$3" archive="$4" url="$5" member="$6" banner="$7"
	local version_key="${prefix}_VERSION" version digest_key digest installed
	version="${!version_key}"
	[[ -n "$version" ]] || die "dev-tools.env: missing key: $version_key"
	digest_key="${prefix}_SHA256_$(tr 'a-z-' 'A-Z_' <<<"$target")"
	digest="${!digest_key:-}"
	[[ "$digest" =~ ^[0-9a-f]{64}$ ]] || die "dev-tools.env: missing or malformed key: $digest_key"

	installed="$tools/bin/$binary"
	if [[ -x "$installed" && "$(cat "$installed.sha256" 2>/dev/null || true)" == "$digest" ]]; then
		echo "reusing $name $version"
		return 0
	fi

	rm -rf "$work"
	work="$(mktemp -d)"
	curl -fsSL -o "$work/$archive" "$url"
	# Compared here, since the sha256sum of macOS has no --status.
	[[ "$("${sha256[@]}" <"$work/$archive" | cut -c1-64)" == "$digest" ]] ||
		die "checksum mismatch for $archive: expected $digest from dev-tools.env"
	tar -xf "$work/$archive" -C "$work" "$member"

	mkdir -p "$tools/bin"
	rm -f "$installed.sha256"
	install -m 0755 "$work/$member" "$installed"
	[[ "$("$installed" --version)" == "$banner" ]] ||
		die "installed $name does not report $version"
	printf '%s\n' "$digest" >"$installed.sha256"
	echo "installed $name $version (checksum verified)"
}

about="cargo-about-$CARGO_ABOUT_VERSION-$target"
install_tool cargo-about CARGO_ABOUT cargo-about "$about.tar.gz" \
	"https://github.com/EmbarkStudios/cargo-about/releases/download/$CARGO_ABOUT_VERSION/$about.tar.gz" \
	"$about/cargo-about" "cargo-about $CARGO_ABOUT_VERSION"

dist="cargo-dist-$target"
install_tool cargo-dist CARGO_DIST dist "$dist.tar.xz" \
	"https://github.com/axodotdev/cargo-dist/releases/download/v$CARGO_DIST_VERSION/$dist.tar.xz" \
	"$dist/dist" "cargo-dist $CARGO_DIST_VERSION"
