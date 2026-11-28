# Architecture

Ryft is a Cargo workspace of five crates. The application crate is a GPUI program; the others hold the parts that don't need a UI and are tested on their own.

| Crate | What it does |
| --- | --- |
| `ryft` | The application: windows, views, actions, dialogs, Settings, the setup assistant, GitHub views, and the helper modes git runs Ryft in |
| `ryft_git` | Repository reads through libgit2 (snapshot, history, status, diffs, blame), the `git` CLI runner and every operation, and `TestRepo` for tests |
| `ryft_graph` | Lane layout for the commit graph |
| `ryft_config` | Settings, profiles and state as TOML files, and the secret store backed by the system keychain |
| `ryft_github` | A blocking GitHub REST client, the OAuth device flow, remote URL parsing and a mock server for tests |

## The application

`AppServices` is a GPUI global that holds the configuration, settings, profiles, state, secret store, the detected `git`, the askpass server and the GitHub services. Its `update_settings`, `update_profiles` and `update_state` mutators change the value and persist it.

The main window is a `Workspace`. It owns the title bar, the repository tabs, sidebar, commit graph, detail panel, center pane (diff, file history and blame, Actions logs) and status bar. Each tab is an `OpenProject` with its own `Repository` entity and views; every tab keeps its file watcher, auto-fetch and GitHub polling, and messages from a tab that isn't shown name its repository. `Repository` loads the snapshot, status and history on background tasks, keeps the selection and runs one operation at a time. The open tabs are saved in `state.toml` and reopened at launch. Until the setup assistant (`Onboarding`) has been completed, the workspace shows it instead and opens the startup repositories afterwards.

Settings and About are single-instance windows. Shared building blocks (icon tiles, setting rows, cards, segmented controls, theme tiles) live in `ui.rs`.

`main_entry` checks the command line before GPUI starts: the same binary answers git's askpass prompts and acts as the interactive-rebase sequence and message editor (`--ryft-sequence-editor`, `--ryft-message-editor`).

## Git backend

