# GitTerm V6 Architecture

This file described the Iced desktop: a single-crate Elm-style app built on
`src/main.rs`, `iced_term`, `wry` and `muda`. That desktop was deleted in
stage 2(c) of TRU-150. Its source, and this document as it was, are at the
`v6-iced-final` tag (see [BUILD.md](BUILD.md)).

For the current layout see:

- `AGENTS.md`, "Architecture": the root agent package, `crates/gitterm-core`,
  `crates/gitterm-browser` and `gpui/`.
- [`gpui/README.md`](gpui/README.md): the macOS desktop.
- [`docs/AGENT_INSTALL.md`](docs/AGENT_INSTALL.md): the agent service.
