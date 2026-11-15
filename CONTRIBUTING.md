# Contributing to Ryft

Thanks for taking a look. Bug reports, fixes and features are all welcome. For larger changes, open an issue first so we can agree on the approach before you spend time on it.

## Setup

You need a stable Rust toolchain (edition 2024) and git 2.30 or newer. On Linux, install the system libraries listed in [`.github/workflows/ci.yml`](.github/workflows/ci.yml).

```bash
cargo run -p ryft -- /path/to/repository
```

Point `RYFT_CONFIG_DIR` at a scratch folder to keep your own settings, profiles and recent repositories out of the way while you work, and set `RYFT_LOG=debug` for more logging:

```bash
RYFT_CONFIG_DIR=/tmp/ryft-config RYFT_LOG=debug cargo run -p ryft
```

[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) explains how the crates fit together.

## Before you open a pull request

```bash
cargo fmt --all -- --check
./script/clippy
cargo test --workspace
```

CI runs the same three commands on macOS, Ubuntu and Windows. Clippy runs with `-D warnings`.

Some tests make commits and expect git's identity to come from their own configuration, so unset `GIT_AUTHOR_*` and `GIT_COMMITTER_*` in your shell before running them.

## Code style

- No `mod.rs` files; a module lives in a file named after it.
- No `unwrap` or `expect` outside tests. Use `?`, or `.log_err()` from `crate::ResultExt` where an error should be logged and dropped. Don't discard a fallible result with `let _ =`.
- Comments explain why something is done, not what the code does. Use full words for names.
- Colors come from `cx.theme()`. The lane palette (`theme::lane_color`) and the theme preview tiles are the only fixed colors; see [Interface](docs/ARCHITECTURE.md#interface).
- Give repeated elements an id with `keyed_id(name, key)`, for example `keyed_id("commit-row", oid)`. Tests and the screenshot harness address it as `name:key`. A custom clickable element that tests need to find ends its builder chain with `.test_support()`; built-in components already do this.
- Animations must settle immediately under reduced motion. Use the transitions in `gpui_kit::base`, which handle that for you.
- Read repositories through libgit2 and change them through the `git` CLI, as described in [Git backend](docs/ARCHITECTURE.md#git-backend).

## Tests

- Unit tests sit next to the code they test.
- `ryft_git` tests build repositories with `test_support::TestRepo`, which uses its own `HOME` and fixed dates so results don't depend on your machine.
- UI tests use `#[gpui_kit::test]` with `workspace::tests::init_test_app` and `open_workspace`, then drive the window with `window.click`, `window.input` and `cx.wait_for`. Call `cx.set_reduce_motion(true)` when a test drives an animated view. `init_test_app` marks the setup assistant as completed; the onboarding tests turn it back on.
- GitHub features are tested against the mock server in `ryft_github::test_support`.
- The 100,000-commit performance test is ignored by default:

  ```bash
  cargo test -p ryft_git --release --test reads -- --ignored --nocapture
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

Write the summary in the imperative and in sentence case, such as "Add tags, reset and blame", and keep one topic per commit.

## Platforms

Ryft is developed on macOS (Apple silicon). Linux and Windows builds compile and pass the tests in CI but haven't been tried by hand yet; reports from those platforms are especially useful.

## License

Ryft is licensed under the [GNU Affero General Public License v3.0 or later](LICENSE). By contributing, you agree that your contributions are licensed under the same terms.
