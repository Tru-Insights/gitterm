---
name: build
description: "Build gitterm-v6 with its configured command and fix build failures."
---
<!-- agent-kit:managed v0.2.2 sha256:7280bc9c63f9f8ba2085011775ad24f2d115cb9d3b0b265f9b69afcd88bac06a -->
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
| Root build (agent + lib) | `cargo build` |
| Ship macOS .app | `scripts/bundle.sh` |
| Install bundle | `scripts/install-gpui.sh 'gpui/target/GitTerm GPUI.app'` |
| Launch installed app | `open "$HOME/Applications/GitTerm GPUI.app"` |

#### Feature Flags

- `stt` — voice (whisper-rs + cpal). Enabled by default.
- `excalidraw` — diagram viewer surface. Optional. Off by default.

The macOS bundler builds GPUI with `stt` and includes the agent.

#### Output Locations

- `cargo build` builds the root debug targets: the agent and the `gitterm` library.
- `scripts/bundle.sh` writes `GitTerm GPUI.app` to `gpui/target/` or `CARGO_TARGET_DIR`.
- There is no Windows or Linux desktop build. The Iced desktop was deleted in
  stage 2(c); its last source is the `iced-final-v6` tag (see `BUILD.md`).
