#!/usr/bin/env bash
set -euo pipefail

# Package the Cargo-built Windows GUI as a portable folder and versioned zip.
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

version="$("$root/scripts/cargo-version.sh")"
readme_src="$root/resources/distribution-readme.md"
if [[ ! -f "$readme_src" ]]; then
  echo "Missing $readme_src" >&2
  exit 1
fi

mkdir -p dist
printf '%s\n' "$version" >dist/VERSION
cp "$exe" dist/
cp LICENSE dist/
cp "$readme_src" dist/README.md
rm -f dist/LICENSE-GPL-3.0

zip_members=(MofuVoice.exe LICENSE README.md)
if [[ "$include_asio" -eq 1 ]]; then
  if [[ ! -f LICENSE-GPL-3.0 ]]; then
    echo "Missing LICENSE-GPL-3.0 required for ASIO-enabled packages" >&2
    exit 1
  fi
  cp LICENSE-GPL-3.0 dist/
  zip_members+=(LICENSE-GPL-3.0)
fi

zip_name="MofuVoice_${version}_windows-x64.zip"
rm -f "dist/${zip_name}"

# Produce a real ZIP (PK\x03\x04). Prefer Info-ZIP, then PowerShell on Windows
# runners, then Python. Do not use `tar -a` — GNU tar writes a tar stream.
if command -v zip >/dev/null 2>&1; then
  (cd dist && zip -9 "$zip_name" "${zip_members[@]}")
elif command -v powershell.exe >/dev/null 2>&1; then
  ps_paths="$(printf "'%s'," "${zip_members[@]}" | sed 's/,$//')"
  (
    cd dist
    powershell.exe -NoProfile -Command \
      "Compress-Archive -LiteralPath @(${ps_paths}) -DestinationPath '${zip_name}' -Force"
  )
elif command -v python3 >/dev/null 2>&1 || command -v python >/dev/null 2>&1; then
  py=python3
  command -v python3 >/dev/null 2>&1 || py=python
  "$py" - "$zip_name" "${zip_members[@]}" <<'PY'
import sys
import zipfile
from pathlib import Path

zip_name = sys.argv[1]
members = sys.argv[2:]
dist = Path("dist")
with zipfile.ZipFile(dist / zip_name, "w", compression=zipfile.ZIP_DEFLATED) as archive:
    for name in members:
        archive.write(dist / name, arcname=name)
PY
else
  echo "Need zip, powershell.exe, or python to create ${zip_name}" >&2
  exit 1
fi

test -f dist/MofuVoice.exe
test -f dist/LICENSE
test -f dist/README.md
test -f "dist/${zip_name}"
# Verify ZIP members and CRC (and reject non-ZIP containers).
if command -v python3 >/dev/null 2>&1 || command -v python >/dev/null 2>&1; then
  py=python3
  command -v python3 >/dev/null 2>&1 || py=python
  "$py" - "dist/${zip_name}" "$include_asio" <<'PY'
import sys
import zipfile
from pathlib import Path

path = Path(sys.argv[1])
include_asio = sys.argv[2] == "1"
expected = {"MofuVoice.exe", "LICENSE", "README.md"}
if include_asio:
    expected.add("LICENSE-GPL-3.0")
with zipfile.ZipFile(path) as archive:
    bad = archive.testzip()
    if bad is not None:
        raise SystemExit(f"{path} failed CRC check for {bad}")
    names = set(archive.namelist())
if names != expected:
    raise SystemExit(f"{path} members {sorted(names)} != {sorted(expected)}")
PY
fi
if [[ "$include_asio" -eq 1 ]]; then
  test -f dist/LICENSE-GPL-3.0
fi
