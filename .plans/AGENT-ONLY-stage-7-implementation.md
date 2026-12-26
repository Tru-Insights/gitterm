# TRU-150 · Stage 7 implementation: repo, Find, remote mirrors and notifications

**Implementation plan, revision 2 (plan only).**

Revision 2 follows the plan review (PROCEED WITH CHANGES). It changes
attention to one notifier per viewer (front, mute and launch grace per
client), keeps a client's attention streams for its lifetime, replays only on
a resumed stream, specifies the notification center, binds the bench method,
adds bars for Find open, remote keystrokes and the title tracker, changes the
idle CPU check, completes the principal table, picks the ranking key's
storage and relabels the decisions.

The source of record is Stage 7 of the agent-only master plan
(`AGENT-ONLY-master-plan.md` at `dcf7b315`), with its Principal model, Store
handoff and Done checklist. This plan also builds on:

- the Stage 3 plan in this tree (`.plans/AGENT-ONLY-stage-3-implementation.md`):
  catalog UIDs, admitted checkouts, the catalog `Watch` stream and its
  principals;
- the Stage 4 plan (`ff08f78a`): `HostSettings`, device identity, the
  connection relay with its stream cap and `relay_bench`, and the
  interest-driven `Work` jobs;
- the Stage 6 plan (`ea0c76ae`): `WatchPrs`, `ListChatFacts`, `GetPlanLimits`,
  subsystem readiness, pane delivery retired, and decisions O6 (the Usage
  page's Codex rollout read) and O9 (desktop notification decisions) handed to
  Stage 7;
- the owner decisions AGENT-ONLY, AGENT-OWNS-ALL, HOST-OWNS-WORKSPACES,
  HOST-OWNS-TABS, CATALOG-PRINCIPALS, MACS-EDIT-EACH-OTHER, OVERNIGHT 12-14
  and STAGE4-TELL-TRACEY in the owner's `docs/agent-only.md` record
  (outside this checkout).

This plan does not restate those documents.

**Slice 0 baseline.** Line references below are pinned to
`origin/v6` at `65b6bcc174d1588c9047dfedf93c3b9a5cd3ba90`. The remote
branch and the build's starting commit match. The Stage 3 catalog (#504),
Stage 5 durable attempts (#502) and 1(a–d) (#494, #498, #496, #499) are
on this base. Stage 4 device identity (#500), host settings and device
presentation (#509, through slice 2(c)) are also on v6. Connections, the
agent credential store and relay (Stage 4 slice 3), and the headless Work
jobs (Stage 4 slice 4) are still outstanding. The Connections and Work
definitions are in `proto/gitterm/agent/v6/agent.proto:1098-1105,1172-1176`.
The local-owner server registers settings, presentation and activation
(`A/local_owner_server.rs:235-256`).
Stage 6 is off base. Its branch at `4f43188b` has `ListChatFacts` and
`GetPlanLimits`. The subsystem readiness contract is pending on both branches.

**Implementation gate.** Slice 1's host-side Repo feeds can use the Stage 3
catalog admission already on v6. Slice 3 requires both the Stage 4
credential store for D5 and the Stage 6 readiness transport. Stage 6 §3.1
defines `SubsystemStatus` in `HandshakeResponse` and readiness updates in
`WatchTasksEvent.subsystems`. Both are absent on this base
(`proto/gitterm/agent/v6/agent.proto:62-80,776-783`). The required
`ranking_key_missing_visible` test covers that readiness row as well as
the typed Rank error. A typed error alone would leave the readiness part
of the reviewed contract out. The 12-17 coordinator boundary advances
slice 1 alone from the merge of v6 at `f601ddd5`. Slice 3 resumes after both
prerequisites land on v6, with its ranking contract intact.

Slices 2, 4, 5 and 6 remain cutovers with their own prerequisites. The repo
and Find cutovers remove desktop code that reads chat facts and PR state,
which Stage 6 moves. The Find cutover also requires the owner to enter the
ranking key on both Macs.

**Baseline calls.** F17 already uses the index path for running Claude
chats. Keep the fallback for newly running chats whose transcripts have
yet to reach the index, and keep the 30-row bound for other history.
The existing terminal mode parser is the ordinary-session hook for D9.
D8 has owner approval for slice 6.

**Gate-machine measurements pending.** This task is limited to the existing
worktree and isolated tests, with computer use and access to running apps,
agents and their state prohibited. Selection of the gate-machine checkout,
the bench launchd fixture, the §3.2 timings, Stage 4 relay throughput and
the §3.5 idle CPU baseline remain open. The relay throughput also needs the
Stage 4 relay implementation.

## 1. Inventory (done is measured against this list)

`S/` is `gpui/crates/shell/src/`, `R/` is `gpui/crates/review/src/`, `C/` is
`crates/gitterm-core/src/`, `A/` is `src/agentd/`. "Runs hidden" means it runs
while no view that shows its result is visible.

Each row's destination says where it goes. A row is done when the GPUI code is
deleted or re-pointed to the named service, with the slice's test, and the
slice's guard fails if it comes back.

### 1.1 Git status, worktrees, diffs and review (GPUI)

There are no git file watchers in GPUI. Status is polled on one clock and
triggered by events. GPUI has no stage, unstage, commit or restore call. Remote
workspaces already use the agent's `GitStatus` and `GitDiff`. The local path
runs git in the GPUI process.

| ID | Where | Today | Cadence and trigger | Runs hidden | Destination |
|---|---|---|---|---|---|
| G1 | `S/owner.rs:253-278` | The owner's 5 s maintenance clock dispatches `Intent::Maintenance{focused: git_visible}`, plus `Intent::Wake` after a gap over 300 s | every 5 s | yes | Deleted. The agent schedules (slice 1). The client sends visibility only |
| G2 | `S/workspace_status.rs:285-401` | Maintenance and context intents go to the **active** workspace only. Inactive workspaces keep cached `session_status` | per tick | active workspace, Git sidebar hidden or not | Demand: the active workspace's checkouts on each connected client (§2.2) |
| G3 | `C/status.rs:43-47,150-183,228-244` | Adaptive cadence: 5/10/15 s dirty, 5/10/15/30 s clean, 20 s not a repo. Floor 15 s when the Git view is not focused. `Input` drops a slowed interval to 5 s. `SchedulePoll` is dropped by the host (`S/owner.rs:1347-1357`) | per tick | yes | Same reducer, run by the agent per checkout (slice 1). Unchanged constants |
| G4 | `S/owner.rs:1359-1437` → `C/runtime.rs:259-270,345-355` → `C/git_status.rs:61-110,218` | `CollectStatus`: local `git status --porcelain=v2 --branch` and `rev-parse --show-toplevel`, git2 fallback. Remote goes to `GitStatus` | per due poll | yes | `Repo.WatchCheckout` (slice 2). One code path for local and remote; remote goes through the Stage 4 relay |
| G5 | `S/lib.rs:683-699`, `S/pane.rs:114-124`, `S/owner.rs:1303-1347,1695-1700`, `S/lib.rs:1414-1463` | Wake on window refocus, `Input` on terminal input, `EnterGit` on sidebar entry, immediate collect on tab, session, workspace or root change | events | yes (active workspace) | `Repo.SetDemand` advisory events (§2.2). The agent runs the same reducer intents |
| G6 | `S/owner.rs:1557-1667`, `S/review_reload.rs:1-60`, `R/repo.rs:105-185`, `C/git_diff.rs:177` | Review: one status job, then one git2 diff per changed file, in sequence. Loads when the review pane is shown, forced, or when the `SnapshotKey` changes | events | no | `Repo.Review` at a status revision (slice 2) |
| G7 | `R/repo.rs:20-110`, `C/review/collect.rs:63,153,181,231,263,547,686` | Aggregate review: status, ahead/behind, `for-each-ref`, then per-source diffs (branch, commit, range, turn). One-shot, no polling | on open | no | `Repo.AggregateReview` (slice 2) |
| G8 | `S/git_view.rs:126-205,247,917-1000`; `S/lib.rs:962-975` | Worktrees mode: `worktree list --porcelain -z`, `for-each-ref refs/heads`, then a full status per worktree. Reload after 15 s while shown (`:152`), on mode entry and after an action | 5 s tick, 15 s gate | no | `Repo.WatchCheckout` field `worktrees` (slice 2) |
| G9 | `S/task_panel.rs:3916-3974` → `S/git_view.rs:2385` | Tasks rail worktree counts: the same `collect()`, 15 s per root while the Tasks rail is shown | 5 s tick, 15 s gate | no | `Repo.WatchCheckout` field `worktrees` |
| G10 | `S/git_view.rs:1110-1133,1200,1209-1219,1272,1291-1310` → `C/task_worktree.rs:407,923,955,1064` | Worktree Open, Adopt and Remove (with `--force` on retry): ownership checks, then `git worktree remove` | user action | no | Adopt and Remove: `Repo.WorktreeAction` (slice 2), with today's validation and task-worktree protections moved unchanged. Open is a Stage 3 open (the catalog opens the worktree as a workspace or tab), not a `Repo` action |
| G11 | `S/git_view.rs:933-955` from `S/task_panel.rs:1159,1227` | Task create form: `rev-parse --git-dir` (synchronous, on the UI path) and `for-each-ref refs/heads` | form open | no | `Repo.ListBranches` (slice 2) |
| G12 | `S/task_host.rs:1262,2681` | `folder_label` runs a full `git status` to name each new pane folder | per new folder | yes | Repo name from the catalog's admitted checkout (Stage 3). No git |
| G13 | `S/data.rs:2006-2108,2207-2225,2330,2363` → `C/work/worktrees.rs:49`; `S/files_view.rs:544` | Worktree follow: `worktree list --porcelain` when a chat tool call yields candidate paths, then `ContextChanged` | per chat tool event | **yes** | Agent: the session's followed worktree is computed from the agent's own chat events and published as session metadata (slice 2) |
| G14 | `S/work_sidebar.rs:35-54,551-700` → `src/workspace_overview.rs:220`; `S/data.rs:1229,1320,1597-1672,2453` → `C/git_facts.rs:295,411` | Work overview: per owned branch `git status`, ahead/behind (`%(ahead-behind)`), `worktree list`; document scan. 10 s `GIT_TIMEOUT` each. `VISIBLE_POLL` 15 s, `VISIBLE_SLOW_POLL` 30 s, `HIDDEN_POLL` 60 s, `DOCUMENTS_POLL` 60 s (`C/work/state.rs:10-14`) | 5 s tick, gated | **yes, 60 s** | `Repo.WatchBranches` (slice 2), demand from shown Work sidebars only (behaviour change 3) |
| G15 | `C/remote/source.rs:146-227`; `S/remote_client.rs:98,361-373`; `S/remote_client/source.rs:30-70` | `WorkspaceSource` dispatch: local arm calls `collect_repo_status` and `collect_file_diff` directly; remote arm uses `block_on` over the RPC | per G4/G6 | as caller | Deleted. GPUI has one `Repo` client. `block_on` goes with it |

### 1.2 Find, chat index, history and overview

Index sources are Claude, Codex and Pi only (`C/chats.rs:79-86`); the walk is
`~/.claude/projects` (depth 1), `~/.codex/sessions` (depth 3) and
`~/.pi/agent/sessions` (depth 1) (`C/find.rs:924-1010`). On this machine that is
1,839 transcripts (3.6 GB Claude, 4.5 GB Codex). Matching is a substring match
over title, folder, branch, issue keys, repos and child titles
(`C/chats.rs:215-260`); there is no full-text search. The native watcher starts
only in the agent (`C/find_watch.rs:1-2`).

| ID | Where | Today | Cadence and trigger | Runs hidden | Destination |
|---|---|---|---|---|---|
| F1 | `C/find_index.rs:16-35,185-331,344-353` | `SharedLocalIndex`: `Mutex<State>` + `Condvar`, one owner per home in each process. The walk runs outside the lock; waiters share one queued pass | per `refresh()` | n/a | Kept, agent process only. Queries take the published `Arc` snapshot (§2.3) |
| F2 | `C/find.rs:1048-1193` | `try_refresh`: walk three roots, `stat` every transcript, parse changed files, one cwd/git proof per unique cwd (unresolved re-tried after 30 s), sort by mtime | every `refresh()` call | as caller | Agent only, driven by the watcher. A query never forces a walk |
| F3 | `C/find_watch.rs:14-16,76-127,134-183,688-710,847-965` | Native watcher (FSEvents and others), epoch coalescing, `INPUT_FLOOR` 5 s, `INPUT_SAFETY_INTERVAL` 60 s recovery walk, 5 s probe | events, 60 s safety | agent | Kept unchanged. Its invalidations also feed `Find.Watch` (slice 3) |
| F4 | `S/data.rs:1673-1687` | `read_local_chat_index`: `refresh()` then a **full `Vec` clone** of every entry. Used by Find, Work, PR discovery and titles | per caller | as caller | Deleted (slice 4) |
| F5 | `S/find_sidebar.rs:3328-3475,3534-3651` | Find `LoadIndex`: F4, optional repo-root clear, Live catch-up, `attach_facts` (a `read_dir` of facts plus one file per entry, `C/chat_facts.rs:1117-1160`), `tasks.load()` + `resolve_tree` | on Find or picker open, freshness 30 s local, 60 s remote (`C/find/state.rs:9-10,180-204`) | no | `Find.Query` and `Find.Watch` (slice 4) |
| F6 | `S/find_sidebar.rs:3548-3552`, `S/remote_shell.rs:609,621,1435-1485`, `S/remote_client.rs:231,718-720`, `C/remote/client.rs:715-731` | Remote Find: full `ListChats` per remote, filtered in GPUI | Find open, 60 s freshness | no | `Find.Query` on the owning host through the relay (slice 4) |
| F7 | `S/find_sidebar.rs:3652-3699` | Preview: local `load_preview_data`; remote `ChatPreview` and `ClaudeChatHistory` | on selection | no | `ChatPreview` and `ClaudeChatHistory` for both, including deferred agent-local resume history |
| F8 | `S/find_sidebar.rs:4016-4239`, `S/lib.rs:949-981` | Overview: remote `ListClaudeChats` every 10 s (60 s while in flight); local transcript gist read every 4.5 s per open session in 4 MiB chunks | 5 s tick | no (gated `:4126-4136`) | `Find.WatchOverview{session_uids, include_running}` for shown sessions and remote running-chat discovery. The agent shares transcript tails by path and sends the waiting ask |
| F9 | `S/find_sidebar.rs:616-775,898-960` | Relevance ranking: POST to `api.typesafe.ai` with `TYPESAFE_API_KEY` from GPUI's env, 15 s timeout, local entries only | on filter change, sidebar active | no | `Find.Rank` on the agent, key in Stage 4's credential store (decision D5) |
| F10 | `S/work_sidebar.rs:680-942` → `S/data.rs:926,1020,1106-1111` | Work load reads the whole index (`read_live_chat_index` or `read_iced_chat_index`) plus repo, PR, branch and task facts | sidebar open, stale, `IndexChanged` | no (except stale-summary paths) | `Find.Query{scope: workspace}` plus Stage 4 `Work.Watch` and Stage 6 `WatchPrs` |
| F11 | `S/workspace_config.rs:1218-1228`; `S/chat/background.rs:88-105,255-263,315-375`; `S/sessions.rs:1413,1675-1720,3800` | Strip titles: whole-index walk and clone on turn end (at most every 30 s) and on title-binding events | events | **yes** | Batched exact `Find.Query{ids}` for open local tabs at restore, title binding and turn end (30 s floor). A single `Find.Watch` can wait for an untitled tab’s publication after a turn |
| F12 | `S/sessions.rs:3538-3588` | After **Index older chats**: invalidate local Find and reload the visible Find or Work sidebar | after backfill | n/a | A `Find.Watch` reset from the agent after its backfill |
| F13 | Removed by `60b16726` (#498) | The dedicated agent phone host owns the phone index reads (F16–F17) | on request | n/a | Closed by 1(b) |
| F14 | `S/lib.rs:5892-5928` → `C/plan_limits.rs:507` | Usage page reads Codex rollouts in GPUI (Stage 6 O6) | on Usage open | no | `GetPlanLimits` serves the agent’s Codex reading. `GetUsageReport` scans usage on demand with agent-owned settings and cache |

Agent-side Find and chat reads that change:

| ID | Where | Today | Destination |
|---|---|---|---|
| F15 | `A/server.rs:1467-1474,2608-2619` | `ListChats`: a fresh `refresh()` walk per call, clone of the whole `Vec`, no limit, **no admission check** | Retired at the slice 4 cutover (§2.6) |
| F16 | `C/remote/phone/agent_host.rs:579-598,667-679`; `C/remote/phone/phone_http.rs:950-1056` | Phone listing: `refresh()` walk and clone per request, then the 30 newest Claude entries (`RECENT_CHATS`) | Snapshot query, no walk per request, same 30 rows (slice 3) |
| F17 | `C/remote/phone/phone_http.rs:1246-1261`; `C/remote/phone/agent_host.rs:600-622,681-716` | History: running Claude uses the published path map, then the runtime registry, then a project-directory lookup. Non-running history refreshes the index and checks the 30 recent Claude rows | Use snapshot history and keep the running-session fallback and the recent-row authority |
| F18 | `A/pr_watch.rs:17,101-142`; `C/work/pr_watch.rs:418-491,1233-1245` | The agent registers the watcher and runs the 60 s safety walk inside the PR loop | Kept (Stage 6 owns the PR loop). Find invalidations come from the same watcher |

### 1.3 Remote and mini mirrors

No poll here is gated on a remote view being visible. Gating is only
`live_chat_enabled`, safe mode and `workspace_save_pending`
(`S/remote_workspaces.rs:1064-1068`).

| ID | Where | Today | Cadence | Runs hidden | Destination |
|---|---|---|---|---|---|
| M1 | `S/lib.rs:1033`, `S/remote_workspaces.rs:877-892` | `start_mirror_poll` at shell construction: `poll_mirrors` then `mount_adopted_chats`, forever | 3 s | yes | Deleted (slice 5) |
| M2 | `S/remote_workspaces.rs:894-896,1058-1332`, `:40-107` | Per connected remote, one job per pass: catalog snapshot or `list_workspaces`, `workspace_tabs` in batches of 128, `chat_snapshot`, worker summaries (batch or per name) | 3 s, or at once after a change (`:1447`) | yes | Relayed host streams (§4). Older hosts: agent poller on demand |
| M3 | `S/remote_workspaces.rs:1332-1450` | Publication on the UI thread: busy chats, workers, catalogs, `ClosedChats`, `apply_desktop_ack`, `mount_saved_mirror_tabs`, prune and sync workers, `refresh_find` + `cx.notify()` on change | per poll | yes | Delta application per stream into the affected entities only (slice 5) |
| M4 | `S/remote_workspaces.rs:897-1056`; `S/remote_catalog.rs:35,206-264`; `S/remote_client.rs:38,527` | Catalog watch per remote on its own OS thread with a current-thread runtime, re-armed by the 3 s poll; fixed 3 s reconnect | stream, 3 s | yes | One relayed `Catalog.Watch` per host while a view needs it (slice 5). No OS thread |
| M5 | `S/remote_workspaces.rs:1452-1556,2196-2232` | One-shot poll of an activating mirror; adopt | on demand | no | Relayed `Catalog.Snapshot` and host `ListWorkerSummaries` |
| M6 | `S/remote_shell.rs:1120-1181,1474-1479` | Handshake per remote without a timer; re-called on a saved-facts refresh | events | yes | Connection health and capabilities from the local agent (`Hosts.Watch`, §2.5) |
| M7 | `S/task_host.rs:1079`, `S/task_host_mirror.rs:299-480` | Local task mirror loop: connect, `WatchTasks`, inner loop that drains channels with `try_recv` and sleeps `IngressPoll` 10–250 ms (`S/task_host.rs:144-174`); reconnect 1–30 s; 15 s ready deadline | 10–250 ms | yes | Event-driven `select!` over the streams. No polling sleep (slice 5) |
| M8 | `S/task_host_mirror.rs` | Former `receive` foreground wait and `resume_task_host` on `IngressPoll` | 10–250 ms | n/a | Mirror controls await the RPC reply. `resume_task_host` has been removed. |
| M9 | `S/task_host_mirror.rs:745-777` | `worker_snapshot` and `mirror_disconnected`: `LivePrs::accept_snapshot` + `cx.refresh_windows()` | per snapshot | yes | **Stage 6** (`WatchPrs`, no `refresh_windows`). Stage 7's guard checks it is gone |
| M10 | `S/task_host_mirror.rs:209-223,781-807,988` | Pane delivery publication and receipts | per tick | yes | **Stage 6** slice 6 (pane delivery retired) |

### 1.4 Attention and notifications

| ID | Where | Today | Cadence | Runs hidden | Destination |
|---|---|---|---|---|---|
| N1 | `S/notifications.rs:474-497`, started at `S/owner.rs:344-346` (Live only) | 200 ms tick calls `notification_scripts` and posts each script | 200 ms | yes | Deleted. The agent decides on each observation change (slice 6) |
| N2 | `S/notifications.rs:646-773` | Builds one observation per pane and per task, runs `NeedsYouNotifier::observe`, maps nudges to scripts | 200 ms | yes | Agent `AttentionService` (§2.4) |
| N3 | `S/notifications.rs:646-657`, `S/task_host_sessions.rs:13-29` | `acknowledge_task_attention(front task)` on **every** tick, even when notifications are off; a synchronous task-store write path | 200 ms | yes | Agent: once per front change (`Attention.SetFront`) |
| N4 | `S/notifications.rs:658-665`, `S/lib.rs:374` | `notifications.needs_you` setting; disabled drops queued parked scripts | per tick | yes | Per client (decision D7): each client sends its own host's setting as `notify` on every viewer stream, and gates presentation on it |
| N5 | `S/notifications.rs:682-722,742-769` | Pane facts: chat `needs_you`, `running`; terminal `needs_input` or title attention, `running` from the title spinner or task live state, `requires_work`; task `RequiresInput` targets | per tick | yes | Agent observations from its own chats, PTY titles and task store |
| N6 | `S/notifications.rs:500-594` | `front` = active workspace and active session; per-chat `cx.observe` | on sync | n/a | Client sends `SetFront` on its viewer stream; suppression is evaluated per viewer (§2.4) |
| N7 | `S/notifications.rs:32-160`, `S/chat.rs:1924-1931` | `ChatAttention` reducer per chat; hidden chats keep ingesting events to keep it current | per harness event | **yes** | Agent per-session attention, published as `SessionAttention` deltas. Hidden client chats stop ingesting for attention |
| N8 | `S/notifications.rs:774-832`; callers `S/task_host.rs:1651`, `S/task_host_watchdogs.rs:268`, `S/task_host_launch.rs:2204`, `S/task_host_runs.rs:581` | Delegation results set the parent chat's attention unless the parent is front | events | yes | Agent: the executor already sees these events (1(b), Stage 5) |
| N9 | `S/park.rs:570-588` | Parked-return notice, bypassing the notifier | event | yes | Agent park transition (Stage 3) emits it, same bypass |
| N10 | `S/notifications.rs:605-644`, `C/attention.rs:5` | Attention pulse, 500 ms, while a pane shows `HumanInputRequired` | 500 ms | n/a | **Kept in the client** (rendering). It reads `SessionAttention` |
| N11 | `C/attention_notifications.rs:41-112` | `NeedsYouNotifier`: `LAUNCH_GRACE` 5 s, `REPEAT_AFTER` 60 s per `(target, label)`, level-triggered. `observe` takes the **full** observation set (`self.raised` is replaced each call) and returns early when disabled | n/a | n/a | Reused unchanged by the agent, one instance per viewer (§2.4) |
| N12 | `C/attention_notifications.rs:114-162` | `osascript -e 'display notification …'` on a spawned thread: a **native helper process per notification** | per notice | n/a | GPUI stops calling it and presents with `UNUserNotificationCenter` in process (decision D8). The posters still live in core after the Stage 2 Iced removal |
| N13 | `C/attention.rs:77-108`, `C/attention_notifications.rs:164-190` | Title glyph classifiers (`✳` idle/needs input, spinner = working) | n/a | n/a | Used by the agent's PTY title tracker (slice 6) |

Agent side today: phone push reuses `NeedsYouNotifier` with `front: false`,
same 5 s and 60 s rules, one-shot Finished/Failed per turn
(`C/remote/phone/phone_push.rs:85-231`), registered at `A/server.rs:879-885`.
The agent already maps attention to park wake reasons (`A/local_host.rs:2209-2216`)
and to worker rows (`A/worker_summaries.rs:158,214-216`). The agent's PTY
sessions do **not** track terminal titles today. The worker reader advances
its vte `Processor` (`A/sessions.rs:887-888,923-931`) into
`Term<VoidListener>` (`A/worker_terminals.rs:587`). Ordinary sessions
already advance a mode-only `Processor` on the replay buffer
(`A/sessions.rs:73-113,148-160,222-233`). Its handler omits OSC titles.
Stage 7 adds title tracking in those existing parser paths (slice 6, D9).

### 1.5 Agent handlers Stage 7 extends

| ID | Where | Today |
|---|---|---|
| A1 | `A/server.rs:1344-1391` | `GitStatus`: catalog-admitted checkout (`admitted_git_checkout`, `:445-461`), `spawn_blocking`, fsmonitor off. Stateless, one collection per call |
| A2 | `A/server.rs:1393-1465` | `GitDiff`: repo-relative path check, containment, 3,000-line cap (`A/git.rs`) |
| A3 | `A/workspace_catalog/rpc.rs:406-454` | Catalog `Watch`: snapshot then deltas, `projection::visible` for non-full access, ends on revocation, channel 4 |
| A4 | `A/server.rs:988-1013`, `A/task_host.rs:743-761` | `WatchTasks` (local owner only), full snapshot per change, channel 1 |
| A5 | `A/server.rs:1225-1342` | `ListWorkspaces`, `ListWorkerSummaries` (batch decode off the executor) |
| A6 | `A/server.rs:1076-1223` | `Handshake` capability list |

### 1.6 Assigned to other stages (checked by the Stage 7 guard)

Four call sites remain in the desktop's Repo guard as explicit exceptions.
The Repo cutover has not eliminated every desktop Git operation.

| Call site | Work and frequency | Required agent data |
|---|---|---|
| `S/chat.rs:922`, `review_request::review_context` | Resolves the workflow or inferred base, short HEAD, dirty state and ahead count each time the review popover opens. | The branch feed uses the Work base policy and lacks the review popover's workflow-base decision. |
| `S/remote_shell.rs:2696`, `launch::restored_terminal_paths` | Discovers a checkout through libgit2 when restoring each local terminal that lacks `repo_dir`. This launches no Git subprocess. | Restore needs the answer before a terminal exists, including when there is no ready checkout feed. |
| `S/chat/background.rs:62`, `turn_snapshots::maintain_projected_cancellable` | Maintains turn-snapshot refs on startup and on chat or workspace cleanup. | The existing snapshot checkout request lists paths. It cannot prune projected refs on the agent. |
| `S/work_sidebar.rs:2754`, `gh_identity::repository_slug_for` | Reads origin once per candidate while resolving a clicked PR review link. | The PR watcher identifies the PR, and Repo branch rows lack the candidate's origin slug. |

- **1(b) closed.** GPUI mirrors the owning agent in Live and the isolated
  Preview agent in Preview. The old desktop create/prepare executor,
  worktree cleanup and publishing, delegation and headless run guards,
  task PTY launcher, watchdogs and delivery probe were removed. Task MCP
  forwards through `task_control`. The panel still uses the existing
  `LaunchFromUi`, `ResumeTaskWorker`, `StopTask`, `CloseWorker`,
  `ArchiveTask`, `CancelTaskQueue`, `CleanupTaskWorktree`, `PublishTask`
  and `ReleaseWorkerFolder` actions. Worker attachment uses the agent’s PTY.
  `tests/gpui_task_host_boundary.rs` scans at least eight desktop task-host
  source files and rejects planted Git calls and local task writes. The
  phone host was already removed (F13). Ordinary terminal setup still
  rechecks its authorized folders through `ServiceContext::recheck_git_work_trees`.
  This admission check is live and has no separate agent command.
  The agent executor completes delivery receipts
  (`crates/gitterm-core/src/task_host/exec/delivery.rs:215-273`). GPUI
  logs a failed result once per event, and its delegation cards still send
  actions and surface agent errors. The chat stream still shows delivered
  messages. `tru150_delivery_results_do_not_save_or_accumulate` sends 101
  results and checks for one failure log, zero receipt save errors, unchanged
  store bytes, and zero task-host notifications.
- **Task overview observations.** The agent collects progress for active
  local tasks from chats admitted for the task, the existing PTY title and
  output path, and status from an already-running Repo feed. Chat deltas
  bypass the durable registry lock. The Repo counts revert to saved values
  when the feed ends or its last viewer leaves. The agent sends changed rows in
  at most one batch per five seconds, with no timer while idle. A new or
  lagged WatchTasks subscriber gets a replacement. Ten representative
  running tasks use 1,463 bytes of protobuf per batch, plus the 5-byte gRPC
  message header. Progress is in memory and does not change the store revision
  or wake its observers. The desktop keeps rows beside the task mirror and
  invalidates only the affected mounted task detail. At live scale, a visible
  progress update renders the detail once and incurs one GPUI Shell root
  render, with zero sidebar renders, store loads, roster syncs, worker visits,
  projections or facts reads. Hidden and unrelated details incur zero draws.
- **Stage 6 gap.** The old standalone GPUI PR scan and watcher cited by the
  inventory survive in test-only paths
  (`S/pr_live.rs:131-240,557-601,2561-2590`). Live still accepts full
  PR snapshots from the task stream and refreshes windows on updates and
  disconnect (M9), publishes pane delivery (M10), and catches up and attaches
  chat facts locally (`S/data.rs:1693-1737`). The Stage 6 readiness
  contract and the v6 usage rollout read (F14) are also outstanding.
- **Stage 4 gap.** GPUI still installs the Live Work notes scheduler
  (`S/lib.rs:6980`, `S/work_background.rs:29-105,122-155`), which
  calls the core git operations (`C/work_notes.rs:466-489`).
  Headless Work jobs remain assigned to Stage 4. Its Connections
  credential store and relay are also outstanding.
- **Stage 8 inventory.** Folder picker and Files tree directory reads
  remain in GPUI (`S/folder_picker.rs:281,634`, `S/files.rs:203`).

<details>
<summary>Coverage of retired desktop task-host tests</summary>

**`live_focus_tests.rs`**

- `tru274_chat_launches_preserve_composer_and_ui_launch_selects_worker`.
  Mirror `tru274_busy_queue_worker_mcp` covers composer focus during forwarded launch and worker snapshots. The old host automatically selected its new local PTY, a path removed with that host.

**`local_session_persistence_tests.rs`**

- `tru274_ev5_worker_change_title_records_progress_line`.
  The desktop worker-title callback and its progress-store write were removed. Agent worker observations reach GPUI via snapshots.

**`task_host_background_tests.rs`**

- `tru274_row58_restores_queued_launches_oldest_first_and_fails_missing_presets`.
  Agent `queue_obeys_slots_preserves_fifo_and_rechecks_plan_limits` and `executor_launch_completion_distinguishes_queued_and_failed`.
- `tru274_row69_startup_records_conversation_and_reports_after_30_seconds`, `tru274_codex_named_wrapper_startup_records_conversation_and_reports_after_30_seconds`.
  Agent `confirmed_startup_saves_conversation_and_objective_delivery`, `startup_timeout_reports_once_without_input` and `codex_startup_probe_requires_the_launched_cwd_marker_and_current_session`.
- `tru274_row70_stable_prompt_reports_at_60_seconds_once`.
  Agent `stable_prompt_blocks_at_sixty_seconds_without_sending_input`.
- `tru274_w2_row72_run_results_light_background_parent`.
  Agent `busy_chat_holds_and_turn_end_flushes_new_and_held_results` and `real_link_replay_delivery_reconnect_and_app_restart`.
- `tru274_w2_row74_tick_acknowledges_only_task_in_view`, `tru274_sync_index_and_poll_writes_match_core_bytes_and_reload`.
  The desktop no longer saves attention acknowledgements or flushes its task store. Mirror snapshot and attention timing remain covered by the existing budget tests.
- `tru274_w2_row76_index_load_links_task_conversations`.
  Mirror `work_index_keeps_the_agent_conversation_links` verifies the sidebar load keeps the agent’s saved links.
- `tru274_w2_ev45_preset_action_launches_task_child_with_environment_and_notice`, `tru274_f1_task_only_overview_acknowledges_and_launches_preset`.
  Mirror `tru150_s6_mirror_hello_tools_actions_watch_and_reseed` and `tru150_s7_worker_rows_attach_detach_and_reopen` cover the corresponding commands and agent snapshots.

**`task_host_delegate_tests.rs`**

- `delegate_task_prepares_and_starts_worker_in_fixture`, `delegate_into_unowned_worktree_adopts_it`.
  Agent `executor_worker_preparation_returns_launch_after_saved_delegation` and `executor_adopts_existing_checkout_and_refuses_busy_reuse`.
- `fixture_add_dir_outside_refused`, `delegate_path_swapped_after_prep_refused`.
  Agent executor delegates the trust check to the shared preview service. Its tests include `path_swapped_after_prep_refused`, `core_worktree_outside_the_fixture_refused` and `worktree_config_outside_the_fixture_refused`.
- `imported_delegation_never_started`, `preview_delegate_task_answers_notice`.
  Mirror `tru150_s6_lock_busy_unreachable_and_rejected_hello_stay_read_only` covers the desktop refusal. `preview_runs_isolated_agent` covers the Preview agent.
- `delegate_into_task_checkout_reuses_the_task`, `blocked_worker_checkout_can_be_delegated_again`, `delegate_repo_folds_as_iced_main_checkout`.
  Agent `executor_reuses_existing_checkout_without_changing_identity` and `executor_adopts_existing_checkout_and_refuses_busy_reuse`.

**`task_host_delivery_tests.rs`**

- `checkout_head_is_reread_when_a_card_appears_or_changes_state`.
  The desktop card checkout probe was removed. Agent `executor_merge_plan_get_overlays_agent_live_prs_and_discovered_prs` covers agent discovery.

**`task_host_launch_close_tests.rs`**

- `closing_an_adopted_task_pane_stops_its_task`, `closing_a_task_pane_lands_on_its_sibling`, `closing_a_task_s_last_pane_lands_on_its_overview`, `closing_a_task_s_last_pane_with_no_general_pane_lands_on_the_first`.
  Mirror `tru150_s7_worker_rows_attach_detach_and_reopen` covers the attached worker and local tab detachment. The old automatic desktop close and its test `tru274_final_worker_close_keeps_active_chat_after_live_save` used only the retired local executor. The mirror test distinguishes local tab detachment from forwarding an explicit Stop or Close Worker.
- `a_blocked_worker_pane_needs_the_user_until_typed_into`, `a_blocked_worker_pane_counts_in_the_workspace_bar`, `a_blocked_worker_pane_title_shows_the_needs_you_glyph`, `typing_into_a_blocked_worker_makes_it_working`.
  Mirror `tru150_s7_worker_rows_attach_detach_and_reopen` checks that the agent's blocked snapshot adds the dock tab's glyph and counts the worker once as Needs You in the workspace bar. A subsequent working snapshot clears both. It uses snapshot transitions, while agent `stable_prompt_blocks_at_sixty_seconds_without_sending_input` covers the blocked transition. The old desktop PTY input callback was removed.

**`task_host_launch_tests.rs`**

- `launch_publishes_only_after_save`, `launch_save_then_attach_failure_leaves_no_child`, `adopted_terminal_exit_updates_its_task`.
  Agent `launch_publishes_identical_session_and_identity_facts_and_exits_once` and `publication_failure_stops_unpublished_child_with_its_recorded_identity`.
- `launch_origin_mcp_vs_ui_preserved`.
  Mirror `tru150_s6_mirror_hello_tools_actions_watch_and_reseed` and `tru150_s7_worker_rows_attach_detach_and_reopen` cover the corresponding commands and agent snapshots.
- `save_failure_on_queued_launch_gives_no_success_reply`, `queued_launch_promoted_when_a_slot_frees`.
  Agent `queue_obeys_slots_preserves_fifo_and_rechecks_plan_limits` and `executor_launch_completion_distinguishes_queued_and_failed`.
- `fixture_worker_checked_trust_equals_effective_config`, `fixture_add_dir_outside_refused`, `launch_refused_when_git_names_a_work_tree_outside`, `fixture_claude_trust_written_to_pinned_config`.
  Agent executor delegates the trust check to the shared preview service. Its tests include `path_swapped_after_prep_refused`, `core_worktree_outside_the_fixture_refused` and `worktree_config_outside_the_fixture_refused`.
- `launched_terminal_env_has_only_the_fixture_env`, `fixture_restore_runs_the_saved_command_in_the_saved_folder`, `restore_falls_back_to_the_worktree_then_a_plain_shell`, `preview_restore_starts_a_plain_shell_and_keeps_the_saved_fields`, `fixture_restore_rewrites_claude_against_the_fixture_transcripts`, `restore_refuses_a_saved_add_dir_outside_the_fixture`, `restore_runs_a_saved_add_dir_inside_the_fixture`, `restore_of_an_unmessaged_claude_launch_starts_fresh`, `restore_runs_only_a_command_in_gpuis_saved_form`, `restore_runs_gpuis_own_saved_forms`, `restore_refuses_a_saved_session_id_gpui_never_makes`, `restore_checks_the_saved_form_before_the_rewrite`, `safe_mode_paused_terminal_keeps_saved_metadata_on_layout_save`.
  The desktop fixture PTY launcher and its saved-command admission rules were removed. No desktop counterpart is needed. Agent-owned resume is covered by `ordinary_guarded_resume_uses_the_conversation_command`.
- `brief_written_under_preview_root`, `launch_adds_documents_note_and_workspace_chrome`, `preassigned_claude_session_id_follows_iced`.
  Agent `agent_and_plain_launch_documents_match_the_shell_host_sequence` and `provider_launches_embed_briefs_and_preassign_only_claude_conversations`.
- `imported_records_never_launched`, `preview_still_answers_notice_for_launch_and_delegate`.
  Mirror `tru150_s6_lock_busy_unreachable_and_rejected_hello_stay_read_only` covers the desktop refusal. `preview_runs_isolated_agent` covers the Preview agent.
- `unadopted_terminal_killed_at_shutdown`, `f1_task_host_cleanup_stops_descendant_after_leader_exits`.
  Agent `terminate_uses_original_identity_and_refuses_replacement` and `guard_drains_a_separate_group_after_pty_master_closes`.
- `shell_adopts_launched_terminal_into_a_pane`, `adopted_terminal_saves_its_startup_command_on_its_layout_pane`.
  Mirror `tru150_s7_worker_rows_attach_detach_and_reopen` covers the attached worker and local tab detachment.
- `host_session_silent_attention_clear_stops_and_restarts_pulse`.
  Mirror `roster_and_pr_snapshot_budgets_at_live_scale` and `stage6_task_rail_keeps_last_agent_rows_and_marks_them_stale`.
- `open_sessions_lists_panes_holding_the_task`, `is_active_follows_the_active_pane`.
  Agent `executor_task_reads_preserve_fresh_open_session_labels_and_active_flags` and mirror `tru150_s7_worker_rows_attach_detach_and_reopen`.
- `launched_terminal_handoff_routes_to_its_task_session`.
  Agent `executor_worker_report_requires_hosted_session_and_matches_shell_tasks_json` and `executor_handoff_and_turn_end_tasks_json_matches_shell_store_path`.
- `fixture_codex_run_gets_guidelines`.
  Agent `executor_headless_effect_runs_fake_codex_and_saves_result` and `executor_review_consult_admission_progress_and_completion`. Agent `agent_and_plain_launch_documents_match_the_shell_host_sequence` and `provider_launches_embed_briefs_and_preassign_only_claude_conversations`.

**`task_host_launch_turn_tests.rs`**

- `turn_ended_counts_launched_terminals`, `turn_ended_keeps_a_workers_final_terminal`.
  Agent `executor_worker_report_requires_hosted_session_and_matches_shell_tasks_json` and `executor_handoff_and_turn_end_tasks_json_matches_shell_store_path`.

**`task_host_live_terminal_tests.rs`**

- `golive10_review_f1_restore_eligibility_precedes_spawn`, `golive10_task_terminal_restart_resumes_without_objective`.
  Mirror `tru150_s7_worker_rows_attach_detach_and_reopen` covers the attached worker and local tab detachment. Agent `ordinary_guarded_resume_uses_the_conversation_command`.

**`task_host_live_worker_tests.rs`**

- `live_recorder`.
  This was a subprocess entry point for the removed desktop recorder fixture.
- `live_workers_launch_record_identity_and_restart_without_adoption`, `live_save_failure_stops_unpublished_fake`, `live_attach_failure_stops_unpublished_fake`, `tru274_w6a_bg78_quit_saves_last_worker_identity`.
  Agent `launch_publishes_identical_session_and_identity_facts_and_exits_once` and `publication_failure_stops_unpublished_child_with_its_recorded_identity`. Agent `restart_reconciles_dead_workers_and_retains_recorded_reports`.
- `live_review_consult_match_iced_runner_argv_env_cwd`.
  Agent `executor_headless_effect_runs_fake_codex_and_saves_result` and `executor_review_consult_admission_progress_and_completion`.
- `live_delegate_final_stop_grace_and_reused_identity_refusal`, `tru274_w6a_bg116_quit_logs_surviving_children`.
  Agent `terminate_uses_original_identity_and_refuses_replacement` and `guard_drains_a_separate_group_after_pty_master_closes`.
- `tru274_row60_worker_deadline_logs_attention_pr_lookup_and_stop`.
  Agent `time_limit_fails_and_closes_worker_with_recorded_identity`.
- `live_worker_terminal_can_request_consult_and_delegate`.
  Mirror `tru150_s6_mirror_hello_tools_actions_watch_and_reseed` and `tru150_s7_worker_rows_attach_detach_and_reopen` cover the corresponding commands and agent snapshots. Agent `executor_headless_effect_runs_fake_codex_and_saves_result` and `executor_review_consult_admission_progress_and_completion`.
- `live_worker_notify_releases_slot_but_imported_notify_stays_closed`, `live_notify_idle_input_reclaims_worker_capacity`.
  Agent `executor_worker_report_requires_hosted_session_and_matches_shell_tasks_json` and `executor_handoff_and_turn_end_tasks_json_matches_shell_store_path`. Agent `queue_obeys_slots_preserves_fifo_and_rechecks_plan_limits` and `executor_launch_completion_distinguishes_queued_and_failed`.
- `live_explicit_relaunch_attaches_saved_worker_constraints`, `tru274_w6a_it1_input_resumes_interrupted_terminal`.
  Agent `ordinary_guarded_resume_uses_the_conversation_command` and mirror `tru150_s7_worker_rows_attach_detach_and_reopen`.
- `tru274_w6a_bg130_quit_removes_only_own_instance`.
  The desktop worker-instance reaper no longer owns worker directories. The ordinary terminal and log lifetime still has `shell_lifetime_holds_host_lock_beyond_quit_and_reaper`.
- `tru274_w6a_ev53_selected_missing_worktree_records_missing`, `tru274_w6a_ev53_discovery_saves_bytes_and_draft_behind_copy`.
  The desktop delivery probe was removed. The mirror renders delivery fields from task snapshots, and agent cleanup uses the tested worktree inspection in `cleanup_inspection_refuses_dirty_unpushed_active_or_published_work`.
- `tru274_w6a_ev267_worktree_snapshot_saves_task_change_counts`, `tru274_w6a_bg62_pty_output_saves_activity_on_tick`, `tru274_w6a_bg62_chat_notes_match_iced_phase_and_line`, `tru274_review_f5_changes_wait_for_progress_flush`, `tru274_review_f6_grid_edits_do_not_stamp_task_activity`.
  These tests covered the old desktop progress flush and local task writes. The production mirror displayed saved values at `7d3a5981` and continues to display agent snapshots. The agent does not populate those chat observations.
- `tru274_w6a_bg56_startup_prunes_and_saves_phantom_claude_refs`.
  The desktop no longer reconciles or prunes tasks at startup. Agent `restart_reconciles_dead_workers_and_retains_recorded_reports` covers startup reconciliation.
- `tru274_w6a_bg65_task_update_refreshes_roster_before_periodic_poll`.
  Mirror `roster_and_pr_snapshot_budgets_at_live_scale` and `stage6_task_rail_keeps_last_agent_rows_and_marks_them_stale`.
- `safe_mode_preserves_restored_worker_queue_for_normal_restart`.
  Agent `queue_obeys_slots_preserves_fifo_and_rechecks_plan_limits` and `executor_launch_completion_distinguishes_queued_and_failed`.

**`task_host_mirror_tests.rs`**

- `tru150_s6_switch_off_does_not_handshake_and_rejected_hello_can_host_with_lock`.
  The removed switch and local host fallback have no corresponding production route.
- `tru150_startup_failure_warning_survives_app_fallback`.
  Mirror `tru150_startup_failure_warning_survives_read_only_startup`.

**`task_host_tests.rs`**

- `reseed_refused_while_work_in_flight`, `shutdown_with_buffered_progress_persists_nothing`, `slow_preflight_blocks_shutdown`.
  The deleted desktop reseed guard, buffered writes and shutdown wait no longer have local work to protect.
- `every_write_tool_answers_preview_notice`, `plain_preview_still_refuses_all_writes`.
  Mirror `tru150_s6_lock_busy_unreachable_and_rejected_hello_stay_read_only` covers the desktop refusal. `preview_runs_isolated_agent` covers the Preview agent.
- `reads_work_in_preview`, `preset_reads_leave_the_ui_thread`.
  Agent `executor_task_reads_preserve_fresh_open_session_labels_and_active_flags` and mirror `tru150_s6_mirror_hello_tools_actions_watch_and_reseed`.
- `html_render_requires_open_gpui_chat`.
  The removed desktop HTML executor had its own pane gate. The mirror forwards tool requests and the agent serves HTML tools.
- `preview_does_not_read_historical_merge_plans`, `preview_fixture_leaves_merge_plan_writes_to_the_agent`.
  Agent `executor_merge_plan_validates_and_uses_callers_conversation` and `executor_merge_plan_get_overlays_agent_live_prs_and_discovered_prs`.
- `fixture_create_prepares_worktree_in_fixture_repo`, `core_reads_live_file_and_custom_worktree_root`, `batch_uses_shared_create_with_ordered_partial_results`.
  Agent `executor_create_and_read_match_prepared_store` and `rpc_create_read_persists_and_watch_revisions_advance`.
- `handoff_done_only_from_hosted_session`.
  Agent `executor_worker_report_requires_hosted_session_and_matches_shell_tasks_json` and `executor_handoff_and_turn_end_tasks_json_matches_shell_store_path`.
- `non_fixture_target_denied`, `path_swapped_after_prep_refused`, `fixture_checkout_with_outside_repo_refused`, `run_path_swapped_after_check_refused`, `checkout_swapped_during_preflight_refused`, `work_tree_moved_out_by_preflight_config_refused`, `clean_filter_can_redirect_git_dir`.
  Agent executor delegates the trust check to the shared preview service. Its tests include `path_swapped_after_prep_refused`, `core_worktree_outside_the_fixture_refused` and `worktree_config_outside_the_fixture_refused`.
- `delegate_runs_fake_codex_with_scoped_env`.
  Agent `executor_headless_effect_runs_fake_codex_and_saves_result` and `executor_review_consult_admission_progress_and_completion`.
- `queued_start_rechecks_policy_trust_and_batch_capacity`, `shutdown_during_pending_check_persists_nothing`, `shutdown_during_queued_start_check_persists_nothing`, `closed_chat_refuses_create`, `exited_chat_refuses_handoff`, `closing_one_chat_preserves_other_caller`, `chat_reset_and_workspace_stop_revoke_callers`, `forged_and_previous_host_callers_refused`, `live_writes_keep_caller_and_runner_guards`.
  Agent `executor_revoked_or_reincarnated_caller_writes_nothing_after_async_check` and `executor_queued_run_rechecks_revocation_before_start`.
- `mixed_allowed_and_denied_headless_queue`, `imported_requested_run_inert_in_fixture_mode`.
  Core `mixed_allowed_and_denied_headless_queue` and agent `executor_queued_run_rechecks_revocation_before_start`.
- `fsmonitor_hook_never_runs_in_run_preflight`.
  Core `inspection_with_fsmonitor_hook_writes_nothing` checks the no-fsmonitor inspection contract. The retired desktop preflight no longer executes Git.
- `shutdown_kills_codex_descendants`.
  Agent `terminate_uses_original_identity_and_refuses_replacement` and `guard_drains_a_separate_group_after_pty_master_closes`.
- `create_handoff_restart`.
  Agent `executor_create_and_read_match_prepared_store` and `rpc_create_read_persists_and_watch_revisions_advance`. Agent `executor_worker_report_requires_hosted_session_and_matches_shell_tasks_json` and `executor_handoff_and_turn_end_tasks_json_matches_shell_store_path`.
- `failed_save_preserves_file_and_memory`.
  Agent `launch_publishes_identical_session_and_identity_facts_and_exits_once` and `publication_failure_stops_unpublished_child_with_its_recorded_identity`.

**`task_panel_live_tests.rs`**

- `task_panel_live_stop_waits_and_preserves_new_session`, `task_panel_live_stop_all_sessions_and_cancel_queue`, `task_panel_live_publish_allows_stop_and_cancel`.
  Mirror `tru150_s6_mirror_hello_tools_actions_watch_and_reseed` asserts Stop,
  Cancel Queue, Push Branch and Open Draft PR payloads. Mirror
  `tru150_s7_worker_rows_attach_detach_and_reopen` asserts the panel forwards
  Stop and Close Worker. These tests cover forwarding. The retired tests also
  covered the local executor's stop timing and concurrent panel actions.
- `task_panel_live_launch_keeps_duplicate_preset_index`.
  Mirror `task_panel_launch_sends_the_chosen_preset_name` checks that the selected index resolves to its configured name in `LaunchFromUi`. As before, the app sends only the name, so duplicate names are indistinguishable on this route. Agent `queue_promotion_preserves_the_recorded_preset_index_with_duplicate_names` covers an index already recorded by the agent.
- `task_panel_live_form_uses_form_authority_and_prepares_worktree`.
  Mirror `task_panel_form_creates_through_the_agent` checks form authority and payload. Agent `executor_create_and_read_match_prepared_store` and `rpc_create_read_persists_and_watch_revisions_advance`.
- `task_panel_live_start_continue_and_resume_use_host_terminal`.
  Mirror `tru150_s6_mirror_hello_tools_actions_watch_and_reseed` asserts
  `LaunchFromUi`. Mirror `tru150_s7_worker_rows_attach_detach_and_reopen`
  checks resume from the agent's returned terminal, worker attachment and
  local tab detachment.
- `task_panel_live_archives_every_workspace_match`.
  Mirror `task_panel_bulk_archive_sends_each_matching_task_to_the_agent`.
- `task_panel_live_delete_inspection_guards_remove_and_clear`.
  Mirror `task_panel_delete_modal_sends_only_safe_cleanup` uses the real delete modal. Dirty and unpushed checkouts send no action, clean sends `remove_checkout: true`, and missing sends `remove_checkout: false` to clear the record. Core `cleanup_inspection_refuses_dirty_unpushed_active_or_published_work` covers agent-side cleanup checks.
- `task_panel_live_review_lands_in_task_session_with_git_changes`.
  Mirror `review_task_changes_uses_the_agent_launch_when_a_task_has_no_open_tab` covers the Review command and sidebar selection.

</details>

## 2. Query and subscription contracts

### 2.1 Rules for every Stage 7 contract

- **Additive.** New services and messages in `proto/gitterm/agent/v6/agent.proto`.
  No existing field, number or RPC changes meaning. `ListChats` keeps its
  number and messages; only its handler changes at the cutover (§2.6).
- **Capabilities.** Each service is advertised in
  `HandshakeResponse.capabilities` only when served: `repo_feed_v1`,
  `find_v1`, `hosts_v1`, `attention_v1`. Clients send `gitterm-stage7: v1`,
  following the catalog `REQUEST_CAPABILITY` pattern
  (`C/remote/catalog.rs:25`). A new client against a host without the
  capability shows **Update agent** on that host's affected views, never a
  local fallback.
- **Principal and request ID.** Every mutation carries a principal-scoped
  `request_id`. A retry with the same ID returns the original receipt.
- **Streams.** Initial scoped snapshot, then ordered deltas with a cursor
  `{agent_epoch, seq}`, as Stage 6 `WatchPrs`. A cursor from another epoch or
  older than the retained window gets `reset` and a fresh snapshot. Queues are
  bounded at 256 events per stream. Only replaceable state coalesces (a
  checkout's status, a session's attention, a host's health). Notices keep
  their identities.
- **Off the executor.** Git, index queries, transcript tails and
  serialisation run on blocking workers. No lock is held across I/O.
- **Hidden views.** A stream's lifetime is the visible view's. Closing or
  hiding the view drops the stream, and the agent's demand count falls.
  **One exception: `Attention.Watch`** is client-lifetime (§2.4). A client
  holds one per connected host that has an open workspace (open, not
  necessarily on screen), including its own host, because notifications are
  for views that are not on screen. The exemption covers the older-host
  attention poller (§4).

### 2.2 `Repo` (`repo_feed_v1`)

| RPC | Contract |
|---|---|
| `WatchCheckout{workspace_uid, checkout, fields[status, worktrees], focused, from}` | Snapshot `{revision, status, worktrees?}`, then deltas carrying only changed files, branch or worktree rows. `revision` increments only when the published content changes |
| `SetDemand{stream_id, focused?, event: wake \| input \| enter_git \| context_changed}` | Advisory. Maps to today's reducer intents (G3, G5). Rate-limited to one per stream per 100 ms; later ones coalesce |
| `GetDiff{workspace_uid, checkout, revision, file, staged}` | Bounded on-demand diff (3,000 lines, as A2). Returns `Aborted` with the current revision if the file is not in that revision's status |
| `Review{workspace_uid, checkout, revision}` | Status plus per-file patches for that revision, streamed per file, capped at today's review limits. Replaces `R/repo.rs:105-185` |
| `AggregateReview{workspace_uid, checkout, source}` | The `C/review/collect.rs` sources (branch, commit, range, turn), one-shot |
| `ListBranches{workspace_uid, checkout}` | Local branches with HEAD marker (G11) |
| `WatchBranches{workspace_uid, branches[]}` | Work overview rows: status counts and ahead/behind per owned branch (G14), at the Work cadence while subscribed |
| `WorktreeAction{request_id, workspace_uid, checkout, adopt \| remove{force}}` | Runs today's checks (`C/task_worktree.rs:407,923,955,1064`) on the owning agent. Returns a receipt; the feed publishes the new worktree list. Worktree **Open** is not here: it is a Stage 3 open through the catalog |

**Scheduler.** One `CheckoutFeed` per `(host, canonical checkout)` with at
least one subscriber. It owns today's `C/status.rs` reducer and constants:
`focused` is true if any subscriber is focused, so the interval is the
fastest any viewer would get in v6. Worktree collection runs only while a
subscriber asks for `worktrees`, with today's 15 s gate. The last unsubscribe
cancels the feed and its timer. A feed collects at most one git job at a
time. No file watchers in Stage 7 (decision D2).

**What the client keeps.** Rendering, the Git sidebar mode, selection, which
workspace is active (its demand), and the stream lifetimes.

### 2.3 `Find` (`find_v1`)

| RPC | Contract |
|---|---|
| `Query{scope: host \| workspace_uid \| checkout, text, backends[], page_size ≤ 200, cursor?, revision?}` | One page `{revision, entries, next_cursor}` in today's mtime order with today's `matches_query`. Entries carry facts (replacing `attach_facts` and Stage 6 `ListChatFacts`), task links, catalog workspace UID and session UID where known. A cursor is bound to its revision; a stale revision gets `Aborted` with the current one |
| `Query{scope: host, ids[] ≤ 200}` | Exact lookup by backend-qualified ID on the published snapshot, with empty text. Terminal restore uses `present_ids`; for an unpublished Claude ID the agent runs v6’s exact transcript existence check on a blocking worker. If the agent is unavailable the desktop waits before starting the saved command |
| `Query{count_wider: true}` | First page only. `match_counts` gives in-scope and host totals over the same backend and text predicate. The desktop combines host totals for v6’s wider-scope hints |
| `Watch{scope}` | `{revision, changed_ids[] \| reset}` invalidations. A client re-queries only the pages or IDs it shows |
| `WatchOverview{session_uids[], include_running}` | Running state, gist and pending question for shown sessions (F8). `include_running` adds the host’s `ListClaudeChats` set, with a `ChatEntry` even when a running chat has no catalog session. The 64-session cap keeps the most recent rows and the stream reports the omitted count |
| `Rank{text, candidate_ids[] ≤ 255}` | The agent calls the ranking service (F9) with the key it holds. Returns ordered IDs or a typed `ranking_unavailable{key_missing \| rejected \| timeout \| error}` |
| `SetRankingKey{request_id, key \| clear}` | Local owner only, raw key material only on the local-owner TLS channel (as Stage 4 `Connections.Upsert`). Writes the agent copy in Stage 4's credential store (D5). Never echoed; readiness shows only `present` and `state` |

`GitTermAgent.GetUsageReport{window_days}` is local-owner only. It returns a
JSON usage report for 7, 30 or 90 days. The agent applies its settings, keeps
the parser cache and shares an in-flight scan per window. GPUI requests a
report only while the Usage page is open.

**Ranking key and its visible state (D5).** The key is a reserved entry,
`service:typesafe-ranking`, in Stage 4's credential store: the agent copy
(Stage 4 plan §2 and §3.3), written with the same writer (`create_new`, 0600,
atomic replace) and redacted the same way in every listing, log and error.
The agent never reads it from its launch environment. Ranking state is a
Stage 6 subsystem readiness row, `ranking: ready | key_missing | failed{reason}`.
Ranking never turns off silently: with the key missing, Find shows "Ranking
off: add the ranking key in Settings" beside the results; a failed call shows
"Ranking unavailable: <reason>" and keeps mtime order. Settings gets a
password field that calls `SetRankingKey`. Remote results stay unranked, as
v6 ranks local entries only (F9).

**Index and query.** The agent keeps the one `SharedLocalIndex` per home
(F1). The published `IndexSnapshot` gains a per-entry partition key
(workspace UID or checkout root) and a `paths` map, built off the lock after
each walk. A query takes the state mutex only to clone the `Arc` snapshot,
then releases it before filtering, ranking, paging or serialising, on a
blocking worker. Exact queries use the ID map. The unpublished Claude
existence check reads only the Claude project directories and the requested
filenames. Only the watcher and its 60 s safety walk start index refreshes. A `revision` is the snapshot generation, so a
page held across an update stays consistent without cloning the index.

**Keystrokes and superseded queries.** A local query is sent on every
keystroke (no debounce; v6 filtered in memory). A remote query (through the
relay) is debounced at 50 ms with a leading edge: the first keystroke after
200 ms of quiet goes at once, later ones in a burst send only the trailing
text. A new query supersedes the one in flight: the client drops it, the
gRPC cancellation crosses the relay (Stage 4 frees the stream slot), and the
host's filter checks a cancellation token every 1,000 entries and stops. The
client renders a page only if its text is still the current text.

**Opens.** Opening a result resolves through Stage 3 by session UID and
workspace UID, including closed and parked rows and remote rollover. Coverage,
ranking and source records are unchanged: Claude, Codex and Pi, as today.

**What the client keeps.** The filter text box, the selected row, scroll and
page position, and the result list it was last given (shown as stale while
the agent is down).

### 2.4 `Attention` (`attention_v1`)

| RPC | Contract |
|---|---|
| `Watch{viewer_id, notify, from?}` | Snapshot of `SessionAttention{session_uid, reason, pending, since}` for every workspace the caller is **authorized** to see (§2.7; not only those on screen), then deltas and new `Notice{notice_id, target, label, title, body, raised_at, expires_at}` for this viewer. Notices are replayed only when `from` is a valid cursor (below) |
| `SetFront{request_id, viewer_id, workspace_uid?, session_uid?, task_id?}` | This viewer's focus on this host, sent on change. A client whose front moves to another host sends an empty `SetFront` here |
| `SetNotify{viewer_id, enabled}` | This viewer's mute, sent when the client's own `notifications.needs_you` changes (D7) |
| `Visit{request_id, session_uid}` | Clears `CompletedUnread` and the delegation reasons, as `ChatAttention::visit` does today |
| `Ack{viewer_id, notice_ids[]}` | The viewer presented the notice |

**Client lifetime.** A client opens `Attention.Watch` at launch on its own
host and on every connected host where it has an open workspace, and keeps
it until it quits, the host disconnects, or its last open workspace on that
host closes. Hiding a workspace, switching to another one or minimizing the
window does not drop it. So the laptop keeps notifications for mini chats
while it shows something else, as v6 did through its mirror panes. An idle
stream costs nothing on either side: no timer, no poll, events only.

**Viewers.** A viewer is one client on one host: the local GPUI of that host,
or one Mac's GPUI through its local agent's relay. `viewer_id` is the
client's own device ID from Stage 3 device identity (verified device of its
local agent), hashed with the host's ID, so it is stable across reconnects
and app restarts. For a relayed viewer it is a dedupe and focus key, not an
authority: the shared bearer already carries the owner's trust
(CATALOG-PRINCIPALS), so a forged ID gains nothing. A host keeps at most 16
viewers; a viewer's state is kept for 10 minutes after its stream ends (the
replay window), then dropped. If a second `Watch` replaces an active stream
for the same viewer, the old stream ends with `ABORTED` and the message
`viewer replaced`. The old client must stop automatic reconnects on that
status. The replacement keeps the viewer's notifier.

**Service policy.** One `AttentionService` per agent. It builds observations
exactly as N5 builds them: chat runtime requests and turn ends from the
agent's chats, PTY titles from the title tracker (below), and task
`RequiresInput` from the task store. It keeps the current observation per
target, so a chat event that changes no observation does no further work.
**Suppression is evaluated per viewer:** each viewer has its own
`NeedsYouNotifier` (N11, unchanged), fed the full observation set on each
observation change with `front` set from that viewer's last `SetFront` and
`enabled` from its last `notify`. So one Mac looking at a chat does not
silence the other, as in v6, where each Mac ran its own notifier. A viewer's
front ends when its stream ends; a disconnected viewer keeps observing (front
cleared) until its state expires, so a resume can replay what it missed. The
phone push watcher keeps its own notifier with `front: false`, as today.
Any connected viewer in front of a chat consumes its shared completion or
delegation marker. A worker-blocked notice still uses each viewer's own
front and mute.

**PTY title tracker.** It hooks title events in the existing vte
parser paths. Worker sessions use the reader `Processor`
(`A/sessions.rs:887-888,923-931`) and replace `VoidListener` with a listener
that keeps `Event::Title` and `Event::ResetTitle`. Ordinary sessions add
`set_title` and `reset_title` to the existing mode handler
(`A/sessions.rs:73-113,222-233`). An observation
is emitted only when the title changes, classified by N13. The bar: no
throughput change against Stage 4's `relay_bench` (§3.2).

**Timing parity with v6.** A cold stream starts the viewer's notifier with
the **v6 launch grace of 5 s from app launch**. A resumed stream keeps its
notifier, even when a catalog scope change requires a fresh snapshot. Same
60 s repeat per `(target, label)`, same level-triggered edges, same labels
(only `INPUT_REQUIRED` and `WORKER_BLOCKED` notify), same `requires_work`
rule, same parked-return
bypass, and with `enabled` false the notifier drops edges, as v6. The agent
evaluates on each observation change instead of a 200 ms poll, so a notice is
raised at the edge, no later than v6's worst case of 200 ms. Enabling
notifications evaluates the viewer's current observations immediately,
including when enabling on a resumed `Watch`. An agent restart
changes the epoch, so every viewer starts again without a cursor (behaviour
change 7).

**Replay only for a resumed stream.** A `Watch` whose `from` is a cursor of
the current epoch for the same `viewer_id`, inside the retained window,
receives that viewer's notices that are unacknowledged, still raised and less
than 10 minutes old (master plan: "Replay eligible notices with
acknowledgement/expiry after reconnect"; behaviour change 6). A `Watch`
without a cursor (cold launch) or with a reset cursor gets the attention
snapshot and **no** notices, so launching GitTerm never shows a backlog. The
client keeps presented `notice_id`s in memory and drops duplicates. The
notice store is in memory; an agent restart drops it, as v6 drops its state
on app restart.

**What the client keeps.** Presentation through the platform notification
API (D8), gated again on its own host's `notifications.needs_you` so the
laptop's toggle mutes mini notices too, as in v6; the attention pulse and
tab markers (rendered from `SessionAttention`); and its own focus, reported
per host.

**Presentation in GPUI (D8).** GPUI presents through
`UNUserNotificationCenter` in process:

- **Delegate.** GPUI sets the center's delegate at launch. `willPresent`
  returns `banner | list`, so banners show while GitTerm is frontmost (v6's
  `osascript` banners showed then too). A click brings GitTerm forward, no
  tab focus (as v6).
- **Authorization** is requested at launch when `notifications.needs_you` is
  on, or when the owner turns it on, never at the first notice. A notice that
  arrives before an answer is dropped, not queued.
- **Denied state.** GPUI reads `getNotificationSettings` at launch and on
  becoming active. When denied, the notifications setting shows "Notifications
  are off for GitTerm in macOS System Settings" with an **Open System
  Settings** button, and the agent is told nothing. An unbundled dev build
  (no bundle ID) shows "Notifications need the bundled app" in the same place
  and presents nothing.
- **Survives installs.** Authorization is keyed to the bundle ID and its
  signature. The gate machine installs a slice 6 build twice in a row, signed
  with the stable signing script (`docs/tools/sign-gpui-bundle.sh` in the
  coordinator's workspace; the repo's `scripts/bundle-gpui.sh` signs ad hoc,
  which macOS treats as a new app), and checks that `authorizationStatus`
  stays `authorized` with no new prompt.

### 2.5 `Hosts` (`hosts_v1`, local agent)

`Hosts.Watch` streams per connection row: `{connection_id, state, capabilities,
agent_version, last_error}`. It replaces GPUI's handshake bookkeeping (M6).
The local agent keeps one connection per host (the Stage 4 relay channel) and
reports its health. See §4 for mirrors.

### 2.6 Retiring `ListChats`

At the slice 4 cutover the agent's `ListChats` handler returns
`FailedPrecondition` with "Update GitTerm to search this host's chats" and the
`update_required` detail. The RPC number and messages stay reserved. A new
client facing a host without `find_v1` shows **Update agent** for that host's
Find results. The agent never serves a full-list compatibility path
(decision D4).

### 2.7 Authorization per principal

Principals follow the master plan and CATALOG-PRINCIPALS. Stage 7 gives no
principal a power it does not have in v6.

| Operation | Local owner (verified device) | Desktop shared bearer (another Mac, through its relay) | Paired phone |
|---|---|---|---|
| `Repo.WatchCheckout`, `GetDiff`, `Review`, `AggregateReview`, `ListBranches`, `WatchBranches` | yes, admitted checkouts | yes, admitted checkouts of this host's catalog (canonical containment, symlink escape refused), as `GitStatus` today | no |
| `Repo.WatchCheckout`, `GetDiff`, `Review`, `AggregateReview`, `ListBranches` with a saved tab as the only checkout grant | yes, the tab's saved folder or its Git root | no, including via a desktop relay | no |
| `Repo.WorktreeAction` | yes | **no** (v6 has no remote worktree actions: `C/remote/source.rs:62-64`) (decision D6) | no |
| `Find.Query`, `Watch` | yes, the host index | yes, **the whole host index**: every chat the host has indexed, including chats outside its catalog workspaces, the same chats `ListChats` returns today (no narrowing, no widening). CATALOG-PRINCIPALS trusts the shared bearer as the agent's OS account | no RPC. The phone listing keeps its 30 recent Claude rows (OVERNIGHT 1) |
| `Find.WatchOverview` (running state and gists) | yes | yes, any session of this host, as `ListClaudeChats` gives it the host's running chats today (`A/server.rs:2014-2035`) | no |
| `ChatPreview` | yes (now also used locally, F7) | yes, any transcript under the agent's home, as today (`A/server.rs:1476-1498`: canonical path, home containment) | no |
| `ClaudeChatHistory` | yes (now also used locally, F7) | yes, any Claude session ID on this host, as today (`A/server.rs:2146-2156`: ID validation, index path map) | no (the phone's history route is separate, F17) |
| `Find.Rank` | yes | no | no |
| `Find.SetRankingKey` | yes, local-owner TLS channel only | no | no |
| `GetPlanLimits` with the Codex reading (F14) | yes | no | no (MCP `plan_limits` tool read only, as Stage 6) |
| `GetUsageReport` (F14) | yes | no | no |
| `WatchWorkerSummaries` | yes | yes, rows for the requested workspaces of this host's catalog, as `ListWorkerSummaries` today (`A/server.rs:1236-1249`) | no |
| `Attention.Watch`, `SetFront`, `SetNotify`, `Visit`, `Ack` | yes, all host catalog workspaces | yes, all of this host's catalog workspaces (a laptop is told about mini chats whether or not they are on screen, as v6 does through its mirror panes) | no (APNs unchanged) |
| `Hosts.Watch` | yes | no (relay is local-owner only, Stage 4) | no |

Explicit tab closes on `Attention.Watch` use the same principal rules.
They carry only host session UIDs, with the same scope as the retained
close list in `ListClaudeChats`.

Tests exercise each row with the local owner, the shared bearer over
loopback and remote transport, and a phone grant, plus an unrelated canonical
root, a symlink escape and a checkout of another host or workspace.

## 3. R4: measured bar, fan-out and idle cost

### 3.1 Real size

70 panes in one workspace across 8 distinct checkouts; about 40 workspaces;
the owner's largest checkout (by tracked files and v6 status time, picked in
slice 0 on the gate machine and named only in the checkpoint, because this
repo is public); at least 10,000 indexed transcripts (synthetic fixture, plus
one run against the gate machine's own transcripts, read-only); a
10,000-event chat; 8 connections.

### 3.2 Measured bar (AGENT-OWNS-ALL)

**Machine.** The gate machine named in the checkpoint: the mini, under
`~/gt-gate`. One extra run from the laptop through the relay to the mini is
recorded alongside.

**Bench agent, never the running agent.** The bench loads its own agent
under its own launchd label (the installed label with a `.bench` suffix).
Its plist is generated from the installed plist, keeping the same settings
(`ProgramArguments` pointing at the build under test, environment,
`ProcessType`, `Nice`, resource limits), and changes only the label, the
agent root (`GITTERM_V6_AGENT_CONFIG_DIR` set to an isolated directory under
`~/gt-gate`), the client config roots and the listening port or socket. The
bench boots it out when it ends, and refuses to start if the label or port
belongs to the installed agent. The running agent is never stopped,
signalled, reconfigured or measured.

**How.** `stage7_bench`, an `#[ignore]` integration test run with
`--ignored` on the gate machine, against the bench agent. It runs v6's direct
path and the agent path, interleaved, 50 iterations each after 5 warm-ups,
and prints p50 and p95.

| Path | Direct (today) | Through the agent | Bar |
|---|---|---|---|
| Git status, largest checkout, clean | `collect_repo_status_with` in process | `WatchCheckout` first snapshot at the client | agent p95 ≤ direct p95 + 10 ms |
| Git status change | touch a file, next due collect | delta received at the client after the same collect | added p95 ≤ 5 ms over the collect |
| Diff, largest changed file | `collect_file_diff` | `GetDiff` | agent p95 ≤ direct p95 + 10 ms |
| Find open, 10,000 entries | `read_local_chat_index` (refresh + clone) + `attach_facts` + filter | `Query` first page (200) | agent p95 ≤ direct p95, **and** p95 ≤ 100 ms absolute |
| Find keystroke | in-memory filter of the cloned `Vec` | `Query{text}` first page | agent p95 ≤ 30 ms |
| Query during an index update | n/a | `Query` while a walk publishes | state mutex held ≤ 1 ms per query; query p95 within 10% of the idle case |
| Remote Find open (laptop → mini) | `ListChats` + local filter | relayed `Query` first page | agent p95 ≤ direct p95 |
| Remote Find keystroke (laptop → mini) | in-memory filter of the listed `Vec` | relayed `Query{text}` first page, timed from send (after the 50 ms debounce) to the page at the client | p95 ≤ 30 ms plus the run's p95 unary round trip (a `Handshake` ping, same run); and in a burst of 10 keystrokes 30 ms apart, at most 3 host queries run to completion, every superseded in-flight query is cancelled on the host, and only the last text's page is rendered |
| Terminal output with the title tracker | Stage 4 `relay_bench`, tracker off | same run, tracker on, interleaved | relayed and direct throughput with the tracker ≥ 98% of without (no throughput change within run-to-run noise); added p95 frame latency ≤ 0.5 ms |

Missing a bar blocks the cutover slice for that path (2 for repo, 4 for
Find, 6 for the title tracker). The numbers go in that slice's PR.

### 3.3 Fan-out limited to what changed

- One `CheckoutFeed` per unique `(host, checkout)`, independent of panes:
  70 panes over 8 checkouts is 8 feeds at most, and only for the active
  workspace. Two clients on one checkout share the feed.
- A status collect that changes nothing publishes nothing. A change publishes
  one delta with only the changed files to that checkout's subscribers.
- A file or transcript event schedules one index update (watcher epoch, 5 s
  floor). `Find.Watch` sends changed IDs only to streams whose scope contains
  them. Clients re-query only what they show.
- A chat event updates one session's attention. A `SessionAttention` delta
  goes only to streams authorized for the workspace that contains that
  session. The client redraws that tab marker; no `refresh_windows`, no
  Shell notify.
- A slow subscriber's coalesced state is replaced in place; a gap gets
  `reset`. A slow subscriber never blocks a feed or another subscriber.

### 3.4 Scheduler cost when nothing changes

- **Zero subscribers:** zero git processes, zero index queries, zero remote
  polls, zero notices. Only the existing watcher and its 60 s safety walk
  (Stage 6 PR loop) run.
- **A settled 70-pane client:** per active checkout, one status collect per
  v6 interval (clean, Git sidebar hidden: one per 30 s; focused: one per 30 s
  after the streak). Hidden panes hold no stream. No transcript reads for
  hidden sessions. Attention runs only on events.
- **Open remote workspaces not on screen:** one idle `Attention.Watch` per
  such host. On a current host it does no work until an observation changes.
  On an older host the local agent polls the chat and worker RPCs v6's mirror
  poll used (§4) once per 3 s, the v6 cadence, and nothing else; with no open
  workspace on that host, zero polls.
- **Per event:** a chat event computes one session's observation, O(1). Only
  when an observation changes does each viewer's notifier run `observe` over
  the full observation set (N11 requires it): O(targets × viewers), about 100
  targets × at most 3 live viewers, per change, not per event or per tick (v6
  scans 70 panes and every task every 200 ms). The title tracker adds no
  scan: it is the existing vte `Processor`'s title event. No catalog or
  task-store write per event; the front-task acknowledgement is one write per
  focus change (v6: a call per 200 ms tick, N3).

### 3.5 Budget tests

- **Agent idle budget, CI: deterministic counters only.**
  `agent_idle_cpu_budget`, headless, 40 workspaces, 10,000 transcripts, a
  10,000-event chat, **at least 90 settled idle seconds** (so it covers the
  30 s clean poll and the 60 s safety walk), on a paused clock where the
  scheduler allows and real time for the watcher. Four cases: zero
  subscribers; the settled demand of a 70-pane client with hidden panes
  unsubscribed; that client plus an open, not-on-screen workspace on a
  current remote host; and on an older remote host. It asserts counters, not
  CPU time: zero full-index clones, zero catalog writes, git processes per
  active feed equal to the reducer's schedule over the window (3 for a clean
  hidden-sidebar checkout over 90 s), one safety walk, zero `Attention` work
  with no observation change, zero remote polls with no subscriber and no open
  workspace, and on the older host exactly the 3 s attention poll (30 per
  90 s) and nothing else. A last-close case fails if the older host's polling
  continues after its last open workspace closes.
- **Idle CPU, gate machine: after ≤ before.** Slice 0 records v6's agent plus
  GPUI CPU time (from `proc_pid_rusage`) over 120 idle seconds with the
  §3.1 fixture: the bench agent and an isolated GPUI (`GITTERM_GPUI_CONFIG_DIR`)
  on v6. Slice 7 repeats it on the Stage 7 build with the same fixture and
  window. The bar: agent plus GPUI CPU after ≤ before. Recorded, gating, never
  asserted in CI.

  From the repository root on the gate machine, build the sampler once. Keep
  both builds' binaries under the bench root and use the isolated launchd
  service and app roots from §3.2. For each build, wait for the same fixture
  to settle with the same workspace, sidebar and window state. Use the PIDs
  of the bench agent and GPUI for that build. Run the two samples in sequence.

  ```sh
  bench="$HOME/gt-gate"
  /usr/bin/cc -std=c11 -Wall -Wextra -Werror scripts/stage7-idle-cpu.c -o "$bench/stage7-idle-cpu"

  # With the v6 bench pair running, use its two PIDs.
  "$bench/stage7-idle-cpu" "$bench" "$before_agent_pid" "$before_app_pid" > "$bench/stage7-before.ns"

  # With the Stage 7 bench pair running, use its two PIDs.
  "$bench/stage7-idle-cpu" "$bench" "$after_agent_pid" "$after_app_pid" > "$bench/stage7-after.ns"
  before_ns=$(cat "$bench/stage7-before.ns")
  after_ns=$(cat "$bench/stage7-after.ns")
  test -n "$before_ns" && test -n "$after_ns" && test "$after_ns" -le "$before_ns"
  ```

  Keep the per-process values printed to stderr with the totals. The sampler
  reads the existing processes and checks their start identities across the
  120-second interval. The gate-machine result is pending.
- **Desktop idle redraw budget:** the unchanged 71-pane
  `idle_redraw_tests::big_workspace_attention_pulse_budget` after slices 2, 4,
  5 and 6, plus a Stage 7 assertion in the same fixture: zero `Repo` or
  `Find` requests from hidden panes in the ten idle seconds, and exactly one
  `Attention.Watch` per host with an open workspace.
- All results are recorded together in the slice 7 PR.

## 4. Remote mirrors under HOST-OWNS-WORKSPACES

A remote workspace is a workspace in the host's catalog. The client keeps
only device view state (which host workspaces are open, selection,
geometry: Stage 4). So a remote view queries and subscribes to the **host
agent**, through the local agent's relay (Stage 4), with the same RPCs it uses
locally:

- workspace rows: the host's `Catalog.Watch`;
- git: the host's `Repo` feeds;
- chats: the host's `Find` and `Attention`;
- workers: a new host stream `WatchWorkerSummaries{workspace_uids[]}`
  (additive, same row shape as `ListWorkerSummaries`), published on task
  store change for those workspaces only;
- busy and closed chats: carried by the host's `Attention` snapshots and
  deltas, replacing `chat_snapshot` polling. An unknown
  session in an open view can request that workspace's tab metadata once.

Each stream lives while a view that needs it is visible: the remote workspace
on screen for its catalog rows, workers and repo feeds; the Find sidebar for
`Find`. **`Attention.Watch` is the exception** (§2.1, §2.4): one per
connected host with an open workspace, for the client's lifetime, so the
laptop still notifies for a mini chat while the mini workspace is open but
not on screen. The local agent's relay multiplexes them on one HTTP/2
connection per host.

**Relayed streams against Stage 4's cap** (256 concurrent relayed streams per
device; unary calls not counted; local workspaces use no relay). Per
connected host, worst case:

| Stream | Per host | When |
|---|---|---|
| Panes (terminal or chat), Stage 4 | its share of 70 | panes shown or attached |
| Catalog watch and attach control, Stage 4 | 2 | connected |
| `Attention.Watch` | 1 | an open workspace on that host, client lifetime |
| `WatchWorkerSummaries` | 1 | a workspace of that host on screen |
| `WatchPrs`, Stage 6 | 1 | as Stage 6 |
| `Find.Watch` | 1 | Find sidebar shown |
| `Find.WatchOverview` (≤ 64 sessions) | 1 | overview shown |
| `Repo.WatchBranches` | 1 | Work sidebar shown |
| `Repo.WatchCheckout` | ≤ 8 | only the host that holds the active workspace (8 checkouts) |
| `Find.Query`, `Rank`, `GetDiff`, `Review` | 0 (unary or one-shot, released at end) | |

Per host that is 6 streams added by Stages 6 and 7 on top of Stage 4's 2,
plus 8 repo feeds for the active host. On
a device with 8 connected hosts, each with an open workspace and every
sidebar shown: 70 panes + 8 × (2 + 6) + 8 = 142, against Stage 4's 86 and
the cap of 256, which leaves 1.8 times headroom. The worst single host
carries all 70 panes: 70 + 2 + 6 + 8 = 86. A superseded remote query frees
its slot on cancellation (Stage 4 `relay_cap_slot_freed`). At the cap, a new
stream fails with Stage 4's `ResourceExhausted` and its view shows the
existing reconnect state; `Attention.Watch` is opened before view streams, so
it is never the one refused.

**Older host agents.** When a host lacks the relevant capability
(`repo_feed_v1`, `find_v1` or `attention_close_v1`), the local agent serves the same stream to the client by
polling that host's existing RPCs, **only while subscribed**: one shared
schedule per `(host, feed)` at v6's 3 s cadence (`GitStatus` at the status
reducer cadence), cancelled on the last unsubscribe. The attention poller
follows `Attention.Watch`'s lifetime, so it runs while the client has any
open workspace on that host, on screen or not: it polls the chat and worker
RPCs v6's mirror poll uses for pane state (`ListClaudeChats` through
`claude_chat_snapshot`, and `ListWorkerSummaries`, M2) every 3 s, derives
`SessionAttention`, forwards the retained close UIDs, and feeds the local
agent's per-viewer notifier for that host. A host with `attention_v1` alone
also uses this adapter. The relay selects one source per host. It stops when the last open workspace on that host closes. Find on a
host without `find_v1` shows **Update agent** (a full-list-only agent cannot
serve paged search). Mutations and runtime actions need the host's current
capability.

**Health.** `Hosts.Watch` gives connection state per host. On failure the
host identity stays the same, the affected views show their last data as
stale, and writes are disabled with "<host> unavailable".

**Deleted** (slice 5): `start_mirror_poll`, `poll_mirrors_for` and its job
body, `watch_host_catalogs`, `remote_catalog::subscribe` and its OS thread,
`poll_activating_mirror`'s polling, the remote handshake bookkeeping, and the
`IngressPoll` loop in `task_host_mirror.rs`.

## 5. Slices, in order

Each slice is one PR, correct on its own. Each lists the tests that fail if
the slice is reverted. **No slice moves persistent data.** Status, the Find
index, attention, notices and mirror state are all process memory in v6
and stay so; the only persisted inputs (`notifications.needs_you`, connection
rows, catalog rows) were moved by Stages 3 and 4.

| # | Slice | Content | Tests that fail on revert |
|---|---|---|---|
| 0 | Re-pin and baseline | Match `origin/v6`, re-pin every reference, verify each prerequisite and report any §1.6 row still present. Pick the largest checkout on the gate machine. Set up the bench agent's launchd label from the installed plist (§3.2). Record v6 baselines for §3.2, Stage 4's `relay_bench` throughput, and v6 agent plus GPUI idle CPU over 120 s (§3.5) | none (measurement PR or checkpoint note) |
| 1 | Agent `Repo` feeds | `A/repo_feed.rs`: `CheckoutFeed` with the `C/status.rs` reducer, worktree collection, branches, diff, review, aggregate review, `WorktreeAction` with the moved checks. Capability `repo_feed_v1`. `GitStatus` and `GitDiff` stay for older clients | `repo_feed_shared_by_two_clients` (one collect, one delta each); `repo_feed_last_unsubscribe_stops_git` (process counter); `repo_feed_cadence_matches_v6` (reducer intervals for dirty, clean, focused, input, wake); `repo_feed_no_change_no_delta`; `repo_feed_slow_subscriber_reset`; `repo_diff_stale_revision_aborted`; `worktree_action_keeps_task_protection` (remove of a task worktree refused as today); principal table rows for `Repo` |
| 2 | GPUI repo cutover | `owner.rs` `CollectStatus` and review → `Repo`; G1 clock deleted; G5 → `SetDemand`; `git_view.rs` worktrees and actions → feed and `WorktreeAction`; review crate → `Review`/`AggregateReview`; task form → `ListBranches`; Work overview → `WatchBranches`; G12 from catalog; G13 from agent session metadata; G15 deleted. Guard (below). Bench bar for repo | `gpui_repo_guard` (§5.1); `git_sidebar_hidden_holds_no_stream`; `inactive_workspace_no_repo_stream`; `work_overview_hidden_no_branch_stream`; `repo_bench` (gate machine, recorded) |
| 3 | Agent `Find` service | Partitioned snapshot, `Query` (with cancellation checks), `Watch`, `WatchOverview`, `Rank`, `SetRankingKey` into Stage 4's credential store, `ranking` readiness row; facts and task links joined on the agent; phone listing and history from the snapshot (F16, F17). `ListChats` unchanged in this slice | `find_query_never_walks` (walk counter stays 0 across 100 queries); `find_query_releases_mutex` (an update and an admission lookup proceed while a slow query filters); `find_paged_large` (10,000 entries, 200 per page, stable across an update by revision); `find_cursor_gap_reset`; `find_watch_changed_ids_only`; `find_missed_watch_event_recovered_by_safety_walk`; `find_burst_coalesced` (100 file events → one update); `find_query_cancelled_stops_filter` (a dropped query stops within one 1,000-entry chunk); `phone_listing_no_walk`; `find_rank_owner_only`; `ranking_key_stored_redacted` (0600 agent copy, absent from listings, logs and errors; the launch environment is never read); `ranking_key_missing_visible` (no key gives `key_missing` readiness and a typed `Rank` error, never a silent empty ranking) |
| 4 | GPUI Find cutover; `ListChats` retired | **Preconditions:** the ranking key is in both Macs' agents (owner action, D5), and both Macs install this slice together (D4). `find_sidebar.rs`, `data.rs`, Work load, strip titles, overview, picker recents and remote Find → `Find`, with the remote debounce and supersede rule (§2.3); ranking state shown in Find; Settings ranking key field; F14 → `GetPlanLimits` and `GetUsageReport`; deferred Claude history → `ClaudeChatHistory`; terminal restore → exact `Find.Query`; GPUI index, `attach_facts` and preview readers deleted; `ListChats` handler → "Update GitTerm". Guard. Bench bars for Find | `gpui_find_guard`; `list_chats_retired_update_required`; `find_hidden_sidebar_no_stream`; `strip_titles_without_index`; `terminal_restore_finds_unindexed_transcript`; `usage_report_matches_v6`; `overview_shows_pending_question`; `overview_lists_uncatalogued_running_chats`; `wider_scope_hints_match_v6`; `remote_find_supersedes` (10 keystrokes 30 ms apart: at most 3 host queries complete, every superseded one is cancelled on the host, only the last text renders); `find_ranking_off_shown` (key missing: Find shows the ranking-off state); `find_bench` (gate machine, recorded) |
| 5 | Mirrors | Host `WatchWorkerSummaries`; local `Hosts.Watch` and the older-host poller on demand, with the attention poller on `Attention.Watch`'s lifetime; GPUI M1–M8 replaced by relayed streams; catalog and worker demand follow visible views, and Attention supplies live busy state and explicit closes for all open mirrors; `task_host_mirror.rs` loop made event-driven | `remote_views_hidden_no_streams` (catalog, worker and repo streams drop when the remote workspace leaves the screen; `Attention.Watch` stays); `older_host_poll_only_while_subscribed` (view feeds stop on last unsubscribe; the attention poll continues while a workspace on that host is open and stops when the last one closes); `relayed_stream_count_within_cap` (the §4 worst case opens 142 streams with no `ResourceExhausted`); `remote_rename_and_loss` (same host identity, stale marking); `incompatible_capability_update_agent`; `credential_rotation_reattaches` (Stage 4 relay); `stale_destructive_request_refused` (a worktree remove at an old revision gets `Aborted`); `task_mirror_no_poll_sleep` (no timer wakes with an idle stream) |
| 6 | Attention | `AttentionService` with a `NeedsYouNotifier` per viewer, PTY title tracker on the existing `Processor`, `Watch`, `SetFront`, `SetNotify`, `Visit`, `Ack`, cursor-only replay, parked-return notices, front-task acknowledgement; GPUI N1–N9 deleted and N12 no longer called; `UNUserNotificationCenter` presenter in GPUI with delegate, launch-time authorization and the denied state; client-lifetime `Attention.Watch` per host with an open workspace; tab markers and pulse from `SessionAttention`. Bench bar for the title tracker | `attention_timing_parity` (the three existing `attention_notifications` tests replayed through the service, per viewer, with the same clock); `laptop_notified_for_hidden_mini_workspace` (a laptop client with a mini workspace open but another workspace on screen, and the window minimized, receives a notice when a mini chat needs input; repeated against an older mini host through the attention poller); `front_is_per_viewer` (viewer A fronting a chat suppresses A's notice only; viewer B still gets it); `relayed_viewer_reconnect_no_duplicate` (a relayed viewer that reconnects with its cursor and stable `viewer_id` gets each notice once); `replay_only_with_cursor` (a resume with a cursor replays unacknowledged notices under 10 minutes old; a cold `Watch` with no cursor replays none; edges in the first 5 s of a cold viewer are swallowed, as v6); `mute_is_per_client` (viewer A muted, B not: only B gets notices; and a client whose own host setting is off presents nothing from any host, including a host that still sends); `attention_replay_expiry`; `parked_return_bypasses_notifier`; `front_task_ack_once_per_change`; `hidden_chat_no_attention_ingest`; `title_tracker_uses_processor` (an OSC 0/2 title on an ordinary and a worker session gives one observation per change, and the reader has no second scan); `title_tracker_bench` (gate machine, recorded: the §3.2 bar); `notification_presenter_never_requests_at_notice` (fake center: no authorization request on a notice; one at launch with the setting on, one on enabling it); `gpui_attention_guard`. **Real-bundle checks on the gate machine** (recorded in the PR, signed with the stable signing script): `bundle_banner_while_frontmost` (a notice posted while GitTerm is frontmost shows as a banner: `willPresent` called and the notice listed in delivered notifications); `bundle_authorization_at_launch` (with status not determined, the request is logged at launch with the setting on, and at enable with it off; never at a notice); `bundle_denied_state_visible` (after denial, the settings row shows the denied state and **Open System Settings**); `bundle_authorization_survives_two_installs` (two consecutive installs keep `authorized` with no prompt) |
| 7 | Audit | Agent-down trace of the repo, Find, mirror and notification UI against isolated roots (`GITTERM_V6_CONFIG_DIR`, `GITTERM_V6_AGENT_CONFIG_DIR`, `GITTERM_GPUI_CONFIG_DIR`); the idle budgets and the gate-machine idle CPU comparison (§3.5); Done checklist ticks | `stage7_agent_down_trace`: no collection job, watcher, subprocess or delivery loop starts in GPUI, with a negative control (a test build re-enabling one deleted poll must fail it); `agent_idle_cpu_budget` (counters, 90 s); the 71-pane budget; idle CPU after ≤ before (gate machine, recorded) |

### 5.1 Guards

Source guards in the style of `tests/workspace_catalog_guard.rs`, over
`gpui/crates` (tests and `*_tests` directories excluded), each with a fixture
that proves it fails:

- **repo:** no `git_status::collect`, `git_diff::`, `git_facts::`,
  `task_worktree::`, `workspace_overview::refresh`, `worktree_follow::`,
  `review::collect`, `git2::`, or `Command::new("git")`.
- **find:** no `find::shared_local_index`, `chats::load_preview`,
  `chat_facts::attach_facts`, `plan_limits::latest_codex_limits`,
  `api.typesafe.ai`, or provider transcript root literals.
- **mirrors:** no mirror-owned threads or runtimes, recurring timer or
  unary snapshot loops in the remote view, host-health, Attention or
  task-mirror code. A retry backoff and a one-shot readiness deadline can
  wait without polling. A fixture rejects a loop that fetches a chat snapshot
  on a fixed timer.
- **attention:** no `NeedsYouNotifier`, `post_notification_script`,
  `post_needs_you_notification` or `osascript`.

`C/attention_notifications.rs`'s posting functions (`post_*`,
`needs_you_notification_script`) are **not** moved into the root crate,
which the agent links. They still live in core after Iced removal because GPUI calls them.
The attention guard keeps GPUI from calling them, and an agent
guard over `src/agentd` forbids them too, since the agent presents nothing.
The notifier and title classifiers stay in core.

### 5.2 Slice 1 record (12-17)

- Baseline `05b2f926` merges v6 `f601ddd5` (#511). Slice 1 uses Stage 3
  admission, the existing local-owner device proof and the existing task
  store authority.
- The shared bearer reads canonical catalog checkouts. A verified local
  owner can also read a linked worktree registered to one of that
  workspace's admitted repositories, preserving local worktree follow.
  Worktree actions require that verified local owner. Removal rechecks
  task ownership and the published revision. A force retry requires a
  prior force-eligible failure. Adoption writes the existing ready task
  record once and returns its task ID.
- The feed carries the v6 status groups, worktree counts and branch
  metadata. Work rows carry status counts, base and upstream divergence,
  timestamps and missing-checkout state. Aggregate review carries the
  existing commit, turn, file and viewed-mark inputs. Scoped diff and
  review reads refuse paths escaping the checkout.
- At 70 panes across eight checkouts, there are at most eight checkout
  collectors for that workspace. The status reducer runs per due
  checkout, Git and delta construction run on a blocking worker, and
  each outbound status delta describes that checkout's changed rows.
  Demand updates touch pending viewers of that feed. The last
  unsubscribe removes its schedule. The feed reads no chat events, so a
  10,000-event chat adds no per-collect cost. Work feeds share a schedule
  for the same requested branch set and retain up to 256 changes.
- Baseline run exited 101. `repo_feed_shared_by_two_clients`,
  `repo_feed_no_change_no_delta`, `repo_diff_stale_revision_aborted`
  and `repo_feed_shared_cannot_remove_worktrees` failed with
  `Unimplemented` on the merged agent. All four pass with the Repo
  service. The targeted suite also covers final unsubscribe, the v6
  reducer cadence, slow-subscriber reset, resumed stream demand,
  task-managed removal, branch snapshots, checkout and principal
  admission, and an aggregate-review symlink escape.
- Gate-machine measurements remain assigned to slice 2. D8 remains
  approved for slice 6.

#### Slice 1 code review fixes (12-25)

- `repo_feed_nested_plain_folder_runs_zero_git_and_detects_init` admits a
  workspace folder inside a parent repo. It checks the non-repo snapshot
  and counts zero Git launches, then initializes the folder and receives a
  repo status delta on the same stream at the 20-second non-repo poll.
  Previously the Git status collector
  would discover and scan the parent, and the root mismatch ended the feed.
- `repo_feed_slow_worktree_sweep_publishes_status_and_stops_without_demand`
  holds up a linked worktree's status read. A combined subscription gets
  its status snapshot and a changed-file delta while the sweep is blocked.
  It then receives all worktrees, including the linked checkouts whose
  `.git` is a file. On the next sweep, dropping worktree demand while
  retaining a status viewer stops collection before the next checkout.
  The original combined job and stream readiness gate held back status.
- `repo_feed_slow_removal_keeps_task_driver_responsive_and_reserves_path`
  pauses a verified owner's removal before Git runs. The task driver
  answers an unrelated list command and refuses adoption and creation
  using the reserved path. Removal finishes through the driver and the
  same request ID replays its receipt. Awaiting removal inside the driver
  previously held all of those commands behind it.
- `repo_feed_review_marks_escaping_symlink_and_continues` receives
  truncated rows with empty patches for both a resolvable and an
  unresolvable escaping link, followed by the ordinary file's patch.
  Previously a containment or path resolution error ended the stream.
- `repo_feed_kills_hung_git_and_allows_reconnect` runs a stub Git that hangs
  in status. It checks that the injected test deadline kills the child and
  the same stream receives a snapshot after Git recovers. A status failure
  after a good snapshot retains that snapshot and recovers on the next poll;
  a deleted checkout still ends its streams. Checkout status and worktree
  sweeps use a separate 120-second deadline to catch hung Git processes,
  while the Work rows keep their existing `GIT_TIMEOUT`.
- `repo_feed_sweep_timeout_keeps_previous_row_values` starts with a populated
  linked-worktree row, times out a later row status read, and checks that the
  last available/count values remain published. Rows without a previous value
  stay unavailable.
- Across 70 panes and eight checkouts with steady demand, the feed
  schedules at most one status read and one sweep per checkout at a time.
  Sweeps reuse the collected status for the current checkout and stop
  before the next worktree when demand ends. Any in-flight Git command
  still has its deadline. Status and delta construction stay on blocking
  workers. Status-only subscribers receive no sweep updates, and chat
  history size adds no collection work.
- Focused regression coverage checks hung-status recovery, post-snapshot
  recovery, sweep-row retention, and deleted-checkout teardown on the same
  feeds that exercise those behaviors.

### 5.3 Slice 3 record (12-25)

Slice 3 resumes on `f2f60e14b6e7f240e39f7ddfaf111ade361e4da9`. The Stage 4
credential store and Stage 6 subsystem readiness prerequisite are both
present on this base, which supersedes the slice 0 implementation gate
for this slice.

| Contract | Reference at `f2f60e14` |
|---|---|
| Single owner, background registration and permanent last release | `C/find_index.rs:63-143,348-355` |
| Native epoch, five-second floor and 60-second recovery | `C/find_watch.rs:14-16,76-127`, `C/work/pr_watch.rs:633-649,678-709`, `A/pr_watch.rs:11-44,141-168` |
| Joined facts and task links | `C/work/pr_watch.rs:1223-1305,2051-2065,2082-2113`, `A/server.rs:1138-1211` |
| Phone listing, recent-history authority and running fallback | `C/remote/phone/agent_host.rs:601-657,673-738`, `C/remote/phone/phone_http.rs:950-1069,1246-1261` |
| Existing ranking and overview request inputs | `S/find_sidebar.rs:656-834,4009-4098` |
| Stage 4 credential writer and active store | `A/stage4/connection_credentials.rs:121-138`, `A/stage4/host.rs:297-309`, `A/state_handoff.rs:214-251` |
| Stage 6 readiness transport | `proto/gitterm/agent/v6/agent.proto:87,786-791,897`, `A/server.rs:788-800,1475-1479`, `A/task_host.rs:1100-1187` |
| Existing full-host listing | `A/server.rs:1729-1736,2894-2936` |

- The PR discovery pass publishes the joined rows, task links and workspace
  and checkout partitions. Query clones the publication handle and filters
  on a blocking worker, checking cancellation every 1,000 candidates. A
  query already in flight keeps its original rows. A new request carrying
  an obsolete cursor gets `Aborted` with the current revision.
- Watch coalesces one pending publication per stream. It sends scoped
  changed IDs for a consecutive publication, and a reset when the client
  skips a publication or changes agent epoch. Phone recents and non-running
  history read the existing published index. Running history keeps the
  transcript lookup fallback.
- The Stage 4 Connections store writes `service:typesafe-ranking` with its
  existing 0600 atomic writer. An inactive Connections store leaves the
  ranking row at `key_missing`. Setting the key requires the active handoff
  and a verified local-owner TLS channel. The relay forwards Query, Watch
  and WatchOverview using the shared bearer. The ranking calls stay local
  to the verified owner.
- At 70 panes the index has the same registered owner and safety schedule.
  An unchanged safety pass emits no publication. With zero subscribers
  there are no Find requests, overview timers or watch delta calculations.
  At an index publication, partition construction is proportional to the
  rows and their scope memberships. Each page encodes up to 200 rows and a
  host text query may inspect the full 10,000-row snapshot. A 10,000-event
  chat adds no per-event Find work. Overview reads only requested
  transcripts on blocking workers, reusing the previous Claude tail
  offset within each visible stream.

The isolated `find_bench_10000` fixture, with 100 samples per case, measured
agent-side p95 of **0.155 ms** for an unfiltered 200-row page, **2.048 ms**
for a full no-match filter, **2.252 ms** while updates were being published,
and **0.084 µs** for taking the snapshot handle. These readings include
blocking-worker dispatch for the page cases. The gate-machine and relay
latency comparisons remain in slice 4.

The slice tests ran with `TMPDIR` under the macOS `/tmp` symlink and
exited 0:

- `find_query_never_walks` checks zero walks across 100 queries with an
  unpublished transcript on disk. `find_query_releases_mutex` pauses
  filtering while an index update and path admission lookup finish.
- `find_paged_large` reads 50 ordered pages, checks an in-flight snapshot
  across publication and requires a typed stale-cursor error for the next
  request. `find_query_cancelled_stops_filter` observes at most one
  1,000-entry chunk after dropping the query.
- `find_cursor_gap_reset` exercises skipped revisions and restart epochs.
  `find_watch_changed_ids_only` checks host and scoped invalidations.
  `find_missed_watch_event_recovered_by_safety_walk` and
  `find_burst_coalesced` exercise one safety publication and one update for
  100 transcript events through the existing gate.
- `phone_listing_no_walk` returns the published recent row even when a
  request-triggered walk would fail. `find_rank_owner_only` checks verified
  TLS owner access and rejects shared and unproven callers.
  `ranking_key_stored_redacted` checks the 0600 entry, idempotent retries,
  the listing and file-read boundaries, and a fixture key supplied only
  in a child launch environment. `ranking_key_missing_visible` checks
  Handshake, WatchTasks and the typed Rank response.
- `find_shared_transport_and_relay_keep_host_scope` reads a chat outside
  the catalog and a requested overview through the relay, then verifies the
  relay refuses a key write. `find_overview_refuses_transcript_symlinks_outside_home`
  checks that a transcript link cannot escape the existing home boundary.

The prerequisite checks `list_is_redacted` and
`stage6_subsystem_bind_error_scoped` each exited 0. The known watcher
flake `repeated_atomic_config_saves_never_restart_stream_or_dirty_unrelated_domains`
also exited 0 when run alone. Root and GPUI formatting, Clippy with
`-D warnings`, the fixture-agent build and both full suites exited 0.
GPUI used this tree's rebuilt fixture agent. The isolated 71-pane budget
exited 0 with 20 attention pulses, two base clock ticks and 22 raw spine
renders over ten idle seconds. The two initial Repo timing failures and
the Stage 6 transfer timeout passed in isolation and in the full root
rerun.

### 5.4 Slice 6 agent half (12-25)

The macOS agent serves `attention_v1` on the verified-device owner listener
and on the shared desktop bearer listener, including all five RPCs through the
Stage 4 relay. The phone routes and APNs policy stay independent. The service
feeds the existing notifier once per viewer on a changed observation. It
keeps notice IDs across valid resumes and gives each Watch a scoped snapshot.
Clients echo the entire cursor, including the opaque viewer history ID.
`SetNotify` and `Ack` carry request IDs per §2.1, as do `SetFront` and `Visit`.

Chat inputs come from original agent events. Task and delegation inputs come
from changed commit slots, and worker live inputs reuse the task host's
publication. OSC 0/2 titles come from the ordinary mode parser and the existing
worker screen parser. Parked-return notices follow the committed running-park
wake and use the v6 bypass for finished and failed wakes. Only a live viewer's
`SetFront` can acknowledge a task, on a front-task change. The acknowledgement
runs on a blocking worker. This slice needs no desktop notification sender or
additional timer. Detached viewer expiry is checked on access and observation
changes.

**Agent review fixes.** A delegation result can establish its parent chat
from an admitted catalog tab after an agent restart. If a commit arrives
while the catalog is unavailable, the next Watch or commit with a good
catalog reseeds task projections from the store. `SetFront` publishes focus
before waiting for the executor. Session-only focus changes skip the task
executor lock, and task acknowledgements recheck focus once they have it.
Focused coverage exercises reducer transitions, viewer replacement and
scope resets, the 16-viewer cap, overflowing streams, device revocation,
the live PTY spawn paths, and a parked terminal's committed wake.

All 27 Attention tests passed with temporary files under `/tmp`.
The default and Excalidraw root suites, formatting, build, and both Clippy
feature sets exited 0. Earlier full-suite attempts hit failures in legacy
ACP adoption and Repo feed deadlines. The affected tests passed in
isolation, and the starting commit reproduced the Repo feed reconnect
deadline failure under its agent library suite.

At 70 panes and a 10,000-event chat, output text does no attention reduction.
A relevant chat event updates one session, and only changed wire state
publishes a session delta. A changed notifier input evaluates the full set of
authorized targets per viewer (around 100 targets × up to three ordinary
viewers). None of that work redraws a pane in this slice.

**Laptop measurement.** `title_tracker_bench` passed on a MacBook Pro with
Apple M5 Max using the Stage 4 70-stream, 256 MiB PTY harness. The samples
interleaved tracking off and on, with one warm-up and five measured pairs per
route. Throughput and frame latency are medians of the five runs.

| Route | Throughput off / on | On relative to off | Frame p95 off / on | Added p95 |
|---|---:|---:|---:|---:|
| Direct | 38.78 / 39.31 MiB/s | 101.37% | 1.252 / 1.196 ms | −0.056 ms |
| Relay | 37.87 / 37.81 MiB/s | 99.86% | 1.483 / 1.512 ms | +0.029 ms |

The mini gate and laptop-to-mini run remain part of cutover verification.

**Review throughput reruns (12-25).** The revised branch measured 33.74 and
33.71 MiB/s with title tracking on over the relay. The starting commit
`bcb49892` measured 33.30 and 33.95 MiB/s in the same native test environment.
All four runs passed the p95 latency limit and missed the 98% relay
throughput ratio. The revised branch measured 95.94% and 96.08%, compared
with 86.61% and 97.77% for the starting commit. The absolute relay throughput
with tracking on stayed within the range measured on the starting commit.
On a later run with lower host load, direct and relayed throughput reached
43.34 and 39.33 MiB/s with tracking on. That run added 0.032 and 0.007 ms
to p95 latency and exited 101 at 97.95% direct and 97.92% relay against the
98% ratio.

**Desktop cutover checks.** `laptop_notified_for_hidden_mini_workspace` including
the older-host fallback, the presentation half of `mute_is_per_client`,
`hidden_chat_no_attention_ingest`, `notification_presenter_never_requests_at_notice`,
`gpui_attention_guard`, and the standing
`idle_redraw_tests::big_workspace_attention_pulse_budget`. Run
`bundle_banner_while_frontmost`, `bundle_authorization_at_launch`,
`bundle_denied_state_visible`, and `bundle_authorization_survives_two_installs`
on the signed gate bundle.

### 5.5 Slice 2 relay and laptop fixture record (12-25)

- The local agent relays Repo reads and advisory demand to the owning host
  with the shared bearer. Worktree actions remain local. The relay test uses
  separate local and upstream catalogs and an unfocused checkout stream.
- The checkout starts with the existing Wake intent so the first snapshot
  arrives immediately with the Git sidebar closed. The recurring hidden
  cadence is unchanged. At 70 panes across eight active checkouts the
  initialization runs at most once per checkout feed lifetime. It does not
  read the transcript or notify views.
- Task-pane and notification labels use the saved catalog tab's checkout.
  A legacy test fixture still exercises the historical local label reader.
  Label resolution is a catalog lookup per pane at roster synchronization.

Run the isolated macOS fixture with an OS-assigned loopback listener:

```sh
fixture_tmp=$(mktemp -d /tmp/tru150-repo-bench.XXXXXX)
TMPDIR="$fixture_tmp" RUST_TEST_THREADS=4 nice -n 10 scripts/cargo.sh test -j 3 \
  -p gitterm-v6 --lib repo_bench -- --ignored --nocapture
```

The 3,000-file fixture measured these laptop p50/p95 times in milliseconds
over 50 samples after five warm-ups. The direct and RPC paths were
interleaved. The delta clock starts when Git status collection returns on
the agent, and ends on client receipt.

| Path | Direct p50 / p95 | Agent p50 / p95 |
|---|---:|---:|
| First clean status | 15.724 / 17.622 | 16.240 / 18.432 |
| Diff | 3.729 / 4.155 | 7.157 / 8.161 |
| Status delta after collection | | 0.287 / 0.338 |

The fixture command exited 0. The designated mini checkout and its isolated
launchd fixture are required for the §3.2 gate, including the laptop-to-mini
comparison. That initial run preceded the GPUI client changes below.

#### Slice 2 GPUI round 2 (12-25)

The GPUI checkout subscription set follows the active workspace and deduplicates
saved checkout paths. The changes sidebar uses the active status subscription,
including when the sidebar is hidden. The Worktrees mode and Tasks rail request
worktree fields only when shown. Work opens one branch stream for the selected
overview after resolving its checkouts through Repo. Closing the view drops its
RPC task. Reconnection preserves the last projection and restores the current
snapshot. Section 1.6 lists the remaining desktop Git calls covered by the
guard.

At 70 panes across eight checkouts, status collection has at most eight agent
feeds. A changed status can update the active Git sidebar, the session strip
when its branch changes, and a visible Review pane. Branch deltas update the
Work sidebar's changed rows by checkout. Review uses the checkout path and
the last file-status revision to decide when to reload. Work opens up to four
concurrent worktree discovery reads when its interest changes. The client does not read
chat history to follow a checkout. On the agent, only completed tool calls
with candidate paths trigger worktree resolution, on a blocking worker. The
unchanged 71-pane budget passed in the first GPUI round-two verification.

The same laptop benchmark command exited 0 again. The p50/p95 values in
milliseconds were **20.868 / 24.986** direct and **22.560 / 26.045** through
Repo for first clean status, **4.389 / 5.233** direct and **8.561 / 9.679**
through Repo for diff, and **0.381 / 0.506** for delivery after collection.
Section 3.2's designated mini and laptop-to-mini runs remain coordinator work.

##### Round 2 deviations

The standalone review command uses the Live agent and requires a catalog
checkout. The branch review picker offers local references and advertised
upstreams. A successful adoption creates the agent-owned task record; the
current receipt does not provide an agent operation for reassigning existing
desktop session anchors. Work documents use catalog paths and the visible
overview's streamed branch ownership for checkout grouping. A saved chat
without an explicit checkout resumes in the most specific catalog repo that
contains its saved folder, or in the saved folder if the catalog has no match.

#### Slice 2 GPUI round 3 (12-25)

The selected checkout supplies status for the active tab, with last status
retained by the workspace reducer on tab switches. The earlier subscription
to every saved checkout produced 32 launches/minute in the Git and hidden
scenarios. Work branch subscriptions change with their checkout or catalog
scope. Edit counts, activity times and owner labels update the corresponding
rows locally. A 20-edit regression observes zero extra agent branch status
launches. A catalog grant change closes and replaces affected view streams.
The Worktrees test probes its actual agent subscription before and after hide.

The review picker includes remote-only refs. The review pane defers stale
revisions until the next status snapshot. The catalog connection triggers
a fresh capability handshake after reconnecting. Adoption records eligible
catalog tabs as task sessions and persists their bindings through the
desktop catalog writer. An open center terminal from an older layout enters
the catalog before adoption, retaining its caller and tab selection. Work
documents scan the listed repos and their
registered worktrees on a blocking worker, including unowned checkouts.
The local owner can read a repo named by a saved tab outside its workspace
repo list. The shared bearer and phone policies still use their existing
admission rules, and that tab grant excludes worktree mutations.

Work uses the branch-list request's lightweight topology response to find
registered checkouts. The 20-repo fixture starts in 61 Git launches against
the existing 101-launch limit. A desktop hidden for three simulated minutes
launches zero Git processes. The previous Repo discovery fetched per-checkout
status during topology discovery and used 121 launches on startup.

The launch benchmark uses a headless shell and an isolated agent. Both
processes run Git through the same counting wrapper. The fixture uses eight
repos, 100 owned branches, and 20 saved tab folders. Each scenario settles for
160 seconds, then counts launches for 60 seconds. The edit case changes the
same checkout's chat-summary edit count once per second. The baseline uses
the shell and agent at `a433c327` in a disposable archive, with the same
fixture and the former Work refresh queue wired to the benchmark summary input.

| Scenario | `a433c327` | Repo cutover |
|---|---:|---:|
| Work shown, idle | 425 | 400 |
| Work shown, one chat edit per second | 3,962 | 391 |
| Git sidebar shown | 2 | 2 |
| Sidebar hidden | 2 | 2 |
| Work shown, one saved tab opened (round 4) | 8 | 0 |
| Work shown, one terminal `cd` in the same checkout (round 4) | 10 | 0 |

The first four rows are launches per minute from round 3. The final two
count launches for one interaction, from the settled Work snapshot through
the catalog acknowledgement and three seconds of delivery. The before
measurements used the archived `a433c327` shell and agent, the same eight
repos, 100 branch checkouts and 20 saved tabs, and the benchmark adapter for
the old Work refresh queue. Both revisions applied the tab edit through the
desktop writer's normal acknowledgement. All benchmark invocations exited 0.
To run the fixture:

```sh
fixture_tmp=$(mktemp -d /tmp/tru150-repo-launches.XXXXXX)
export TMPDIR="$fixture_tmp" RUST_TEST_THREADS=4
nice -n 10 scripts/cargo.sh build -j 3 --bin gitterm-v6-agent
GITTERM_V6_FIXTURE_AGENT="$PWD/target/debug/gitterm-v6-agent" \
  nice -n 10 scripts/cargo.sh test -j 3 --manifest-path gpui/Cargo.toml \
  -p gitterm-gpui-shell --lib repo_launches_per_minute -- --ignored --nocapture
```

The interaction benchmark uses the same command with
`repo_launches_on_tab_changes` as the filter.

The round 3 `repo_bench` rerun also exited 0. In milliseconds, clean
status measured 48.151/65.443 p50/p95 direct and 49.171/63.595 through
the feed. Diff measured 3.419/3.630 direct and 6.647/7.046 through the
agent. The post-collection status delta measured 0.307/0.337.

Standalone `--review-repo` still requires a Live catalog checkout. Review
of an unlisted checkout in the standalone viewer needs a scoped agent
admission path. Adoption promotes older center terminal tabs. Legacy bottom
console entries remain a separate inventory and do not gain a task binding.

#### Slice 2 GPUI round 4 (12-25)

The Repo scope generation follows workspace grants. Catalog tab edits leave
that generation and the Work branch snapshot in place. Changes to Work's saved
chat links still rebuild its summary. The selected status watch retries after
an out-of-workspace folder is saved. An active terminal directory change
checks the repository identity through the agent's head-only Repo request
and keeps the status watch when the checkout matches. The agent's blocking
checkout resolution is bounded by path depth. It has no chat-history
dependency at 70 panes and 10,000 events.
Changing the saved sidebar mode to Git closes the visible Work stream.

The 20-repo agent branch feed used 250 Git launches over three minutes
against the existing 540-launch visible refresh limit.
The saved-tab principal tests exercise the desktop bearer, relay, and phone
boundary. Review opts in to remote refs. Chat reads HEAD directly. A tab
with an explicit checkout can show that checkout's name inside the
workspace home, including a checkout absent from the repo list.

The `a433c327` adoption loop visited every mounted workspace and pane,
including mounted parked workspaces. The owner includes mounted parked tab
IDs in its adoption request. The agent checks those tabs against the
adopted worktree, and the desktop attaches the receipt to surviving tab
identities. A parked row with no mounted pane stays outside the request.

`f4_fresh_conversation_invalidates_previous_title` passed ten isolated
runs. The earlier full-suite timeout followed a completed fixture turn and
was treated as load-sensitive. A separate earlier run failed catalog
activation because the sandbox denied `/bin/ps`.

### 5.6 Slice 5 agent half (12-25)

`GitTermAgent.WatchWorkerSummaries` uses the host's existing worker row and
provenance checks. Workers are selected by catalog workspace UID. A worker
cursor is bound to the selected grants, and a gap or scope change requires a
fresh snapshot. The task owner seeds a narrow index once, then uses the
committed task and delegation slots. A commit that changes no worker row
publishes nothing. The reverse index follows a task update to its associated
delegation rows and wakes only the affected workspace partitions.

Seeding is one pass through the tasks and 2,800 delegations in the real 28 MB
store, retaining worker summaries and provenance instead of copying task
documents or serializing the store. A commit processes its changed slots and
the delegation slots linked to changed task summaries. An ordinary one-row
commit touches one partition and no unrelated subscriber. A subscriber
projects only its selected snapshot or the rows in a retained delta.
Provenance checks and wire projection run on a blocking worker. The event
cost is independent of 70 open panes and the length of a 10,000-event chat.

`Hosts.Watch` watches connection IDs from the Stage 4 store, and health and
handshake data from the same relay channel used by remote calls. It does a
demand-driven handshake on watch open and after relay traffic reaches a new
socket or succeeds while the row is unavailable, including legacy terminal
traffic. It retains the last capabilities on loss. A down row has one shared
retry while watched, starting at 1 s and doubling up to 60 s. The retry stops
on recovery or the last watch closing. A host that rejects its credential
waits for new traffic, a watch open or a credential change. Credential changes
reattach under the same ID, which Stage 4 binds to its endpoint. A rename or
re-save of the same managed token or credential reference leaves open streams
attached.
Socket-open events wake calls on that host that are still waiting for
headers. Already-attached panes and chat histories are outside that path. A
health change publishes one row to Hosts viewers. Clients
reopen ended streams after a disconnect or credential change and keep their
last visible data until a fresh snapshot arrives.

Older hosts share one demanded worker poll per connection. Attention holds
that worker demand for its own lifetime and polls the older chat listing at
the 3 s cadence. It starts from the worker feed's current sample when one is
already available. Transient worker or chat RPC failures keep the last rows
and the open streams, mark the host unavailable, and back off from 3 s up
to 60 s until success. Permission failures end the affected feed. Attention
observations use the existing per-viewer notifier.
Viewer focus, notice acknowledgement and mute are local bookkeeping. An
older host's worktree actions, branch/worktree inventory, Find and Attention
Visit require an update. Legacy Git status polls use the existing status
reducer and the remote host's existing checkout admission for the requested
workspace. Pre-catalog hosts can supply Catalog Watch rows through
`ListWorkspaces`. A previously sleeping connection does no compatibility
work until a stream subscribes, and last unsubscribe cancels the feed.
A channel opened solely by Stage 7 is released on last close. Calls already
using the Stage 4 relay keep its existing channel lifetime. TLS setup uses a
blocking worker and the relay reuses its configuration for the same target
generation.

| RPC | Verified local owner | Shared desktop bearer on host | Paired phone |
|---|---|---|---|
| `GitTermAgent.WatchWorkerSummaries` | Admitted workspace UIDs, including through the Stage 4 relay | Admitted workspace UIDs on this host | Denied |
| `Hosts.Watch` | Connection health on the local-owner listener | Service absent, including on loopback | Service absent |
| `Catalog.Watch` legacy adapter | Selected connection, admitted legacy workspace rows | Existing Catalog access | Denied |
| `Repo.WatchCheckout` / `SetDemand` legacy adapter | Selected connection, admitted checkout, demand scoped to the opening device | Existing Repo access | Denied |
| `Attention.Watch` / `SetFront` / `SetNotify` / `Ack` legacy adapter | Selected connection, viewer scoped to the verified device | Existing Attention access | Denied |
| `Find.Query` / `Find.Watch` / `Find.WatchOverview` relay | Selected connection, requires `find_v1` | Existing Find access | Denied |

The Stage 4 cap applies to compatibility streams as well as forwarded ones.
Stage 6's local-owner-only `WatchPrs` keeps its existing admission.

**Desktop cutover checks.** Run `remote_views_hidden_no_streams`,
`task_mirror_no_poll_sleep` and the 71-pane idle redraw budget. Check stale
marking and write disablement across remote loss and rename, the Update agent
view for Find, and that re-pairing reconnects views under the same host ID.
Repeat `laptop_notified_for_hidden_mini_workspace` against an older agent and
run the current- and older-host cases of `agent_idle_cpu_budget` at the audit.

### 5.7 Slice 4 record (12-25)

The laptop fixture runs the v6 open and keystroke paths interleaved
with the local-owner TLS path,
with five warm-ups and 50 measured samples. The command also runs the
slice 3 concurrent publication fixture.

```sh
mkdir -p /tmp/tru150-slice4
TMPDIR=/tmp/tru150-slice4 RUST_TEST_THREADS=4 nice -n 10 scripts/cargo.sh \
  test -p gitterm-v6 --lib -j 3 find_bench -- --ignored --nocapture
```

Both round-two benchmarks exited 0. Times are milliseconds. The local
TLS keystroke includes the wider-scope counts request.

| Laptop path | Direct p50 / p95 | Local TLS p50 / p95 |
|---|---:|---:|
| Find open, 10,000 fixture transcripts | 125.506 / 142.911 | 2.054 / 2.575 |
| Find keystroke, full no-match filter | 1.933 / 2.718 | 2.579 / 3.050 |

The in-process agent fixture measured 0.091 ms p95 for the first page,
1.752 ms during a full no-match filter and 1.834 ms during publication
(4.7% added). Taking the snapshot handle measured 0.084 µs p95. These
fixtures ran with FSEvents available and isolated configuration roots.

Round two resolves the F11 title source, terminal restore, F7 deferred
Claude history, F14 Usage reports, overview discovery and wider-scope hints
as recorded in §1.2, §2.3 and §2.7. The ranking input remains masked in the
existing Workspace Settings sheet.

With 70 open panes, a title refresh gathers at most the bound tab IDs and
resolves them with the agent’s ID map. The turn-end gate runs at most once
per 30 seconds. While an untitled tab awaits a publication, a delta with no
pending IDs does not start a lookup. Applying a new title invalidates the
affected pane and strip. A 10,000-entry index adds no scan to strip-title
lookup. Wider-scope counts run only for a visible nonempty search’s first
page and count in the existing blocking, cancellable filter.

The fresh-conversation regression exposed a registration replay that
could replace the mounted local chat with its older saved tab while
Find waited for publication. The local replay keeps the mounted chat
in that slot. The regression checks the title and the pane identity.

The full GPUI shell suite exited 0 with 1,180 unit tests passed and seven
ignored. It also passed its integration and doc tests. The 71-pane idle
budget, the Find contract tests over the enrolled owner listener, the
strict Find guard, both format checks and both all-target Clippy checks
exited 0.

The ranking sheet screenshot uses GPUI’s headless Metal renderer and
Apple text system. The shell’s test-only GPUI Apple dependency enables
that renderer. The lockfile adds the shell’s dependency edge to the
existing package.

```sh
mkdir -p /tmp/tru150-slice4-r3
GITTERM_RANKING_SETTINGS_IMAGE=/tmp/tru150-slice4-r3/ranking-settings.png \
TMPDIR=/tmp/tru150-slice4-r3 RUST_TEST_THREADS=4 nice -n 10 scripts/cargo.sh \
  test --manifest-path gpui/Cargo.toml -p gitterm-gpui-shell --lib -j 3 \
  render_ranking_settings_offscreen -- --ignored
```

Round three adds `find_exact_v1` alongside `find_v1`. The desktop
requires the new capability for round-two fields and the owner Usage
route. Terminal restore waits on agent access while an upgrade is
required. A Claude session is absent only when an exact reply includes
its ID in `checked_ids` and omits it from `present_ids`. A cold lookup
waits for the first published revision and retries once.

Find retains the last answered page and its widening counts while a
new query is pending within the same scope. Overview entries use the
same batched ID lookup as strip titles, independent of the pages in
the sidebar. At 70 open tabs, this looks up the distinct open bindings
on overview admission or when the binding set changes. It does not
walk the 10,000-entry index for tab metadata. Query completion updates
the Find sidebar. Overview stream changes update views showing the
affected overview facts. The selected preview holds its chosen entry
through subsequent page changes. Remote discovery watches are limited
to connected, capable agents.

The opt-in relevance request uses the currently displayed revision,
scope, and backend to score all local matches in 254-candidate batches.
The desktop fetches the visible ranked rows by ID. New Work recents
come from this Mac's host-scope Find query. The ranking field shows
saved-key state from the owning agent's handshake.

GPUI shell tests link the agent only as a dev dependency. The ACP
compile-fail checks run against the production desktop dependency graph
in `scripts/check-agent-only-host-apis.sh`, with a separate positive
control that enables ACP hosting.

The round-three laptop Find fixtures both exited 0. Local owner TLS
p95 was 3.352 ms for opening and 3.659 ms for a no-match keystroke.
The direct comparison measured 173.709 ms and 3.764 ms respectively.
The concurrent 10,000-entry publication fixture measured 2.321 ms p95
for the no-match scan versus 2.256 ms without publication.

The agent reconciles repos when Find publishes changed checkout inputs, a
catalog activates or is replaced, or a committed task or delegation changes
the inputs used for repo attribution. Task and delegation updates compare
those inputs in the committed slots. Status and handoff updates alone do
not schedule a join. Changing the chats, visibility, folder or removal list
of an open local workspace queues that workspace. The desktop sends
`claims_new_chats` with the owner write, including when publication must
finish after a retry. Owned chats determine scope. A claimed workspace
without owned chats includes descendants of chats rooted in its folder.

One detached blocking worker at a time reads the published catalog, Find
entries and committed tasks. It folds linked worktrees, resolves checkout
identities and detects run commands. A blocked probe leaves the catalog
writer and PR watcher free, logs once after five seconds, and does not hold
up agent shutdown. Pending workspaces and the claim state are captured when
the run starts. Changes while it runs stay pending for another pass. Reads
and saves retry starting at five seconds and doubling up to five minutes.
Fresh input replaces the waiting retry. A folder that appears later is
picked up on the next relevant change.

The writer checks the catalog and workspace identities, current eligibility,
chats, folder, removal list and claim state before applying a result. Tab
metadata revisions do not invalidate those inputs. A concurrent checkout
edit that introduces an unresolved alias sends the work back to discovery.
The writer keeps repo settings and manual removals and saves once for a
batch of additions. A result without additions uses no writer command
during normal operation. A save emits the ordinary catalog change for PR
discovery and Find. Its index pass can cause at most one additional join,
which saves and signals nothing. The catalog records which workspace repos
came from discovery so Work can display the automatic-add notice.

The workspace writer publishes paths without probing them. Normalization
needed for legacy repo settings runs in the task publish and backfill
workers. Repo discovery scans the shared entries without copying the index.
A full pass visits eligible workspaces, with one task lookup table for all
of them. A workspace-only pass scans for that workspace. The save and its
catalog delta affect only rows that gained repos, including with 70 panes
open.

The isolated 10,000-chat, 20-workspace, 800-task fixture measured
60–71 ms for full discovery and 4–9 ms for one workspace. Discovery with
no additions sent no writer command. The writer spent 35–114 ms on a save,
including filesystem persistence and publication. The real Find publication test
counted one initial discovery and zero after the resulting index pass,
zero over 60 simulated seconds of a streaming chat, and zero over 60
simulated seconds of worker status and task handoff updates. Both Find
benchmarks passed. Local TLS p95 measured 2.785 ms to open and 3.116 ms
for a no-match scan. The 10,000-entry fixture measured 2.119 ms during
publication and 2.122 ms without it.

The independent R4 plan review approved this split and the input, claim
and retry rules. The coordinator arranges the independent diff review.

The closing round distinguishes a live history reload before the first
transcript entry from a saved chat whose transcript is missing. The former
returns an empty replay, and the latter reports the missing session. The
desktop's saved history tests use the agent client or a fixture client.
After a host has answered, an empty result keeps its no-matches message
while the next query is pending. The desktop build excludes the Repo
fixture scope. A qualified ID can occur at multiple transcript paths.
Ranking and the ranked-row lookup choose the newest copy in the requested
partition by modification time, with the lexicographically first path
breaking ties. The agent carries the chosen positions into label and
snippet building, collapses duplicates before the 254-candidate batches,
and applies the same selection to explicit IDs across the host.

Chat gists come from the agent's tail, the agent's Usage scan runs to
completion after the client disconnects, and `CLAUDE_CONFIG_DIR` comes
from the agent's environment.

Fable approved the R4 plan on 12-25. The coordinator owns the independent
diff review. The visible overview keeps a Find watch for each host with
open chats or shown detached parents. A delta checks only affected IDs
and a reset checks the entire open set for that host. An unsuccessful
lookup waits for the next event. Each host has one lookup in flight and
one pending set of IDs. A busy chat on another host incurs no overview
lookup or redraw. A changed row rebuilds the visible Find facts once
through the existing refresh path, whose local restored-chat digest can
still traverse a visible 10,000-event history. An unchanged row does not
visit that history. For 71 panes the overview exact lookup fits one
request per affected host, and a hidden overview does no exact lookup
work. The strip-title budget keeps its existing test.

The local agent's existing settings stream reports its connection
transitions to Find capability discovery. Recovering access only
publishes an update when the resulting backend or status changes.
Remote Find responds to the connection state and its Find capabilities.
Repeated health updates with the same pair leave the active watches alone.
Pending restores share one Find publication stream for this Mac. Each
does one presence check at a time and waits for publication or an access
change after a failure. The app fixtures cover request supersession at
the host and restore waiting when an OK reply omits the checked ID.

Both Find benchmarks passed after the closing-round merge. Local owner
TLS p95 was 2.814 ms to open and 3.277 ms for a no-match keystroke with
wider counts. The 10,000-entry fixture measured 4.063 ms p95 during
publication and 2.865 ms without publication.

The full root Excalidraw suite passed after the merge, including the Repo
feed reconnect and ACP history-stream tests that failed in earlier
runs. The GPUI workspace passed with 1,192 shell tests and seven
ignored. The strict guards, both workspaces' all-target Clippy checks,
and the 71-pane, visible Work, and churn budgets passed. The new
regressions passed with the default temporary directory and with
`TMPDIR=/tmp`. The release binary and normal dependency graph excluded
the Find fixtures.

For the coordinator, repeat the `find_bench` command on the gate machine.
The launchd-backed `stage7_bench` runner described in §3.2 still needs a
checked-in entry point for the isolated installed-agent and two-Mac
relay comparisons. The local fixture numbers above cover local TLS.
Run `scripts/bundle.sh` and use
`scripts/install-gpui.sh "gpui/target/GitTerm GPUI.app"` on the two Macs
in D4 order once the slice passes its checks. Check the old-client and
old-agent update messages during the gap, and enter each machine's key
in Settings under D5.

### 5.8 Slice 5 desktop cutover, part 1

The desktop uses the local owner's `Hosts.Watch` for connection health and
capabilities. Remote catalog and worker views use the existing relay on
the desktop's shared executor. A visible workspace selects one worker
scope and one host catalog. The workspace picker can also demand catalog
rows. Leaving a view drops its receiver and upstream stream. A host loss
keeps the last rows, renders them as stale and disables host actions that
require current catalog data. The same connection ID can reattach.

Catalog changes apply to the changed rows. Tab metadata is fetched after
catalog events or a workspace activation. Legacy migration completes once
per host identity. Worker deltas change the affected workspace's row map
and notify only its Work sidebar. A one-row worker delta is one
row lookup and one sidebar notification at most, regardless of 70 panes
or a 10,000-event chat. A catalog snapshot is proportional to that host's
catalog. Snapshot decoding, reconciliation and desk-store projection run
off the foreground executor.

The task mirror parks on its event sources. The readiness deadline is
one-shot and the reconnect delay is armed only after failure. Task control
and action replies await their background tasks. `task_mirror_no_poll_sleep`
advances an idle mirror by 60 seconds and then verifies that a worker
snapshot wakes it. Older-host repo and catalog adapters keep their streams
and last samples across transient errors. Only `Unavailable` and
`DeadlineExceeded` change host availability. Verified link recovery wakes
a waiting compatibility feed for one immediate attempt per backoff episode.
A successful RPC resets the backoff and allows another recovery wake.

Visible catalog and worker subscriptions reopen after failures while host
health stays connected. The one-shot delays grow from 1 to 30 seconds.
Part 2 publishes a fresh snapshot within three seconds of opening and
resets the retry delay once the stream has outlived it. A rejected catalog
delta drops that attempt and reopens from a snapshot. Projection errors
keep the host notice and retry queued work on the same schedule without
marking the stream stale.
Changed catalog rows also hydrate non-active views of the visible host.
Workspace activation awaits the first scoped worker stream snapshot with a
three-second deadline before applying a queued close. The terminal launch
handoff waits for the workspace save receipt without a timer.

Closing a chat prompts for confirmation while its Attention or worker
state is unknown. Cached Attention and worker rows remain available while
a watch is reconnecting.

`snapshot_then_failure_backs_off_until_a_quiet_stream_recovers` exercises
the two gRPC watches through repeated snapshot failures, prompt publication
with a retry delay above three seconds, quiet recovery and a prompt
reconnect after the next loss.

A settled render compares borrowed host identity and workspace fields.
It does no serialization or remote configuration cloning for existing
watches. The cost is bounded by visible scopes and configured hosts, with
no pane or chat-history scan at 70 panes or 10,000 chat events. A worker
delta still affects only its workspace sidebar. A catalog delta checks its
changed rows and schedules device projection on the background executor.
Retries close with the view or host connection.

An older local agent shows **Update agent on this Mac** in the workspace
sheet and machine menu, and the workspace action uses the same wording.
The owner-channel fixtures verify that host health resumes after an agent
restart and rebinds to a new device enrollment. Stage 4 enrolls
at startup today, so re-enrollment still follows its restart flow. Its
settings and Work watches also end on revocation, and the presentation
and connection inventory watches hold the session supplied at startup.
A future in-process enrollment flow would need to rebind those clients.

Part 2 replaces the 3 s desktop chat sampler with indexed Attention updates.
A removed row carries no close semantics. The host publishes an explicit
`closed_session_uid` after registry removal commits, including for a chat
that never had a row. A valid cursor replays missed retained closes, and all
snapshots carry the current close set (30 days, at most 1,000, excluding
live UIDs). Ordinary shutdown, restart and a tab move create no closes.
The older-host adapter diffs successful `ListClaudeChats` close sets and
uses the same wire events. A failed poll contributes no sample. Only hosts
with `attention_close_v1` use the native relayed stream.

The desktop uses an open-tab UID index per host for explicit closes. It
queues closes received during a workspace save and resolves each UID after
that save publishes. Duplicate delivery and unmatched UIDs cause no write.
Desktop reconciliation commits only the device view. It detaches the
mounted pane without sending a shutdown command back to the host.

For live adoption, the desktop reads `ListClaudeChats` through its owner
relay once when an open workspace has an Attention row for an unknown UID,
when a remote workspace becomes visible, or when its host reconnects.
Native and older hosts use the same read. Requests coalesce per host.
Hidden adoption installs a saved placeholder, so the bar can show the mark
before the chat attaches. Local agent registration mounts its saved tab
after publication, which preserves the sampler's local adoption behavior.
Unchanged unknown rows wait for a row, catalog or connection change.
`ListDesktopTabs` hydrates saved tabs of the visible workspace. Adoption
retains v6's close and suppression rules. An admitted Claude chat that
needs input before its catalog tab exists has a row and a live chat handle.
The agent fixture reproduces that starting state. The desktop fixture
adopts it while hidden and checks the needs-you mark and one request.

Notifications and mirror views consume the desktop's single `Hosts.Watch`.
A change to `attention_close_v1` ends the prior relay source. The client
keeps the last busy rows through the transition. An unknown Attention event
advances the cursor. Live terminal title state is retained through a gap
between removal and insertion, and is released on explicit stop or exit. ACP
registry closes use the same durable close log as Claude.

With 71 panes and three hosts, a one-session Attention delta looks up just
the selected host, the row and its tab and workspace bindings. It makes no
transcript reads or pane scans. Only chrome that shows a changed marker
invalidates. An unknown row schedules at most one in-flight read on that
host. A matched close saves device views off the foreground executor and
detaches the indexed pane after publication.

The closing round checks three revisions on an adoption snapshot: the
mirror scope, the host connection and the desktop workspace save. A pending
save prevents new reads. The desktop checks the sample before submitting the
edit and the store checks it when the edit reaches the serial queue. A
stale sample restores its scopes so save completion can read again. A
failed read keeps its scopes until another event for that host or its
reconnect. A failed write can also retry at save completion. A newly
registered remote chat handle advances the
save revision before its background write. The desktop resolves closes
received during adoption after the write publishes. Reconciliation uses that host's
current `ListClaudeChats` close set, capped at 1,000 UIDs, to remove
adopted tabs without a catalog tab ID. A tab for an ended conversation
remains resumable. The agent filters expired close records in memory and
persists the prune on the next recorded close.

**Decision H.** A paired-device workspace edit that removes a terminal
from one mirror row and inserts it in another can send **two commits**.
`commit_host_edits` submits a separate `EditDesktopTabs` for each changed
row (`crates/gitterm-core/src/desktop_store/device_views.rs:616` and
`:640`). A host-local multi-row edit goes through one `CommitOwnerEdit`
(`crates/gitterm-core/src/desktop_store/catalog_owner.rs:310`), and the
dedicated `MoveTab` RPC also commits both rows together
(`src/agentd/workspace_catalog/mod.rs:540`). GPUI's explicit cross-workspace
transfer action is for conversations (`gpui/crates/shell/src/work_sidebar.rs:4038`).
Attention retains terminal titles through the two-revision case. On a
permanent desktop close the pane stops the terminal
(`gpui/crates/shell/src/sessions.rs:524`), and the agent releases the retained
state when it handles the stop, before the terminal exit arrives
(`src/agentd/sessions.rs:1293`). A row deletion by itself can represent the
first half of a move.

The mirrors guard scans both GPUI source trees. It checks timer construction
in `loop`, `while` and `for` bodies and follows named calls from timed
loops to known mirror snapshots. Its callsite exceptions cover the
TaskHost stream initialization and drain deadlines, stream backoff,
event-driven demand deadlines, animation clocks, existing local sampling
and finite catalog batches. Outside loop bodies, `schedule_cwd_save`
debounces terminal directory writes and `retry_mirror_projection` schedules
one retry after a catalog projection error. The visible Find overview sample is tracked
separately in Slice 4. Indirect calls through function values, aliases,
ambiguous names, macro-generated loops and cadence implemented outside a
lexical timer loop require diff review.

The default and Excalidraw root suites, the full GPUI workspace suite,
both root all-target Clippy variants and GPUI all-target Clippy on Rust
1.101.0 exited 0. The unchanged 71-pane Attention budget and the mirrors
guard passed. The new mirror, Attention, close and relay fixtures ran
against both macOS's standard temporary directory and `TMPDIR=/tmp`.

On the coordinator's gate machine, run the 71-pane check with
`RUST_TEST_THREADS=4 nice -n 10 scripts/cargo.sh test --manifest-path gpui/Cargo.toml -p gitterm-gpui-shell -j 3 idle_redraw_tests::big_workspace_attention_pulse_budget`.
Run the existing relay and title tracker gates separately with
`RUST_TEST_THREADS=4 nice -n 10 scripts/cargo.sh test -p gitterm-v6 --lib -j 3 relay_bench -- --ignored --nocapture --test-threads=1`
and
`RUST_TEST_THREADS=4 nice -n 10 scripts/cargo.sh test -p gitterm-v6 --lib -j 3 title_tracker_bench -- --ignored --nocapture --test-threads=1`.
Build and launch the signed application fixture on each Mac after its
isolated bench agent and device roots are prepared:

```sh
gate_root="$HOME/gt-gate"
CARGO_TARGET_DIR="$gate_root/target" nice -n 10 scripts/bundle.sh
GITTERM_V6_CONFIG_DIR="$gate_root/desktop" \
GITTERM_V6_AGENT_CONFIG_DIR="$gate_root/agent" \
GITTERM_GPUI_CONFIG_DIR="$gate_root/gpui" \
"$gate_root/target/GitTerm GPUI.app/Contents/MacOS/gitterm-gpui"
```

Exercise current-host loss, rename, re-pairing and recovery with the
laptop and mini's bench agents, then repeat with the older-host fixture.
The §3.2 `stage7_bench` integration
harness, the 90 s `agent_idle_cpu_budget` harness and the §3.5 120 s
before/after CPU capture remain slice 7 work.

### 5.9 Slice 6 desktop cutover (12-25)

The desktop keeps one `Attention.Watch` for its own host and one for each
remote host with an open workspace. The watch survives selection, hidden
workspaces and window deactivation. It preserves the full viewer cursor and
last rows during a disconnect. The client sends focus and mute through the
same enrolled transport and acknowledges a notice after macOS accepts it.
The Notifications window edits the local host setting and displays macOS
permission status. Test builds use a fake notification center.

A catalog scope refresh replaces the session snapshot and discards notices
raised in the previous scope. A cursor still in the same viewer history can
resume notices raised after the scope refresh. An invalid epoch, history or
retention cursor still replays nothing. A cold replacement keeps the existing
notifier and swallows regular edges during five seconds of launch grace.
Removing a catalog tab removes its chat projection and fences late events
until the tab returns or the runtime closes. An admitted runtime can still
publish before its tab is saved. The executor acknowledges a task visit even
if the viewer moves on while the write is waiting.

One session delta does an indexed row update and checks only the affected
session's chrome inputs. A strip-only change redraws the strip. The spine
updates when reason, waiting age or running state changes. A chip updates
when its attention kind changes. On redraw, the shared chrome projection
walks the mounted tabs (71 in the budget fixture) and uses indexed row lookups.
The update and redraw read no transcript and are independent of a 10,000-event
history. The 500 ms pulse remains a rendering clock. Scope snapshots reconcile
once per watch attach or reset.

**Local verification.** The default root and full GPUI shell suites passed
sequentially. The shell suite passed 1,184 tests, including the fake-center
acceptance cases and the 71-pane gate with 20 pulses and two base clock ticks.
The root guard rejected its planted desktop notifier. Root all-targets and
GPUI shell Clippy passed with warnings denied.

**Coordinator verification.** On the isolated gate, run the following with
the fixture agent and the Stage 4 bench launchd label from §3.2:

```sh
export RUST_TEST_THREADS=4
nice -n 10 scripts/cargo.sh test -j 3 -p gitterm-v6 --lib title_tracker_bench -- --ignored --nocapture
nice -n 10 scripts/cargo.sh test -j 3 -p gitterm-v6 --lib older_host_poll_only_while_subscribed
```

Repeat the title bench from the laptop through the isolated relay, recording
throughput and frame latency against the §3.2 bars. Run `scripts/bundle-gpui.sh`
on the gate and use the coordinator's `docs/tools/sign-gpui-bundle.sh` to sign
the bundle. Run `codesign --verify --deep --strict "gpui/target/GitTerm GPUI.app"`
before the signed installs. Verify the frontmost banner, authorization on launch
and enable, denied state, and that authorization stays granted across two
installs. On both current and older mini agents, minimize the laptop window
with a mini workspace open and raise an input request on the mini. Toggle the
laptop's setting off and repeat while checking that the mini still presents.

#### Slice 6 desktop review fixes (12-25)

The agent removes an unmapped task from focus while retaining the admitted
workspace and session. A rejected focus clears that viewer's previous selection.
Desktop control calls have their own deadlines and retry on stream or catalog
events. Scope detach reconnects immediately without a strip warning.
An unimplemented Watch waits for the host feed or local session to report a
different agent version or capabilities. Replayed notices targeting the current
front are acknowledged without presentation. The settings toggle remains
available when Attention is down.

The strip and workspace chips merge the agent's task attention and undismissed
parent delegation markers with live SessionAttention. The shared projection
indexes the existing task and delegation rows once. Stored worker terminal
bindings use their task-session ID to read Attention, while remote catalog
hydration keeps the host's session UID. Open workspace ownership keeps a watch
alive across an incomplete Connections refresh. The owning catalog determines
whether a tab closed. Attention publishes per-host changed and removed
session UIDs and reports elapsed waiting time on the sender's clock. A
two-revision tab move withdraws its projection until the catalog admits the new
workspace, with pending runtime requests retained through that gap.

Each incoming session delta applies one indexed row update and checks that
tab's strip, bar and spine facts. A chrome projection visits the 71 open tabs
and the existing durable task and delegation rows once. Pulse frames reuse
that projection between invalidations. This path does not read chat history,
including when a tab retains 10,000 events. The wire-backed 71-pane test
receives pending and removed rows through the production Attention watch
and applies the same idle and pulse ceilings as the standing desktop gate.
Both passed at 20 attention pulses, two base clock ticks and 22 spine
renders. Each quiet period resulted in zero Shell or pane notifications.

#### Slice 6 round 3

The wire-backed hidden-title phase traced a second Shell notification to a
Work sidebar Repo Watch update. The Shell observes that sidebar's task rows
and confirmation visibility. Branch-only changes stay in the Work view.
The fixture starts the Work watch for the replacement Repo scope and receives
its initial snapshot before measuring the title event.

With 71 tabs across seven workspaces, a hidden title change checks the current
selection and workspace visibility. It rebuilds zero Attention bindings,
sends no SetFront or catalog retry, and publishes one Shell notification and
one pane notification. The Shell prepares once and the title event uses one
render. Both fixtures check these title ceilings alongside the standing
idle and pulse ceilings. The notification path reads no transcript events,
including for the 10,000-event chat. The spine reads elapsed age from the
live Attention rows during its existing renders.

Every clean Watch end following a snapshot retries immediately. An empty
stream enters the unavailable backoff. The agent validates a rowless worker
front against its mapped task and workspace. The desktop uses the catalog UID
for parent delegation markers and the task-session ID for worker Attention.
Delegation results received during a chat move publish after the destination
admits the tab.

Mounted Claude and ACP closes reach the Attention hub through
`LocalHost::closing` and `LocalHost::close_acp` respectively. Their
`ChatClosed` events retire live state, including when they arrive before
catalog reconciliation. Terminal closes go through `Pane::stop_target`
and terminal teardown. A catalog departure keeps the state of a live terminal
or chat eligible for a move until the destination appears or the runtime ends.

To reproduce the settings render without opening a native window:

```sh
export RUST_TEST_THREADS=4
GITTERM_ATTENTION_RENDER_DIR=/tmp/tru150-r2-renders nice -n 10 scripts/cargo.sh test --manifest-path gpui/Cargo.toml -p gitterm-gpui-shell -j 3 render_notification_settings_offscreen -- --ignored
```

### 5.10 Slice 7 ownership audit

#### Ownership findings and gate work

- **Visible Work documents.** Work.Watch owns document rows and per-repo
  running counts. See §5.11(b) for the FSEvents and direct-child scopes,
  limits, and coverage checks.
- **Saved-facts mutation cost.** The former 15 s interval causes zero idle
  reads. The 40-workspace, 1,000-task fixture measured UI ingress and
  publication at 1.61 ms for catalog, 1.47 ms for task, and 1.45 ms for
  facts before replacing the serialized keys. The respective background
  samples were 2.78 ms, 0.62 ms, and 0.45 ms. The projection retains Ready
  and Parked rows by workspace, with the catalog rows shared by reference.
  After this change, the fixture reported UI-side samples of 1.63 µs,
  2.08 µs, and 0.63 µs, with background samples of 2.25 ms, 0.58 ms, and
  0.25 ms. Catalog and fact changes rebuilt one list row each. The task
  change rebuilt zero Ready or Parked rows. The UI-side samples cover key
  preparation and projection publication. The `/tmp` run measured 5.63 µs,
  4.75 µs, and 1.00 µs for the same operations. Shell redraw routing compares
  bar inputs and the open list's own rows before notifying each view.
- **Native Find idle gate.** The fixture waits for 15 s of unchanged
  Index input and no new walk before counting. This excludes delayed
  FSEvents for transcripts written during setup. `agent_idle_cpu_budget`
  passed in isolation with the original 90 s measurement and limits.
  The concurrent Excalidraw suite observed two safety walks in that window,
  so the full native gate remains open.
- **Stage 8 ownership stays open.** The desktop still schedules the
  snapshot sweep in `S/chat/background.rs`, polls browser status and
  labels in `S/browser.rs`, enumerates directories in Files and the
  folder picker, and manages the agent lifecycle. The isolated
  presentation outbox writes on quit remain covered by the Stage 4 trace.
- **Stage 8 roster membership.** `RosterDelta::prepare` and
  `RosterFacts::from_store` still canonicalize membership paths in the
  desktop background job. The catalog's canonical repo keys cover the
  repo settings paths. Moving membership requires the owner to resolve the
  task and workspace paths together, including local aliases, and publish
  membership changes back to the client.
- **Stage 8 app sources.** File and folder picking (`S/files.rs`,
  `S/folder_picker.rs`), local Plans and content reads (`S/plans_viewer.rs`,
  `S/content/`), editor and terminal folder admission (`S/sessions.rs`,
  `S/remote_shell.rs`), task workspace matching (`S/task_panel.rs`), Git
  worktree adoption and action guards (`S/git_view.rs`), and the browser
  and agent lifecycle paths above still run on the desktop. Layout and
  presentation persistence, agent discovery, and isolated Preview/Safe
  Mode file access remain part of the Stage 8 startup and persistence audit.
  Stage 9 owns local speech capture and transcription (`S/dictation.rs`).
  The source inventory searches `gpui/crates` with `rg` for filesystem
  reads, canonicalization, subprocess construction, timed callbacks and
  the retired Work, Task and Run collection names. Inline fixtures are
  distinguished from production functions using the repository source
  guard. Stage 7's remaining release, scale and native verification gates
  are listed here and in §5.11.

  ```sh
  rg -n 'fs::(read_dir|canonicalize|read_to_string|read)|Command::new|\.canonicalize\(' gpui/crates --glob '*.rs' --glob '!**/*tests.rs' --glob '!**/tests/**' --glob '!**/*_tests/**'
  rg -n 'tokio::time::interval|\.timer\(|sleep_until' gpui/crates --glob '*.rs' --glob '!**/*tests.rs' --glob '!**/tests/**' --glob '!**/*_tests/**'
  rg -n 'ScanDocuments|CatalogDocuments|scan_work_documents|running_by_repo|sync_task_worktree_presence|run_url_poll|scan_run_urls|next_url_scan|poll_work_overview' gpui/crates --glob '*.rs' --glob '!**/*tests.rs' --glob '!**/tests/**' --glob '!**/*_tests/**'
  ```
- **The trace has a defined boundary.** It covers a bootstrapped Live shell
  after its fixture agent stops. It traps subprocess, listener, FSEvents,
  direct fixture-remote connect and selected repository, provider and
  delivery-file effects through the Stage 4 interposer. It does not prove the
  absence of an empty task, every watcher registration API, or untraced FFI
  and metadata operations. The source guards and stream-lifetime fixtures
  provide separate evidence. The native notification center is replaced by
  the test platform. The signed-bundle and two-Mac notifications, real remote
  Find latency, title tracker and relay measurements, and 120 s idle CPU
  comparison still require the gate machine. The four on-machine bundle
  checks in slice 6 remain open.
- **Legacy Attention counts.** §3.4 defines one sample as a chat poll and
  worker sample. The budget expects 30 `ListClaudeChats` and 30
  `ListWorkerSummaries` calls per 90 s against a legacy host with the batch
  worker capability. It expects zero other settled host RPCs and zero after
  the last remote Attention lease closes. Worker RPC fan-out for hosts
  without batch support remains covered by the compatibility source, not
  that exact-count test.

The native task folder feed and owner Archive Finished action replace the
desktop checks. A no-change Find safety walk keeps the cached rows and
their publication identity. Hosted Claude pushes Codex cards and the PTY
owner pushes detected run URLs. Saved facts and repo keys update from
input events. The owner handles Review context, snapshot cleanup, PR
checkout selection and Find's explicit directory recovery.

The five-second chrome callback no longer reprojects mirror worker state.
Worker and health events still project to the affected sidebar, and view
setup still seeds it. With 70 panes and a 10,000-event chat the idle callback
does zero mirror projections, traverses zero chat events for this work, and
redraws zero views for this work. The 71-pane fixture counts the projections,
checks no Repo or Find requests reach its shared signer during the idle
sample, and asserts one Attention Watch for the local host and one for the
hidden remote workspace. Existing redraw ceilings stay in force.
Set `GITTERM_STAGE7_RESTORE_REPO_POLL=1` when running `stage7_agent_down_trace`
to make the test fail on the restored desktop calls. The ordinary run
plants and detects the old Git launch and mkdir in a separate child.

#### Inventory evidence

`[x]` means the stated ownership or replacement was verified at the cited
path. `[ ]` identifies a residual or a missing proof. Paths use the §1
abbreviations. Test names locate the specific assertion in the cited file.

| Row | Status | Evidence |
|---|---|---|
| G1 | [x] | `stage7_agent_down_trace` rejects the restored five-second Git poll. The remaining chrome clock sends no Work or Git collection intent. |
| G2 | [x] | `S/owner.rs:1954–2048` retains one selected checkout. `inactive_workspace_no_repo_stream` and the 71-pane budget assert the scope. |
| G3 | [x] | `A/repo_feed/checkout.rs`, `status_schedule` uses `C/status.rs:163–179`. `agent_idle_cpu_budget` verifies the settled 30 s clean status cadence. |
| G4 | [x] | `S/repo_client.rs:156–200` mounts `WatchCheckout`, using the local owner or relay scope in `S/owner.rs:1891–1928`. `repo_agent_down_keeps_stale_data_and_recovers`, `repo_feed_relay_reads_upstream_and_refuses_worktree_actions` and the Repo guard cover both routes. |
| G5 | [x] | `S/owner.rs`, `repo_demand`, and `S/repo_client.rs:188–205` send visibility, wake, input and context demand. `repo_feed_shared_by_two_clients` asserts advisory wake uses the shared collector. |
| G6 | [x] | `A/repo_feed.rs:468` handles revision-bound review. `repo_diff_stale_revision_aborted` and `repo_feed_review_marks_escaping_symlink_and_continues` exercise authority and results. |
| G7 | [x] | `A/repo_feed.rs:489` owns aggregate review. `repo_feed_aggregate_review_does_not_read_external_untracked_symlinks` exercises its path. |
| G8 | [x] | `S/git_view.rs:174–208` gates its worktree watch. `git_sidebar_hidden_holds_no_stream` and `worktree_watch_reopens_after_catalog_scope_changes` exercise demand and scope. |
| G9 | [x] | `S/task_panel.rs` requests the Repo worktree field. `task_worktree_presence_is_owner_driven` exercises the agent’s folder presence and `archive_finished_rechecks_the_folder_at_action_time` exercises the owner action. |
| G10 | [x] | `S/git_view.rs:1650–1666` calls `WorktreeAction`. `worktree_action_keeps_task_protection` and `repo_feed_shared_cannot_remove_worktrees` cover protections. Open uses the catalog. |
| G11 | [x] | `S/task_panel.rs:1321` and `A/repo_feed.rs:504` use `ListBranches`. `repo_feed_lists_untracked_remote_branches_for_review` exercises the shared branch RPC. |
| G12 | [x] | The old `folder_label` collector is gone from `S/task_host.rs`. The Repo guard scans GPUI production paths for Git collectors. |
| G13 | [x] | `S/owner.rs`, `apply_session_checkout`, consumes host session metadata. The Repo guard checks GPUI no longer calls the Git worktree collector from chat events. |
| G14 | [x] | `S/work_sidebar.rs` uses `WatchBranches` and `Work.Watch`. The agent owns document collection and per-repo running counts. `work_overview_hidden_no_branch_stream` and `work_documents_visible_owner_only` cover the leases. |
| G15 | [x] | Checkout and review use typed Repo calls (`S/repo_client.rs:156`, `S/owner.rs:2315`). The old `WorkspaceSource` status/diff dispatch is absent from production GPUI and guarded by `tests/gpui_repo_guard.rs`. |
| F1 | [x] | `C/find_index.rs:65–78` shares an `Arc` snapshot. `find_query_releases_mutex` exercises the Find read path. The equal-mtime regression and per-row copy counters exercise the no-change safety path. |
| F2 | [x] | `find_query_never_walks` asserts no walk counter change. `C/work/pr_watch.rs:711–736` drives safety reads in the background. |
| F3 | [x] | `C/find_watch.rs:14–16`, `build_watcher` and `controller_run_with` own the cadence and native watcher. `find_watch_changed_ids_only` covers publication. |
| F4 | [x] | `read_local_chat_index` at `S/data.rs:1490` is a fixture under `cfg(test)`. `gpui_repo_guard` rejects production uses of the local index. |
| F5 | [x] | `S/find_sidebar/search.rs:304–353,425–506` opens paged Query and Watch. `find_hidden_sidebar_no_stream` and `find_paged_large` exercise scope and paging. |
| F6 | [x] | `S/find_sidebar/search.rs:97–114` picks the owning host via the Stage 4 session. `find_shared_transport_and_relay_keep_host_scope` tests the relay path. |
| F7 | [x] | `S/find_sidebar/agent.rs` issues the preview/history requests, as does deferred load at `S/sessions.rs:1518`. `find_remote_workspace_previews_use_the_agent` and `terminal_restore_finds_unindexed_transcript` cover the two entrances. |
| F8 | [x] | `S/find_sidebar.rs:4231` opens overview demand. `S/find_sidebar/agent.rs:292` sends `WatchOverview`. `overview_exact_looks_up_changed_open_ids_and_retries_failed_lookups` exercises bounded exact lookups. |
| F9 | [x] | `S/find_sidebar.rs:926` calls Rank. `find_rank_owner_only`, `find_ranks_only_when_visible_ids_or_filter_change` and `find_ranking_off_shown` cover the key boundary and changed requests. |
| F10 | [x] | `S/work_sidebar.rs` watches workspace Find publications with visibility gating. The Work job and PR streams supply the other data. G14 records the owner document and running-count streams. |
| F11 | [x] | `S/chat/background.rs:243,356` has the title watch and batched exact lookup. `strip_fixture_resolves_all_saved_tabs_and_facts_without_loading_history` checks startup result parity. Gate timing remains open. |
| F12 | [x] | `S/sessions.rs:3498`, `index_older_chats`, calls the agent. `A/find_service.rs` carries resets from the publication. The completion also refreshes visible Find facts in GPUI at `S/sessions.rs:3563`. `find_cursor_gap_reset` checks cursor recovery. |
| F13 | [x] | `A/server.rs:1100` registers phone push in the agent. `phone_and_worker_launch_only_under_serve` covers agent ownership. |
| F14 | [x] | `S/lib.rs:6055` requests the usage report. `A/server.rs:1258,1277` serves plan limits and usage; `round6_usage_pin_uses_agent_result` covers the desktop action. |
| F15 | [x] | `A/server.rs:1962` rejects old `ListChats`; `list_chats_retired_update_required` checks the status and message. |
| F16 | [x] | `C/remote/phone/agent_host.rs:612,714` selects from the published snapshot. `workspace_catalog_scopes_recent_and_history_by_session_ownership` and the `RECENT_CHATS` bound cover scope and limit. |
| F17 | [x] | `C/remote/phone/agent_host.rs:728` selects snapshot or admitted live history. The same ownership fixture and `agent_listed_chat_allows_history_send_answer_and_interrupt` exercise history. |
| F18 | [x] | `C/work/pr_watch.rs:658,711–736` owns watcher registration and the safety walk. `stage6_idle_pr_owner_no_listing` and Slice 7's idle fixture exercise this source. |
| M1 | [x] | The named mirror poll is gone. `gpui_mirrors_guard_rejects_planted_timer_and_snapshot_polls` checks the former polling shape. |
| M2 | [x] | `S/remote_workspaces.rs:1046` derives view demand. `remote_views_hidden_no_streams` and `older_host_poll_only_while_subscribed` check modern and compatibility lifetimes. |
| M3 | [x] | `S/remote_workspaces.rs:1406` applies worker deltas and `S/notifications.rs:726` handles host events. The 71-pane regression asserts zero idle mirror projections after removal of the redundant chrome-tick call. |
| M4 | [x] | `S/remote_workspaces.rs:1046`, `sync_remote_view_streams`, uses the shared executor. `visible_catalog_and_worker_watches_reopen_after_stream_loss` verifies recovery. |
| M5 | [x] | `S/remote_workspaces.rs`, `open_host_workspace`, uses relay/catalog data for an explicit open. `workspace_sheet_remote_groups_open_search_offline_browse_and_menu` exercises connected and stale choices. |
| M6 | [x] | `S/remote_shell.rs:327` consumes `Hosts.Watch`. `watch_hosts_recovers_after_the_owner_agent_restarts` and `connect_remotes_rebinds_the_host_watch_to_a_new_device` exercise sharing and restart. |
| M7 | [x] | `S/task_host_mirror.rs`, `start_task_mirror`, awaits events and ingress. `task_mirror_no_poll_sleep` checks the idle loop. |
| M8 | [x] | `S/task_host_mirror.rs`, `mirror_control`, awaits the RPC reply and replies once. `resume_task_host` has been removed. |
| M9 | [x] | `S/local_agent.rs:314` uses `WatchPrs`. `stage6_client_boundary` and the mirrors guard cover the retired refresh path. |
| M10 | [x] | `tru150_delivery_results_do_not_save_or_accumulate` verifies unchanged receipt storage and zero task-host notifications after delivery results. |
| N1 | [x] | The 200 ms delivery loop is absent from `S/notifications.rs`, which consumes streams. `gpui_attention_guard` rejects desktop scripts and notifier policy; `stage7_agent_down_trace` traps helper launches and agent-owned file effects. |
| N2 | [x] | `A/attention_service.rs:321,886` decides per viewer. `attention_timing_parity` covers transitions with the old decision timings. |
| N3 | [x] | `A/attention_service.rs`, `acknowledge_front`, reacts to front changes. `front_task_ack_once_per_change` checks the write edge. |
| N4 | [x] | `S/notifications.rs:823` sends notify policy to each host. Mute fixtures cover per-viewer and local presentation gates. |
| N5 | [x] | `A/attention_service/sources.rs:127` ingests agent chat observations. `title_tracker_uses_processor` and `task_input_does_not_duplicate_a_catalog_tab_notice` cover terminal/task input. |
| N6 | [x] | `S/notifications.rs:606–680` binds front state to each stream. `front_is_per_viewer` and `sync_attention_front_and_watch_follow_open_workspaces` exercise its scope. |
| N7 | [x] | `hidden_chat_no_attention_ingest` and `attention_delta_redraws_strip_bar_and_spine_only` verify hidden behavior and targeted projection. |
| N8 | [x] | `A/attention_service/sources.rs` projects delegation-blocked notices. `front_consumes_the_worker_blocked_marker_but_only_its_own_notice` checks the agent path. |
| N9 | [x] | `parked_return_bypasses_notifier` and `finishing_a_parked_terminal_emits_notice_after_catalog_wake` exercise agent-owned park notices. |
| N10 | [x] | The two 71-pane tests assert the existing 20 pulse and redraw ceilings. |
| N11 | [x] | `Viewer::observe` (`A/attention_service.rs:321`) reuses `NeedsYouNotifier`. `attention_timing_parity` and `replay_only_with_cursor` check grace, repeat and replay behavior. |
| N12 | [x] | `S/notifications/presenter.rs` uses `UNUserNotificationCenter`; `notification_presenter_never_requests_at_notice` checks its authorization contract. The four signed-bundle checks remain open. |
| N13 | [x] | `A/attention_service/sources.rs` uses the glyph classifiers. `title_tracker_uses_processor` and `spawned_terminal_titles_use_saved_session_and_worker_ids` verify the output path. |
| A1 | [x] | `A/server.rs:1839` retains scoped legacy GitStatus for older clients. Stage 7 uses `Repo`; `repo_feed_principals_and_checkout_scope` checks new admission. |
| A2 | [x] | `A/server.rs:1888` retains scoped legacy GitDiff. `repo_feed_review_marks_escaping_symlink_and_continues` checks new Repo containment. |
| A3 | [x] | `A/workspace_catalog/rpc.rs`, `watch`, keeps scoped snapshots/deltas. `remote_views_hidden_no_streams` covers the desktop relay subscription. |
| A4 | [x] | `A/server.rs:1211` keeps owner WatchTasks. `task_mirror_no_poll_sleep` exercises its desktop consumer. |
| A5 | [x] | `A/server.rs:1677,1688,1711` retains unary handlers and adds the worker stream. The legacy budget checks their observed cadence. |
| A6 | [x] | `A/server.rs:1487` advertises capabilities. `handshake_returns_agent_capabilities` and `incompatible_capability_update_agent` verify negotiation. |

The Repo guard now has zero desktop exceptions. The owner routes are
covered by `review_popover_context_comes_from_owner`,
`snapshot_ref_maintenance_runs_in_owner` and
`pr_review_checkout_is_resolved_by_owner`. Terminal restore uses the saved
path, exercised by `terminal_restore_has_no_desktop_git_discovery`.
`saved_facts_and_repo_keys_do_not_poll`
advances past two former ticks with 71 panes. The catalog alias, PR fact
child and durable task delta fixtures exercise distinct replacement inputs.
`find_recreate_directory_requires_owner_action` checks Find identity,
idempotency, stale paths, revocation and symlink containment. The stopped-agent
desktop trace checks that this action creates no directory and starts no terminal.
The 1(b) task executor and delivery guards are covered by
`gpui_task_host_boundary` and the no-save delivery test. Directory enumeration
and ordinary terminal folder admission remain Stage 8 work. The historical
Stage 6 gaps correspond to M9, M10, F10 and F14.

#### Master Done checklist cross-check

Rows follow the order at `dcf7b315:.plans/AGENT-ONLY-master-plan.md:708`.
Earlier-stage evidence is scoped to the named fixture or code path. An open
release item remains open even when component tests are green.

| Group | Item | Status and evidence |
|---|---|---|
| Runtime | Native Claude, local | [ ] `durable_open_launches_once_under_serve_and_rejects_the_test_parent` proves agent launch; a sweep of every local entrance is pending. |
| Runtime | Native Claude, remote/mini | [ ] Mirror identity and hidden adoption fixtures exercise host scope; real paired Macs are pending. |
| Runtime | Codex interactive/CLI | [x] `managed_ptys_keep_the_provider_under_serve_across_detach` covers agent PTYs and saved attach. |
| Runtime | Antigravity, OpenCode and legacy ACP | [x] `antigravity_starts_once_under_the_agent`, `opencode_recovers_from_agent_kill_and_reopens_the_same_session`, `adopts_a_legacy_session_when_iced_is_gone`. |
| Runtime | Plain terminal/CLI | [ ] `managed_ptys_keep_the_provider_under_serve_across_detach` covers the core PTY. The complete legacy transport migration was not traced. |
| Runtime | Bottom terminals | [ ] Durable inventory paths remain in `S/remote_shell.rs`; restored bottom terminal behavior was not part of the Stage 7 trace. |
| Runtime | Run-command terminals | [ ] `run_url_uses_pty_event_without_scanning_panes` checks the repo button, start identity and restart. The complete legacy transport matrix remains open. |
| Runtime | Task workers | [x] `phone_and_worker_launch_only_under_serve`, `guarded_worker_recovers_and_resumes_after_hard_kill`, and `gpui_task_host_boundary` cover launch, recovery and ownership. |
| Runtime | Review/consult runs | [ ] The managed executor is agent-owned, hosted Codex run cards are streamed and the Review popover reads scoped owner context. The complete harness-internal command matrix remains open. |
| Runtime | Chrome/CDP and HTML preview | [ ] The agent hosts the browser. The app browser status timer remains (`S/browser.rs:377`); browser/HTML release execution was not audited. |
| Runtime | Task/browser MCP and Claude proxy | [ ] `gpui_task_host_boundary` checks task forwarding. Release checks of cross-backend proxy admission are pending. |
| Runtime | Speech-to-text | [ ] Stage 9 and the selected iOS input path are pending. |
| Runtime | Desktop content server and helpers | [ ] The stopped-agent trace and Stage 6 cold fixture check the exercised listeners/spawn paths. Stage 8 content, log and artifact boundaries remain. |
| Switch | `run_chats_in_agent` | [ ] Source occurrences in GPUI are fixture metadata. Unknown legacy value round trips across all clients were not traced. |
| Switch | New local Claude readiness | [ ] Agent admission is exercised by the Claude ownership fixture. Stage 8 repair/connect readiness is pending. |
| Switch | `agent_local` and `agent_chat_session_id` | [ ] Agent attach and stable workspace identity are fixture-covered. Every saved legacy row and all resume variants remain unverified here. |
| Switch | `agent_owns_tasks` | [x] `gpui_task_host_boundary` and `phone_and_worker_launch_only_under_serve` prove desktop forwarding and agent worker ownership. |
| Switch | Task startup fallback | [x] `stage6_cold_live_has_no_agent_effects` and the task boundary guard exercise the absence of local task hosting. |
| Switch | Task disconnect and return | [x] `S/task_host_mirror_tests.rs`, `tru150_mirror_disconnect_logs_cause_once`, and `task_mirror_no_poll_sleep` cover loss and the task stream. |
| Switch | Old task lock/default-off drain | [ ] The old lock drain and direct relaunch require the retirement gate. |
| Switch | Desktop lifetime lock | [ ] `gpui_lifetime_lock_does_not_fence_legacy_acp_adoption` covers one migration boundary. The complete lock transfer was not repeated. |
| Switch | MCP binds and admission | [ ] Agent root ownership and fixture bind guards exist. All real bind settings, credentials and visible failures were not exercised here. |
| Switch | Remote workspace legacy fields | [ ] `repo_feed_principals_and_checkout_scope` verifies Repo; full legacy wire-field parity across session entrances was not repeated. |
| Switch | Phone listener policy and rollback | [ ] Server capability and disabled-state RPC fixture (`A/server.rs:7400`) cover one boundary. Rollback and live pairing are pending. |
| Switch | Launch mode/roots/link discovery | [ ] Stage 4 and Stage 7 trace use isolated Live roots. Preview/Safe Mode and Stage 8 discovery across all configurations are pending. |
| Switch | Feature and behavior settings | [ ] Stage 4 settings trace and N4 cover settings/notification behavior. Stage 9 policy and input remain. |
| Writes | `workspaces.json` | [x] `stage4_trace_client_writes` checks activation and the GPUI write boundary. Repo-join tests exercise catalog writes and stable UIDs. |
| Writes | `tasks.json` and attempts | [ ] Agent leases, no local writer and interrupted-worker recovery are covered. Full migration/recovery of uncertain attempts was not repeated. |
| Writes | Dock layout and terminal inventory | [ ] `stage4_trace_client_writes` verifies layout and outbox. The full durable terminal inventory matrix was not exercised here. |
| Writes | `settings.json` | [x] `stage4_trace_client_writes` and its restored writer control verify Live settings ownership. |
| Writes | Agent chat/close/delivery stores | [ ] Explicit closes and delivery receipts have fixtures. All older records and restart states were not repeated. |
| Writes | Activation backup and record | [x] `A/workspace_catalog/import.rs:93` activates through the writer, with the Stage 4 live-state trace and writer guard. |
| Writes | Provider transcripts and `chat-meta/` | [ ] F1–F4 and the cold Live trace cover current discovery and the client boundary. The historical one-time transfer was not repeated. |
| Writes | Find/chat index | [x] `find_query_releases_mutex`, `find_paged_large` and `list_chats_retired_update_required`. The safety copy remains an idle-budget gap. |
| Writes | PR and plan-limit state | [x] `stage6_client_boundary`, `stage6_idle_pr_owner_no_listing` and F14 cover agent ownership. |
| Writes | `mcp-tokens.json` | [ ] The Stage 6 cold trace guards desktop writes; service-side token creation and revocation were not repeated. |
| Writes | Phone host and pairing | [ ] Agent owner and history/pairing scope fixtures exist. A real imported device and revocation were not exercised. |
| Writes | Other desktop state | [ ] Stage 4 verifies settings, marks, connections and presentation. Stage 8 artifacts and the complete persistence sweep remain. |
| Background | Git status/diffs/worktree polling | [x] G1–G14 cover the Repo and Work projections, including the Work document scan and running counts. |
| Background | PR watch/auto-tell | [x] `stage6_idle_pr_owner_no_listing`, `stage6_client_boundary` and `tru150_delivery_results_do_not_save_or_accumulate`. |
| Background | Find watchers and refresh | [x] F1–F6 and F18 prove agent ownership. The unchanged walk and equal-mtime fixtures verify stable publication, ordering and bounded row copies. |
| Background | Remote workspace/worker mirrors | [x] `remote_views_hidden_no_streams`, `older_host_poll_only_while_subscribed`, M1–M8 and the 71-pane projection check. Paired-device acceptance remains a release gate. |
| Background | Phone listener and sleep prevention | [ ] Fixture phone ownership is proven; unattended power, pairing and listener behavior remain unverified on the gate machine. |
| Background | Notifications and delivery | [ ] N1–N13 prove decision/presentation boundaries in fixtures. Signed-bundle, paired-Mac and authorization checks remain. |
| Background | Worker queue/watchdogs/restart | [ ] Agent ownership and selected forced-restart paths are fixture-covered; real supervisor restart and every uncertain disposition remain. |
| Background | Work notes, titles, focus and logs | [ ] Stage 4 Work and presentation streams cover notes/focus. Work.Watch supplies visible document rows. Stage 8 log/artifact work remains. |
| Background | Agent install/repair/upgrade | [ ] Stage 8 and installed-bundle verification remain. |
| Creation | GPUI `+` → Create | [ ] Catalog create/seed paths live on the agent. Recoverable first-session intent with preselected repos was not exercised here. |
| Creation | Workspace open/picker/empty startup | [ ] Cold Live waits for its agent and the catalog validates opens. Local directory enumeration remains. |
| Creation | Reopen/unpark/restore | [ ] Mirror reopen and retained-close fixtures cover Stage 7 paths. Full durable restore across all clients was not repeated. |
| Creation | Add repo/discovered joins/edits | [x] `repo_join_v6_ownership_parity_and_ordinary_catalog_delta`, `repo_join_conflicts_with_stale_desktop_edit_and_normal_retry_keeps_the_repo`, G10 and the catalog Repo admission path. |
| Creation | Find/recent/Work/task link/native picker | [ ] Find query, preview and resume paths include the local owner recovery action and stopped-agent boundary. The full cross-entry open matrix and real remote Find timing remain. |
| Creation | Remote/mini workspace/folder/Find | [ ] `workspace_sheet_remote_groups_open_search_offline_browse_and_menu` and `find_shared_transport_and_relay_keep_host_scope` cover fixtures; real Mac-to-Mac open and admission remain. |
| Creation | Plain/bottom/run/editor/replacement terminals | [ ] Agent PTY ownership is fixture-covered. Stage 8 editor/replacement and the full launch matrix remain. |
| Creation | New task/MCP/start/Continue | [ ] Owner commands are forwarded and the worker launch fixture proves the agent parent. Every entrance was not traced. |
| Creation | Delegation/retry/queued launches | [ ] Worker recovery tests cover selected durable attempts. A full controller-closed restart with uncertain receipts is pending. |
| Creation | Phone/iOS | [ ] Phone history/attachment scope and agent ownership have fixtures. Real device pairing and Stage 9 remain. |
| Creation | Legacy Iced | [ ] `no_iced_runtime` guards the build. Installed drain and relaunch proof were not rerun. |
| Release | Shipped guards for every supported client/mode | [ ] Stage 7 guards and focused desktop traces do not cover the future Stage 8/9 and mobile release matrix. |
| Release | Enabled, unavailable, outdated and restarted traces | [ ] Stage 4 plus Stage 7 cover these states in isolated desktop fixtures. Audio, signed app and the remaining local producers are open. |
| Release | All clients closed, restart, budgets and receipts | [ ] The headless and 71-pane counters cover their settled samples. Gate CPU, all-client restart proof and mobile verification remain. |

### 5.11 Slice 8: the remaining app-side work

Independent R4 plan review on December 26, 2026 approved proceeding with
the corrections below. The costs describe
a settled Live fixture with 70 panes, 100 branch rows, 40 workspaces and 1,000
tasks. The Find fixture also has 10,000 transcripts, one of them with 10,000
events. Branch rows, actual worktree registrations, distinct directories and
run terminals are counted separately. These are work bounds for fixtures,
with timing to be measured at implementation. Keep the §3.5 budgets and add
the named regression checks below. Exercise first snapshots, no-change time,
one mutation, hidden/show, and connection loss wherever a feed changes. Plant
the old app call or timer as a negative control for each boundary test.

Land 8.1 first. Land 8.2 in small steps: delete the desktop external-run
timer and restore-time Git discovery (d timer, f2), restore the Codex cards
(d), then do e, a, b, c, f1/f3/f4 and h in that order. Slice 8.1 owns
`C/find.rs`, `C/find_index.rs` and `A/stage4/stage7_idle_budget_tests.rs`.
Slice 8.2 leaves those files alone and uses the existing Find projection.
Use existing demand and wake signals, native filesystem events where an
external edit can change an answer, and a reseed on first demand, stream
reset or watcher overflow. Keep filesystem and Git work off UI and async
executor threads. A change reaches only the views consuming that row.

#### 8.1 Keep the Find publication without copying rows (g)

- **Today.** `C/find.rs:1074–1221` discovers and stats sources, clones each
  cached row, rechecks distinct CWD proofs, projects the CWD facts into the
  temporary entries and sorts by mtime. `C/find_index.rs:295–320` compares
  that vector and keeps the old publication when equal. Users see the same
  Find ordering, badges and cursor while the safety walk checks for missed
  events.
- **Replacement.** Keep the existing agent Find Query/Watch publication and
  the existing safety cadence (`C/find_watch.rs:14,90–101`). Use the cached
  rows by reference during the walk. Compare lightweight source/order data
  and the projected CWD facts against the last publication before
  materializing output. Use prior row positions to verify relative walk
  order within each equal-mtime group without sorting unchanged entries.
  Reuse the existing publication construction on a real ordering, row or
  checkout change. Delete the speculative row clones, full entry sort and
  owned-vector comparison on the no-change path. Preserve retry on source
  races and errors, and the checkout revision fence on explicit refresh.
- **Cost and behavior.** Before, a no-change walk visits 10,000 source files,
  checks each distinct CWD, clones up to 10,000 entries and sorts and
  compares the candidate vector. After, it visits the same sources and CWDs
  with linear metadata/order checks, zero entry clones, zero full entry sort,
  no new published Arc and no redraw. Pane, branch, workspace, task and
  transcript event counts cause no extra work here. Adds, deletes, title
  edits, a removed/recreated CWD and equal mtimes keep the existing results.
- **Regression.** `find_safety_walk_keeps_rows_without_copying` counts row
  materializations at the walk boundary and checks unchanged Arc/revision,
  then changes one row and a CWD and checks the changed IDs and ordering.
  Extend `agent_idle_cpu_budget` to count the transient copies as well as
  the retained publication.

#### 8.2 Project the remaining owner data and actions (a–f, h)

Use the order above where steps share the shell constructor, Claude runtime,
Work sidebar or wire definitions in `proto/gitterm/agent/v6/agent.proto`.
Add optional payloads or explicit owner actions. On reconnect reapply the authoritative
snapshot. Old or unavailable hosts keep the last valid projection where one
exists and surface stale/unavailable or Update agent for the affected control.
Keep the existing Safe Mode suppression and remote ownership boundaries.

**(a) Missing task worktrees.**

- **Today.** The 5 s chrome clock calls `sync_task_worktree_presence` even
  with Tasks hidden (`S/lib.rs:1025–1037`, `S/chrome_cache.rs:26`).
  `S/task_panel.rs:268–279,3792–3804` walks the mirror and asks the store to
  find each row again and stat its local worktree directory
  (`C/tasks/store.rs:183–188,1554–1563`). The rail uses that flag for
  missing/finished rows (`S/task_panel.rs:418`); Archive Finished independently
  rechecks it for all matching rows (`S/task_panel.rs:1786–1806`).
- **Replacement.** Extend the local-owner `WatchTasks` contract with
  visibility-scoped presence demand and presence-only snapshots/deltas by
  task ID, using the existing progress payload as the stream precedent
  (proto lines 796–800 and 909–926). Keep base task mirroring subscribed
  independently of Tasks visibility. The Repo Worktrees view has useful
  registration events but cannot decide presence for paths outside its
  checkout or after a registration disappears. On first demand, probe
  distinct paths for the admitted rail's task rows once. Watch only the
  distinct parent folders of task worktrees. FSEvents is recursive, so
  admit only direct-child create, remove and rename for a recorded name.
  Coalesce events per affected path before probing. Where a parent is
  absent, watch the nearest existing ancestor for a direct-child change
  at the first missing component, then rebind as the path appears.
  Agent task mutations also recheck their affected paths. Release presence
  demand when the rail hides. Delete
  both desktop presence scans and the clock call. Use the projected flag
  in the remaining Preview rail helper (`S/task_panel.rs:330–333,1558–1559`).
  Keep the chrome age tick.
  Extend the existing owner HostAction archive flow
  (`S/task_host_panel.rs:75–95`) with a batch Archive Finished action that
  revalidates the current matching rows and directory state before archiving.
- **Cost and behavior.** Before, each idle tick can do 1,000 task probes
  and about 500,500 ID comparisons for 1,000 rows, regardless of the other
  scales. After, zero idle checks, and at most 1,000 distinct directory
  checks on the first visible snapshot if all rows match. A path event
  yields one check and deltas for the affected IDs. There are at most
  1,000 distinct parent watches for 1,000 task rows, regardless of the 100
  registered worktrees. Redraw the Tasks rail
  only if its rows change. Missing/recreated and plain unregistered
  directories retain the `is_dir` semantics. External changes arrive by
  event rather than within the next 5 s. While disconnected, last-known
  badges can be stale and Archive Finished needs the agent.
- **Regression.** `task_worktree_presence_is_owner_driven` hides and shows
  Tasks with 1,000 rows, deletes and recreates an unregistered worktree
  without a task write, and asserts zero app probes with a shell source
  guard banning both `task_worktree_missing` and `missing_task_worktrees`.
  Count zero hidden presence demand. Check Archive Finished with a stale
  badge and a restored directory to require action-time validation.
  `worktree_build_writes_do_not_wake_work_projections` writes thousands of
  files below one worktree, outside its document roots. With both rails
  visible, assert at most one owner presence check, including any
  coalesced boundary event, and zero document rescans.

**(b) Work documents and Git administrative files.**

- **Today.** The visible Work sidebar's chrome tick drives the 60 s document
  eligibility window (`S/work_sidebar.rs:1018–1085,4504–4514`,
  `C/work/state.rs:14,431–487`). Open, explicit refresh and summary loads can
  also schedule collection. `S/data.rs:1268–1303,1980–2070` reads the Git
  common directory for running counts and reads the worktree registry,
  gitdir and HEAD for documents. Users get the Documents list and per-repo
  running counts. The scan sets document labels, ordering and scratch
  exclusions (`C/work/documents.rs:197–235,277–333`).
- **Replacement.** Extend the already visibility-gated local `Work.Watch`
  (`S/work_sidebar.rs:612–632`, `A/stage4/work_rpc.rs:34–62`) with the
  admitted workspace's document snapshot/deltas and running counts.
  Derive repo roots, task exclusions and written-document facts on the
  owner. Reuse Repo's worktree rows and common-directory resolution on the
  agent. Preserve main checkout and detached-worktree labels, including
  unregistered/missing paths and the plain-folder fallback. Read only
  admitted document roots and owned written-document entries. Watch only
  existing checkout `.plans` and `docs` roots and the workspace's own
  `<home>/docs` recursively in one FSEvents stream per visible Work. A
  direct-child kqueue watch at each checkout and the workspace home catches
  creation of missing roots. A catalog or Repo event resolves the canonical
  roots again. One canonical watch can cover several logical roots. Root
  changes build and commit the replacement stream before stopping the old
  one. A replacement also dirties the retained roots once to cover events
  the old stream had yet to deliver. File events use the scan's names and
  depth. Directory creation, removal, rename and Rescan events mark the
  corresponding root dirty.
  Writes outside the roots use file kqueue watches, with direct-child
  watches on their parents while a file is missing. Explicit Refresh is an
  owner wake. Replace
  `CatalogDocuments`, local scan effects and local running-count Git
  resolution. Remove the Work clock callback after its visible PR projection
  and first-load/fallback behavior are wired to the existing view/stream
  edges. Keep document rendering and click actions.
- **Cost and behavior.** Before, one visible workspace can read all its repo
  registrations and retained markdown candidates on each due scan. If 100
  branch rows correspond to 100 worktrees, that can include 100 registration
  reads, plus the main checkout(s); plain branch rows add no registrations.
  The scan processes up to 20,000 entries and 2,000 documents. It also
  enumerates and sorts each reached directory before charging its entries
  to that budget (`C/work/documents.rs:38–45,366–405`). Running counts can
  compare 1,000 task records per listed repo on summary load. After, no app
  filesystem work or settled document timer. One owner seed per visible
  workspace, shared by subscribers. At 100 worktree checkouts, one stream
  covers up to 200 document roots there, two per distinct main checkout,
  and one for the visible workspace home. Each dirty root has at most
  one walk in flight, at least one second between walks and a trailing
  walk when another event arrives. Unchanged size and mtime keep the
  cached title and content comparison. The projection applies the original
  order, duplicate removal, 20,000-entry and 2,000-file shared limits.
  A root cache can inspect up to 20,000 entries independently of the shared
  result limit. Seeding or replacing a stream across 201 roots can inspect
  up to 4.02 million entries on the documents worker, with directory
  enumeration and sorting ahead of each walk's entry budget.
  The 39 hidden workspaces add zero collection. Running count changes
  update their part of the payload without encoding the retained list. Document
  changes arrive by event rather than by the next due scan. Cached rows may
  be stale during agent loss. Keep grouping, truncation, exclusions, plain
  folders, manual refresh and the existing remote Work policy.
  The stream uses no vnode descriptor per descendant. The owner uses up
  to about 3,100 Work and Tasks vnode descriptors at this scale, including
  up to 2,000 outside documents and 1,000 task parents. Agent startup raises
  the soft limit to 8,192, up to the process hard limit. The next install
  updates the launchd limit. Work reports registration or stream errors
  in the Documents section and retains rows during recovery. The documents
  worker creates, replaces and stops the stream on its own thread.
- **Regression.** `work_documents_visible_owner_only` exercises open,
  refresh, create, delete and linked worktrees at scale, closes the only
  visible Work rail, then stops the agent and advances past 60 s. Assert
  equivalent document rows and counts and zero hidden collection. A
  shell source guard rejects `ScanDocuments`, `CatalogDocuments` and
  the local document and running-count collectors. Count zero app walks
  or Git administrative-file reads at those ingress points, including
  summary loads. `worktree_build_writes_do_not_wake_work_projections`
  keeps the Work and Tasks owner leases open during 3,000 build writes
  and checks for zero document walks or publications and at most one
  task-directory probe.

**(c) Repo settings and saved facts.**

- **Today.** `S/lib.rs:1103–1120,3692–3955` refreshes both every 15 s and
  also refreshes on catalog/task inputs. RepoSnapshot canonicalizes local
  aliases and picks repo names, run commands, env and home keys
  (`S/chrome_cache.rs:213–293`, `C/workspace_config.rs:148–162`).
  SavedFacts combines tasks, PR plans/news, parked state, connections and
  chat facts for the workspace bar and park sheet
  (`S/workspace_bar.rs:99–181`). RosterFacts supplies task membership and
  delegation/tab rows (`S/data.rs:62–106`). Live can load the task mirror
  store twice in that pass (`S/data.rs:128–134,165–174`).
- **Replacement.** Project the owner-resolved local keys through Catalog
  snapshots/deltas, reusing owner discovery/canonicalization
  (`A/workspace_catalog/repo_join.rs:194–261`). Keep the client name and
  run/env presentation and existing remote key semantics. Use Catalog
  membership/connection events and rendered WatchPrs changes. WatchTasks
  currently supplies a store path/revision for durable changes and IDs for
  progress deltas (proto lines 909–926). Seed from the existing mirrored
  revision and extend its durable updates with changed IDs from agent
  task mutations, so one task change reaches only its member views. Consume
  WatchPrs's existing `FactsChanged(ChatFactId)` (proto line 846,
  `A/pr_stream.rs:162–188`), currently ignored by `S/pr_stream.rs:147`.
  Use bounded ListChatFacts
  lookups for the affected tree on first demand, reset and changes,
  including facts-only chats and newly linked children. Keep scopes and
  route through the current owner. Verify that the producer covers
  facts-only edits and deletions, and extend its existing invalidation
  ingress if needed. Delete the combined timer, recurring repo resolve and
  periodic full facts reads. Reuse shared immutable projections on the UI
  thread, without a synchronous canonicalization fallback.

  Watch the local paths passed to `RepoKey::of_config`: each local
  `catalog.repos[].dir`, each non-legacy local open workspace's
  `home_dir()` (saved `home`, or `dir`), and each such workspace's
  `repos[]` entry (or the home fallback). Deduplicate configured paths
  and watch their exact directory entries and the entries for each
  symlink and resolved target component on those paths. Watch their
  distinct nearest existing parent directories and accept only
  direct-child create, remove and rename for the relevant entries.
  Rebind when a component changes or becomes available. Remote keys
  are lexical and take no local watch. With 100 configured checkout
  paths and 40 additional homes, there are at most 140 leaf watches.
  The bound including components is the number of distinct existing
  parent directories for those entries and their link/target components.
  Task and worktree counts alone do not bound configured aliases or
  path depth. Record both alias and parent counts in the fixture.

  | Input or side effect | Replacement event and scope |
  |---|---|
  | Catalog source, open IDs and rows, closed/parked rows, saved chat IDs, chat tabs, workspace name and park order | Catalog snapshot/reset or the affected workspace/tab delta. No catalog or revocation clears the derived projections and errors once. |
  | Catalog repo order, settings, env and run command, workspace home, repo list, location, legacy remote state and home run fallback | Catalog repo/workspace delta and initial snapshot. Derive display names and preserve first matching repo settings. Apply only the affected keys and workspace rows. |
  | Local canonicalization, including missing paths and retargeted aliases | The owner coalesces native entry events for configured repo keys and reseeds the aliases that rebind. Task membership still uses desktop background canonicalization on task/catalog input. Stage 8 owns the membership move. |
  | Task-source identity, task lifecycle and tab Attention counts, workspace membership, task rows and reverse delegation order | Task Watch snapshot/reset or changed task/delegation IDs. Join to the affected workspace and chat IDs. Tab/catalog changes also update counts and links. |
  | Recent Work coordinator roots per workspace, from root and child activity | Work summary/root deltas and a one-shot deadline at the next `active + RECENT_WINDOW` crossing for the workspace. Expire only those roots and rearm for the next expiry. Rebaseline on clock or visibility/stream reset. |
  | Chat fact source and availability, linked children and PR keys | Enrollment or stream reset seeds the admitted tree. `FactsChanged` adds, updates or retires the affected edge and triggers only the bounded lookup it needs. |
  | PR briefs, open news, merge plans and their next-ready entries | WatchPrs snapshot or delta. Update owners of the changed PR/plan and derived news, ready and park rows. |
  | Theme colors on saved news, errors and repo machine menu rows | Theme change reprojects colors from retained data. |
  | Connections service identity/availability, configured remotes, saved SSH sessions and already-open SSH workspaces | Enrollment/capability transition, Connections snapshot/delta and Catalog workspace changes. Update the remaining remote-session choices. |
  | `connect_remotes` on a successful facts read and M6's per-remote handshake | Bind or rebind Hosts.Watch on enrollment/device/capability change. The owning agent's remote configuration/connection event drives the affected handshake and publishes the readiness change. Facts success sends no handshake. |
  | Saved facts/roster snapshots, their errors, and RepoSnapshot publication | Publish a changed projection or availability error on the relevant input event. Discard stale responses against the current source, scope and revision. Coalesce pending changes during a flight and rerun affected scopes. Retain last valid rows where the existing read errors do. |
  | `sync_machine_menus` | Refresh affected menus when the effective machine rows, connection state or theme change, including clearing them on source removal. |
  | `sync_rosters` and Find's `find_key` reset | Changed roster/task links, delegations and tab bindings invalidate the affected rosters and Find request key. Clear both on source removal. |
  | Shell notify and render dirtiness | Notify each affected consumer when its rendered projection or error changes. Mark the cleared projections dirty on source removal. |

  `refresh_saved_facts` resets Find's `find_key` and calls `sync_rosters`
  after a changed roster or catalog removal. `sync_rosters` compares the
  current inputs and final roster before updating a pane. `RosterDelta` and
  `Attention::project` also check durable identities before applying slot
  deltas. Task-store mutators append new delegations and edit existing
  slots. Dismissal changes status metadata, and leaves the slot in place.
  A replaced store or an inconsistent delta reseeds the projection.
  `sync_machine_menus` consumes the catalog event, enrolled connection
  updates and theme changes in the Shell. `bar_input_with_attention`
  applies the same current connection projection. `SavedFacts::assemble`
  reads the enrolled SSH session list and removes sessions already open
  in the catalog. `RepoSnapshot::project` and `patch_paths` in
  `chrome_cache.rs` consume owner-supplied keys and preserve catalog order
  for aliases. `data::RosterFacts` retains tab and task ordering on a seed,
  and `RosterDelta::apply` preserves reverse delegation order on append.
  The first catalog Watch snapshot announces whether the agent will send
  repo keys. A supported feed can be unseeded or temporarily unavailable.
  It retries failures with a one-shot backoff while the Watch is open.

- **Cost and behavior.** Before, a tick clones catalog inputs and resolves
  each distinct local repo/home path, visits 40 workspace rows and up to
  70 tab roots, can load 1,000 task records twice, and can perform 40,000
  task/workspace membership tests in RosterFacts. Facts reads also follow
  reachable children. RepoSnapshot cost scales with distinct configured
  paths independently of the 100 branch rows. After, zero reads, queries
  or reprojection at idle beyond the existing feeds' own budgets. Initial
  projections can seed those same scopes off the UI thread, then a delta
  touches the affected workspaces,
  tasks, repos or fact-tree edges. On one change, redraw only the related
  bar/park/roster views. Changes outside the catalog that affect aliases
  must invalidate the owner projection via native path events for its
  admitted roots. Values become event-current instead of 15 s current.
  Preserve first-alias precedence, layered env, fallback run command,
  parked news, and the legacy remote and Safe Mode behavior.
- **Regression.** `saved_facts_and_repo_keys_do_not_poll` advances beyond
  two old ticks at the stated scale. Assert zero app canonicalizations
  with `REPO_KEY_RESOLVES`, zero bulk facts/roster calls with `FACTS_READS`,
  and zero desktop task-store reads, whole-catalog reprojections and
  fact lookups with ingress counters at the respective boundaries.
  Count redraws at the affected entities and guard the removed timer
  and synchronous RepoSnapshot resolve sites in Live. Change an alias, a PR, a task and a facts-only
  child independently. Assert each updates its consumers without a
  40-workspace/1,000-task recompute. The pre-frame test keeps the supported
  feed unseeded without a warning. The compatibility fixture runs the
  desktop against a real agent built from `2b487c53`, whose catalog sends
  no key frames, and checks the update notice.

**(d) Claude external runs.**

- **Before Slice 8.2.** `S/chat.rs:1945–1956` tried to start it on runtime attach.
  `S/chat/external.rs:10–65` checks for live Claude and a non-remote controller,
  then ticks every 5 s with no visibility check. It needs a nonzero local PID
  to seed the process watcher. A discovered run would add a Codex (exec) card
  and roster row (`gpui/crates/chat/src/view/external.rs:5–38`).
- **Hosted path.** Live local Claude sets `controller.remote` before
  `launch_remote` (`S/chat.rs:1089–1106`), and Preview sets it before attach
  (`S/chat.rs:838–849`). The remote transport constructs the session from a
  port (`C/harness/remote_chat.rs:309`, `C/chat/runtime.rs:210–237`); its
  PID is zero and `local_pid` returns `None` (`C/chat/runtime.rs:299–304`).
  Even with a controller flag regression, an empty root list on a fresh
  watcher never discovers a process (`C/codex_exec.rs:598–674`). Hosted chats
  therefore lost the cards and roster rows that worked from `e5df517a`
  until `31298a8b`. Slice 8.2 deleted the poll, its fields, registration and
  mirrors-guard exception.
- **Replacement.** The macOS agent gives each hosted Claude launch one
  random, in-memory environment marker. It is inherited by Bash children
  and survives reparenting. Agent-launched task workers and terminals do
  not receive it. The marker grants no permissions and does not enter
  logs, chat events or saved state. Bash tool starts and finishes and new
  rollouts from the existing Find watcher wake one coalescing native worker.
  It lists same-user Codex processes and reads arguments and the launch
  marker through `KERN_PROCARGS2` once per PID and birth time. It attributes
  marked exec runs to their launching chat, and checks ancestry when a
  process predates marking or its environment is unreadable. The marker
  table only contains current launches, so agent restart drops orphan
  attribution. The worker uses the existing rollout parser and verifies
  process identity when registering a kqueue exit notification. Native
  rollout writes update activity, including writes to a file the process
  still holds open.
- **Delivery.** One additive `external_runs` event carries the existing
  run type over the Claude chat stream to `set_external_runs`
  (`gpui/crates/chat/src/view/external.rs`). Each opted-in stream receives
  the current snapshot on attach and changes for its own chat. The relay
  forwards the client's opt-in header, so the same stream carries the
  cards to another Mac. The event stays outside the transcript cursor,
  and older peers continue using their existing history and event contract.
  An attach includes running cards and the last 50 completed cards, in
  start order. A Claude process exit ends any still-running cards in its pane.
- **Cost and behavior.** Seventy idle chats schedule zero discovery scans.
  One admitted batch lists the user's processes once. Ordinary rollout
  writes target their owning run and read a bounded tail on the native
  worker. An untracked modification is discarded at ingress. A pending card
  update arms a one-shot timer for that run's 500 ms delivery interval.
  Codex process exit reads the final tail and publishes it immediately.
  The native reader restarts with backoff after errors. A card update uses
  its row index even in a 10,000-event chat.
  Only a changed card and its chat view receive a projection update.
  Hidden panes retain the latest updates until shown.
- **Regression.** `hosted_codex_cards_follow_the_launch_across_bash_and_reattach`
  exercises the real launcher, native discovery and stream with fake Claude
  and Codex executables. It covers a foreground run and a background run
  reparented before writing its rollout, concurrent chat attribution, an
  unmarked terminal run, a marked non-exec process, activity and exit,
  reattach, older clients, a second viewer, idle at 70 chats, and marker
  exclusion from logs. The mirrors guard forbids restoring the desktop
  timer or desktop Libproc dispatch.

**(e) Run URLs.**

- **Today.** `S/lib.rs:4604–4636,5044–5070` scans all workspace panes,
  copies the full terminal text of unresolved run tabs when due, then
  looks for a URL in the last 200 lines (`S/bottom_panel.rs:663–699`,
  `gpui/crates/terminal/src/backend.rs:1225–1237`). It runs after the first
  launch even when all run tabs close. The detected URL selects the existing
  Run action's open behavior (`S/lib.rs:4894`).
- **Replacement.** Recognize URLs on the owning agent's existing PTY
  output ingress (`A/sessions.rs:394–418`) for explicitly tagged run
  launches. The new-run path currently uses the generic shell launcher
  (`S/lib.rs:5027–5032`, `S/pane.rs:290–307`), while restart already uses
  kind `run` (`S/lib.rs:5207–5215`). Carry the explicit run intent on both
  paths and keep stored launch and attach identities compatible.
  Use an incremental line scanner bounded to the last 200 lines and
  64 KiB of retained text per unresolved run. Evict the oldest bytes
  when either limit is exceeded, and release the scanner at the first
  accepted match. The agent's ordinary replay parser currently
  tracks modes without keeping screen text (`A/sessions.rs:164–171,321–334`).
  Cover split UTF-8, ANSI, wraps and overwrites. Commit a complete token
  once delimited or, for output without a trailing delimiter, after a
  single output-triggered settle deadline. Add the detected value to
  AttachTerminal metadata for that same authorized PTY, including replay
  after reconnect, with updates bound to the start identity. Preserve its
  first accepted match printed by the PTY, including a line later overwritten. Delete
  `run_url_poll`, `scan_run_urls`, and `next_url_scan`. Keep URL opening a
  user action and retain the platform's scheme check.
- **Cost and behavior.** Before, every 2 s after the first run the app
  traverses 40 workspace containers and 70 panes, and can copy up to
  70 terminal scrollbacks if all panes are unresolved runs. After, zero
  idle traversals and scrollback copies. Work is proportional to incoming
  run output and capped terminal history per unresolved run. Ordinary
  terminals and the branch/task counts add no work. Project at most the
  changed run tab's button, lazily on show if hidden. A complete match
  can appear sooner, and a partial/transient token need not become an
  Open URL button. Preserve restart clearing, command/path labels,
  accepted URL/port patterns and reconnect to the same running PTY.
- **Regression.** `run_url_uses_pty_event_without_scanning_panes` covers
  first start and restart, split output with escapes, hidden output
  and reattach, then close and advance through several former ticks.
  Assert one targeted affordance change, zero GPUI text scans, and no
  work on idle or on other terminals.

**(f) Four Repo guard exceptions.**

1. **Review popover.** On open, `S/chat.rs:921–949` runs
   `C/review_request.rs:281–344` for the workflow/inferred base, source,
   ahead count, short HEAD, dirty flag and error. Branch data uses a different
   base policy. Add a scoped read to the existing Repo service for this
   context and call the same helper in a blocking job on the owner. Keep
   the Settings projection for the review configuration. Delete the GPUI
   collector and guard exemption. Idle cost is zero today and after.
   One open costs one checkout query and the existing Git sequence on the
   agent, zero app subprocesses, independent of all fixture counts.
   Preserve the opened draft, settings and base precedence. Agent loss
   surfaces context unavailability rather than resolving on the desktop.
   `review_popover_context_comes_from_owner` opens and reopens with a custom
   workflow base, verifies context and stale-reply handling, and trips the
   guard/trace for any desktop Git call.
2. **Terminal restore.** `S/remote_shell.rs:2922–2924` calls
   `C/remote/launch.rs:246–273`, which can discover a checkout with libgit2
   for a local shell without saved `repo_dir`. The local branch has already
   checked that the tab directory exists. It uses `open_live_terminal` with
   the saved tab and never consumes the discovered cwd
   (`S/remote_shell.rs:2925–2940,2971–2993`). Only the remote branches
   consume `paths.cwd`, where the helper returns the local HOME fallback
   without discovery. Delete the desktop helper call, now-unused helper
   and guard exemption. Keep the saved tab directory for local and remote
   presentation and the existing local HOME fallback for remote terminal
   display. Use the existing managed StartSession/AttachTerminal path with
   the saved CWD and identity. For 70 qualifying legacy tabs, up to 70 app
   libgit2 discoveries disappear, with zero replacement repo lookups.
   Normal admission and the remote attach/fallback branches retain their
   existing costs and behavior. If the directory disappears during
   restore, keep the saved display path. The launcher still uses its
   declared repo fallback or surfaces its existing launch error
   (`S/task_host_launch.rs:585–604`). General local file/dir admission stays
   in Stage 8.
   `terminal_restore_has_no_desktop_git_discovery` exercises local tabs
   with/without `repo_dir`, nested and plain directories, a missing CWD
   and remote restore. It asserts the saved CWD and attach identity and
   rejects the removed source call via the Repo guard.
3. **Projected snapshot refs.** The desktop submits Git maintenance for
   explicit chat/workspace cleanup, and the startup/hourly sweep shares
   the same job (`S/chat/background.rs:23–65,77–99,145–155,161–240`,
   `S/chat.rs:1488–1500`). Users get retained recent snapshots and
   pruned obsolete refs. ListChatFacts's snapshot-checkout option returns
   only paths (`A/server.rs:1378–1398`). Put the maintenance body behind an
   owner-only cleanup action, called from the existing agent close/done
   path when it owns the action, with a scoped owner RPC for desktop
   cleanup intents and the existing sweep trigger. Reuse
   `C/turn_snapshots.rs:73–94` and derive checkout candidates and scope on
   the owner. Delete desktop Git/ref work and checkout list consumption.
   The startup/hourly timer stays in the app until Stage 8. Before, the sweep
   can visit checkout candidates from 70 saved panes across 40 workspaces
   plus recorded snapshot checkouts, with explicit cleanup scoped to its
   chats. After, one request per trigger, with discovery and ref work
   entirely on the agent. Preserve recorder-close ordering, cancellation
   and retention, with cleanup pending on owner loss. The 100 branch
   and 1,000 task rows contribute no independent fan-out.
   `snapshot_ref_maintenance_runs_in_owner` asserts no GPUI Git/ref
   accesses and checks chat/workspace cleanup and the existing sweep
   request against the same retained refs.
4. **PR review link.** On click, `S/work_sidebar.rs:2848–2896` first sends
   the existing owner PR Review command to clear unseen comments
   (`S/pr_live.rs:129–131,214–221`, `C/work/pr_watch.rs:1809–1820`). It then
   finds candidates from branch rows and reads origins in the app. Extend the
   existing PR Review request/receipt in `HostAction.PrWatch` with the
   admitted workspace and resolved checkout. Use the agent's branch
   projection and the existing ordered, case-insensitive origin match
   (`C/work/pr_actions.rs:332–369`). Return either an admitted checkout
   or the existing PR URL fallback. Delete local candidate/origin
   resolution and its guard exemption. With 100 visible branch rows this
   is up to 100 candidate origin reads today in the worst case. After,
   one action RPC, zero app reads, and at most the distinct candidate repos
   read on the agent on click, with no fan-out across 40 workspaces or
   1,000 tasks. Preserve first match, skip unreadable origins, unread
   comment handling, local review vs base, and fallback. The click uses the
   owner's current branch rows, so a stale row whose checkout no longer
   matches can now fall back to the URL. Agent loss retains the existing
   error. `pr_review_checkout_is_resolved_by_owner`
   covers matching, ambiguous and unreadable candidates and the URL
   fallback, with zero desktop origin reads.

**(h) Recreate directory.**

- **Today.** Find's dead-CWD flag exposes **Recreate directory & resume**
  for local results only (`S/find_sidebar.rs:1643–1656`).
  `S/sessions.rs:3219–3238` tests the CWD and runs `create_dir_all` in
  the app, then selects/reopens a saved workspace or starts a new one
  and resumes the same conversation (`S/sessions.rs:3265–3382`).
- **Replacement.** Keep native Find's `dead_cwd` for presentation. Add an
  explicit local-owner action on Find, keyed by the backend-qualified
  conversation ID and expected recorded CWD, with current Find
  ownership lookup. The caller supplies no destination path to create.
  The owner implementation lives in `A/find_service*` only. Verify that
  the path equals the folder recorded in the index and no component
  created is a symlink. Any recorded folder can be recreated, as today.
  Reject stale IDs, changed paths, files and symlink races before the
  idempotent create succeeds. Catalog.Admit/ResolveCheckout and StartSession currently
  require existing paths (`A/workspace_catalog/rpc.rs:627–679`,
  `A/server.rs:2059–2078`) and remain the regular admission/start route
  after the receipt. Continue the existing resume once per intent and
  surface errors there. Delete the app's existence gate and mkdir, keeping
  same-conversation reopening ahead of any create.
- **Cost and behavior.** No idle work today or after. A click changes from
  one app check and a directory creation proportional to missing path
  components to one owner RPC and that same filesystem work. The existing
  resume still searches up to 70 panes and 40 workspaces and can match
  worktree ancestry against 1,000 task rows (`S/sessions.rs:3155–3159,3253–3309`,
  `C/task_host/create.rs:64–89`). The 100 branch rows add no work.
  Preserve local-only explicit recovery, existing provider choice and
  the workspace selection order. An unavailable agent, stale recorded
  path or a symlink race fails before creating a directory through it.
- **Regression.** `find_recreate_directory_requires_owner_action` checks
  local missing/success, already-present and retry cases, revoked/remote
  callers, stale path and a symlink escape. The stopped-agent app trace
  must see zero mkdir effects and no terminal start.

#### Stage 8 ownership

General file and folder reads (including Files and folder picking),
attachments, logs, the turn-snapshot sweep scheduler, and the agent lifecycle
loop belong to Stage 8. The Work document metadata producer in (b) is the
Stage 7 exception to the general read transfer. Propose Stage 8 for removing
the browser status poll. The backend is already agent-owned and BrowserUi
is unary (proto line 16, `A/server.rs:1183`). Use browser-host status
publication and pane lifecycle/title events there, and retire the 1 s
status/label loop (`S/browser.rs:341–375,377–467`).

## 6. Behaviour changes versus v6

Each is required by the master plan or by a decision in §7. Nothing else
changes.

1. **Repo, Find and notifications need the agent.** With the agent down, git
   status, worktrees and Find results show their last data as stale; worktree
   actions and new searches are disabled; no notifications are posted. v6
   ran all of these in the app.
2. **Remote views go through the host's own feeds, relayed by the local agent**
   (HOST-OWNS-WORKSPACES, Stage 4 relay). With the laptop agent down, mini
   views are stale.
3. **Hidden views do no work, except notifications and an open tab awaiting its title.** The Work overview's
   branch rows refresh only while shown (v6: every 60 s hidden), and refresh
   on show if older than 15 s. A remote workspace's catalog rows, workers and
   git are fetched only while it is on screen (v6: every 3 s from launch).
   Attention for every open remote workspace stays live for the client's
   lifetime, on screen or not, so the laptop still notifies for mini chats,
   as v6 did; on an older host that is a 3 s attention poll, as v6.
   An idle Claude chat started in a hidden workspace without an Attention
   row no longer appears in that workspace's tab list within three seconds.
   It is discovered when the workspace comes on screen or the host reconnects.
   The active workspace's status is still collected while the Git sidebar is
   hidden, at v6's 15 s floor, as in v6.
4. **Status cadence is per checkout across clients.** Two clients on one
   checkout share one collection at the fastest cadence either would get. A
   single client sees v6's cadence.
5. **Notifications come from GitTerm, not from `osascript`.** macOS asks once
   for permission to show GitTerm's notifications, at launch or when the
   setting is turned on (never at the first notice), and they appear under
   GitTerm's name and icon, not Script Editor's. Banners still show while
   GitTerm is frontmost. If permission is denied, the notifications setting
   says so with a button to System Settings. Clicking a notice brings
   GitTerm forward; it does not select the tab (as v6, no tab focus).
6. **Missed notices are replayed on a resumed connection only.** When a
   client's stream to a host drops and resumes with its cursor (agent or
   network blip, laptop sleep, the app still running), a needs-you notice
   raised in the gap is shown if it is unacknowledged, still raised and under
   10 minutes old (master plan). v6 lost it. Launching GitTerm replays
   nothing, as v6. *For the owner's review.*
7. **An agent restart opens the launch grace again.** The 5 s launch grace
   from app launch is kept, per client, as v6. An agent restart also starts
   every client's notifier afresh, so edges in its first 5 s are swallowed
   and nothing is replayed (v6 had no agent in this path).
8. **Attention and unread state are per host.** Visiting a chat on one
   desktop clears its unread marker on the other. v6 had one desktop per host,
   so a single-desktop setup sees no change. Notification suppression is not
   shared: it stays per client (kept, below).
9. **`ListChats` is retired.** An older GitTerm searching a Stage 7 host gets
   "Update GitTerm". A Stage 7 GitTerm searching an older host gets "Update
   agent". Both Macs are updated together (D4).
10. **Relevance ranking uses a key stored in the agent** (decision D5). The
    key is entered once per Mac in Settings. If it is missing, Find says
    ranking is off. The request key contains the text, backend, scope,
    machine, and the sorted set of visible local IDs. v6 included transcript
    size and modification time when its index refreshed every 30 to 60 s.
    With live publication, a visible chat gaining text keeps its existing
    ranking until the search text, filters, or visible IDs change. The
    agent checks the request revision before charging for a ranking. Find
    retries one stale revision with the revision supplied by the agent.
    A second stale reply keeps the previous order until the key changes.
11. **Remote Find keystrokes are debounced** at 50 ms after the first one,
    and only the latest query runs on the host. v6 filtered a full remote
    list in memory after a slower open.
12. **The agent holds transient Work claims for repo discovery.** An app
    restart keeps an empty workspace's claim while the agent is running.
    An agent restart forgets it. The claim expires when the workspace owns its first
    chat, parks, closes or is deleted. v6 kept the claim in the app's
    memory. Claims do not enter the workspace document.
13. **Repo discovery follows the saved repo entry.** A second workspace that
    shares a home folder but has no saved repo entry no longer inherits the
    first one's environment. Discovery runs one folder probe at a time, so a
    folder that never answers holds up later repo joins until the agent
    restarts. It never holds up a save.
14. **Task worktree badges follow watched parent directories.** Folder
    changes that leave an external symlink entry unchanged, or a rename
    above the watched parent, can leave a badge stale until the next show
    or an affected task write. Archive Finished checks the current target
    directory when clicked and reports authorization failures by task.
15. **External Codex cards follow the hosted chat lifetime.** The app marks
    still-running cards finished when Claude exits. The old watcher followed
    those runs until their own exit. Up to 50 finished cards survive an app
    restart while the agent keeps that Claude chat alive.
16. **Repo settings and workspace-bar facts follow their inputs.** Canonical
    repo keys follow native changes to configured paths. Saved PR and chat
    facts update from the owner stream, and recent Work roots expire at their
    seven-day deadline. The agent's last repo-key projection remains on screen
    during a disconnect. An older agent can leave repo settings unavailable
    until it is updated. Roster membership after an external path alias change
    can remain stale until the next affected task or catalog change.
17. **Review lookups and snapshot cleanup use the owning agent.** The review
    popover requires an admitted workspace and checkout and has a 10 s
    limit. PR review chooses among matching checkouts in path order, with
    the main checkout ahead of linked worktrees in the same repository.
    It falls back to the URL when there is no match or checkout resolution
    fails after the comments were marked seen. Explicit snapshot cleanup
    derives its checkout scope from the selected workspace or chat. A late
    chat cleanup request is refused while that chat is live. The periodic
    sweep still removes legacy refs across recorded checkouts. Pending
    desktop cleanup intents live in memory while the app is open, as before.
    The catalog activation records the source root used by the desktop Work
    sweep and workspace cleanup, and the agent uses its `turn-snapshots`
    subdirectory. Workspace cleanup cancels only the desktop token for a
    hosted chat. Explicit hosted `CloseTab` reaches the owning recorder
    through the hosted process's close handler.
18. **Find directory recovery requires the local owner.** An unavailable
    agent or stale Find record rejects a new recovery request. Recovery
    rejects symlink components outside the standard macOS system aliases.
    Ordinary resume uses the last Find directory flag and the existing owner
    admission. The explicit recovery action can resume a folder that returned
    after Find marked it missing.
19. **Run URLs come from the PTY owner.** The first accepted match printed
    by a run wins even when the terminal later overwrites that line. Agents
    without RunUrl events leave the Open URL button unavailable.
20. **Work documents follow native events while the sidebar is open.** A
    Repo event, a change to the workspace's folders or repos, or Refresh
    resolves a retargeted document-root symlink; a plain workspace row change,
    such as a tab switch, does not run git. Until then, a path change above that root can leave its rows
    stale. The agent presents observable native stream failures and retries
    them with backoff. If the documents worker itself exits, the visible
    list retains its rows with a notice. Closing the last Work subscriber
    and reopening Work starts a fresh worker.
    The pinned FSEvents backend can silently lose its callback thread on a
    non-UTF-8 event path or an unknown event flag, as with Find. The Work
    stream and any blocked stop are confined to its documents worker.
    Refresh remains available when a stream registration fails. The agent's
    higher soft descriptor limit applies at startup and to the launchd
    configuration on the next install. Agents without the document stream
    capability show an update notice in Documents. Their running counts are
    unavailable through Work.
    The Documents heading and its notice can show above "Loading…" before the
    summary arrives. Documents written by chats known only from saved facts
    are listed. Worktrees come from git rather than registration files:
    prunable ones are dropped and linked ones are sorted by path.

Kept as v6: status reducer constants; no git file watchers; Find coverage
(Claude, Codex, Pi), order and matching; the watcher floor and 60 s safety
walk; preview limits; phone listing (30 recent Claude chats); phone push
rules; notification labels, the 5 s launch grace from app launch, repeat and
front suppression; **front suppression per client** (one Mac looking at a
chat never silences the other); **mute per client** (each Mac's
`notifications.needs_you` mutes that Mac's notices, from every host, mini
included); notifications for open workspaces not on screen, mini included;
the attention pulse; no remote worktree actions.

## 7. Decisions

Each is marked: *coordinator* (the coordinator confirms), *owner approval*
(the owner approves before the slice that needs it), *owner action* (the
owner does something before that slice), or *for the owner's review* (the
coordinator decides, the owner is shown it). Behaviour change 6 is also
listed for the owner's review.

