---
name: test
description: "Run the gitterm-v6 test suite and fix or report failures."
---
<!-- agent-kit:managed v0.2.2 sha256:8923289a3276ae4e6cdab53f396f91cbb0527e12eef4b4b90e1f7337d61bbb2a -->
# Test

1. Run the tests:

```sh
cargo test
```

2. For each failure, decide from the code whether the test or the code is wrong.
   Do not weaken or delete a test to make it pass.
3. Fix, re-run, and report the exit code with a pass/fail summary.

## Repo notes

### gitterm-v2 Test Notes

#### Feature Coverage

`cargo test` covers the default feature set. `cargo test --features excalidraw`
also covers the optional diagram-viewer feature. CI runs both — run both
locally for parity:

```bash
cargo test
cargo test --features excalidraw
```

#### Test Coverage

- **`gitterm-core` `plans::tests::*`** cover path-traversal safety on
  `/plans/raw`. Don't regress these without scrutiny — they protect against
  directory escapes and non-`.md` requests.
- **`tests/no_iced_runtime.rs`** keeps the Iced runtime deleted (no extra
  root binary, no `src/main.rs`, no Iced dependency, no `--bin gitterm-v6`
  build or `iced_term_fork` clone in workflows, scripts or hooks).

#### Setup Requirements

No external services required. Tests use `tempfile` for filesystem fixtures
and don't touch the network. The GPUI tests (`gpui/`) need the root debug agent:
build it with `scripts/cargo.sh build --bin gitterm-v6-agent` and set
`GITTERM_V6_FIXTURE_AGENT` to it, as `ci.yml` does.

#### Test Layout

Tests primarily live inline in source modules under `#[cfg(test)]`. The
`tests/` directory holds fixtures and page-check scripts, alongside an
integration test.
