# Changelog

Ryft's changes in each release, written by script/changelog.sh from the commit history. Ryft shows them in What's New.

## 0.2.4 - 2026-12-09

### Changed

- Compose Commits can include Git LFS files

### Fixed

- Stop asking for a GitHub password when a fetch, pull or push can't sign in
- Stop showing “Git needs input” when Git LFS needs the GitHub sign-in

## 0.2.3 - 2026-12-08

### New

- Ryft opens repositories that use SHA-256, such as new ones on GitHub
- Convert a repository between SHA-1 and SHA-256
- Choose SHA-1 or SHA-256 for new repositories in Settings → Git

### Fixed

- Pull no longer stops at “has no upstream branch” after a rejected first push

## 0.2.2 - 2026-12-08

### Changed

- Long repository and branch names in the title bar end in “…”

### Fixed

- The Ryft window now fits on screens down to 800 px wide

## 0.2.1 - 2026-12-06

### Fixed

- Opening Settings → Command Line no longer flashes a console window on Windows

## 0.2.0 - 2026-12-05

### New

- Commit and push from a terminal or a coding agent with the ryft command
- Install the ryft command with Ryft on Windows and with Homebrew
- Add Settings → Command Line for the ryft command and coding agents

### Changed

- Make the ChatGPT sign-in page in the browser match Ryft
- Redesign Settings with page buttons above one scrolling page

### Fixed

- Fix ChatGPT sign-in on Windows for large sessions
- Round the corners of the theme previews inside their frame
- Keep theme preview labels aligned when one is selected
- Let the keyboard reach the theme previews

## 0.1.10 - 2026-12-04

### New

- Shift-click commits to cherry-pick, squash or reorder several at once
- Reorder a branch's commits by dragging them
- Skip a commit a cherry-pick or revert stopped on

### Changed

- Install updates from within Ryft on Windows again
- Make the title bar taller

### Fixed

- Undo a squash merge after a squashed file was saved unchanged

## 0.1.9 - 2026-11-30

### New

- Connect your ChatGPT plan to a profile in Settings → Profiles
- Generate a commit message from your staged changes with ChatGPT
- Draft a pull request from the branch diff with ChatGPT
- Compose staged changes into a series of commits with ChatGPT
- Send a reviewed error report when an AI draft fails
- Show the source code, third-party licenses and copyright in About

### Fixed

- Stop showing the old branch in the toolbar and sidebar after switching

## 0.1.8 - 2026-11-29

### New

- Share anonymous usage data to help improve Ryft
- Add Force Push with Lease for rewritten branches
- Add Restore This Version to file history
- Compare branches from their merge base
- Add Recover from Reflog to create a branch where HEAD was
- Choose how to merge: fast-forward only, merge commit or squash

### Changed

- Speed up opening a file's diff
- Speed up the commit graph in large repositories
- Poll GitHub less often and share its requests between tabs
- Load restored tabs one at a time, starting with the shown one

## 0.1.7 - 2026-11-27

### New

- Sign commits and tags with SSH or OpenPGP keys
- Keep open tabs per profile
- Show What's New after an update

### Changed

- Link Windows updates to the release instead of installing them

### Fixed

- Keep Undo, Redo and Discard from losing changes
- Stop rebases and confirmed actions when the branch changed since
- Restore only Ryft's own stash, staged changes included, after switching branches
- Stage and discard lines without changing line endings or encodings
- Keep existing folders when a clone fails
- Send stored GitHub tokens only to the servers an operation contacts
- Stop repositories from choosing how signatures are checked

### Removed

- Drop the new-tab button from the tab bar

## 0.1.6 - 2026-11-26

### New

- Add Ignore Whitespace, inline highlighting options and image diffs
- Follow renames in file history and blame uncommitted lines
- Compare two commits
- Reword, squash, fixup or drop a commit from its menu
- Drag a branch onto another to merge or rebase it
- Add to .gitignore, Open in Terminal and external diff and merge tools
- Review pull requests with line comments
- Open repositories in tabs
- Switch branches by double-clicking them in the graph
- Pin the default branch at the top of the sidebar

### Changed

- Let repository tabs fill the bar and switch on press

## 0.1.5 - 2026-11-24

### Changed

- Show the whole title-bar mark and drop its hover background
- Redraw the Windows icon without the glass rim

### Fixed

- Make the title-bar buttons clickable on Windows

## 0.1.4 - 2026-11-22

### New

- Open the Clone dialog's repository list at once and add Refresh

## 0.1.3 - 2026-11-22

### New

- Return to the welcome screen from the title-bar mark and add a Settings button

### Fixed

- Stop git, gh and ssh from flashing console windows on Windows

## 0.1.2 - 2026-11-17

### Fixed

- Renew expiring GitHub tokens instead of losing the sign-in after eight hours

## 0.1.1 - 2026-11-17

### New

- Add a conflict editor
- Add undo and redo for Git operations
- Notarize macOS releases and publish to Homebrew and WinGet
- Add submodule, worktree and Git LFS support

### Changed

- Serve releases and updates from the Ryft website
- Require a Ryft account to use the app
