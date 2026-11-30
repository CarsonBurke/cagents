#!/bin/bash
# Builds and lays out "pm.app" the way CEF requires on macOS: the framework in
# Contents/Frameworks and five helper apps that each carry the helper binary.
# Usage: bundle.sh CEF_DIR OUT_DIR
set -euo pipefail
cef=$1 out=$2
here=$(cd "$(dirname "$0")" && pwd)
(cd "$here" && CEF_PATH="$cef" cargo build --release)
app=$out/pm.app
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Frameworks" "$app/Contents/Resources"
cp "$here/target/release/pm" "$app/Contents/MacOS/pm"
cp -R "$cef/Chromium Embedded Framework.framework" "$app/Contents/Frameworks/"
plist() { # name id executable
    cat <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>$3</string>
<key>CFBundleIdentifier</key><string>$2</string>
<key>CFBundleName</key><string>$1</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>LSUIElement</key><string>1</string>
<key>NSHighResolutionCapable</key><true/>
</dict></plist>
PLIST
}
plist pm dev.cagents.spike.pm pm >"$app/Contents/Info.plist"
for suffix in "" " (GPU)" " (Renderer)" " (Plugin)" " (Alerts)"; do
    name="pm Helper$suffix"
    h="$app/Contents/Frameworks/$name.app"
    mkdir -p "$h/Contents/MacOS"
    cp "$here/target/release/pm-helper" "$h/Contents/MacOS/$name"
    id=$(echo "dev.cagents.spike.pm.helper$suffix" | tr -d ' ()' | tr 'A-Z' 'a-z')
    plist "$name" "$id" "$name" >"$h/Contents/Info.plist"
done
du -sh "$app"