- **Reads and writes are split.** History, graph topology, status, diffs, refs and config are read through libgit2 (`git2`, vendored, without network features). Every change and every network operation runs the system `git`, so `~/.ssh/config` host aliases, credential helpers, hooks and LFS behave exactly as in a terminal. Ryft requires git 2.30 or newer.
- **No async runtime.** Background work runs on GPUI's executor, and each task opens its own `git2::Repository`.
- **Literal pathspecs per command.** `GIT_LITERAL_PATHSPECS=1` is set only for commands that receive user paths (stage, unstage, discard, mark resolved, take side). Set globally, it breaks the `:/` pathspec `git stash push -u` uses internally and leaves untracked files behind.
- **Cancellation** kills the command's whole process group (hooks, ssh, credential helpers), so cancelling never waits on a child that keeps git's pipes open. A failed or cancelled clone removes the partly created folder, because git is stopped before it can clean up.
- **Per-file patches** are scoped by what the file list the file was picked from says (`PatchScope`). A file those rename-detecting lists don't show as renamed is diffed through a literal pathspec on its own path, without rename detection. A renamed file is diffed on its old and new paths, with rename detection on that small diff. Only when nothing is known does the patch diff the whole tree, so rename detection sees both sides of a rename, and keep only the matching delta. The diff view parses the patch for display and for staging on a background thread, and indexes its lines once so a line selection maps to patch lines in one pass.
- **Partial staging** builds a patch from the displayed diff that keeps only the chosen hunk or lines. Unchosen deletions become context when staging, unchosen additions become context when unstaging or discarding, and the patch goes through `git apply --recount` (`--cached` to stage, `--cached -R` to unstage, `-R` to discard). Removing only part of a created or deleted file is refused because git can't express it.
- **Blame and file history** read through libgit2. Blame runs on the working-tree file (`blame_buffer` over the HEAD blame), so uncommitted lines show with a zero oid. History compares tree entries with git's default simplification (merges that match one parent are skipped) and, where a file appears, follows a rename from the first parent.
- **The commit graph** walks the whole topology (oids and parents) once per refs change or remote-branches setting change. Lanes are laid out from that topology alone, so they can run ahead to any row, and a working tree turning dirty or clean only lays the lanes out again with or without the WIP row. Commit summaries are read in chunks around the visible rows and dropped far from them, so jumping to the last commit reads only the commits around it.
- **Comparing commits** diffs the two trees directly (`git diff A B`), not from their merge base.
- **Image diffs.** A binary file with an image extension loads both sides' bytes (blobs, or the working file) instead of a "Binary files differ" header.
- **External tools** come from `diff.tool` and `merge.tool` in the Git configuration and run as `git difftool -y` and `git mergetool -y`. Tools that need a terminal (vimdiff, nvimdiff, emerge) are refused, since Ryft has no terminal to show them in.
- **Interactive rebase.** The todo list and reword messages are written to `.git/ryft-rebase-todo` and `.git/ryft-reword/`, so a rebase stopped on a conflict still applies rewords after Continue. They are removed once no rebase is in progress.
- **Merge continue** commits with `--cleanup=strip`; without an editor git would keep the `# Conflicts:` lines of `MERGE_MSG`.
- **Undo** captures what an operation is about to change before it runs (`ryft_git::prepare_undo`) and turns that into an `UndoEntry` afterwards: HEAD moves are undone with `git reset --soft/--mixed/--keep`, a hard reset also restores a `git stash create` snapshot, ref and config changes with `update-ref` and `config`, and discarded files from blobs written with `git2::Repository::blob`. Those blobs bypass `git hash-object`, which would run clean filters such as LFS on them. Undo and redo first check that the repository still holds the recorded state. A merge or rebase stopped by conflicts keeps its capture until Continue finishes it.
- **Conflicts** are parsed from the working file's markers (`ryft_git::parse_conflict_markers`) into byte ranges, so a block choice replaces exactly that block in the editor as one undoable edit. Mark Resolved writes the editor text back with the file's original line endings.
- **Worktrees, submodules and LFS.** A linked worktree's refs live in the common git dir, which the file watcher also watches. A submodule whose checked-out commit matches the recorded one has no unstaged entry, since edits inside it can't be staged from the parent. LFS files are recognized by their `filter=lfs` attribute.

## Credentials and profiles

- **Profiles** are identities: commit name and email, SSH key, commit signing, HTTPS accounts, clone folder, recent repositories and open tabs. One profile is active at a time and is switched by hand. Switching replaces the workspace's tabs with the ones saved for the new profile (`AppState::open_tabs`, kept current on every tab change), and waits while an operation runs in a tab, since closing the tab would drop it. Ryft writes a repository's `.git/config` only through "Apply to Repository".
- **Prompts in the app.** Ryft sets itself as `GIT_ASKPASS` and `SSH_ASKPASS`; prompts travel over a loopback socket to the running app and open a dialog. Each connection blocks a server thread, not a GPUI task, while the dialog is open. Dropping the reply answers "no answer", so closing the window can't leave git waiting; unanswered prompts time out after ten minutes.
- **Token precedence.** When the profile has a token for a host, git runs with `credential.https://<host>.helper=` set to empty, which clears every earlier helper for that host, so another identity's keychain entry can't win. The token is answered through the askpass session and never appears on the command line or in the environment.
- **Keychain access** goes through `CachedSecretStore`, so each item is read at most once per launch.

## Commit signing

