<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/ryft-logo-dark.svg">
    <img src="assets/ryft-logo-light.svg" alt="Ryft" width="270">
  </picture>
</p>

<p align="center">A native Git client for macOS, Windows and Linux, written in Rust.</p>

<p align="center">
  <a href="https://github.com/sympact06/Ryft/releases/latest">Download</a> ·
  <a href="CONTRIBUTING.md">Contributing</a> ·
  <a href="docs/ARCHITECTURE.md">Architecture</a>
</p>

![Ryft showing the commit graph of a demo repository](assets/screenshots/main.png)

Ryft is built with [GPUI](https://github.com/longbridge/gpui-kit). It reads repositories with libgit2 and runs every change through your own `git`, so your config, credential helpers, hooks, SSH setup and Git LFS work just like they do in a terminal.

## Features

- A commit graph that stays fast on repositories with 100k+ commits
- Stage files, hunks or single lines, with split or unified diffs
- Undo and redo for most Git operations, from commits to rebases
- Resolve conflicts with ours, theirs or both, side by side
- Interactive rebase, cherry-pick, revert, reset, stashes and tags
- File history, blame and comparing any two commits
- Submodules, worktrees and Git LFS
- Profiles for separate identities, with SSH or OpenPGP commit signing
- A `ryft` command to commit and push with your profile from the terminal, which coding agents such as Claude Code and Codex can use after you approve each request, or without asking if you turn that on
- GitHub pull requests, reviews, issues and Actions runs
- Optional AI drafts (preview) for commit messages, pull request descriptions and splitting staged changes into commits, using your own ChatGPT plan

## Install

Download the latest release for macOS (Apple silicon), Windows or Linux from [Releases](https://github.com/sympact06/Ryft/releases/latest). The macOS app is signed and notarized and keeps itself up to date. The Windows installer isn't code-signed yet.

Ryft needs Git 2.30 or newer and, on macOS, macOS 11 or newer. It's developed on macOS; the Windows and Linux builds pass CI but haven't seen much real use yet, so reports from those platforms are very welcome.

## Build from source

You need a stable Rust toolchain and Git 2.30 or newer. On Linux, first install the system libraries listed in [ci.yml](.github/workflows/ci.yml).

```bash
git clone https://github.com/sympact06/Ryft.git
cd Ryft
cargo run --release -p ryft
```

Build with `--no-default-features` to leave out the AI drafts.

## Privacy

Ryft sends anonymous usage data to help improve it: which features are used, how operations end and where it crashes. It never sends paths, repository or branch names, file contents, commit messages or account details. Turn it off in Settings → General, or set `DO_NOT_TRACK=1`. See [what Ryft collects](https://ryft.accesshlabs.com/telemetry).

AI drafts stay off until you turn them on for a profile. Ryft sends your changes to OpenAI only when you ask for a draft, and sends an AI error report only after you've reviewed it.

## Contributing

Bug reports and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) to get started, and report security issues privately as described in [SECURITY.md](SECURITY.md). Everyone taking part follows the [Code of Conduct](CODE_OF_CONDUCT.md).

## License

Copyright © 2026 Olivier Flentge. Ryft is licensed under the [GNU Affero General Public License v3.0 or later](LICENSE).
