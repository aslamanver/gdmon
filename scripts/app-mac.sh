#!/bin/sh
# Puts a Mac program into GDMon.app, which scripts/sign-mac.sh then signs:
#
#   scripts/app-mac.sh PROGRAM FOLDER
#
# As an app, macOS shows its name and icon in the settings, and remembers what it may open by
# its name and signature, wherever it is. GDMon is still used in the terminal.
#
# scripts/icon.sh draws the icon and makes assets/GDMon.icns.
set -e
[ $# = 2 ] || { echo "Usage: scripts/app-mac.sh PROGRAM FOLDER" >&2; exit 2; }
here=$(cd "$(dirname "$0")/.." && pwd)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/Cargo.toml" | head -1)
app=$2/GDMon.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$1" "$app/Contents/MacOS/gdmon"
chmod 755 "$app/Contents/MacOS/gdmon"
cp "$here/assets/GDMon.icns" "$app/Contents/Resources/"
# LSUIElement: it has no windows, so it does not belong in the Dock.
cat > "$app/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDisplayName</key><string>GDMon</string>
    <key>CFBundleExecutable</key><string>gdmon</string>
    <key>CFBundleIconFile</key><string>GDMon</string>
    <key>CFBundleIdentifier</key><string>com.gdmon.cli</string>
    <key>CFBundleName</key><string>GDMon</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>LSUIElement</key><true/>
</dict>
</plist>
EOF
echo "Made $app"
