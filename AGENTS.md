# Working on Ryft

Follow [CONTRIBUTING.md](CONTRIBUTING.md): its setup, checks, code style and tests apply to agents too.

## Never start the app

Don't launch Ryft on the user's machine: no `cargo run -p ryft`, no `target/*/ryft` or `Ryft.app` binary, no `open`, not even briefly for a measurement. Every launch opens windows on the user's screen and can raise keychain password prompts. Verify and measure headless instead:

- UI behavior: `#[gpui_kit::test]` tests with `workspace::tests::init_test_app` and `open_workspace`.
- Layout: the offscreen screenshot harness in `crates/ryft/tests/screenshots.rs`.
- Performance: tests or `#[ignore]`d benchmarks that time the code itself and count loads, watchers or requests; report what can't be measured that way as not measured.

Tests that run the `ryft` binary as the askpass or editor helper (`CARGO_BIN_EXE_ryft` in helper mode) are fine; they open no window.

## Commits

Commit subjects become the lines of What's New and the release notes (`script/changelog.sh` builds `CHANGELOG.md` from them), so the rules in [Commits](CONTRIBUTING.md#commits) are strict:

- One user-visible change per commit, with a subject that tells a Ryft user what changed, in the interface's words. Internal work goes in separate commits.
- Add a `Changelog:` trailer (`new`, `changed`, `fixed`, `removed` or `skip`) as the last paragraph whenever the subject's first word would put it in the wrong section. Fixes nearly always need `Changelog: fixed`; work users can't notice needs `Changelog: skip`.
- Run `script/changelog.sh preview` before pushing and fix any line that reads badly, by amending unpushed commits.
- Leave `CHANGELOG.md` alone outside a `Release x.y.z` commit, except to correct a released section.
- Push to a branch and open a pull request; `master` rejects direct pushes.

## Checks

Unset `GIT_AUTHOR_*` and `GIT_COMMITTER_*` before running tests; some make commits and expect their own identity.
