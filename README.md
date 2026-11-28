<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/ryft-logo-dark.svg">
    <img src="assets/ryft-logo-light.svg" alt="Ryft" width="270">
  </picture>
</p>

# Ryft

Ryft is a native Git desktop client written in Rust with [GPUI](https://github.com/longbridge/gpui-kit). It reads repositories through libgit2 and runs every change and network operation through your system `git`, so SSH host aliases, credential helpers, hooks and Git LFS behave exactly as they do in a terminal.

![The commit graph of a demo repository with branches, tags and a selected merge commit](assets/screenshots/main.png)

## Features

- **Commit graph** for large histories (100k+ commits) with colored lanes, branch / tag / remote pills, search by message, author or SHA, and keyboard navigation.
- **Working tree**: stage, unstage or discard whole files, single hunks or selected lines; split or unified diffs with syntax highlighting, word or character highlighting within lines, Ignore Whitespace and side-by-side image diffs; commit with amend, Undo Last Commit; live refresh when files change on disk. Add untracked files to `.gitignore`, open a file's folder in a terminal, or open a diff in the diff tool from your Git configuration.
- **Conflicts**: each conflict of a file shows ours and theirs side by side with Use Ours, Use Theirs and Use Both, above the merged result, which you can edit freely before Mark Resolved stages it. Merge Tool opens the file in the merge tool from your Git configuration.
- **Undo and redo** (⌘Z, ⇧⌘Z) for commits, resets, merges (squash merges too), rebases, pulls, cherry-picks, reverts, checkouts, branches, tags, stashes, discarded changes, restored file versions, `.gitignore` additions, remotes and config, up to 50 steps back. Undo checks that the repository hasn't changed since, and asks first when the commits were already pushed.
- **History**: file history that follows renames, blame that includes uncommitted lines, Restore This Version… of a file from its history (a preview of the working copy against that version, restored unstaged), tags (create, annotated or lightweight, push, delete; annotated tags are signed when the profile signs), reset to any commit (soft, mixed, hard), cherry-pick, revert, interactive rebase, and Reword, Squash, Fixup or Drop of a single commit from its menu. ⌘-click a second commit (or Compare with HEAD on a branch or tag) to compare two commits, directly or from their merge base; Changes on HEAD since a branch shows only what the current branch added. Recover from Reflog creates a branch at any commit HEAD was on.
- **Branches**: create, switch (with stash-and-switch when local changes are in the way), rename, delete, track remote branches, check out commits, merge with Git's default, fast-forward only, a merge commit or a squash into staged changes, and drag a branch onto another to merge or rebase it.
- **Remotes**: fetch, pull (fast-forward, fast-forward only, rebase), push with publish-to-remote, Force Push with Lease after reviewing the commits it replaces, clone with progress and cancel, new repositories, auto-fetch.
- **Submodules, worktrees and Git LFS**: sidebar sections list submodules with their state (initialize or update them, open one) and worktrees (create one for any branch, open, reveal, remove, prune); clones include submodules. Files stored in Git LFS are marked, Pull LFS Files fetches them, and Ryft warns when a repository uses LFS but Git LFS isn't installed.
- **Profiles**: several identities (name and email, SSH key, commit signing, HTTPS accounts with tokens in the system keychain, clone folder, recent repositories). Switch from the title bar or the command palette; a banner offers to write the profile into a repository's `.git/config` when it would commit as someone else outside Ryft.
- **Commit signing** with SSH or OpenPGP keys: pick a key from `~/.ssh` or your GnuPG keyring, generate a new one, test it, and add it to your GitHub account in one click (Settings → Profiles or the setup assistant). Commits and annotated tags are signed, and Ryft warns when GitHub wouldn't mark them Verified, such as an unverified commit email. Every signed commit shows a shield in the graph and its verification in the commit details, from Git's own check and GitHub's verdict.
- **Credential prompts** inside the app for HTTPS passwords and tokens, SSH key passphrases (which can be remembered in the system keychain) and unknown host keys.
- **GitHub**: sign in with a one-time code in the browser (or reuse the GitHub CLI login, or paste a token); your avatar shows in the profile switcher. Pull requests (open, check out, create from a branch, merge or close, merge state and reviews, changed files and their diffs, and reviews with line comments), issues (create a branch from one), Actions runs with jobs, steps and logs (re-run all or failed jobs, cancel, a notification when your branch's run finishes), a CI status icon on every commit in the graph, and your repositories in the Clone dialog.
- **Tabs** for several open repositories (⌘T, ⌘W, Ctrl-Tab), restored at launch. Each profile keeps its own tabs: switching profiles closes the current ones and reopens the tabs that profile had open. The repository switcher in the title bar and ⌘P open recent repositories in a tab. Clicking the Ryft mark beside it shows the welcome screen with your recent repositories.
- **Setup assistant**: a first-run walkthrough of Git, your identity, GitHub, SSH keys and commit signing, theme and text size, fetch and pull defaults, and your first repository. Run it again from Ryft → Set Up Ryft….
- Command palette (⌘K), keyboard shortcuts overview (⌘/), a Settings window (⌘, or the gear at the right of the title bar) with General, Appearance, Git, Profiles and Shortcuts pages, light, dark and system themes, and an About window. The main window reopens where you left it.

| | | |
| --- | --- | --- |
| ![A split diff with syntax highlighting](assets/screenshots/diff.png) | ![The identity step of the setup assistant](assets/screenshots/setup.png) | ![The Appearance page of the Settings window](assets/screenshots/settings.png) |
| Split diff | Setup assistant | Settings |

## Requirements

- Git 2.30 or newer on your `PATH` (or set its location in Settings → Git).
- macOS 11 or newer. Linux and Windows builds compile and pass the tests in CI but haven't been tried by hand yet.

## Build and run

Ryft isn't packaged for download yet; build it from source with a stable Rust toolchain:

```bash
cargo run -p ryft -- /path/to/repository
```

To build a macOS app bundle:

```bash
./script/bundle-macos.sh   # builds a release and prints the path of Ryft.app
```

The script signs the bundle with your first Developer ID Application identity (else an Apple Development identity); set `RYFT_CODESIGN_IDENTITY` to pick one, or to `-` to sign ad hoc. With `RYFT_NOTARIZE=1` it signs with a secure timestamp for notarization; `script/notarize-macos.sh path/to/Ryft.app` then notarizes, staples and checks the bundle. It needs notarization credentials stored once with `xcrun notarytool store-credentials ryft-notary --apple-id <Apple ID> --team-id <Team ID>` (`RYFT_NOTARY_PROFILE` picks another profile).

### Releases and updates

Each release's notes live in `CHANGELOG.md`; Ryft shows them in What's New, once after an update and from the Ryft menu. `script/changelog.sh` writes the file from the commit history: every `Release x.y.z` commit closes a release, and once `Cargo.toml` has a version no release commit has yet, the commits after the last release go under it. `script/changelog.sh preview` prints those commits as notes at any time. A commit lands under New, Changed, Fixed or Removed by its `Changelog:` trailer (`new`, `changed`, `fixed`, `removed` or `skip`), else by the first word of its subject; release, merge, CI, workflow, test, docs and script commits are left out. [Commits](CONTRIBUTING.md#commits) explains how to write commits that read well there. Released sections keep any edits. To release, bump the version in `Cargo.toml`, run `script/changelog.sh`, edit the new section if needed, and commit both as `Release x.y.z`; a test fails while the Cargo version has no notes.

`script/publish.sh [notes.md]` publishes the Cargo version of Ryft. From a clean, pushed branch it starts the `Release` workflow for the commit with `publish` set and waits for it; it needs a signed-in GitHub CLI and runs on macOS, Linux and Windows (Git Bash). The workflow builds, signs and notarizes the macOS app, builds the Windows installer with Inno Setup and the Linux tarball, and uploads `Ryft-<version>-macos-<arch>.zip`, `Ryft-<version>-windows-x86_64-setup.exe` and `Ryft-<version>-linux-x86_64.tar.gz` to the website (https://ryft.accesshlabs.com), which serves the downloads and the update feed. It checks each upload's SHA-256 and publishes the release with the notes file, or the version's notes in `CHANGELOG.md`, which publish.sh requires either way. It then tags the commit `v<version>` and creates the GitHub release (`sympact06/Ryft`), updates the `ryft` cask in `sympact06/homebrew-tap` when the `TAP_TOKEN` secret is set, and submits `Sympact06.Ryft` to WinGet when `WINGET_TOKEN` is set. The Windows installer is not code-signed.

The build jobs get no secrets and only read access to the repository; the macOS app they build is signed ad hoc. With `publish`, jobs in the `release` environment check out the same commit, sign and notarize that app, upload to the website and check its update feed lists the new version and files; only the job that tags the commit and creates the GitHub release can write to the repository. The `release` environment (Settings → Environments) holds these secrets:

- `MACOS_CERTIFICATE`: a Developer ID Application certificate with its private key, as a base64-encoded `.p12`, and `MACOS_CERTIFICATE_PASSWORD`, the password of that file.
- `NOTARY_KEY`: the contents of an App Store Connect API key (`.p8`), with `NOTARY_KEY_ID` and `NOTARY_ISSUER_ID`.
- `RYFT_RELEASE_TOKEN`: the website's upload token.
- `TAP_TOKEN` and `WINGET_TOKEN`, both optional.

Limit the environment's deployment branches to `master`, and add required reviewers to approve each release; publish.sh waits while they do.

To only build, run the workflow without `publish`: `gh workflow run release-windows.yml`, then `gh run download` fetches the ad hoc signed macOS app (`macos-unsigned`), the setup with its checksum and `Ryft-<version>-linux-x86_64.tar.gz`. The Windows installer can't be built on a Mac, because gpui compiles its DirectX shaders with the Windows SDK's `fxc.exe`.

Installed copies check the website's update feed (`/api/updates`, in the shape of the GitHub Releases API; `RYFT_UPDATE_API_URL` overrides it) for a newer release shortly after launch and every 6 hours (Settings → General, or Ryft → Check for Updates…). The macOS app downloads it in the background, verifies it (it must be signed by the same Developer ID team and carry Ryft's bundle identifier and the expected version, checked again right before it replaces the installed app) and offers Restart to Update. Other copies, such as Windows installs, `cargo run` builds, Linux builds or an app macOS runs from a read-only translocated copy, link to the release instead.

## Getting started

On first launch the setup assistant checks that Git is found, asks for the name and email your commits should use, and offers to connect GitHub, pick an SSH key, choose a theme and set fetch and pull defaults. Everything it sets can be changed later in Settings. Then open a repository (⌘O), clone one (⇧⌘O) or create a new one (⌥⌘N).

## Keyboard shortcuts

On Linux and Windows, use Ctrl where macOS uses ⌘. ⌘/ shows every shortcut.

| Shortcut | Action |
| --- | --- |
| ⌘K | Command palette |
| ⌘P / ⌥⌘P | Switch repository / profile |
| ⌘O / ⇧⌘O / ⌥⌘N | Open / clone / new repository |
| ⌘F | Search commits |
| ⇧⌘F / ⇧⌘L / ⇧⌘U | Fetch / pull / push |
| ⌘B | New branch |
| ⇧⌘S / ⇧⌘A | Stash changes / stage all |
| ⌘R | Refresh |
| ⌘Z / ⇧⌘Z | Undo / redo the last Git operation (Ctrl+Y also redoes on Linux and Windows) |
| ⌘\\ | Toggle the sidebar |
| ⌘, | Settings |
| ↑ ↓ or K J, Home, End, Return | Move through the graph, show the commit's details |
| [ ] / N ⇧N / Esc | Previous and next file / change in a diff, back to the graph |

## Configuration

Settings, profiles and app state are TOML files in `~/Library/Application Support/dev.Ryft.Ryft` on macOS (the platform's configuration directory elsewhere). Tokens are stored in the system keychain, never in those files.

- `RYFT_CONFIG_DIR` points Ryft at a different configuration folder.
- `RYFT_LOG=debug` raises the log level.
- `RYFT_UPDATE_API_URL` points update checks at another GitHub API, such as a local test server.
- `DO_NOT_TRACK=1` or `RYFT_TELEMETRY=0` turns usage data off, whatever the setting says. Development builds send none unless `RYFT_TELEMETRY=1` is set.
- `RYFT_TELEMETRY_URL` sends usage data to another endpoint, such as a local copy of the website.

Ryft shares anonymous usage data with the website: which features and screens are used, how operations end and how long they take, settings as fixed choices, counts and size buckets, and where it crashes. It never sends paths, repository, branch, tag or remote names, remote URLs, commit contents or messages, file names, user names, email addresses, tokens or error text, and each installation is a random id that turning usage data off deletes. Nothing is sent before the setup assistant (or, for existing users, a one-time notice) has said so. Turn it off in Settings → General, where Show Sent Data opens what was sent in the last 7 days. [What Ryft collects](https://ryft.accesshlabs.com/telemetry) lists every event.

## Not supported yet

Editing issues and GitHub Enterprise.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for setup, checks and code style, and [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for how Ryft is put together. Report security problems privately as described in [SECURITY.md](SECURITY.md).

The app icon is the Icon Composer document `assets/Ryft.icon`, with `assets/Ryft.icns` as a fallback and `assets/Ryft.ico` for Windows. `assets/ryft-logo-dark.svg`, `assets/ryft-logo-light.svg` and `assets/ryft-icon.svg` are the logo and a flat icon for documentation.

## License

AGPL-3.0-or-later. See [LICENSE](LICENSE).
