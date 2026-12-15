---
name: lint
description: "Run the gitterm-v6 lint and format checks and fix what they report."
---
<!-- agent-kit:managed v0.2.2 sha256:930c42f5273f046b62ea6d7956492d45766e0d7c4aaa20f160faffbf7591dfdb -->
# Lint

1. Run:

```sh
cargo fmt -- --check
cargo clippy -- -D warnings
```

2. Fix each finding in the code. Do not silence a rule unless the code
   explains why the rule does not apply there.
3. Re-run and report the exit codes.

## Repo notes

### gitterm-v2 Lint Notes

#### CI Command Set

CI runs `cargo clippy -- -D warnings` twice — once with default features and
once with `--features excalidraw`. Run both locally to mirror:

```bash
cargo clippy -- -D warnings
cargo clippy --features excalidraw -- -D warnings
```

CI does not pass `--all-targets`. `cargo clippy --all-targets -- -D warnings`
is clean too (stage 2(c)); run it before a PR, since only it lints tests and
examples.
