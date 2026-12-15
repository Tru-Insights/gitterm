# Building GitTerm

The GPUI app (`gpui/`) and the root workspace need **rustup stable, Rust 1.99
or newer** (GPUI declares it in its `rust-version`). `rust-toolchain.toml`
selects stable for rustup proxies. If Homebrew's Cargo comes first on PATH,
invoke `scripts/cargo.sh` instead of plain `cargo`; it calls rustup by absolute
path and does not install or update a toolchain. Bundle scripts and macOS CI
use this selection too.

The root workspace contains the GitTerm agent (`gitterm-v6-agent`) and the
shared crates. The macOS GPUI desktop has a separate workspace and lockfile
under `gpui/`. See [`gpui/README.md`](gpui/README.md).

## First-Time Setup

After cloning, activate the local git hooks once so commits run the same
gates CI does (`cargo clippy -- -D warnings && cargo fmt --check && cargo test`)
and reject commit messages without a `TRU-NN` Linear key:

```bash
git config core.hooksPath .githooks
```

This is a per-clone setting; you don't need to commit it.

## macOS (Local Build)

### Development Build

```bash
scripts/cargo.sh run --manifest-path gpui/Cargo.toml -- --preview
scripts/cargo.sh run -- --help  # agent CLI
```

### Release Build and Installation

```bash
scripts/bundle.sh
scripts/install-gpui.sh 'gpui/target/GitTerm GPUI.app'
open "$HOME/Applications/GitTerm GPUI.app"
```

The app includes the agent. If `CARGO_TARGET_DIR` is set, the bundler
writes the app there instead. See [agent installation](docs/AGENT_INSTALL.md)
for the local service.

Feature flags:
- `stt` — voice (whisper-rs + cpal). On by default.
- `excalidraw` — diagram viewer surface. Optional.

## Windows and Linux

There is no Windows or Linux desktop. GPUI builds only on macOS, and the
legacy Iced desktop that shipped there was deleted in stage 2(c) of TRU-150
(owner decision D1 = A). `windows-build.yml` builds the agent on Windows as a
compile check and uploads nothing.

## The legacy Iced desktop (`iced-final-v6`)

The last commit with the Iced desktop is tagged `iced-final-v6`. The name
must not start with `v`: `build.yml` runs on `v*` tags and would publish a
release from that old commit.

- gitterm commit: `b6cb87751c51ef444ed192d05330e300be90806d`
- `iced_term` fork it builds against: `Tru-Insights/iced_term` at
  `261234b14952d9607ae9298db2e33f11733e9248` (the fork's `master` when the tag
  was made; its workflows cloned `master` fresh, so pin it by hand)

To build it, check out both at those commits side by side and build the Iced
binary with the toolchain of that time:

```bash
git clone https://github.com/Tru-Insights/gitterm.git
git clone https://github.com/Tru-Insights/iced_term.git iced_term_fork
git -C iced_term_fork checkout 261234b14952d9607ae9298db2e33f11733e9248
cd gitterm
git checkout iced-final-v6
cargo build --release --bin gitterm-v6
```

Linux needs the system packages that tag's `BUILD.md` lists.

## GitHub Actions

- `ci.yml` (push to `master`, `main`, `v3`–`v6`; manual dispatch): format,
  Clippy and tests with and without `excalidraw`, the GPUI checks, the GPUI
  bundle and the GPUI tests against the root debug agent.
- `windows-build.yml` (push to `v6`; manual dispatch): the agent on Windows.
- `build.yml` (tag push `v*`; manual dispatch): the arm64 macOS GitTerm GPUI
  app zip with the bundled agent. A tag push also creates a Release with it.

### Creating a Release

1. Tag your commit:
   ```bash
   git tag v1.0.0
   git push origin v1.0.0
   ```

2. GitHub Actions builds the macOS app, creates a GitHub Release and attaches
   the zip.

## Notes

- The HTTP log server uses the V6-only `localhost:33030-34029` range
- The browser MCP uses the adjacent V6-only `localhost:34030-35029` range
- The task-control MCP uses the V6-only `localhost:35030-36029` range
- `gitterm-v6-agent` defaults to the V6-only `127.0.0.1:8797` endpoint
