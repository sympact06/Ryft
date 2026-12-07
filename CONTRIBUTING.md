# Contributing to Ryft

Thanks for taking a look. Bug reports, fixes and features are all welcome. For larger changes, open an issue first so we can agree on the approach before you spend time on it. Everyone taking part follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## Setup

You need a stable Rust toolchain (edition 2024) and git 2.30 or newer. On Linux, install the system libraries listed in [`.github/workflows/ci.yml`](.github/workflows/ci.yml).

```bash
cargo run -p ryft -- /path/to/repository
```

Point `RYFT_CONFIG_DIR` at a scratch folder to keep your own settings, profiles and recent repositories out of the way while you work, and set `RYFT_LOG=debug` for more logging:

```bash
RYFT_CONFIG_DIR=/tmp/ryft-config RYFT_LOG=debug cargo run -p ryft
```

Other variables for development:

- `RYFT_TELEMETRY=1` sends usage data from a development build, which sends none otherwise; `RYFT_TELEMETRY_URL` points it at another endpoint, such as a local copy of the website.
- `RYFT_UPDATE_API_URL` points update checks at another GitHub-style API, such as a local test server.
- `RYFT_AI_REPORT_URL` sends AI error reports to another endpoint.

[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) explains how the crates fit together.

## Before you open a pull request

```bash
cargo fmt --all -- --check
./script/clippy
cargo test --workspace
```

CI runs the same three commands on macOS, Ubuntu and Windows for pull requests and pushes to master, except when only Markdown or `docs/` changed and for release commits. Clippy runs with `-D warnings`. A newer push to the same branch cancels the older run.

Some tests make commits and expect git's identity to come from their own configuration, so unset `GIT_AUTHOR_*` and `GIT_COMMITTER_*` in your shell before running them.

## Code style

- No `mod.rs` files; a module lives in a file named after it.
- No `unwrap` or `expect` outside tests. Use `?`, or `.log_err()` from `crate::ResultExt` where an error should be logged and dropped. Don't discard a fallible result with `let _ =`.
- Comments explain why something is done, not what the code does. Use full words for names.
- Colors come from `cx.theme()`. The lane palette (`theme::lane_color`) and the theme preview tiles are the only fixed colors; see [Interface](docs/ARCHITECTURE.md#interface).
- Give repeated elements an id with `keyed_id(name, key)`, for example `keyed_id("commit-row", oid)`. Tests and the screenshot harness address it as `name:key`. A custom clickable element that tests need to find ends its builder chain with `.test_support()`; built-in components already do this.
- Animations must settle immediately under reduced motion. Use the transitions in `gpui_kit::base`, which handle that for you.
- Read repositories through libgit2 and change them through the `git` CLI, as described in [Git backend](docs/ARCHITECTURE.md#git-backend).
- Telemetry events carry only enums, counts, buckets or code identifiers; update the website catalog and `samples.json` with them. See [Telemetry](docs/ARCHITECTURE.md#telemetry).
- After adding or updating a dependency, run `script/third-party-licenses.sh` (it needs `cargo install --locked cargo-about`) and commit `THIRD_PARTY_LICENSES.txt`; a test fails until you do. A dependency under a license that isn't in `script/about/about.toml` needs checking against AGPL-3.0-or-later first.

## Tests

- Unit tests sit next to the code they test.
- `ryft_git` tests build repositories with `test_support::TestRepo`, which uses its own `HOME` and fixed dates so results don't depend on your machine.
- UI tests use `#[gpui_kit::test]` with `workspace::tests::init_test_app` and `open_workspace`, then drive the window with `window.click`, `window.input` and `cx.wait_for`. Call `cx.set_reduce_motion(true)` when a test drives an animated view. `init_test_app` marks the setup assistant as completed; the onboarding tests turn it back on.
- GitHub features are tested against the mock server in `ryft_github::test_support`.
- The 100,000-commit performance test is ignored by default:

  ```bash
  cargo test -p ryft_git --release --test reads -- --ignored --nocapture
  ```
- The diff loading performance test is ignored too. It times opening one file's diff among 20,000 changed files (set `RYFT_DIFF_BENCH_FILES` for another count) and preparing large line selections:

  ```bash
  cargo test -p ryft --release --lib diff_load_performance -- --ignored --nocapture
  ```

## Screenshots

`crates/ryft/tests/screenshots.rs` renders the real UI offscreen and writes PNGs, which is handy for checking layout without screen-recording permission. It does nothing unless `RYFT_SCREENSHOT_DIR` is set:

```bash
RYFT_SCREENSHOT_DIR=/tmp/ryft-shots RYFT_SCREENSHOT_REPO=/path/to/repository \
  RYFT_SCREENSHOT_STEPS="wait:1000 click:fetch-button wait:1000 shot:after-fetch" \
  cargo test -p ryft --test screenshots
```

The comment at the top of the file lists every option: clicks, key presses, typing, the setup assistant, the Settings pages and the About window. The screenshots in the README come from a demo repository and a throwaway `HOME`, so no personal data ends up in them.

## Commits

`master` only changes through pull requests, which are merged without squashing. Every commit subject can therefore become a line in What's New and in the release notes on GitHub, because `script/changelog.sh` builds `CHANGELOG.md` from them. Write commits so that list reads well to someone who uses Ryft:

- **Subject:** imperative, sentence case, no trailing period, about 72 characters at most, no `feat:`-style prefix. Describe what changes for the user, not the code: "Refuse Redo when files changed after Undo", not "Check the tracked state in undo.rs". Name features as the interface does (Settings → Profiles, Test Signing).
- **One change per commit.** A feature, a fix and a refactor go in three commits, so each lands in the right section. Keep internal work (CI, tests, docs, refactors, release scripts) in commits of its own.
- **Body:** `- ` bullets with the details a reviewer needs; What's New shows only the subject.
- **Kind:** the first word of the subject decides the section: Remove, Drop or Delete is Removed; Fix, Stop, Prevent, Refuse, Avoid, Handle or Restore, or "instead of" in the subject, is Fixed; Change, Make, Move, Rename, Replace, Update or Improve is Changed; anything else is New. Subjects naming CI, workflows, tests, docs, the README or scripts are left out. When that guess is wrong, end the message with a `Changelog:` trailer, its own paragraph after a blank line:

  ```text
  Keep Undo from overwriting newer changes

  - Redo checks the index and tracked files, not only HEAD

  Changelog: fixed
  ```

  The values are `new`, `changed`, `fixed`, `removed` and `skip`. Use `skip` for anything a user wouldn't notice. Fixes and security fixes almost always need `Changelog: fixed`, since their subjects rarely start with Fix.
- **Check:** `script/changelog.sh preview` prints the changes since the last release as they will appear. Read it before you push.
- **Releases:** a `Release x.y.z` commit holds only the version in `Cargo.toml` and `Cargo.lock` and the new section of `CHANGELOG.md`, written by `script/changelog.sh` and then edited by hand where a line reads badly. Commit `CHANGELOG.md` only there, or to correct an already released section. [docs/RELEASING.md](docs/RELEASING.md) describes publishing.

## Platforms

Ryft is developed on macOS (Apple silicon). Linux and Windows builds compile and pass the tests in CI but haven't been tried by hand yet; reports from those platforms are especially useful.

## License

Ryft is licensed under the [GNU Affero General Public License v3.0 or later](LICENSE). By contributing, you agree that your contributions are licensed under the same terms.
