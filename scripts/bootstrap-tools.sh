#!/usr/bin/env bash
# Installs the pinned release tools into .tools/bin: cargo-about, which `cargo dev notices` runs.
# Each prebuilt download is checked against the digest dev-tools.env pins before it is unpacked or run.
# Requires network access. Writes only .tools/ inside the repository. The gates never need it.
set -euo pipefail

repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo"

die() {
	echo "bootstrap-tools: $*" >&2
	exit 1
}

for tool in curl tar; do
	command -v "$tool" >/dev/null 2>&1 || die "missing prerequisite '$tool'"
done
if command -v sha256sum >/dev/null 2>&1; then
	sha_check=(sha256sum -c --status)
elif command -v shasum >/dev/null 2>&1; then
	sha_check=(shasum -a 256 -c --status)
else
	die "missing prerequisite 'sha256sum' or 'shasum'"
fi

# Pins: parsed, never sourced.
keys=(CARGO_ABOUT_VERSION CARGO_ABOUT_SHA256_X86_64_UNKNOWN_LINUX_MUSL CARGO_ABOUT_SHA256_AARCH64_UNKNOWN_LINUX_MUSL
	CARGO_ABOUT_SHA256_X86_64_APPLE_DARWIN CARGO_ABOUT_SHA256_AARCH64_APPLE_DARWIN)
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

version="$CARGO_ABOUT_VERSION"
[[ -n "$version" ]] || die "dev-tools.env: missing key: CARGO_ABOUT_VERSION"
digest_key="CARGO_ABOUT_SHA256_$(tr 'a-z-' 'A-Z_' <<<"$target")"
digest="${!digest_key:-}"
[[ "$digest" =~ ^[0-9a-f]{64}$ ]] || die "dev-tools.env: missing or malformed key: $digest_key"

tools="$repo/.tools"
installed="$tools/bin/cargo-about"
# Reuse only a binary whose bytes this script verified: the digest of its archive is recorded beside it.
if [[ -x "$installed" && "$(cat "$installed.sha256" 2>/dev/null || true)" == "$digest" ]]; then
	echo "reusing cargo-about $version"
	exit 0
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
release="cargo-about-$version-$target"
archive="$release.tar.gz"
curl -fsSL -o "$work/$archive" \
	"https://github.com/EmbarkStudios/cargo-about/releases/download/$version/$archive"
(cd "$work" && printf '%s  %s\n' "$digest" "$archive" | "${sha_check[@]}") ||
	die "checksum mismatch for $archive: expected $digest from dev-tools.env"
tar -xzf "$work/$archive" -C "$work" "$release/cargo-about"

mkdir -p "$tools/bin"
rm -f "$installed.sha256"
install -m 0755 "$work/$release/cargo-about" "$installed"
[[ "$("$installed" --version)" == "cargo-about $version" ]] ||
	die "installed cargo-about does not report $version"
printf '%s\n' "$digest" >"$installed.sha256"
echo "installed cargo-about $version (checksum verified)"
