# G5 runtime coverage

The table describes runtime effect coverage for the local client. The enabled,
unavailable and restarted columns cover Live unless a cell names Preview or Safe
Mode. Outdated means a local agent below the app's required floor. Restarted
means after the monitored connection recovers. During the interruption, use
the unavailable column. The desktop never falls back to a local implementation
in a passing trace. The release runner by itself records the selected scenario's
window, not the agent version.

A trace cell names the entry point the test actually calls. Headless tests
drive shell methods or startup and shutdown functions through GPUI's test
platform. They do not post events or exercise macOS LaunchServices. The
release-proof cells require the installed app and an operator. An inaccessible
state stays unproven in the release evidence.

| Scenario | enabled | unavailable | outdated | restarted |
| --- | --- | --- | --- | --- |
| startup | `stage4_trace_client_writes` (startup handler functions and shell mount) | `stage6_cold_live_has_no_agent_effects` (startup handler functions) | `stage4_trace_client_writes` (startup refuses with fixture Stage 4 services disabled) | same as startup/enabled (a fresh launch after recovery runs the same startup functions) |
| open workspace | `inactive_workspace_no_repo_stream` (workspace owner dispatch, subscription switch) | release proof (stale workspace switching) | same as startup/outdated (Live stops before workspace dispatch) | `repo_agent_down_keeps_stale_data_and_recovers` (workspace owner and repository subscriptions resume) |
| new chat | `client_process_and_file_audit` (New Claude Chat shell method and mounted chat) | `stage7_agent_down_trace` (New Claude Chat shell method after agent stop) | same as startup/outdated (Live stops before chat methods) | same as new chat/enabled (after recovery the same local Live chat method opens a composer) |
| terminal | `client_process_and_file_audit` (New Terminal shell method and tab) | `stage7_agent_down_trace` (New Terminal shell method after agent stop) | same as startup/outdated (Live stops before terminal methods) | same as terminal/enabled (the restored owner uses the same terminal shell method) |
| Find | `client_process_and_file_audit` (Find sidebar shell method) | `stage7_agent_down_trace` (Find sidebar shell method after agent stop) | same as startup/outdated (Live stops before Find mounts) | same as Find/enabled (the recovered owner supplies the same Find sidebar) |
| file and artifact | `client_process_and_file_audit` (file viewer shell method and agent artifact receipt) | `viewer_reads_through_agent` (Preview file viewer shell method with workspace reads denied in the client, plus the artifact action in `client_process_and_file_audit` after stop) | same as startup/outdated (Live stops before mounting the viewer) | `viewer_reads_through_agent` (Preview file viewer shell method after real fixture restart, with workspace reads denied in the client) |
| Open in browser | `client_process_and_file_audit` (viewer shell method to agent artifact receipt and GPUI test platform) | `client_process_and_file_audit` (viewer shell method with stopped content actions) | same as startup/outdated (Live stops before browser methods) | same as Open in browser/enabled (recovered content actions use the same artifact request and platform open) |
| Open in editor | `client_process_and_file_audit` (editor shell method with agent-side editor receipt) | `client_process_and_file_audit` (editor shell method with stopped action gate) | same as startup/outdated (Live stops before editor methods) | same as Open in editor/enabled (the recovered owner uses the same editor request) |
| attach image | `client_process_and_file_audit` (composer's image connection and upload with decoded fixture raster) | `client_process_and_file_audit` (composer's image connection refuses with the stopped action gate) | same as startup/outdated (Live stops before providing a composer) | same as attach image/enabled (recovery permits the same image connection and upload) |
| Preview | release proof (installed app's supervised Preview route) | `preview_tasks_without_agent_is_read_only` (headless Preview shell, explicit Tasks shell method and traced spawn refusal) | release proof (real agent missing the Preview capability) | release proof (supervised Preview reopens after restart) |
| Safe Mode | release proof (accept the installed app recovery prompt) | `safe_mode_mount_without_agent_is_read_only` (shell mount with Safe Mode set and clean shutdown) | release proof (installed recovery prompt with outdated agent) | release proof (installed recovery prompt across agent restart) |
| Start agent | release proof (real activation requires a stopped job that can start) | release proof (Start button and attributable launchctl vector) | release proof (observe the real outdated-agent state) | release proof (observe the restarted job and available actions) |
| quit | `stage4_trace_client_writes` (app shutdown function and outbox assertions) | `stage4_trace_client_writes` (offline shutdown with pending presentation) | same as startup/outdated (the app refuses Live before mounting a shell) | `stage4_trace_client_writes` (app shutdown after recovery and presentation receipt) |
