#!/usr/bin/env bash
# Publishes the Cargo version of Ryft to the website, which serves the
# downloads and the update feed. It starts the Release workflow for the pushed
# commit (Windows installer and Linux tarball), builds and signs the macOS app
# here meanwhile, uploads all three artifacts and publishes the release.
# Usage: script/publish.sh [release notes file]
set -euo pipefail

cd "$(dirname "$0")/.."

fail() {
    echo "$1" >&2
    exit 1
}

repository="sympact06/Ryft"
workflow="release-windows.yml"
site="${RYFT_SITE_URL:-https://ryft.accesshlabs.com}"
site="${site%/}"
feed="$site/api/updates/repos/$repository/releases/latest"
# Cloudflare rejects request bodies over 100 MB; stay clear of the limit.
max_bytes=$((95 * 1024 * 1024))

notes_file="${1:-}"
if [ -n "$notes_file" ]; then
    [ -f "$notes_file" ] || fail "Notes file $notes_file doesn't exist."
fi

origin=$(git remote get-url origin 2>/dev/null) || fail "Point origin at https://github.com/sympact06/Ryft first."
grep -qi 'sympact06/Ryft' <<<"$origin" || fail "Point origin at https://github.com/sympact06/Ryft first."

[ -z "$(git status --porcelain)" ] || fail "Commit or stash your changes first."

branch=$(git symbolic-ref -q --short HEAD) || fail "Check out a branch first; HEAD is detached."
git fetch -q origin
upstream=$(git rev-parse -q --verify '@{u}' 2>/dev/null) || fail "Push $branch first."
head=$(git rev-parse HEAD)
[ "$head" = "$upstream" ] || fail "Push $branch first; HEAD differs from its upstream."

gh auth status >/dev/null 2>&1 || fail "Sign in to GitHub CLI first: gh auth login"

token="${RYFT_RELEASE_TOKEN:-}"
if [ -z "$token" ]; then
    token=$(security find-generic-password -s ryft-release-token -w 2>/dev/null) ||
        fail "No release token. Set RYFT_RELEASE_TOKEN, or store it once: security add-generic-password -s ryft-release-token -a ryft -w <token>"
fi

version=$(cargo metadata --format-version 1 --no-deps |
    python3 -c 'import json, sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "ryft"))')

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The token goes in a header file so it doesn't show up in the process list.
(
    umask 077
    printf 'Authorization: Bearer %s\n' "$token" >"$work/auth"
)

json_field() {
    python3 -c 'import json, sys; print(json.load(open(sys.argv[1])).get(sys.argv[2]) or "")' "$1" "$2" 2>/dev/null || true
}

status=$(curl -sS -o "$work/feed.json" -w '%{http_code}' -H 'Accept: application/json' "$feed") ||
    fail "Couldn't reach $feed."
case "$status" in
    200) [ "$(json_field "$work/feed.json" tag_name)" != "v$version" ] ||
        fail "Ryft $version is already published; bump the version in Cargo.toml first." ;;
    404) ;;
    *) fail "The update feed answered HTTP $status: $feed" ;;
esac

dist="target/release/dist/$version"
mkdir -p "$dist"

# Started first so the Windows and Linux builds run while the Mac builds. The
# dispatch doesn't return a run id, so the run is the newest one for HEAD
# created after the dispatch (minus some clock skew).
since=$(date -u -v-30S +%Y-%m-%dT%H:%M:%SZ)
gh workflow run "$workflow" --repo "$repository" --ref "$branch"
run_id=""
for attempt in $(seq 1 36); do
    run_id=$(gh run list --repo "$repository" --workflow "$workflow" --event workflow_dispatch --branch "$branch" \
        --limit 20 --json databaseId,headSha,createdAt \
        --jq "[.[] | select(.headSha == \"$head\" and .createdAt >= \"$since\")] | sort_by(.createdAt) | last | .databaseId // empty")
    [ -n "$run_id" ] && break
    sleep 5
done
[ -n "$run_id" ] || fail "The $workflow run for $head didn't appear; see https://github.com/$repository/actions/workflows/$workflow"
echo "Building Windows and Linux in https://github.com/$repository/actions/runs/$run_id"

notary_profile="${RYFT_NOTARY_PROFILE:-ryft-notary}"
notarize=0
if xcrun notarytool history --keychain-profile "$notary_profile" >/dev/null 2>&1; then
    notarize=1
fi

