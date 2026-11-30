#!/usr/bin/env bash
# Builds ~/Applications/SafeshDash.app, so Spotlight and Launchpad can start safesh-dash.
# The bundle runs the installed binary, so `cargo install` updates need no rebuild here.
# Run it again after changing the icon.
#
# The icon source is crates/safesh-dash/assets/icon.svg. To render icon.png after editing it:
#   rsvg-convert -w 1024 -h 1024 icon.svg -o icon.png
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin=${SAFESH_DASH_BIN:-$HOME/.cargo/bin/safesh-dash}
app=$HOME/Applications/SafeshDash.app
id=io.github.jchip.safesh-dash

if [[ $(uname) != Darwin ]]; then
  echo "macOS only" >&2
  exit 1
fi
if [[ ! -x $bin ]]; then
  echo "$bin not found. Install it first: cargo install --locked --path crates/safesh-dash" >&2
  exit 1
fi
# Replace only a bundle this script made.
if [[ -e $app ]] && ! grep -q "<string>$id</string>" "$app/Contents/Info.plist" 2>/dev/null; then
  echo "$app exists and was not made by this script. Move it away first." >&2
  exit 1
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
png=$root/crates/safesh-dash/assets/icon.png
set_dir=$tmp/AppIcon.iconset
mkdir "$set_dir"
for s in 16 32 128 256 512; do
  sips -z "$s" "$s" "$png" --out "$set_dir/icon_${s}x${s}.png" >/dev/null
  sips -z $((s * 2)) $((s * 2)) "$png" --out "$set_dir/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$set_dir" -o "$tmp/AppIcon.icns"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$tmp/AppIcon.icns" "$app/Contents/Resources/AppIcon.icns"
# --foreground: `open` already detaches it, and detaching again would end the process
# macOS launched.
cat >"$app/Contents/MacOS/safesh-dash" <<EOF
#!/bin/sh
exec "$bin" --foreground
EOF
chmod +x "$app/Contents/MacOS/safesh-dash"
cat >"$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$id</string>
  <key>CFBundleName</key><string>SafeshDash</string>
  <key>CFBundleDisplayName</key><string>Safesh Dash</string>
  <key>CFBundleExecutable</key><string>safesh-dash</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
# Tell Finder and the Dock the icon changed.
touch "$app"
echo "Built $app"
