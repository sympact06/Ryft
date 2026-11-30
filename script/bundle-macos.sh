#!/usr/bin/env bash
# Builds a release Ryft.app in target/release/bundle.
set -euo pipefail

cd "$(dirname "$0")/.."

cargo build --release -p ryft

version=$(cargo metadata --format-version 1 --no-deps |
    python3 -c 'import json, sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "ryft"))')

bundle=target/release/bundle/Ryft.app
rm -rf "$bundle"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"
cp target/release/ryft "$bundle/Contents/MacOS/ryft"

# Xcode 26+ compiles the layered Icon Composer document into Liquid Glass
# renditions (Assets.car); Ryft.icns covers older macOS and machines without it.
icon_name_key=""
if xcrun actool assets/Ryft.icon --compile "$bundle/Contents/Resources" --platform macosx \
    --minimum-deployment-target 11.0 --app-icon Ryft \
    --output-partial-info-plist "$bundle/Contents/Resources/icon.plist" >/dev/null 2>&1; then
    rm "$bundle/Contents/Resources/icon.plist"
    icon_name_key="    <key>CFBundleIconName</key>
    <string>Ryft</string>"
fi
cp assets/Ryft.icns "$bundle/Contents/Resources/Ryft.icns"
# Every copy of the app carries its license and the third-party notices.
cp LICENSE THIRD_PARTY_LICENSES.txt "$bundle/Contents/Resources/"

cat >"$bundle/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>Ryft</string>
    <key>CFBundleDisplayName</key>
    <string>Ryft</string>
    <key>CFBundleIdentifier</key>
    <string>dev.ryft.Ryft</string>
    <key>CFBundleExecutable</key>
    <string>ryft</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${version}</string>
    <key>CFBundleVersion</key>
    <string>${version}</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSHumanReadableCopyright</key>
    <string>Copyright © 2026 Olivier Flentge</string>
    <key>CFBundleIconFile</key>
    <string>Ryft</string>
${icon_name_key}
</dict>
</plist>
PLIST

# The keychain remembers "Always Allow" for a code signature. Ad-hoc
# signatures change with every build, so macOS would ask for Ryft's tokens
# again after each one; a certificate keeps the signature stable. Set
# RYFT_CODESIGN_IDENTITY to choose one, or "-" to sign ad hoc.
identity="${RYFT_CODESIGN_IDENTITY:-}"
if [ -z "$identity" ]; then
    identities=$(security find-identity -v -p codesigning 2>/dev/null || true)
    identity=$(printf '%s\n' "$identities" | grep -o '"Developer ID Application: [^"]*"' | head -n 1 | tr -d '"' || true)
    if [ -z "$identity" ]; then
        identity=$(printf '%s\n' "$identities" | grep -o '"Apple Development: [^"]*"' | head -n 1 | tr -d '"' || true)
    fi
fi
timestamp="--timestamp=none"
if [ "${RYFT_NOTARIZE:-}" = "1" ]; then
    timestamp="--timestamp"
fi
codesign --force --sign "${identity:--}" --options runtime "$timestamp" "$bundle"

echo "$PWD/$bundle"
