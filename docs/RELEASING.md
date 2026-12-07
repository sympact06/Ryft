# Releasing Ryft

## Release notes

Each release's notes are its section of `CHANGELOG.md`, which Ryft shows in What's New. `script/changelog.sh` writes that file from the commit history, so the notes are only as good as the commit subjects; see [Commits](../CONTRIBUTING.md#commits).

To prepare a release:

1. Bump the version in `Cargo.toml`.
2. Run `script/changelog.sh` and edit the new section if a line reads badly.
3. Commit `Cargo.toml`, `Cargo.lock` and `CHANGELOG.md` as `Release x.y.z` and merge it into `master` through a pull request.

`script/changelog.sh preview` prints the notes since the last release at any time. A test fails while the Cargo version has no notes, and another while `THIRD_PARTY_LICENSES.txt` misses a crate from `Cargo.lock`; `script/third-party-licenses.sh` rewrites that file. Every download ships it next to `LICENSE`.

## Publishing

Once the release pull request is merged, from a clean `master` that matches `origin/master`, run:

```bash
script/publish.sh [notes.md]
```

It starts the `Release` workflow with `publish` set and waits for it. The workflow:

- builds the macOS app, the Windows installer (Inno Setup) and the Linux tarball;
- signs and notarizes the macOS app;
- uploads the three artifacts to the website, which serves the downloads and the update feed, and checks the feed lists them;
- tags the commit `v<version>` and creates the GitHub release;
- updates the Homebrew cask when `TAP_TOKEN` is set, and submits to WinGet when `WINGET_TOKEN` is set.

The notes are the version's section of `CHANGELOG.md` unless a notes file is given. The Windows installer is not code-signed.

The build jobs get no secrets and read-only access, so the macOS app they build is signed ad hoc. Only jobs in the `release` environment sign, notarize and upload, and only the job that creates the GitHub release can write to the repository. Limit the environment's deployment branches to `master` and add required reviewers; `publish.sh` waits while they approve.

The `release` environment holds:

| Secret | Contents |
| --- | --- |
| `MACOS_CERTIFICATE`, `MACOS_CERTIFICATE_PASSWORD` | Developer ID Application certificate with its private key, as a base64-encoded `.p12`, and its password |
| `NOTARY_KEY`, `NOTARY_KEY_ID`, `NOTARY_ISSUER_ID` | App Store Connect API key (`.p8`) for notarization |
| `RYFT_RELEASE_TOKEN` | The website's upload token |
| `TAP_TOKEN`, `WINGET_TOKEN` | Optional |

To build without publishing, run `gh workflow run release-windows.yml` and fetch the artifacts with `gh run download`. The Windows installer can't be built on a Mac: gpui compiles its DirectX shaders with the Windows SDK's `fxc.exe`.

## Building the macOS app locally

```bash
./script/bundle-macos.sh   # builds a release and prints the path of Ryft.app
```

The script signs with your first Developer ID Application identity, else an Apple Development identity. `RYFT_CODESIGN_IDENTITY` picks one, or `-` signs ad hoc. With `RYFT_NOTARIZE=1` it adds a secure timestamp; `script/notarize-macos.sh path/to/Ryft.app` then notarizes, staples and checks the bundle. Store the notarization credentials once with `xcrun notarytool store-credentials ryft-notary --apple-id <Apple ID> --team-id <Team ID>`; `RYFT_NOTARY_PROFILE` picks another profile.

The app icon is the Icon Composer document `assets/Ryft.icon`, with `assets/Ryft.icns` as a fallback and `assets/Ryft.ico` for Windows. `assets/ryft-logo-*.svg` and `assets/ryft-icon.svg` are for documentation.

## Updates

Installed copies check the website's update feed (`/api/updates`, shaped like the GitHub Releases API) shortly after launch and every 6 hours. The macOS app downloads a newer release in the background and verifies it before offering Restart to Update: it must be signed by the same Developer ID team and carry Ryft's bundle identifier and the expected version, checked again right before it replaces the installed app. A Windows install downloads the setup from the website and runs it only when it matches the SHA-256 that GitHub shows for the same file in the release, so every release needs its GitHub release as well as the website upload, and an asset replaced on one must be replaced on the other. Other copies, such as Linux builds, `cargo run` builds or a translocated app, link to the release instead.
