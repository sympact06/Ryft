# Working on Ryft

Follow [CONTRIBUTING.md](CONTRIBUTING.md): its setup, checks, code style and tests apply to agents too.

## Commits

Commit subjects become the lines of What's New and the release notes (`script/changelog.sh` builds `CHANGELOG.md` from them), so the rules in [Commits](CONTRIBUTING.md#commits) are strict:

- One user-visible change per commit, with a subject that tells a Ryft user what changed, in the interface's words. Internal work goes in separate commits.
- Add a `Changelog:` trailer (`new`, `changed`, `fixed`, `removed` or `skip`) as the last paragraph whenever the subject's first word would put it in the wrong section. Fixes nearly always need `Changelog: fixed`; work users can't notice needs `Changelog: skip`.
- Run `script/changelog.sh preview` before pushing and fix any line that reads badly, by amending unpushed commits.
- Leave `CHANGELOG.md` alone outside a `Release x.y.z` commit, except to correct a released section.

## Checks

Unset `GIT_AUTHOR_*` and `GIT_COMMITTER_*` before running tests; some make commits and expect their own identity.
