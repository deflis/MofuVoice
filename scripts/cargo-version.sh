#!/usr/bin/env bash
set -euo pipefail

# Print the root crate [package].version. Cargo.toml is the source of truth for
# release tags (vX.Y.Z), package asset names, and GitHub Release metadata.
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

# Cargo SemVer: MAJOR.MINOR.PATCH[-pre][+build] without leading zeros or empty ids.
semver_re='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$'

version=""
if command -v cargo >/dev/null 2>&1; then
  # Prefer cargo so package resolution matches the built crate.
  if pkgid="$(cargo pkgid --offline --manifest-path Cargo.toml 2>/dev/null)"; then
    version="${pkgid##*#}"
    version="${version##*@}"
  fi
fi

if [[ -z "$version" ]]; then
  version="$(
    awk '
      BEGIN { in_package = 0 }
      /^\[package\]/ { in_package = 1; next }
      /^\[/ { in_package = 0 }
      in_package && $1 == "version" {
        gsub(/"/, "", $3)
        print $3
        exit
      }
    ' Cargo.toml
  )"
fi

if [[ ! "$version" =~ $semver_re ]]; then
  echo "Cannot determine package version from Cargo.toml (got: ${version:-<empty>})" >&2
  exit 1
fi

printf '%s\n' "$version"
