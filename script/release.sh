#!/usr/bin/env bash
# Publishes Ryft <version> on GitHub: builds and signs the macOS app, tags the
# pushed commit and creates a draft release. The tag starts the Windows
# workflow, which adds the installer and then publishes the release.
set -euo pipefail

cd "$(dirname "$0")/.."

fail() {
    echo "$1" >&2
    exit 1
}

version="${1:-}"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "Usage: script/release.sh <version>, such as 0.2.0"
tag="v$version"
repository="sympact06/Ryft"

origin=$(git remote get-url origin 2>/dev/null) || fail "Point origin at https://github.com/sympact06/Ryft first."
grep -qi 'sympact06/Ryft' <<<"$origin" || fail "Point origin at https://github.com/sympact06/Ryft first."

[ -z "$(git status --porcelain)" ] || fail "Commit or stash your changes first."

cargo_version=$(cargo metadata --format-version 1 --no-deps |
    python3 -c 'import json, sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "ryft"))')
[ "$cargo_version" = "$version" ] || fail "Set version = \"$version\" in Cargo.toml and commit it first."

git fetch -q origin
upstream=$(git rev-parse -q --verify '@{u}' 2>/dev/null) || fail "Push your branch first."
[ "$(git rev-parse HEAD)" = "$upstream" ] || fail "Push your branch first."

if git rev-parse -q --verify "refs/tags/$tag" >/dev/null ||
    git ls-remote --exit-code --tags origin "refs/tags/$tag" >/dev/null; then
    fail "$tag already exists."
fi

gh auth status >/dev/null 2>&1 || fail "Sign in to GitHub CLI first: gh auth login"
notary_profile="${RYFT_NOTARY_PROFILE:-ryft-notary}"
xcrun notarytool history --keychain-profile "$notary_profile" >/dev/null 2>&1 ||
    fail "Store notarization credentials first: xcrun notarytool store-credentials $notary_profile --apple-id <Apple ID> --team-id <Team ID>"

previous=$(git describe --tags --abbrev=0 --match 'v*' 2>/dev/null || true)
notes=$(mktemp)
trap 'rm -f "$notes"' EXIT
git log --no-merges --format='- %s' "${previous:+$previous..}HEAD" >"$notes"

RYFT_NOTARIZE=1 ./script/bundle-macos.sh
app=target/release/bundle/Ryft.app

# Captured first: grep -q closing the pipe early would fail the pipeline.
signature=$(codesign -dv --verbose=4 "$app" 2>&1)
grep -q '^Authority=Developer ID Application:' <<<"$signature" ||
    fail "Releases must be signed with a Developer ID Application certificate; set RYFT_CODESIGN_IDENTITY."
RYFT_NOTARY_PROFILE="$notary_profile" ./script/notarize-macos.sh "$app"

archs=$(lipo -archs "$app/Contents/MacOS/ryft")
if [[ "$archs" == *" "* ]]; then
    arch=universal
else
    arch=$archs
fi
mkdir -p target/release/dist
zip="target/release/dist/Ryft-$version-macos-$arch.zip"
rm -f "$zip"
ditto -c -k --keepParent "$app" "$zip"

git tag -a "$tag" -m "Ryft $version"
git push origin "$tag"
gh release create "$tag" "$zip" --repo "$repository" --draft --verify-tag \
    --title "Ryft $version" --notes-file "$notes"

echo "Draft release $tag created. The Windows workflow adds the installer and publishes it: https://github.com/sympact06/Ryft/actions/workflows/release-windows.yml"
