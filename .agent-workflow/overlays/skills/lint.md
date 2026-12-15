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
