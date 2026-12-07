<!--
Thanks for contributing! For a larger change, open an issue first so we can agree on the approach.
CONTRIBUTING.md covers setup, code style, tests and commit messages:
https://github.com/sympact06/Ryft/blob/master/CONTRIBUTING.md
-->

## What changes

<!-- What changes for someone using Ryft, and why. Link the issue it resolves, for example "Fixes #123". -->

## How it was tested

<!-- The tests you added or ran, and what you tried by hand. -->

Tried by hand on:

- [ ] macOS
- [ ] Windows
- [ ] Linux

## Screenshots

<!-- For interface changes, before and after. The screenshot harness in crates/ryft/tests/screenshots.rs renders them offscreen. Remove this section otherwise. -->

## Checklist

- [ ] `cargo fmt --all -- --check`, `./script/clippy` and `cargo test --workspace` pass
- [ ] Each commit holds one change, and its subject tells a Ryft user what changed, with a `Changelog:` trailer where needed ([Commits](https://github.com/sympact06/Ryft/blob/master/CONTRIBUTING.md#commits)); pull requests are merged without squashing, so every subject can end up in What's New
- [ ] New or changed behavior has tests
- [ ] `THIRD_PARTY_LICENSES.txt` is regenerated if dependencies changed
