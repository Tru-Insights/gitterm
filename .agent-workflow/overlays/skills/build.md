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
