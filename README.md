# GitTerm V6

A Git status viewer with an integrated terminal and coding agents. The macOS desktop ships as GitTerm GPUI with the GitTerm agent.

![GitTerm V6](assets/icon.png)

GitTerm V6 is an isolated development lane for the next browser-aware GitTerm
architecture. It uses its own configuration, application identity, local port
range, helper state, and Chrome profile so it can run alongside the V5 daily
driver without mutating V5 state. On first launch, the retained Iced desktop
can import V5 workspaces, remotes, profiles, tokens and whisper models into a
missing V6 configuration directory. See `src/config_import.rs` for the import
rules.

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

### Features Overview

#### HTTP Log Server (localhost:33030-34029, optional)
- View all terminal logs in your browser
- Perfect text selection and copy
- Live search
- Auto-updates every 5 seconds
- Disabled by default; toggle from the app menu/UI when needed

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

See [BUILD.md](BUILD.md) for detailed build instructions for Windows and Linux.

## Performance Notes

See [docs/PERFORMANCE_TUNING.md](docs/PERFORMANCE_TUNING.md) for:
- recent rendering/performance changes
- profiling guidance (`GITTERM_PERF=1`)
- all tuning knobs and recommended adjustment order

### Quick Cross-Platform Build (GitHub Actions)

1. Fork and push your `iced_term_fork` changes
2. Update `Cargo.toml` to use git dependency
3. Push to GitHub - CI builds for all platforms automatically

## Architecture

The macOS desktop uses GPUI. The GitTerm agent and desktop share Rust core
and browser crates. Windows and Linux still ship the legacy Iced desktop
and its `iced_term` terminal widget.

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
ignored. The log server uses ports 33030-34029, the browser MCP reserves
34030-35029, the task-control MCP uses 35030-36029, and the remote helper
defaults to `127.0.0.1:8797`.

## License

MIT

## Credits

- Based on [iced_term](https://github.com/Harzu/iced_term) by Harzu
- Built with ❤️ using Rust and Iced
