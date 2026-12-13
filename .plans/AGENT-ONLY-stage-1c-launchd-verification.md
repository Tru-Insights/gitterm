# TRU-150 · Stage 1(c) ACP verification under launchd

The stage 1(c) cutover is blocked. Antigravity passed the installed-service check. OpenCode loaded the saved session but could not pass the recorded replay check in a relocated checkout. Its original checkout is missing.

Each provider ran under a throwaway job in the per-user Aqua launchd domain with the shipped `PATH` and the real `HOME`. The probes used isolated GitTerm configuration and copied provider records. The OpenCode copy used isolated XDG directories and excluded credentials. No credentials or interactive shell environment were injected. Both jobs were unloaded and their plists deleted. The installed GitTerm agent and its service ports were untouched.

## Antigravity 1.5.29

`session/load` reopened the recorded ID in its original Git checkout. The provider log reported successful native keyring access and the probe received no interactive login request. One short follow-up completed on that ID. A second process reloaded the same ID and preserved all seven ordered history frames, including the recorded tool-call frame. It appended the follow-up and its reply, bringing the total to nine history frames.

## OpenCode 2.0.32

The native database contained the session used for `tests/fixtures/acp/opencode_load_replay.jsonl`. Its original checkout was missing, so the probe relocated a copy of the saved session to a temporary checkout. `session/load` kept the recorded ID and returned six history frames. The messages and tool result text matched the capture. The tool-start frame differed in `locations` and `rawInput`, and the completion frame differed in `locations`, even after mapping the recorded checkout path to the capture's redacted path. The probe stopped before sending a prompt. These differences were observed in the relocated fixture, so they do not establish how OpenCode would replay from the original checkout.

Repeat the OpenCode gate with a recorded session whose original checkout is available. Verify ordered replay, then send one harmless follow-up and reload the same session ID. Stage 1(c) implementation remains held until that check passes.
