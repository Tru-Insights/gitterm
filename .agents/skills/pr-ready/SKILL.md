---
name: pr-ready
description: "Check that the current branch is ready for review against v6."
---
<!-- agent-kit:managed v0.2.2 sha256:356d3a3293a3bf817165821402a5b6479c52a1d5e947d7332779bb2d93c2927d -->
# PR ready

Run before opening a pull request for review or marking one ready.

1. Read `AGENTS.md` for rules this repo adds.
2. Review the whole change against the base:

```sh
git fetch origin v6
git log --oneline origin/v6..HEAD
git diff origin/v6...HEAD
```

3. Run every check and record each exit code:

```sh
cargo fmt -- --check
cargo clippy -- -D warnings
cargo test
cargo build
```

4. Block the PR on any of:
   - a failing or skipped check;
   - changed behaviour without a test that would catch it breaking;
   - changes outside the stated scope, or unexplained dependency, lockfile or
     generated-file changes;
   - swallowed errors, silent fallbacks for required values, or secrets in the
     diff;
   - a commit without an issue key matching `TRU-[0-9]+`;
   - a base branch other than `v6` without a stated reason.
5. Report **Ready** or **Blocked**, with each blocker as `file:line` and why.

## Repo notes

### gitterm-v2 PR-Readiness Notes

#### Pre-flight: GitHub push access

Before pushing, check `gh auth status` and use a GitHub account that has push
access to the repository's organization.

See `BUILD.md` for the full build context.

#### Full Verification Set

The skill's checks above are format, lint, test and build. The actual
command set CI runs (mirror locally for parity):

```bash
cargo fmt -- --check
cargo clippy -- -D warnings
cargo clippy --features excalidraw -- -D warnings
cargo test
cargo test --features excalidraw
cargo build --release
```

The pre-commit hook (`.githooks/pre-commit`) runs Clippy, formatting, and
`cargo test`; see the hook for the exact commands. CI is still the authoritative
gate.

#### Linear workspace

Issues go to the `TRU` team in the `truinsights` Linear workspace. Pass the
workspace explicitly when using the Linear CLI:

```bash
linear --workspace truinsights issue create --team TRU \
  --title "..." --description-file <path> \
  --assignee self --no-interactive
```

#### Branch + PR Conventions

Branches carry the issue key. The configured default base is `v6`. PRs default
to **draft**; flip to ready only after this skill reports **Ready**. Never
merge without the user's instruction.
