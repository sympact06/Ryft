#!/usr/bin/env bash
# Publishes the Cargo version of Ryft: starts the Release workflow for the
# pushed commit and waits for it. The workflow builds the macOS app, the
# Windows installer and the Linux tarball; its jobs in the `release`
# environment then sign and notarize the macOS app, upload the artifacts to
# the website, which serves the downloads and the update feed, and create the
# GitHub release. When that environment requires reviewers, approve its jobs
# on the run's page while this script waits. The release notes are the
# version's section of CHANGELOG.md, which Ryft also shows in What's New,
# unless a notes file is given.
# Usage: script/publish.sh [release notes file]
set -euo pipefail

cd "$(dirname "$0")/.."

fail() {
    echo "$1" >&2
    exit 1
}

repository="sympact06/Ryft"
workflow="release-windows.yml"

notes=""
if [ -n "${1:-}" ]; then
    [ -f "$1" ] || fail "Notes file $1 doesn't exist."
    notes=$(cat "$1")
fi

origin=$(git remote get-url origin 2>/dev/null) || fail "Point origin at https://github.com/sympact06/Ryft first."
grep -qi 'sympact06/Ryft' <<<"$origin" || fail "Point origin at https://github.com/sympact06/Ryft first."

[ -z "$(git status --porcelain)" ] || fail "Commit or stash your changes first."

# Ryft shows these notes in What's New, so every release needs them.
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
script/changelog.sh notes "$version" >/dev/null || exit 1

branch=$(git symbolic-ref -q --short HEAD) || fail "Check out a branch first; HEAD is detached."
git fetch -q origin
upstream=$(git rev-parse -q --verify '@{u}' 2>/dev/null) || fail "Push $branch first."
head=$(git rev-parse HEAD)
[ "$head" = "$upstream" ] || fail "Push $branch first; HEAD differs from its upstream."

gh auth status >/dev/null 2>&1 || fail "Sign in to GitHub CLI first: gh auth login"

# The dispatch doesn't return a run id, so the run is the first one for HEAD
# that is newer than the newest run from before the dispatch.
last=$(gh run list --repo "$repository" --workflow "$workflow" --limit 1 --json databaseId --jq '.[0].databaseId // 0')
gh workflow run "$workflow" --repo "$repository" --ref "$branch" -f publish=true -f notes="$notes"
run_id=""
for attempt in $(seq 1 36); do
    run_id=$(gh run list --repo "$repository" --workflow "$workflow" --event workflow_dispatch --branch "$branch" \
        --limit 20 --json databaseId,headSha \
        --jq "[.[] | select(.headSha == \"$head\" and .databaseId > $last)] | min_by(.databaseId) | .databaseId // empty")
    [ -n "$run_id" ] && break
    sleep 5
done
[ -n "$run_id" ] || fail "The $workflow run for $head didn't appear; see https://github.com/$repository/actions/workflows/$workflow"
echo "Building and publishing in https://github.com/$repository/actions/runs/$run_id"
echo "Approve the release environment there when GitHub asks for a review."

gh run watch "$run_id" --repo "$repository" --exit-status ||
    fail "The release failed: https://github.com/$repository/actions/runs/$run_id"
echo "The release is published."
