#!/usr/bin/env bash
set -euo pipefail

# Package the Cargo-built GUI; no WebView or Node toolchain is involved.
root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
app="$root/target/release/bundle/macos/MofuVoice.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" dist
cp target/release/MofuVoice "$app/Contents/MacOS/MofuVoice"
version="$("$root/scripts/cargo-version.sh")"
readme_src="$root/resources/distribution-readme.md"
if [[ ! -f "$readme_src" ]]; then
  echo "Missing $readme_src" >&2
  exit 1
fi
printf '%s\n' "$version" >dist/VERSION
cp "$readme_src" dist/README.md

iconset_root=""
stage=""
mount=""
cleanup() {
  if [ -n "$mount" ]; then
    hdiutil detach "$mount" -force >/dev/null 2>&1 || true
  fi
  rm -rf "$stage" "$mount" "$iconset_root"
}
trap cleanup EXIT

iconset_root="$(mktemp -d)"
iconset="$iconset_root/MofuVoice.iconset"
mkdir -p "$iconset"
for pixels in 16 32 128 256 512; do
  sips -z "$pixels" "$pixels" icons/icon.png --out "$iconset/icon_${pixels}x${pixels}.png" >/dev/null
  double=$((pixels * 2))
  sips -z "$double" "$double" icons/icon.png --out "$iconset/icon_${pixels}x${pixels}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/MofuVoice.icns"
cp Info.plist "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $version" "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion $version" "$app/Contents/Info.plist"
codesign --force --deep --sign - "$app"
codesign --verify --deep --strict "$app"

stage="$(mktemp -d)"
mount="$(mktemp -d)"
ditto "$app" "$stage/MofuVoice.app"
ln -s /Applications "$stage/Applications"
cp "$readme_src" "$stage/README.md"
arch="$(uname -m)"
dmg="dist/MofuVoice_${version}_${arch}.dmg"
hdiutil create -volname MofuVoice -srcfolder "$stage" -ov -format UDZO "$dmg"
hdiutil attach "$dmg" -readonly -nobrowse -mountpoint "$mount"
test -x "$mount/MofuVoice.app/Contents/MacOS/MofuVoice"
test -L "$mount/Applications"
test -f "$mount/README.md"
codesign --verify --deep --strict "$mount/MofuVoice.app"
hdiutil detach "$mount"
tar -czf "dist/MofuVoice_${version}_${arch}.app.tar.gz" -C "$(dirname "$app")" MofuVoice.app
# Keep a stable alias for local workflows that still expect the unversioned name.
cp "dist/MofuVoice_${version}_${arch}.app.tar.gz" dist/MofuVoice.app.tar.gz
cp LICENSE dist/
test -f dist/README.md
