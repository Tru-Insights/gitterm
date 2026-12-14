# TRU-150 · Stage 1(d) LaunchAgent verification

The required pre-cutover check passed on macOS with Codex CLI 0.177.3.

| Check | Result |
| --- | --- |
| Plain shell | Both stdin and stdout were a PTY. The shell reported the installer’s exact HOME and PATH. |
| Fresh Codex | A read-only prompt in a scratch git checkout completed one turn and returned `ok`. One rollout identified that checkout and contained the prompt followed by the reply. |
| Codex resume | `codex resume` reopened the same provider ID and checkout. The original rollout remained a byte-for-byte prefix. The same rollout contained a second completed turn, with the follow-up prompt and reply appended in order. No replacement rollout appeared. |

The one-shot Aqua LaunchAgent used a unique label and the installer’s
HOME and PATH. Both Codex launches used a PTY, native sign-in and
`--no-daemon`. The probe supplied no credentials and acknowledged
opening the explicitly untrusted scratch checkout without saving trust.
The probe used isolated GitTerm config directories and bound no GitTerm
ports. The installed GitTerm agent and its configuration were untouched.
The throwaway job was unloaded and its plist, scratch checkout and probe
output were removed.