1. **D1 · Status demand is the active workspace on each client.** Inactive
   workspaces hold no feed, as v6 polls only the active one. *Coordinator.*
2. **D2 · No git file watchers in Stage 7.** Keep v6's adaptive polling on the
   agent. Watchers on `.git` internals for large repos are a separate
   optimisation, worth doing only if slice 0 shows polling cost matters.
   *Coordinator.*
3. **D3 · No persistent data moves.** Every Stage 7 state is in memory in v6;
   the notice store stays in memory too. *Coordinator.*
4. **D4 · Retire `ListChats` outright at slice 4**, as the master plan says,
   with no capped compatibility list. The only full-list callers are GPUI
   remote Find (moved) and older Macs (told to update). **Cutover order:**
   both Macs install the slice 4 build together, in one session (mini, then
   laptop at once); in the gap each side's remote Find shows the update
   message, never wrong results. *Coordinator.*
5. **D5 · Relevance ranking runs on the agent, with the key in Stage 4's
   credential store** (the agent copy, `service:typesafe-ranking`, §2.3),
   entered through Settings with `SetRankingKey`. Not the launch
   environment: launchd agents do not get shell variables, and a plist
   variable would put the key in a readable file. A client never holds the
   key after entry. A missing key shows a visible state; ranking never turns
   off silently. Key presence on both Macs is a slice 4 precondition.
   *Owner action: provide the ranking key to each Mac's agent (Settings, once
   per Mac) before slice 4.*
