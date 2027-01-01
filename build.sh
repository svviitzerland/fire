#!/bin/sh
# Builds fire. Each program contains the next: Mac CLI > Linux CLI > the VM's init.
#   ./build.sh           build into dist/
#   ./build.sh install   also copy it to ~/.local/bin
set -eu
cd "$(dirname "$0")"
root=$PWD

case "$(uname -m)" in
  arm64 | aarch64) target=aarch64-unknown-linux-musl ;;
  x86_64) target=x86_64-unknown-linux-musl ;;
  *) echo "fire needs arm64 or x86_64" >&2; exit 1 ;;
esac
target=${TARGET:-$target}
rustup target list --installed | grep -qx "$target" || rustup target add "$target"

out=$root/target/$target/release
cargo build --release --locked --target "$target" -p fire-init
export FIRE_INIT="$out/fire-init"
cargo build --release --locked --target "$target" -p fire-cli
mkdir -p dist
if [ "$(uname)" = Darwin ]; then
  cp "$out/fire" dist/fire-linux
  FIRE_LINUX="$out/fire" cargo build --release --locked -p fire-cli
  # A new file each time: macOS remembers the signature of a program that it has run.
  rm -f dist/fire
  cp target/release/fire dist/fire
else
  cp "$out/fire" dist/fire
fi
echo "Built dist/fire"

if [ "${1:-}" = install ]; then
  mkdir -p "$HOME/.local/bin"
  rm -f "$HOME/.local/bin/fire"
  cp dist/fire "$HOME/.local/bin/fire"
  echo "Installed ~/.local/bin/fire"
fi
