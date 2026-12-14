# TRU-150 · Stage 1(c) ACP verification under launchd

Both providers passed the launchd gate. The fresh OpenCode verification below resolves the earlier hold based on a relocated fixture.

Each provider ran under a throwaway job in the per-user Aqua launchd domain with the shipped `PATH` and the real `HOME`. The probes used isolated GitTerm configuration and copied provider records. The OpenCode copy used isolated XDG directories and excluded credentials. No credentials or interactive shell environment were injected. Both jobs were unloaded and their plists deleted. The installed GitTerm agent and its service ports were untouched.

## Antigravity 1.5.29

`session/load` reopened the recorded ID in its original Git checkout. The provider log reported successful native keyring access and the probe received no interactive login request. One short follow-up completed on that ID. A second process reloaded the same ID and preserved all seven ordered history frames, including the recorded tool-call frame. It appended the follow-up and its reply, bringing the total to nine history frames.

## OpenCode 2.0.32

The native database contained the session used for `tests/fixtures/acp/opencode_load_replay.jsonl`. Its original checkout was missing, so the probe relocated a copy of the saved session to a temporary checkout. `session/load` kept the recorded ID and returned six history frames. The messages and tool result text matched the capture. The tool-start frame differed in `locations` and `rawInput`, and the completion frame differed in `locations`, even after mapping the recorded checkout path to the capture's redacted path. The probe stopped before sending a prompt. These differences were observed in the relocated fixture, so they do not establish how OpenCode would replay from the original checkout.

### Fresh session in the original checkout

A throwaway Aqua LaunchAgent ran OpenCode 2.0.32 from the installed binary with the shipped `PATH` and real `HOME`. GitTerm and the provider's XDG directories were isolated. The probe used the provider's default free model and received no login request. It created one session in a scratch Git checkout and received `ok` with `end_turn`.

Two independent `session/load` calls in that checkout returned the original ID on every history update and three identical ordered frames after removing transport envelopes and timestamps. Replay included the saved user prompt and a reasoning frame. The live answer frame matched its replayed frame exactly. A follow-up on the loaded ID returned `ok` with `end_turn`. A final load preserved all three earlier frames and appended the follow-up's three history frames to the same session.

The probe job was unloaded and its plist, checkout and isolated state were deleted. The installed agent and its service ports were untouched.
