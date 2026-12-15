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
  stage 2(c); its last source is the `v6-iced-final` tag (see `BUILD.md`).