6. **D6 · No remote worktree actions.** A shared bearer gets repo reads only,
   as v6. MACS-EDIT-EACH-OTHER covers workspaces, not worktree removal. Adding
   remote worktree actions later is one row in §2.7. *Coordinator.*
7. **D7 · Mute is per client.** Each Mac's `notifications.needs_you` stays
   in its own host's `HostSettings`. The client sends it as `notify` on each
   of its viewer streams, so each host's per-viewer notifier runs with that
   client's setting (v6's `enabled`), and the client also gates presentation
   on it. So the laptop toggle mutes mini notices on the laptop and nowhere
   else, as in v6. *Coordinator.*
8. **D8 · GPUI presents through `UNUserNotificationCenter` in process** (§2.4):
   no helper process; a delegate that shows banners while frontmost;
   authorization requested at launch or when the setting is turned on, never
   at a notice; a visible denied state; authorization kept across installs
   signed with the stable signing script. Its cost to the owner is a one-time
   macOS permission prompt, and notices showing under GitTerm instead of
   Script Editor (behaviour change 5). *Owner approved for slice 6.*
9. **D9 · The agent tracks PTY titles** (OSC 0/2) for attention, from the
   title events in the existing vte parser paths (§2.4), with no
   throughput change against Stage 4's `relay_bench`. 1(d) has no title
   tracking, so Stage 7 adds it in both paths. Clients do not report titles.
   *Coordinator.*
10. **D10 · Notice replay window is 10 minutes**, for still-raised,
    unacknowledged notices, on a stream resuming with a cursor only.
    *Coordinator.*
11. **D11 · Attention and unread are per host**, not per device (behaviour
    change 8); notification suppression and mute stay per client.
    *For the owner's review.*

Out of scope: git file watchers; full-text transcript search; Antigravity and
OpenCode in Find (not in v6's index); remote worktree actions; notification
click-to-tab; surviving agent restarts for notices; ranking remote results.
