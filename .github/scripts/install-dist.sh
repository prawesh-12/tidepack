#!/usr/bin/env bash
# Install the dist release tool, refusing any archive whose SHA-256 differs
# from the one recorded here. The release jobs run it with signing rights.
# On an upgrade, change the version and all three hashes together, along with
# cargo-dist-version in dist-workspace.toml.
set -euo pipefail

version=0.34.0
host="${1:-$(rustc -vV | sed -n 's/^host: //p')}"
bin_dir="${2:-$HOME/.cargo/bin}"

case "$host" in
  aarch64-apple-darwin) sha256=d1eec30e63eed23e5a5bd48fe96eae314799811bffca254ec1d2264638ba1890 ;;
  aarch64-unknown-linux-gnu) sha256=58efb33edf01342875bfd0c3ce2befa9d73075579ca1b3e5dd75b98c88f92e83 ;;
  x86_64-unknown-linux-gnu) sha256=7fee44ff3ff71ed0064b32d4ec62fee6b58bd37c5887b12a86aedddc5af0c7b5 ;;
  *) echo "error: no recorded dist hash for '$host'" >&2; exit 1 ;;
esac

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
archive="cargo-dist-$host.tar.xz"
curl --proto '=https' --tlsv1.2 -LsSf --retry 3 -o "$work/$archive" \
  "https://github.com/axodotdev/cargo-dist/releases/download/v$version/$archive"
# shasum is on both the Linux and macOS runners.
(cd "$work" && echo "$sha256  $archive" | shasum -a 256 -c -)
tar -xJf "$work/$archive" -C "$work"
mkdir -p "$bin_dir"
install -m 755 "$work/cargo-dist-$host/dist" "$bin_dir/dist"
