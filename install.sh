#!/bin/sh
# Downloads the latest fire, checks it and installs it.
#   curl -fsSL https://raw.githubusercontent.com/svviitzerland/fire/main/install.sh | sh
# Options: FIRE_VERSION=v0.1.0  FIRE_INSTALL_DIR=$HOME/.local/bin
set -eu

repo=https://github.com/svviitzerland/fire/releases
dir=${FIRE_INSTALL_DIR:-/usr/local/bin}
fail() { echo "fire: $*" >&2; exit 1; }

case "$(uname -s) $(uname -m)" in
  "Darwin arm64") name=fire-mac-arm64 ;;
  "Linux x86_64") name=fire-linux-x86_64 ;;
  "Linux aarch64" | "Linux arm64") name=fire-linux-arm64 ;;
  *) fail "needs Linux, or a Mac with an M3 or newer" ;;
esac

if [ -n "${FIRE_VERSION:-}" ]; then url=$repo/download/$FIRE_VERSION; else url=$repo/latest/download; fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
get() { curl -fsSL --proto '=https' --tlsv1.2 -o "$tmp/$1" "$url/$1" || fail "could not download $url/$1"; }
get SHA256SUMS
get $name.tar.gz

cd "$tmp"
grep " $name.tar.gz\$" SHA256SUMS >sum || fail "no checksum for $name.tar.gz"
if command -v sha256sum >/dev/null; then sha256sum -c sum >/dev/null; else shasum -a 256 -c sum >/dev/null; fi || fail "the download is damaged"
tar xzf $name.tar.gz fire

sudo=
mkdir -p "$dir" 2>/dev/null || true
[ -w "$dir" ] || { sudo=sudo; echo "Installing to $dir needs your password"; }
$sudo mkdir -p "$dir"
$sudo rm -f "$dir/fire"
$sudo install -m 755 fire "$dir/fire"

echo "fire is installed. Try: fire run ubuntu"
if [ "$(uname -s)" = Darwin ] && ! command -v limactl >/dev/null; then echo "It needs Lima first: brew install lima"; fi
case ":$PATH:" in *":$dir:"*) ;; *) echo "$dir is not in your PATH" ;; esac
