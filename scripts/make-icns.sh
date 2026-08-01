#!/usr/bin/env bash
# Build the macOS icon set from the source artwork in Icons/.
#
# The sources are full-bleed squares with the squircle tile painted on an
# opaque background; prepare-icon.swift masks that tile to alpha and fits it
# to Apple's icon grid, then iconutil assembles the .icns.
#
# Outputs (committed, since `tauri build` needs them and regeneration is rare):
#   src-tauri/icons/icon.icns          light — the bundle icon
#   src-tauri/icons/icon-dark.icns     dark  — swapped onto the Dock at runtime
#   src-tauri/icons/{32x32,128x128,icon}.png
set -euo pipefail

cd "$(dirname "$0")/.."
OUT="src-tauri/icons"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$OUT"

build_icns() {
  local src="$1" name="$2"
  swift scripts/prepare-icon.swift "$src" "$TMP/$name-1024.png" >/dev/null

  local set_dir="$TMP/$name.iconset"
  mkdir -p "$set_dir"
  for size in 16 32 128 256 512; do
    sips -z $size $size "$TMP/$name-1024.png" --out "$set_dir/icon_${size}x${size}.png" >/dev/null
    sips -z $((size * 2)) $((size * 2)) "$TMP/$name-1024.png" \
      --out "$set_dir/icon_${size}x${size}@2x.png" >/dev/null
  done
  cp "$TMP/$name-1024.png" "$set_dir/icon_512x512@2x.png"
  iconutil -c icns "$set_dir" -o "$OUT/$name.icns"
  echo "built $OUT/$name.icns"
}

build_icns "Icons/App icon - light mode.png" "icon"
build_icns "Icons/App icon - dark mode.png" "icon-dark"

# Bitmap sizes Tauri references directly in tauri.conf.json.
swift scripts/prepare-icon.swift "Icons/App icon - light mode.png" "$TMP/light-1024.png" >/dev/null
cp "$TMP/light-1024.png" "$OUT/icon.png"
sips -z 32 32 "$TMP/light-1024.png" --out "$OUT/32x32.png" >/dev/null
sips -z 128 128 "$TMP/light-1024.png" --out "$OUT/128x128.png" >/dev/null
sips -z 256 256 "$TMP/light-1024.png" --out "$OUT/128x128@2x.png" >/dev/null
echo "built $OUT/{icon,32x32,128x128,128x128@2x}.png"
