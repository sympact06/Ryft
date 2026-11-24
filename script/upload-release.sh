#!/usr/bin/env bash
# Publishes a version of Ryft to the website, which serves the downloads and
# the update feed: uploads the artifacts, checks the SHA-256 the site stored
# for each and publishes the release with its notes. The Release workflow runs
# it with the artifacts it built and the upload token in RYFT_RELEASE_TOKEN.
# Usage: script/upload-release.sh <version> <release notes file> <artifact>...
set -euo pipefail

fail() {
    echo "$1" >&2
    exit 1
}

repository="sympact06/Ryft"
site="${RYFT_SITE_URL:-https://ryft.accesshlabs.com}"
site="${site%/}"
feed="$site/api/updates/repos/$repository/releases/latest"
# Cloudflare rejects request bodies over 100 MB; stay clear of the limit.
max_bytes=$((95 * 1024 * 1024))

[ "$#" -ge 3 ] || fail "Usage: script/upload-release.sh <version> <release notes file> <artifact>..."
version="$1"
notes_file="$2"
shift 2
[ -f "$notes_file" ] || fail "Notes file $notes_file doesn't exist."
[ -n "${RYFT_RELEASE_TOKEN:-}" ] || fail "No release token; set RYFT_RELEASE_TOKEN."

for file in "$@"; do
    [ -f "$file" ] || fail "$file doesn't exist."
    size=$(($(wc -c <"$file")))
    [ "$size" -le "$max_bytes" ] ||
        fail "$(basename "$file") is $((size / 1024 / 1024)) MB; Cloudflare rejects uploads over 100 MB."
done

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The token goes in a header file so it doesn't show up in the process list.
(
    umask 077
    printf 'Authorization: Bearer %s\n' "$RYFT_RELEASE_TOKEN" >"$work/auth"
)

status=$(curl -sS -o "$work/feed.json" -w '%{http_code}' -H 'Accept: application/json' "$feed") ||
    fail "Couldn't reach $feed."
case "$status" in
    200) [ "$(jq -r '.tag_name // ""' "$work/feed.json")" != "v$version" ] ||
        fail "Ryft $version is already published; bump the version in Cargo.toml first." ;;
    404) ;;
    *) fail "The update feed answered HTTP $status: $feed" ;;
esac

for file in "$@"; do
    name=$(basename "$file")
    local_sha=$(shasum -a 256 "$file" | cut -d' ' -f1)
    echo "Uploading $name…"
    response=$(curl --fail-with-body -sS -X PUT \
        -H @"$work/auth" \
        -H 'Accept: application/json' \
        -H 'Content-Type: application/octet-stream' \
        --data-binary @"$file" \
        "$site/api/releases/$version/assets/$name") ||
        fail "Uploading $name failed: $response"
    [ "$(jq -r '.sha256 // ""' <<<"$response" 2>/dev/null)" = "$local_sha" ] ||
        fail "The site stored $name with a different SHA-256 than $local_sha: $response"
done

response=$(jq -Rs '{notes: .}' "$notes_file" | curl --fail-with-body -sS -X POST \
    -H @"$work/auth" \
    -H 'Accept: application/json' \
    -H 'Content-Type: application/json' \
    --data-binary @- \
    "$site/api/releases/$version/publish") ||
    fail "Publishing $version failed: $response"

echo "Ryft $version is published."
echo "Downloads:   $site/waitlist"
echo "Update feed: $feed"
