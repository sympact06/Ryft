#!/usr/bin/env bash
# Writes CHANGELOG.md from the commit history. Ryft shows its notes in the
# What's New window, and the Release workflow publishes them with the release.
#
# Each "Release x.y.z" commit closes a release: the commits since the
# previous one are its changes. Once Cargo.toml has a version no release
# commit has yet, the commits after the last release are written under it,
# ready for the release commit. Released sections already in CHANGELOG.md
# stay as they are, edits included; the pending one is written again from
# its commits each time, so edit it last, before the release commit.
#
# A commit goes under New, Changed, Fixed or Removed by its "Changelog:"
# trailer (new, changed, fixed, removed or skip), else by the first word of
# its subject: Remove, Drop or Delete is Removed; Fix, Stop, Prevent, Refuse
# and the like, or "instead of" in the subject, is Fixed; Change, Make, Move,
# Rename, Replace, Update or Improve is Changed; the rest is New. Release and
# merge commits, and commits about CI, workflows, tests, docs or scripts, are
# left out.
#
# Usage: script/changelog.sh                  update CHANGELOG.md
#        script/changelog.sh preview          print the changes since the last release
#        script/changelog.sh notes <version>  print the notes of <version>
set -euo pipefail

cd "$(dirname "$0")/.."

fail() {
    echo "$1" >&2
    exit 1
}

changelog=CHANGELOG.md

# Drops the blank lines at the start and end of the input.
trim() {
    awk '{ lines[NR] = $0 }
        END {
            first = 1
            while (first <= NR && lines[first] ~ /^[ \t]*$/) first++
            last = NR
            while (last >= first && lines[last] ~ /^[ \t]*$/) last--
            for (i = first; i <= last; i++) print lines[i]
        }'
}

# The section of <version> in CHANGELOG.md, heading included.
section() {
    [ -f "$changelog" ] || return 0
    awk -v version="$1" '/^## / { inside = ($2 == version) } inside' "$changelog" | trim
}

# The changes of the commits in <range>, as "### Kind" lists.
changes() {
    git log --reverse --no-merges \
        --format='%s%x1f%(trailers:key=Changelog,valueonly,separator=%x20)%x1e' "$1" |
        awk -v RS='\036' -v FS='\037' '
            function kind(subject, trailer,    value, word) {
                value = tolower(trailer)
                gsub(/[ \t\n]+/, "", value)
                if (value ~ /^(new|changed|fixed|removed|skip)$/) return value
                if (subject ~ /^(Release [0-9]|Initial commit|Merge |Revert )/) return "skip"
                if (subject ~ /(^|[^A-Za-z])(CI|workflows?|README|docs|tests?|scripts?)([^A-Za-z]|$)/) return "skip"
                word = tolower(subject)
                sub(/[^a-z].*/, "", word)
                if (word ~ /^(document|test|expect|bump|lint|format|refactor)$/) return "skip"
                if (word ~ /^(remove|drop|delete)$/) return "removed"
                if (word ~ /^(fix|stop|prevent|repair|correct|avoid|refuse|handle|restore)$/ || subject ~ / (instead of|no longer) /) return "fixed"
                if (word ~ /^(change|make|move|rename|redraw|replace|update|improve|speed|simplify|rework)$/) return "changed"
                return "new"
            }
            {
                sub(/^\n+/, "", $1)
                if ($1 == "") next
                category = kind($1, $2)
                if (category != "skip") items[category] = items[category] "- " $1 "\n"
            }
            END {
                split("new changed fixed removed", order, " ")
                split("New Changed Fixed Removed", titles, " ")
                for (i = 1; i <= 4; i++)
                    if (order[i] in items) printf "### %s\n\n%s\n", titles[i], items[order[i]]
            }' |
        trim
}

if [ "${1:-}" = notes ]; then
    [ "$#" -eq 2 ] || fail "Usage: script/changelog.sh notes <version>"
    notes=$(section "$2" | sed 1d | trim)
    [ -n "$(section "$2")" ] || fail "$changelog has no notes for $2. Run script/changelog.sh and commit $changelog."
    printf '%s\n' "${notes:-No user-facing changes.}"
    exit 0
fi
[ "$#" -eq 0 ] || [ "$*" = preview ] || fail "Usage: script/changelog.sh [preview | notes <version>]"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || fail "Couldn't read the version from Cargo.toml."

# The release commits, newest first: "<commit> <version> <date>".
releases=$(git log --format='%H%x1f%s%x1f%as' |
    awk -F '\037' '$2 ~ /^Release [0-9]+\.[0-9]+\.[0-9]+$/ { sub(/^Release /, "", $2); print $1, $2, $3 }')

commits=()
versions=()
dates=()
while read -r commit released date; do
    [ -n "$commit" ] || continue
    commits+=("$commit")
    versions+=("$released")
    dates+=("$date")
done <<<"$releases"

pending=$(changes "${commits[0]:+${commits[0]}..}HEAD")
if [ "${1:-}" = preview ]; then
    printf '%s\n' "${pending:-No user-facing changes since the last release.}"
    exit 0
fi

output=$(mktemp)
trap 'rm -f "$output"' EXIT
{
    printf '# Changelog\n\n'
    printf "Ryft's changes in each release, written by script/changelog.sh from the commit history. Ryft shows them in What's New.\n"

    if ! grep -qF " $version " <<<"$releases"; then
        printf '\n## %s - %s\n\n%s\n' "$version" "$(date +%Y-%m-%d)" "${pending:-No user-facing changes.}"
    fi

    for i in "${!commits[@]}"; do
        existing=$(section "${versions[$i]}")
        if [ -n "$existing" ]; then
            printf '\n%s\n' "$existing"
            continue
        fi
        previous="${commits[$((i + 1))]:-}"
        notes=$(changes "${previous:+$previous..}${commits[$i]}")
        printf '\n## %s - %s\n\n%s\n' "${versions[$i]}" "${dates[$i]}" "${notes:-No user-facing changes.}"
    done
} >"$output"
# Written over, not moved, so CHANGELOG.md keeps its permissions.
cat "$output" >"$changelog"
echo "Wrote $changelog."
