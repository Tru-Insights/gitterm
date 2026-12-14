---
name: build
description: "Build gitterm-v6 with its configured command and fix build failures."
---
<!-- agent-kit:managed v0.2.2 sha256:d251798a38b92e27e5ac59acbe5a7a07562e47954ba82f9e2582c59eab9c96ae -->
# Build

1. Run the build:

```sh
cargo build
```

2. On failure, keep the exact output (file, line, error). Read the failing code
   and its callers before changing anything.
3. Fix the cause with the smallest change. If the failure is the local toolchain
   or setup, report that instead of changing source.
4. Run the build again and report its exit code and what you fixed.

## Repo notes

### gitterm-v2 Build Pipeline

Full reference is `BUILD.md` at the repo root — Linux deps, cross-compilation,
GitHub Actions, etc. The configured `cargo build` is just the dev-loop default;
shipping has more flags and a bundle step.

#### Common Commands

| Need                  | Command                                           |
|-----------------------|---------------------------------------------------|
| Agent CLI | `scripts/cargo.sh run -- --help` |
| GPUI Preview | `scripts/cargo.sh run --manifest-path gpui/Cargo.toml -- --preview` |
| Root baseline build | `cargo build` |
| Ship macOS .app | `scripts/bundle.sh` |
| Install bundle | `scripts/install-gpui.sh 'gpui/target/GitTerm GPUI.app'` |
| Launch installed app | `open "$HOME/Applications/GitTerm GPUI.app"` |

#### Feature Flags

- `stt` — voice (whisper-rs + cpal). Enabled by default.
- `excalidraw` — diagram viewer surface. Optional. Off by default.

The macOS bundler builds GPUI with `stt` and includes the agent.

#### Before triggering GitHub Actions CI

All three workflows (`build.yml`, `ci.yml`, `windows-build.yml`) clone
`Tru-Insights/iced_term` master fresh on every run. If you've made local
commits to `../iced_term_fork` that gitterm depends on, push them first or
CI fails with `no method named X found` errors:

```bash
cd ../iced_term_fork
git log @{u}..HEAD --oneline   # must be empty before CI
git push origin master          # if it's not
```

#### Output Locations

- `cargo build` builds the root debug targets, including the agent and the retained Iced baseline.
- `scripts/bundle.sh` writes `GitTerm GPUI.app` to `gpui/target/` or `CARGO_TARGET_DIR`.
- Legacy Windows and Linux release builds select `--bin gitterm-v6` explicitly.
