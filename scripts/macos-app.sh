#!/bin/bash
# Builds mlog.app for macOS: a release build in an app bundle, signed ad hoc so it runs on the
# machine that built it. Not notarized: on another Mac, the first launch needs right-click >
# Open (or `xattr -dr com.apple.quarantine mlog.app`).
#
#   scripts/macos-app.sh            # writes target/release/mlog.app
#   scripts/macos-app.sh --install  # and copies it to ~/Applications
set -euo pipefail

cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
cargo build --release -p mlog

app=target/release/mlog.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp target/release/mlog "$app/Contents/MacOS/mlog"

# The icon: every size macOS asks for, from assets/icon.png (scripts/make-icon.py draws it).
iconset=$(mktemp -d)/mlog.iconset
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
  sips -z $size $size assets/icon.png --out "$iconset/icon_${size}x${size}.png" >/dev/null
  double=$((size * 2))
  sips -z $double $double assets/icon.png --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/mlog.icns"
rm -rf "$(dirname "$iconset")"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>mlog</string>
  <key>CFBundleDisplayName</key><string>mlog</string>
  <key>CFBundleIdentifier</key><string>io.github.nkendra.mlog</string>
  <key>CFBundleExecutable</key><string>mlog</string>
  <key>CFBundleIconFile</key><string>mlog</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${version}</string>
  <key>CFBundleVersion</key><string>${version}</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.developer-tools</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
</dict>
</plist>
PLIST
codesign --force --sign - "$app"
echo "Built $app (version $version)"

if [[ "${1:-}" == "--install" ]]; then
  mkdir -p "$HOME/Applications"
  rm -rf "$HOME/Applications/mlog.app"
  cp -R "$app" "$HOME/Applications/"
  echo "Installed to $HOME/Applications/mlog.app"
fi