- A profile's `SigningConfig` (format, key, sign commits, sign tags) becomes `-c` overrides on every command (`signing::signing_overrides`): `user.signingkey` (with `~` expanded), `gpg.format`, `commit.gpgsign`, and `tag.gpgSign=false`, because Ryft passes `-s` for annotated tags itself. Without a key nothing is overridden and git follows its own configuration.
- A `gpg.format` that isn't `openpgp`, `x509` or `ssh` in the global or XDG configuration (other Git apps leave an empty one behind) makes git refuse to sign, and no `-c` can override it because git rejects the file's value first. The signing setup finds such values (`ryft_git::invalid_gpg_formats`) and removes them on request with `git config --file … --fixed-value --unset-all`.
- `SigningTools::detect` finds `ssh-keygen` and `gpg` next to git (Git for Windows' bundled copies, Gpg4win, MacGPG2, the login-shell PATH). Ryft passes `gpg.ssh.program` or `gpg.program` only when git's configuration doesn't name the program.
- Verification runs `git show --format=%G?…` with an `allowed_signers` file in the configuration directory listing every profile's SSH signing key under its email. GitHub's verdict comes from `/repos/{slug}/commits/{sha}` for the selected commit and from one `/commits?sha=` request for the upstream branch's newest 100 commits. A bad local signature always wins; otherwise GitHub's verdict beats Git's.
- SSH key passphrases the user asks to remember live in the keychain under the host `ssh-passphrase` and the private key's path. The askpass session answers each key's prompt with it once; a second prompt for the same key opens the dialog, and a wrong-passphrase failure deletes the stored one. OpenPGP passphrases stay with gpg-agent's pinentry.
- Key generation runs `ssh-keygen` with the passphrase answered through askpass (never on the command line), or `gpg --quick-generate-key` with the passphrase on stdin. Test Signing signs a throwaway commit with `git commit-tree -S` in a temporary bare repository and verifies it.

## GitHub

- `ryft_github` is a blocking `ureq` client (rustls) run on GPUI's background executor.
- Sign-in uses the OAuth device flow of Ryft's GitHub OAuth app (a public client id, no secret), with the GitHub CLI token or a pasted token as alternatives. The requested scopes are `repo workflow read:org user:email write:ssh_signing_key write:gpg_key`; sign-ins from before the signing-key scopes are asked to sign in again before Ryft adds a key.
- The token is stored in the keychain as the profile's `github.com/<login>` HTTPS account, so the same token answers git's HTTPS prompts for github.com. Sign Out removes both.
- GitHub issues expiring tokens to new OAuth apps: the access token lasts eight hours, with a refresh token for six months. Ryft keeps the refresh token next to the access token (`github.com#refresh`) and renews both ten minutes before expiry, one renewal at a time because GitHub rotates the refresh token on use. Device-flow tokens renew without the client secret.
- An account signed in through the GitHub CLI stores no token: git and the API read `gh auth token --user <login>` on every use, because `gh` replaces and refreshes its own tokens.
- When GitHub rejects the sign-in (git authentication failing on an HTTPS github.com remote, or a 401 from the API), Ryft says so and offers to sign in again, instead of pointing at SSH keys.
- The repository's GitHub remote is the current branch's upstream remote, then `origin`, then any other github.com remote. SSH host aliases are resolved with `ssh -G`.
- The CI status of the commits in the graph comes from one workflow-runs request per refresh (the latest run per workflow and head commit), not one request per commit. A repository refreshes when it opens, when refs change, on Refresh, every 10 seconds while a run is in progress and every 60 seconds otherwise.
- The Clone dialog's repository list (`RepositoryList` in `github.rs`, one per GitHub login) is saved in `cache/repositories/<login>.json` and loaded at launch, so the dialog lists repositories at once. It is fetched again when older than 10 minutes, or on the dialog's Refresh button; a failed fetch keeps the saved list and shows the error. GitHub takes about a second per page of `/user/repos`, so `repositories()` requests 50 per page and fetches the pages after the first at the same time, up to the `rel="last"` page.

## Updates

- `updater.rs` holds the `Updater` global. It reads `releases/latest` of `sympact06/Ryft` from the website's feed (`UPDATE_API_URL`, which answers in the shape of the GitHub Releases API; `RYFT_UPDATE_API_URL` overrides it) 10 seconds after launch and every 6 hours, or on Check for Updates, and picks the asset named for the platform and architecture.
- How Ryft updates depends on how it was installed (`InstallKind`), decided at runtime rather than with `#[cfg]` so every platform compiles and lints the same code. Only a macOS `.app` installs updates itself: it is unpacked into `cache/updates/<version>`, must pass `codesign` with a requirement on the running app's team identifier and carry the `dev.ryft.Ryft` `CFBundleIdentifier` and the expected `CFBundleShortVersionString`; Restart to Update copies it next to the installed bundle, checks that copy the same way again, swaps the two with renames and reopens Ryft after it exits. Every other copy, including Windows installs (the installer isn't code-signed, and a checksum from the same feed only catches corruption), shows the update and links to the release.
- `whats_new.rs` reads `CHANGELOG.md`, embedded at build time, into releases with New, Changed, Fixed and Removed sections. At launch, when `last_seen_version` in `state.toml` differs from the running version, it opens What's New with the releases newer than that version (only the running one's when the field is missing), then records the running version. A fresh install, whose onboarding isn't done, only records it; a locked app leaves it for a later launch. `script/changelog.sh` writes the file from the commit history (see the README).

