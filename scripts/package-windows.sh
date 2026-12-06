#!/usr/bin/env bash
set -euo pipefail

# Package the Cargo-built Windows GUI as a portable folder.
# ASIO-enabled builds (the default Windows release) must ship GPLv3 text
# because the Steinberg ASIO SDK open-source path requires it.
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

exe="$root/target/release/MofuVoice.exe"
if [[ ! -f "$exe" ]]; then
  echo "Missing $exe; build with: cargo build --release --features desktop --locked --bin MofuVoice" >&2
  exit 1
fi

include_asio="${MOFU_PACKAGE_ASIO:-1}"
case "$include_asio" in
  1|true|TRUE|yes|YES) include_asio=1 ;;
  0|false|FALSE|no|NO) include_asio=0 ;;
  *)
    echo "MOFU_PACKAGE_ASIO must be 1/0 (got: $include_asio)" >&2
    exit 1
    ;;
esac

mkdir -p dist
cp "$exe" dist/
cp LICENSE dist/
rm -f dist/LICENSE-GPL-3.0

if [[ "$include_asio" -eq 1 ]]; then
  if [[ ! -f LICENSE-GPL-3.0 ]]; then
    echo "Missing LICENSE-GPL-3.0 required for ASIO-enabled packages" >&2
    exit 1
  fi
  cp LICENSE-GPL-3.0 dist/
fi

test -f dist/MofuVoice.exe
test -f dist/LICENSE
if [[ "$include_asio" -eq 1 ]]; then
  test -f dist/LICENSE-GPL-3.0
fi
