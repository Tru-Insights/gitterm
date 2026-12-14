# GitTerm agent on macOS

The Live GPUI app offers **Install the GitTerm agent** when the local service is
missing. Workspace settings shows its version, health, local address and hosted
chat count. Preview and isolated Live instances never maintain the real service.

To install from a packaged app in Terminal:

```sh
'/Applications/GitTerm GPUI.app/Contents/MacOS/gitterm-v6-agent' install
```

The installer first asks any verified Iced GitTerm V6 process to quit normally.
If it reports a blocking PID, finish quitting Iced and retry `install`.
Installing the macOS desktop bundle retires the old desktop launch paths.
See [desktop installation](../gpui/README.md#versioned-package-install-and-rollback).

Installation uses `HOME`, requires no sudo, and writes to these paths:

- `~/.local/bin/gitterm-v6-agent` (the previous binary is `.prev`)
- `~/Library/LaunchAgents/com.cree8.gitterm.v6.agent.plist`
- `~/.config/gitterm-v6-agent/config.json` and a private `token` (0600)

The LaunchAgent runs `serve` directly, at login and after process exit. Logs go
to `agent.stdout.log` and `agent.stderr.log` in the agent config directory.
New installs listen on `127.0.0.1:8797` with `phone_addr: "off"`; the app still
serves phones. Reinstall retains the token, unknown config fields and persisted
chat/delivery registries. Existing launch arguments for address, name and phone
address migrate to config, overriding older config values. Unsupported dynamic
arguments, shell-exported agent settings and custom agent storage directories fail
before replacing the installation. For those existing setups, move the effective
settings into config.json and relocate the full agent state (including token,
chats, deliveries and paired phones) to the default agent directory. Remove the
corresponding exports/storage override from the old plist before rerunning install.

`serve` resolves address/name/phone settings in CLI, environment, config, default
order. The remote token uses CLI, `GITTERM_V6_AGENT_TOKEN`, then the token file.
`GITTERM_V6_AGENT_PHONE_ADDR` accepts an address or `off`.

Packaged agents report `package_version+source_epoch.git_revision` through both
`--version` and the existing handshake (wire protocol remains 1). The app checks
health by listing all hosted Claude chats. It automatically updates an older
healthy agent only after two idle observations immediately before installation;
awaiting input counts as busy. A busy agent offers an explicit restart action.
After an attempted install, retry requires that action. Failed health checks
never authorize an automatic restart. Persisted chats resume lazily on attach
or send after the service restarts.

The installer tests inject a temporary home and a fake launchctl. The existing
`registry_reloads_lazily_preserves_tools_is_not_reaped_and_stop_removes` test
checks restoration and resume after creating a new agent registry/host.