## Configuration

- `settings.toml`, `profiles.toml` and `state.toml` live in the platform's configuration directory (`~/Library/Application Support/dev.Ryft.Ryft` on macOS), or in `RYFT_CONFIG_DIR` when it is set. A file that fails to parse is moved aside as `*.corrupt-<seconds>` and defaults are used.
- Writes are staged on the main thread and flushed in the background under a lock, so the newest text always lands last.
- `onboarding_completed` in `state.toml` defaults to false, which is why existing users also see the setup assistant once. The main window's last frame is saved there as `window_placement` and restored when it still fits a connected display.

## Interface

- Colors come from the theme (`themes/ryft.json`, Ryft Dark and Ryft Light). Two kinds of color are fixed on purpose: the lane palette in `theme.rs`, which identifies lines of history and is reused for avatars, icon tiles and branch pills, and the theme preview tiles in Settings, which show each theme regardless of the active one.
- Icons are the full Lucide set from `gpui_kit::assets::AllAssets`; the default asset set lacks git, tag, archive and cloud icons.
- Animations use `gpui_kit::base` transitions and settle immediately when the system asks for reduced motion.
- The controls in the main window's title bar sit in groups made by `title_bar_controls`. The title bar is a window drag area; on Windows the system takes a press anywhere on it for a window move and swallows the mouse-up, so the groups occlude it there and their controls are ordinary client area. On macOS and Linux the bar moves the window itself once a press turns into a drag, and the groups change nothing.

## Packaging

- `assets/Ryft.icon` (an Icon Composer document with three glass layers) is the icon source. `script/bundle-macos.sh` compiles it with `actool` when Xcode 26 or newer is installed and always ships `assets/Ryft.icns` as a fallback. The in-app mark draws the same geometry on a canvas.
- The bundle is signed with the hardened runtime and the first Developer ID Application identity, else an Apple Development identity, or `RYFT_CODESIGN_IDENTITY` (`-` signs ad hoc). A certificate-based signature keeps keychain "Always Allow" grants across rebuilds; an ad hoc signature changes with every build. `RYFT_NOTARIZE=1` adds a secure timestamp, and `script/notarize-macos.sh` submits the bundle with `notarytool`, staples the ticket and runs `spctl --assess`.
- `assets/Ryft.ico` is embedded in `ryft.exe` by `crates/ryft/build.rs` and used by the installer. Windows release builds use the GUI subsystem, so no console window opens.
- `script/publish.sh` dispatches `.github/workflows/release-windows.yml` for the pushed commit with `publish` set. The workflow builds the three artifacts on their own runners without secrets and with read-only repository access; the macOS app is signed ad hoc. Jobs in the protected `release` environment then check out the same commit (`github.sha`) and work on the built artifacts: `sign-macos` imports the Developer ID certificate and an App Store Connect API key from the environment's secrets into a keychain on the runner, signs the app with the hardened runtime and runs `script/notarize-macos.sh`. `publish` runs `script/upload-release.sh`, which uploads the artifacts to the website with a bearer token and publishes the release, and then checks the update feed lists the new version and its files. Every action is pinned to a commit SHA.
- The workflow then tags the commit and creates the GitHub release, updates the Homebrew cask (from `script/homebrew/ryft.rb`) and submits to WinGet when their tokens are set. Those jobs live in the same workflow because a release published with `GITHUB_TOKEN` doesn't trigger other workflows. A release starts from a dispatch on a branch rather than from a pushed tag, because the dependency cache a run saves for one tag can't be restored by the run for the next.
