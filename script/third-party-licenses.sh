#!/usr/bin/env bash
# Writes THIRD_PARTY_LICENSES.txt, which every release ships next to LICENSE:
# the licenses of the crates built into Ryft, collected by cargo-about
# (cargo install --locked cargo-about), and the notices of the libgit2 C
# library that libgit2-sys compiles in. Crates in Cargo.lock that Ryft doesn't
# build in are listed at the end. Run it after changing dependencies; a test
# fails while the file misses a crate from Cargo.lock.
# Usage: script/third-party-licenses.sh
set -euo pipefail

cd "$(dirname "$0")/.."

command -v cargo-about >/dev/null 2>&1 || {
    echo "Install cargo-about first: cargo install --locked cargo-about" >&2
    exit 1
}

output=THIRD_PARTY_LICENSES.txt
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

cargo about generate --locked --all-features \
    -c script/about/about.toml script/about/notices.hbs -o "$work/notices.txt"
cargo metadata --format-version 1 --locked >"$work/metadata.json"

python3 - "$work/notices.txt" "$work/metadata.json" <<'PYTHON'
import json
import os
import re
import sys

notices_path, metadata_path = sys.argv[1:]
rule = "-" * 80

with open(metadata_path, encoding="utf-8") as file:
    packages = json.load(file)["packages"]
libgit2 = next(package for package in packages if package["name"] == "libgit2-sys")
copying_path = os.path.join(os.path.dirname(libgit2["manifest_path"]), "libgit2", "COPYING")
with open(copying_path, encoding="utf-8") as file:
    copying = file.read().strip()

with open(notices_path, encoding="utf-8") as file:
    notices = file.read().rstrip()
listed = {line[2:].strip() for line in notices.splitlines() if line.startswith("- ")}

with open("Cargo.lock", encoding="utf-8") as file:
    lock = file.read()
locked = set()
for package in lock.split("[[package]]")[1:]:
    if re.search(r'^source = ', package, re.M):
        name = re.search(r'^name = "(.*)"$', package, re.M).group(1)
        version = re.search(r'^version = "(.*)"$', package, re.M).group(1)
        locked.add(f"{name} {version}")
unused = sorted(locked - listed, key=lambda package: package.lower())

version = libgit2["version"]
parts = [
    notices,
    "",
    rule,
    f"libgit2 {version.split('+')[-1]}, compiled into Ryft by libgit2-sys {version}",
    "",
    copying,
    "",
    rule,
    "Not built into Ryft",
    "",
    "Cargo.lock also has these crates, which only development, tests or features",
    "Ryft doesn't use need:",
    "",
    *(f"- {package}" for package in unused),
]
with open(notices_path, "w", encoding="utf-8") as file:
    file.write("\n".join(parts) + "\n")
PYTHON

mv "$work/notices.txt" "$output"
echo "Wrote $output."
