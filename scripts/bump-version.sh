#!/usr/bin/env bash
set -euo pipefail

# Bump the root crate version in Cargo.toml / Cargo.lock / Info.plist.
# Usage: bump-version.sh <patch|minor|major|X.Y.Z>
# Prints the new version on stdout.
# Info.plist gets the numeric MAJOR.MINOR.PATCH core only (CFBundle* rules);
# Cargo.toml / Cargo.lock keep the full SemVer including pre-release.

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

semver_re='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'

if [[ $# -ne 1 ]]; then
  echo "Usage: $0 <patch|minor|major|X.Y.Z>" >&2
  exit 1
fi
request="$1"
current="$("$root/scripts/cargo-version.sh")"

bump_numeric() {
  local kind="$1"
  local major minor patch
  IFS=. read -r major minor patch <<<"${current%%[-+]*}"
  if [[ ! "$major" =~ ^[0-9]+$ || ! "$minor" =~ ^[0-9]+$ || ! "$patch" =~ ^[0-9]+$ ]]; then
    echo "Cannot auto-bump non-numeric base version: $current" >&2
    exit 1
  fi
  case "$kind" in
    patch) patch=$((patch + 1)) ;;
    minor)
      minor=$((minor + 1))
      patch=0
      ;;
    major)
      major=$((major + 1))
      minor=0
      patch=0
      ;;
    *)
      echo "Unknown bump kind: $kind" >&2
      exit 1
      ;;
  esac
  printf '%s.%s.%s\n' "$major" "$minor" "$patch"
}

case "$request" in
  patch | minor | major) next="$(bump_numeric "$request")" ;;
  *)
    next="$request"
    if [[ ! "$next" =~ $semver_re ]]; then
      echo "Invalid SemVer version: $next" >&2
      exit 1
    fi
    ;;
esac

if [[ "$next" == "$current" ]]; then
  echo "Version is already $current" >&2
  exit 1
fi

plist_version="${next%%[-+]*}"
if [[ ! "$plist_version" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
  echo "Cannot derive numeric CFBundle version from $next" >&2
  exit 1
fi

# Reject numeric SemVer identifiers with leading zeros in core/pre-release only.
# Build metadata may contain leading zeros (e.g. +001).
python3 - "$next" <<'PY'
import re
import sys

version = sys.argv[1]
core_and_pre, _, build = version.partition("+")
core, _, pre = core_and_pre.partition("-")
for label, part, ban_leading_zero in (
    ("core", core, True),
    ("pre-release", pre, True),
    ("build", build, False),
):
    if not part:
        continue
    for ident in part.split("."):
        if ban_leading_zero and ident.isdigit() and len(ident) > 1 and ident.startswith("0"):
            raise SystemExit(f"Invalid {label} numeric identifier with leading zero: {ident}")
        if not re.fullmatch(r"[0-9A-Za-z-]+", ident):
            raise SystemExit(f"Invalid {label} identifier: {ident}")
PY

python3 - "$current" "$next" "$plist_version" <<'PY'
import pathlib
import re
import sys

current, next_version, plist_version = sys.argv[1], sys.argv[2], sys.argv[3]
root = pathlib.Path(".")

cargo_toml = root / "Cargo.toml"
toml_text = cargo_toml.read_text(encoding="utf-8")
package_started = False
replaced = False
out_lines = []
for line in toml_text.splitlines(keepends=True):
    stripped = line.strip()
    if stripped.startswith("["):
        package_started = stripped == "[package]"
    if package_started and re.match(r"^version\s*=", stripped):
        line = re.sub(r'"[^"]*"', f'"{next_version}"', line, count=1)
        replaced = True
        package_started = False
    out_lines.append(line)
if not replaced:
    raise SystemExit("Failed to update version in Cargo.toml")
toml_new = "".join(out_lines)

cargo_lock = root / "Cargo.lock"
lock = cargo_lock.read_text(encoding="utf-8")
pattern = re.compile(
    r'(name = "mofu-voice"\nversion = ")' + re.escape(current) + r'(")',
    re.MULTILINE,
)
lock_new, count = pattern.subn(r"\g<1>" + next_version + r"\g<2>", lock, count=1)
if count != 1:
    raise SystemExit(f"Failed to update mofu-voice version in Cargo.lock (replacements={count})")

info = root / "Info.plist"
plist = info.read_text(encoding="utf-8")
for key in ("CFBundleShortVersionString", "CFBundleVersion"):
    plist, n = re.subn(
        rf"(<key>{key}</key><string>)[^<]*(</string>)",
        rf"\g<1>{plist_version}\g<2>",
        plist,
        count=1,
    )
    if n != 1:
        raise SystemExit(f"Failed to update {key} in Info.plist")

cargo_toml.write_text(toml_new, encoding="utf-8")
cargo_lock.write_text(lock_new, encoding="utf-8")
info.write_text(plist, encoding="utf-8")
PY

if command -v cargo >/dev/null 2>&1; then
  if ! cargo metadata --format-version 1 --no-deps --manifest-path Cargo.toml >/dev/null; then
    echo "cargo metadata rejected the bumped Cargo.toml" >&2
    exit 1
  fi
  actual="$("$root/scripts/cargo-version.sh")"
  if [[ "$actual" != "$next" ]]; then
    echo "cargo-version.sh returned $actual after bump to $next" >&2
    exit 1
  fi
fi

printf '%s\n' "$next"