if [ "$notarize" = 1 ]; then
    RYFT_NOTARIZE=1 ./script/bundle-macos.sh
else
    ./script/bundle-macos.sh
fi
app=target/release/bundle/Ryft.app

# Captured first: grep -q closing the pipe early would fail the pipeline.
signature=$(codesign -dv --verbose=4 "$app" 2>&1)
grep -q '^Authority=Developer ID Application:' <<<"$signature" ||
    fail "Releases must be signed with a Developer ID Application certificate; set RYFT_CODESIGN_IDENTITY."

if [ "$notarize" = 1 ]; then
    RYFT_NOTARY_PROFILE="$notary_profile" ./script/notarize-macos.sh "$app"
else
    cat >&2 <<EOF
WARNING: Ryft $version is signed but NOT notarized, so Gatekeeper will warn
people who download it. Store notarization credentials once to fix that:
  xcrun notarytool store-credentials $notary_profile --apple-id <Apple ID> --team-id <Team ID>
EOF
fi

archs=$(lipo -archs "$app/Contents/MacOS/ryft")
if [[ "$archs" == *" "* ]]; then
    arch=universal
else
    arch=$archs
fi
mac_zip="$dist/Ryft-$version-macos-$arch.zip"
rm -f "$mac_zip"
ditto -c -k --keepParent "$app" "$mac_zip"

size_of() {
    stat -f %z "$1"
}
check_size() {
    [ "$(size_of "$1")" -le "$max_bytes" ] ||
        fail "$(basename "$1") is $(($(size_of "$1") / 1024 / 1024)) MB; Cloudflare rejects uploads over 100 MB."
}
check_size "$mac_zip"

gh run watch "$run_id" --repo "$repository" --exit-status ||
    fail "The Windows or Linux build failed: https://github.com/$repository/actions/runs/$run_id"

ci="$dist/ci"
rm -rf "$ci"
gh run download "$run_id" --repo "$repository" -D "$ci"

find_artifact() {
    local found
    found=$(find "$ci" -type f -name "$1" | head -n 1)
    [ -n "$found" ] || fail "The workflow didn't produce $1."
    echo "$found"
}
windows_exe=$(find_artifact "Ryft-$version-windows-x86_64-setup.exe")
windows_sha=$(find_artifact "Ryft-$version-windows-x86_64-setup.exe.sha256")
linux_tar=$(find_artifact "Ryft-$version-linux-x86_64.tar.gz")
check_size "$windows_exe"
check_size "$linux_tar"

sha256_of() {
    shasum -a 256 "$1" | cut -d' ' -f1
}

# Catches a download that differs from what CI built.
expected_windows=$(grep -oE '[0-9a-fA-F]{64}' "$windows_sha" | head -n 1 | tr 'A-F' 'a-f')
[ "$(sha256_of "$windows_exe")" = "$expected_windows" ] ||
    fail "$(basename "$windows_exe") doesn't match the checksum CI computed."

upload() {
    local file="$1" name local_sha response
    name=$(basename "$file")
    local_sha=$(sha256_of "$file")
    echo "Uploading $name…"
    response=$(curl --fail-with-body -sS -X PUT \
        -H @"$work/auth" \
        -H 'Accept: application/json' \
        -H 'Content-Type: application/octet-stream' \
        --data-binary @"$file" \
        "$site/api/releases/$version/assets/$name") ||
        fail "Uploading $name failed: $response"
    printf '%s' "$response" >"$work/upload.json"
    [ "$(json_field "$work/upload.json" sha256)" = "$local_sha" ] ||
        fail "The site stored $name with a different SHA-256 than $local_sha: $response"
}
upload "$mac_zip"
upload "$windows_exe"
upload "$linux_tar"

if [ -n "$notes_file" ]; then
    cp "$notes_file" "$work/notes.md"
else
    git log --no-merges --format='- %s' -20 >"$work/notes.md"
fi
python3 -c 'import json, sys; print(json.dumps({"notes": open(sys.argv[1]).read()}))' "$work/notes.md" >"$work/publish.json"

response=$(curl --fail-with-body -sS -X POST \
    -H @"$work/auth" \
    -H 'Accept: application/json' \
    -H 'Content-Type: application/json' \
    --data-binary @"$work/publish.json" \
    "$site/api/releases/$version/publish") ||
    fail "Publishing $version failed: $response"

echo "Ryft $version is published."
echo "Downloads:   $site/waitlist"
echo "Update feed: $feed"
