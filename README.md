# GitTerm V6

A Git status viewer with an integrated terminal and coding agents. The macOS desktop ships as GitTerm GPUI with the GitTerm agent.

![GitTerm V6](assets/icon.png)

GitTerm V6 is an isolated development lane for the next browser-aware GitTerm
architecture. It uses its own configuration, application identity, local port
range, helper state, and Chrome profile so it can run alongside the V5 daily
driver without mutating V5 state.

## Features

- 🖥️ **Integrated Terminal** - Full-featured terminal emulator with scrollback
- 📊 **Git Integration** - Real-time git status, diffs, and file navigation
- 🌐 **HTTP Log Viewer** - Browse terminal output in your browser with perfect text selection
- 📁 **File Viewer** - View files with syntax highlighting, copy, and browser export
- 🎨 **Native UI** - macOS menu bar integration, theme toggle
- ⌨️ **Keyboard Shortcuts** - Vim-style navigation, Cmd+K to clear terminal
- 🔍 **Search** - Search through terminal scrollback (Cmd+F)

## Quick Start

### macOS

Download the GitTerm GPUI app zip from the latest release, or build and install
it from source.

```bash
scripts/bundle.sh
scripts/install-gpui.sh 'gpui/target/GitTerm GPUI.app'
open "$HOME/Applications/GitTerm GPUI.app"
```

For an upgrade from GitTerm V6, run `scripts/install-gpui.sh` with the
unpacked release bundle. See the [macOS installer guide](gpui/README.md#versioned-package-install-and-rollback)
for retirement and rollback details.

The installer reports the agent update separately after committing the app.
Use `--restart-agent` to approve interrupting active work. Use
`--retry-failed-package` to retry a package that already failed, or
`--rollback-agent` to ask the update guard to restore the previous compatible
agent. A failed update or automatic rollback exits nonzero after the app
installs. If an older agent still has active work, the installer lists that
work and exits with status 3. Rerun once the work finishes, or rerun with
`--restart-agent` to end it and apply the update immediately.

Before release, run `scripts/test-agent-update-launchd.sh` on macOS to
verify that launchd restores the agent after an interrupted update.

Roll out a release on the laptop first. Install the same package on the Mac
mini only after the laptop reports `done <version>` for that package or
shows the completed update in Settings. Stop the rollout if the laptop
reports a failed or rolled-back update. See the [Mac mini deployment steps](docs/AGENT_INSTALL.md#mac-mini-deployment).

### Features Overview

#### Terminal Logs (optional)
- Mirroring is off by default. Enable it and choose **Open terminal logs** to view main terminal output in your browser.
- The agent renders current output on request, with Copy All, Search and Refresh.
- The link is local to this Mac and changes whenever the agent restarts.

#### File Viewer
- Click any file to preview
- "Copy All" button for instant clipboard copy
- "Open in Browser" for viewing with line numbers

#### Keyboard Shortcuts
- `Cmd+K` - Clear terminal
- `Cmd+F` - Search terminal output
- `Cmd+G` / `Cmd+Shift+G` - Next/previous search match
- `Cmd+1-9` - Switch tabs
- `Ctrl+1-9` - Switch workspaces
- `Cmd++/-` - Increase/decrease terminal font
- `Cmd+Shift++/-` - Increase/decrease UI font
- `Option+Shift+1-9` - Launch agent preset by index
- `Option+Shift+T` - Open folder picker
- `j/k` - Navigate files (when viewing diff)

## Recommended Shell Setup

GitTerm's integrated terminal works with your existing shell configuration. For the best experience, we recommend:

### Starship Prompt

[Starship](https://starship.rs) is a fast, customizable prompt that shows git branch, package versions, language runtimes, cloud context, and more.

```bash
# macOS
brew install starship

# Linux
curl -sS https://starship.rs/install.sh | sh

# Windows
winget install starship
```

Add to your shell config:

```bash
# ~/.zshrc or ~/.bashrc
eval "$(starship init zsh)"    # zsh
eval "$(starship init bash)"   # bash
```

```powershell
# PowerShell profile (~\Documents\PowerShell\Microsoft.PowerShell_profile.ps1)
Invoke-Expression (&starship init powershell)
```

### Native Codex chat

In a local workspace, choose **+ Session → New Codex chat**. The GitTerm
agent runs `codex-acp` on the host Mac. Install the adapter on the agent's
PATH and sign in to Codex with your ChatGPT account. Tested with
`@agentclientprotocol/codex-acp` 2.18.0.

```sh
npm install -g @agentclientprotocol/codex-acp
codex login
```

Chats start in read-only mode and use the adapter's default model. Use the
chat controls to change permissions, model or reasoning effort. To continue
a saved local Codex conversation, select **Resume as Chat**. Open chats
are also available from a paired phone. **+ Session → CLI → Codex** still
opens a terminal.

### Agent Presets

GitTerm V6 ships with configurable AI coding agent presets. Option+click the `+` tab button to pick from your configured agents, or click `+` to launch the default. Presets are stored in `~/.config/gitterm-v6/config.json`:

```json
{
  "agent_presets": [
    { "name": "Claude Code", "command": "claude", "resume_command": "claude --resume", "icon": "❯", "color": "peach" },
    { "name": "Codex", "command": "codex", "resume_command": "codex resume", "icon": "≡", "color": "green" },
    { "name": "Antigravity", "command": "agy", "resume_command": "agy --continue", "icon": "✧", "color": "blue" }
  ]
}
```

Available colors: `lavender`, `blue`, `green`, `peach`, `pink`, `yellow`, `red`, `teal`

## Building for Other Platforms

GitTerm GPUI is macOS only. The agent builds on Windows; there is no Windows or
Linux desktop. See [BUILD.md](BUILD.md), which also explains how to build the
legacy Iced desktop from the `iced-final-v6` tag.

## Performance Notes

See the "Performance (R4 review trigger)" rules in `AGENTS.md`.

## Architecture

The macOS desktop uses GPUI (`gpui/`). The GitTerm agent (the root package)
and the desktop share the Rust core and browser crates (`crates/`). The Iced
desktop was deleted in stage 2(c) of TRU-150.

## Development

```bash
# Run the agent CLI
scripts/cargo.sh run -- --help

# Run the macOS desktop in Preview
scripts/cargo.sh run --manifest-path gpui/Cargo.toml -- --preview

# Create the macOS app bundle
scripts/bundle.sh
```

V6 defaults to `~/.config/gitterm-v6`. Tests or temporary development
instances can override that with an absolute `GITTERM_V6_CONFIG_DIR`; V5's
`GITTERM_V5_CONFIG_DIR`, V4's `GITTERM_V4_CONFIG_DIR` and earlier `GITTERM_CONFIG_DIR` are intentionally
ignored. The agent's log server uses an OS-assigned localhost port, the browser MCP
reserves 34030-35029, the task-control MCP uses 35030-36029, and the remote helper
defaults to `127.0.0.1:8797`.

## License

MIT

## Credits

- Earlier versions were built on [Iced](https://github.com/iced-rs/iced) and
  [iced_term](https://github.com/Harzu/iced_term) by Harzu
- Built with ❤️ using Rust
