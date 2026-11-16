#!/usr/bin/env bash
# Notarizes and staples a signed Ryft.app.
# Usage: script/notarize-macos.sh <path to Ryft.app>
set -euo pipefail

app="${1:-}"
if [ -z "$app" ]; then
    echo "Usage: script/notarize-macos.sh <path to Ryft.app>" >&2
    exit 1
fi
profile="${RYFT_NOTARY_PROFILE:-ryft-notary}"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

ditto -c -k --keepParent "$app" "$work/Ryft.zip"
xcrun notarytool submit "$work/Ryft.zip" --keychain-profile "$profile" --wait --output-format json >"$work/result.json" || true

read_field() {
    python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d.get(sys.argv[2], ""))' "$work/result.json" "$1" 2>/dev/null || true
}
status=$(read_field status)
id=$(read_field id)

if [ "$status" != "Accepted" ]; then
    if [ -n "$id" ]; then
        xcrun notarytool log "$id" --keychain-profile "$profile" >&2 || true
    fi
    echo "Notarization failed with status ${status:-unknown}." >&2
    exit 1
fi

xcrun stapler staple "$app"
spctl --assess --type execute "$app"
