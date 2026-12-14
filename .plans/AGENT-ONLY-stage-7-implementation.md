# TRU-150 · Stage 7 implementation: repo, Find, remote mirrors and notifications

**Implementation plan, revision 1 (plan only).**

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
  and STAGE4-TELL-TRACEY in `docs/agent-only.md`.

This plan does not restate those documents.

**Line references** are pinned to `b5564416`, the Stage 3 branch head this
task is based on. That head has the agent's headless worker terminals and
mirrored worker tabs, but GPUI still carries `agent_owns_tasks`
(`gpui/crates/shell/src/task_host.rs:547`) and the `Legacy`/`Host` task
decisions (`task_host_mirror.rs:17-50`). So the 1(b) GPUI task-host deletion is
**not** on this base. Slice 0 re-pins every reference against `v6` once
Stages 3, 4 and 6 are merged.

**When implementation can start.** Stages 3, 4 and 6 and 1(a–d) are on `v6`.
Slices 1 and 3 (agent services, additive) can start once Stage 4 is on `v6`.
The GPUI cutovers (slices 2, 4, 5 and 6) need Stage 6 as well. The repo and
Find cutovers delete code that reads `chat-meta/` and PR state, which Stage 6
moves.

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
| G3 | `C/status.rs:43-47,150-183,228-244` | Adaptive cadence: 5/10/15 s dirty, 5/10/15/30 s clean, 20 s not a repo. Floor 15 s when the Git view is not focused. `Input` drops a slowed interval to 5 s. `SchedulePoll` is dropped by the host (`S/owner.rs:1330-1340`) | per tick | yes | Same reducer, run by the agent per checkout (slice 1). Unchanged constants |
| G4 | `S/owner.rs:1342-1420` → `C/runtime.rs:259-270,345-355` → `C/git_status.rs:61-110,218` | `CollectStatus`: local `git status --porcelain=v2 --branch` and `rev-parse --show-toplevel`, git2 fallback. Remote goes to `GitStatus` | per due poll | yes | `Repo.WatchCheckout` (slice 2). One code path for local and remote; remote goes through the Stage 4 relay |
| G5 | `S/lib.rs:660-675`, `S/pane.rs:106-116`, `S/owner.rs:1286-1330,1678-1683`, `S/lib.rs:1334-1383` | Wake on window refocus, `Input` on terminal input, `EnterGit` on sidebar entry, immediate collect on tab, session, workspace or root change | events | yes (active workspace) | `Repo.SetDemand` advisory events (§2.2). The agent runs the same reducer intents |
| G6 | `S/owner.rs:1540-1650`, `S/review_reload.rs:1-60`, `R/repo.rs:105-185`, `C/git_diff.rs:177` | Review: one status job, then one git2 diff per changed file, in sequence. Loads when the review pane is shown, forced, or when the `SnapshotKey` changes | events | no | `Repo.Review` at a status revision (slice 2) |
| G7 | `R/repo.rs:20-110`, `C/review/collect.rs:63,153,181,231,263,547,686` | Aggregate review: status, ahead/behind, `for-each-ref`, then per-source diffs (branch, commit, range, turn). One-shot, no polling | on open | no | `Repo.AggregateReview` (slice 2) |
| G8 | `S/git_view.rs:126-205,247,917-1000`; `S/lib.rs:938-951` | Worktrees mode: `worktree list --porcelain -z`, `for-each-ref refs/heads`, then a full status per worktree. Reload after 15 s while shown (`:152`), on mode entry and after an action | 5 s tick, 15 s gate | no | `Repo.WatchCheckout` field `worktrees` (slice 2) |
| G9 | `S/task_panel.rs:3800-3860` → `S/git_view.rs:2350` | Tasks rail worktree counts: the same `collect()`, 15 s per root while the Tasks rail is shown | 5 s tick, 15 s gate | no | `Repo.WatchCheckout` field `worktrees` |
| G10 | `S/git_view.rs:1119-1131,1198,1207-1217,1269,1288-1307` → `C/task_worktree.rs:407,897,929,1038` | Worktree Open, Adopt and Remove (with `--force` on retry): ownership checks, then `git worktree remove` | user action | no | `Repo.WorktreeAction` (slice 2), with today's validation and task-worktree protections moved unchanged |
| G11 | `S/git_view.rs:933-955` from `S/task_panel.rs:1143,1211` | Task create form: `rev-parse --git-dir` (synchronous, on the UI path) and `for-each-ref refs/heads` | form open | no | `Repo.ListBranches` (slice 2) |
| G12 | `S/task_host.rs:1256,2663` | `folder_label` runs a full `git status` to name each new pane folder | per new folder | yes | Repo name from the catalog's admitted checkout (Stage 3). No git |
| G13 | `S/data.rs:1999-2101,2200-2218,2323,2356` → `C/work/worktrees.rs:49`; `S/files_view.rs:544` | Worktree follow: `worktree list --porcelain` when a chat tool call yields candidate paths, then `ContextChanged` | per chat tool event | **yes** | Agent: the session's followed worktree is computed from the agent's own chat events and published as session metadata (slice 2) |
| G14 | `S/work_sidebar.rs:35-54,551-700` → `C/workspace_overview::refresh`; `S/data.rs:1222,1313,1590-1665,2446` → `C/git_facts.rs:295,411` | Work overview: per owned branch `git status`, ahead/behind (`%(ahead-behind)`), `worktree list`; document scan. 10 s `GIT_TIMEOUT` each. `VISIBLE_POLL` 15 s, `VISIBLE_SLOW_POLL` 30 s, `HIDDEN_POLL` 60 s, `DOCUMENTS_POLL` 60 s (`C/work/state.rs:10-14`) | 5 s tick, gated | **yes, 60 s** | `Repo.WatchBranches` (slice 2), demand from shown Work sidebars only (behaviour change 3) |
| G15 | `C/remote/source.rs:146-227`; `S/remote_client.rs:98,338-350`; `S/remote_client/source.rs:30-70` | `WorkspaceSource` dispatch: local arm calls `collect_repo_status` and `collect_file_diff` directly; remote arm uses `block_on` over the RPC | per G4/G6 | as caller | Deleted. GPUI has one `Repo` client. `block_on` goes with it |

### 1.2 Find, chat index, history and overview

Index sources are Claude, Codex and Pi only (`C/chats.rs:79-86`); the walk is
`~/.claude/projects` (depth 1), `~/.codex/sessions` (depth 3) and
`~/.pi/agent/sessions` (depth 1) (`C/find.rs:912-998`). On this machine that is
1,839 transcripts (3.6 GB Claude, 4.5 GB Codex). Matching is a substring match
over title, folder, branch, issue keys, repos and child titles
(`C/chats.rs:215-260`); there is no full-text search. The native watcher starts
only in the agent (`C/find_watch.rs:1-2`).

| ID | Where | Today | Cadence and trigger | Runs hidden | Destination |
|---|---|---|---|---|---|
| F1 | `C/find_index.rs:16-35,181-327,340-349` | `SharedLocalIndex`: `Mutex<State>` + `Condvar`, one owner per home in each process. The walk runs outside the lock; waiters share one queued pass | per `refresh()` | n/a | Kept, agent process only. Queries take the published `Arc` snapshot (§2.3) |
| F2 | `C/find.rs:1036-1181` | `try_refresh`: walk three roots, `stat` every transcript, parse changed files, one cwd/git proof per unique cwd (unresolved re-tried after 30 s), sort by mtime | every `refresh()` call | as caller | Agent only, driven by the watcher. A query never forces a walk |
| F3 | `C/find_watch.rs:14-16,76-127,134-179,663-685,822-940` | Native watcher (FSEvents and others), epoch coalescing, `INPUT_FLOOR` 5 s, `INPUT_SAFETY_INTERVAL` 60 s recovery walk, 5 s probe | events, 60 s safety | agent | Kept unchanged. Its invalidations also feed `Find.Watch` (slice 3) |
| F4 | `S/data.rs:1666-1680` | `read_local_chat_index`: `refresh()` then a **full `Vec` clone** of every entry. Used by Find, Work, PR discovery and titles | per caller | as caller | Deleted (slice 4) |
| F5 | `S/find_sidebar.rs:3328-3475,3534-3640` | Find `LoadIndex`: F4, optional repo-root clear, Live catch-up, `attach_facts` (a `read_dir` of facts plus one file per entry, `C/chat_facts.rs:1117-1160`), `tasks.load()` + `resolve_tree` | on Find or picker open, freshness 30 s local, 60 s remote (`C/find/state.rs:9-10,173-197`) | no | `Find.Query` and `Find.Watch` (slice 4) |
| F6 | `S/find_sidebar.rs:3548-3552`, `S/remote_shell.rs:362,374,1186-1236`, `S/remote_client.rs:208,666-668`, `C/remote/client.rs:614-630` | Remote Find: full `ListChats` per remote, filtered in GPUI | Find open, 60 s freshness | no | `Find.Query` on the owning host through the relay (slice 4) |
| F7 | `S/find_sidebar.rs:3641-3670` | Preview: local `load_preview_data`; remote `ChatPreview` and `ClaudeChatHistory` | on selection | no | `ChatPreview` and `ClaudeChatHistory` for both (existing RPCs, now also local) |
| F8 | `S/find_sidebar.rs:3987-4210`, `S/lib.rs:925-957` | Overview: remote `ListClaudeChats` every 10 s (60 s while in flight); local transcript gist read every 4.5 s per open session in 4 MiB chunks | 5 s tick | no (gated `:4097-4107`) | `Find.WatchOverview{session_uids}` for shown sessions (slice 4). The agent tails transcripts it already writes or reads |
| F9 | `S/find_sidebar.rs:616-775,898-960` | Relevance ranking: POST to `api.typesafe.ai` with `TYPESAFE_API_KEY` from GPUI's env, 15 s timeout, local entries only | on filter change, sidebar active | no | `Find.Rank` on the agent (decision D5) |
| F10 | `S/work_sidebar.rs:680-935` → `S/data.rs:919,1013,1099-1104` | Work load reads the whole index (`read_live_chat_index` or `read_iced_chat_index`) plus repo, PR, branch and task facts | sidebar open, stale, `IndexChanged` | no (except stale-summary paths) | `Find.Query{scope: workspace}` plus Stage 4 `Work.Watch` and Stage 6 `WatchPrs` |
| F11 | `S/workspace_config.rs:1186-1196`; `S/chat/background.rs:88-105,255-263,315-375`; `S/sessions.rs:1223,1485-1530,3575` | Strip titles: whole-index walk and clone on turn end (at most every 30 s) and on title-binding events | events | **yes** | Session title in the session metadata the agent publishes (Stage 3 tab metadata). No index read |
| F12 | `S/sessions.rs:3341-3359` | After **Index older chats**: forced `LoadIndex` and every Work sidebar reload | after backfill | n/a | A `Find.Watch` reset from the agent after its backfill |
| F13 | `S/phone_host.rs:255-283,322-360` | GPUI phone host reuses GPUI's loaded index | follows F5 | n/a | Deleted with GPUI's index (the agent phone host is the only one after 1(b)) |
| F14 | `S/lib.rs:5594-5630` → `C/plan_limits::latest_codex_limits` | Usage page reads Codex rollouts in GPUI (Stage 6 O6) | on Usage open | no | `GetPlanLimits` (Stage 6) gains the Codex reading, parsed on the agent (slice 4) |

Agent-side Find and chat reads that change:

| ID | Where | Today | Destination |
|---|---|---|---|
| F15 | `A/server.rs:1149-1156,2038-2049` | `ListChats`: a fresh `refresh()` walk per call, clone of the whole `Vec`, no limit, **no admission check** | Retired at the slice 4 cutover (§2.6) |
| F16 | `C/remote/phone/agent_host.rs:507-526,595-607`; `C/remote/phone/phone_http.rs:905-1010` | Phone listing: `refresh()` walk and clone per request, then the 30 newest Claude entries (`RECENT_CHATS`) | Snapshot query, no walk per request, same 30 rows (slice 3) |
| F17 | `C/remote/phone/phone_http.rs:1200-1215`; `agent_host.rs:528+` | History: `read_dir(~/.claude/projects)` per request when the session path is not cached | Unchanged lookup, but through the index path map first (`claude_session_path`, no walk) |
| F18 | `A/pr_watch.rs:17,101-142`; `C/work/pr_watch.rs:403-480,1220-1232` | The agent registers the watcher and runs the 60 s safety walk inside the PR loop | Kept (Stage 6 owns the PR loop). Find invalidations come from the same watcher |

### 1.3 Remote and mini mirrors

No poll here is gated on a remote view being visible. Gating is only
`live_chat_enabled`, safe mode and `workspace_save_pending`
(`S/remote_workspaces.rs:1062-1066`).

| ID | Where | Today | Cadence | Runs hidden | Destination |
|---|---|---|---|---|---|
| M1 | `S/lib.rs:1007`, `S/remote_workspaces.rs:875-890` | `start_mirror_poll` at shell construction: `poll_mirrors` then `mount_adopted_chats`, forever | 3 s | yes | Deleted (slice 5) |
| M2 | `S/remote_workspaces.rs:892-894,1056-1330`, `:40-107` | Per connected remote, one job per pass: catalog snapshot or `list_workspaces`, `workspace_tabs` in batches of 128, `chat_snapshot`, worker summaries (batch or per name) | 3 s, or at once after a change (`:1445`) | yes | Relayed host streams (§4). Older hosts: agent poller on demand |
| M3 | `S/remote_workspaces.rs:1330-1448` | Publication on the UI thread: busy chats, workers, catalogs, `ClosedChats`, `apply_desktop_ack`, `mount_saved_mirror_tabs`, prune and sync workers, `refresh_find` + `cx.notify()` on change | per poll | yes | Delta application per stream into the affected entities only (slice 5) |
| M4 | `S/remote_workspaces.rs:895-1054`; `S/remote_catalog.rs:35,206-264`; `S/remote_client.rs:38,475` | Catalog watch per remote on its own OS thread with a current-thread runtime, re-armed by the 3 s poll; fixed 3 s reconnect | stream, 3 s | yes | One relayed `Catalog.Watch` per host while a view needs it (slice 5). No OS thread |
| M5 | `S/remote_workspaces.rs:1450-1554,2194-2230` | One-shot poll of an activating mirror; adopt | on demand | no | Relayed `Catalog.Snapshot` and host `ListWorkerSummaries` |
| M6 | `S/remote_shell.rs:849-930,3533` | Handshake per remote without a timer; re-called on a saved-facts refresh | events | yes | Connection health and capabilities from the local agent (`Hosts.Watch`, §2.5) |
| M7 | `S/task_host.rs:1059`, `S/task_host_mirror.rs:254-402` | Local task mirror loop: connect, `WatchTasks`, inner loop that drains channels with `try_recv` and sleeps `IngressPoll` 10–250 ms (`S/task_host.rs:144-174`); reconnect 1–30 s; 15 s ready deadline | 10–250 ms | yes | Event-driven `select!` over the streams. No polling sleep (slice 5) |
| M8 | `S/task_host_mirror.rs:133-148,196-250,447-475` | `receive` foreground wait and `resume_task_host`, both on `IngressPoll` | 10–250 ms | n/a | `receive` becomes an awaited reply. `resume_task_host` is 1(b)'s deletion |
| M9 | `S/task_host_mirror.rs:660-692` | `worker_snapshot` and `mirror_disconnected`: `LivePrs::accept_snapshot` + `cx.refresh_windows()` | per snapshot | yes | **Stage 6** (`WatchPrs`, no `refresh_windows`). Stage 7's guard checks it is gone |
| M10 | `S/task_host_mirror.rs:194-207,696-722,903` | Pane delivery publication and receipts | per tick | yes | **Stage 6** slice 6 (pane delivery retired) |

### 1.4 Attention and notifications

| ID | Where | Today | Cadence | Runs hidden | Destination |
|---|---|---|---|---|---|
| N1 | `S/notifications.rs:432-455`, started at `S/owner.rs:344-346` (Live only) | 200 ms tick calls `notification_scripts` and posts each script | 200 ms | yes | Deleted. The agent decides on each observation change (slice 6) |
| N2 | `S/notifications.rs:604-731` | Builds one observation per pane and per task, runs `NeedsYouNotifier::observe`, maps nudges to scripts | 200 ms | yes | Agent `AttentionService` (§2.4) |
| N3 | `S/notifications.rs:604-615`, `S/task_host_sessions.rs:13-29` | `acknowledge_task_attention(front task)` on **every** tick, even when notifications are off; a synchronous task-store write path | 200 ms | yes | Agent: once per front change (`Attention.SetFront`) |
| N4 | `S/notifications.rs:616-623`, `S/lib.rs:352` | `notifications.needs_you` setting; disabled drops queued parked scripts | per tick | yes | Agent reads `HostSettings` (decision D7) |
| N5 | `S/notifications.rs:640-680,700-727` | Pane facts: chat `needs_you`, `running`; terminal `needs_input` or title attention, `running` from the title spinner or task live state, `requires_work`; task `RequiresInput` targets | per tick | yes | Agent observations from its own chats, PTY titles and task store |
| N6 | `S/notifications.rs:458-552` | `front` = active workspace and active session; per-chat `cx.observe` | on sync | n/a | Client sends `SetFront`; the agent combines (§2.4) |
| N7 | `S/notifications.rs:32-120`, `S/chat.rs:1864-1868` | `ChatAttention` reducer per chat; hidden chats keep ingesting events to keep it current | per harness event | **yes** | Agent per-session attention, published as `SessionAttention` deltas. Hidden client chats stop ingesting for attention |
| N8 | `S/notifications.rs:732-790`; callers `S/task_host.rs:1645`, `S/task_host_watchdogs.rs:268`, `S/task_host_launch.rs:1996`, `S/task_host_runs.rs:581` | Delegation results set the parent chat's attention unless the parent is front | events | yes | Agent: the executor already sees these events (1(b), Stage 5) |
| N9 | `S/park.rs:547-565` | Parked-return notice, bypassing the notifier | event | yes | Agent park transition (Stage 3) emits it, same bypass |
| N10 | `S/notifications.rs:563-602`, `C/attention.rs:5` | Attention pulse, 500 ms, while a pane shows `HumanInputRequired` | 500 ms | n/a | **Kept in the client** (rendering). It reads `SessionAttention` |
| N11 | `C/attention_notifications.rs:41-112` | `NeedsYouNotifier`: `LAUNCH_GRACE` 5 s, `REPEAT_AFTER` 60 s per `(target, label)`, level-triggered | n/a | n/a | Reused unchanged by the agent |
| N12 | `C/attention_notifications.rs:114-162` | `osascript -e 'display notification …'` on a spawned thread: a **native helper process per notification** | per notice | n/a | Deleted from client reach. GPUI presents with `UNUserNotificationCenter` in process (decision D8) |
| N13 | `C/attention.rs:77-108`, `C/attention_notifications.rs:164-190` | Title glyph classifiers (`✳` idle/needs input, spinner = working) | n/a | n/a | Used by the agent's PTY title tracker (slice 6) |

Agent side today: phone push reuses `NeedsYouNotifier` with `front: false`,
same 5 s and 60 s rules, one-shot Finished/Failed per turn
(`C/remote/phone/phone_push.rs:85-228`), registered at `A/server.rs:2595-2601`.
The agent already maps attention to park wake reasons (`A/local_host.rs:1785-1792`)
and to worker rows (`A/worker_summaries.rs:155,211-213`). The agent's PTY
sessions (`A/sessions.rs`) do **not** track terminal titles today.

### 1.5 Agent handlers Stage 7 extends

| ID | Where | Today |
|---|---|---|
| A1 | `A/server.rs:1026-1073` | `GitStatus`: catalog-admitted checkout (`admitted_git_checkout`, `:344-360`), `spawn_blocking`, fsmonitor off. Stateless, one collection per call |
| A2 | `A/server.rs:1075-1147` | `GitDiff`: repo-relative path check, containment, 3,000-line cap (`A/git.rs`) |
| A3 | `A/workspace_catalog/rpc.rs:322-380` | Catalog `Watch`: snapshot then deltas, `projection::visible` for non-full access, ends on revocation, channel 4 |
| A4 | `A/server.rs:753-771`, `A/task_host.rs:434-452` | `WatchTasks` (local owner only), full snapshot per change, channel 1 |
| A5 | `A/server.rs:907-1024` | `ListWorkspaces`, `ListWorkerSummaries` (batch decode off the executor) |
| A6 | `A/server.rs:834-905` | `Handshake` capability list |

### 1.6 Assigned to other stages (checked by the Stage 7 guard)

- GPUI task-host git: task create, prepare and remove (`S/task_host.rs:1815-1960`,
  `S/task_host_panel.rs:258-372`), delegation guards (`S/task_host_delegate.rs:916-1077`,
  `S/task_host_runs.rs:839-880`), delivery probe and push
  (`S/task_host_panel.rs:27-100,362-372`). These belong to the GPUI task host,
  which **1(b)** deletes. If any survives on `v6` at slice 0, it is reported to
  the coordinator as a 1(b) gap; Stage 7's guard fails on it either way.
- GPUI PR loops (`S/pr_live.rs:125-285,543-565,2549-2575`) and the Live fact
  catch-up (`S/data.rs:1686-1730`): **Stage 6** (F4, F5 and slice 7 there).
- Work notes git (`S/work_background.rs`, `C/work_notes.rs`): **Stage 4**.
- Folder picker and Files tree directory reads (`S/folder_picker.rs:281,634`,
  `S/files.rs:203`): file content, **Stage 8**.

## 2. Query and subscription contracts

### 2.1 Rules for every Stage 7 contract

- **Additive.** New services and messages in `proto/gitterm/agent/v6/agent.proto`.
  No existing field, number or RPC changes meaning. `ListChats` keeps its
  number and messages; only its handler changes at the cutover (§2.6).
- **Capabilities.** Each service is advertised in
  `HandshakeResponse.capabilities` only when served: `repo_feed_v1`,
  `find_v1`, `hosts_v1`, `attention_v1`. Clients send `gitterm-stage7: v1`,
  following the catalog `REQUEST_CAPABILITY` pattern
  (`C/remote/catalog.rs:24`). A new client against a host without the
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
| `WorktreeAction{request_id, workspace_uid, checkout, open \| adopt \| remove{force}}` | Runs today's checks (`C/task_worktree.rs:407,897,929,1038`) on the owning agent. Returns a receipt; the feed publishes the new worktree list |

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
| `Watch{scope}` | `{revision, changed_ids[] \| reset}` invalidations. A client re-queries only the pages or IDs it shows |
| `WatchOverview{session_uids[]}` | Running state and gist for shown sessions (F8). Capped at 64 sessions per stream |
| `Rank{text, candidate_ids[] ≤ 255}` | The agent calls the ranking service (F9) with the key it holds. Returns ordered IDs or a typed `ranking_unavailable` |

**Index and query.** The agent keeps the one `SharedLocalIndex` per home
(F1). The published `IndexSnapshot` gains a per-entry partition key
(workspace UID or checkout root) and a `paths` map, built off the lock after
each walk. A query takes the state mutex only to clone the `Arc` snapshot,
then releases it before filtering, ranking, paging or serialising, on a
blocking worker. A query never calls `refresh()`; only the watcher and its
60 s safety walk start walks. A `revision` is the snapshot generation, so a
page held across an update stays consistent without cloning the index.

**Opens.** Opening a result resolves through Stage 3 by session UID and
workspace UID, including closed and parked rows and remote rollover. Coverage,
ranking and source records are unchanged: Claude, Codex and Pi, as today.

**What the client keeps.** The filter text box, the selected row, scroll and
page position, and the result list it was last given (shown as stale while
the agent is down).

### 2.4 `Attention` (`attention_v1`)

| RPC | Contract |
|---|---|
| `Watch{from}` | Snapshot of `SessionAttention{session_uid, reason, pending, since}` for the caller's visible workspaces and the unacknowledged notices, then deltas and new `Notice{notice_id, target, label, title, body, raised_at, expires_at}` |
| `SetFront{request_id, workspace_uid?, session_uid?, task_id?}` | Advisory focus from one device, sent on change |
| `Visit{request_id, session_uid}` | Clears `CompletedUnread` and the delegation reasons, as `ChatAttention::visit` does today |
| `Ack{notice_ids[]}` | The device presented the notice |

**Service policy.** One `AttentionService` per agent. It runs today's
`NeedsYouNotifier` (N11) unchanged on observations built exactly as N5 builds
them: chat runtime requests and turn ends from the agent's chats, PTY titles
from a new title tracker on agent sessions (OSC 0/2 only, O(bytes) on the
existing read path, an observation only when the title changes), and task
`RequiresInput` from the task store. A target is `front` when the last `SetFront`
of any live desktop viewer names it. A viewer is a local verified device, or
one relayed stream from another Mac (its shared bearer carries no device);
its front ends when its stream ends. The phone push watcher keeps its
own notifier with `front: false`, as today.

**Timing parity with v6.** Same 5 s launch grace (from agent start), same
60 s repeat per `(target, label)`, same level-triggered edges, same labels
(only `INPUT_REQUIRED` and `WORKER_BLOCKED` notify), same front suppression,
same `requires_work` rule, same parked-return bypass. The agent evaluates on
each observation change instead of a 200 ms poll, so a notice is raised at
the edge, no later than v6's worst case of 200 ms. Notices are deduplicated
by `notice_id` per device.

**Replay.** After a reconnect the snapshot includes notices that are
unacknowledged, still raised and less than 10 minutes old (master plan:
"Replay eligible notices with acknowledgement/expiry after reconnect";
behaviour change 6). The notice store is in memory; an agent restart drops
it, as v6 drops its state on app restart.

**What the client keeps.** Presentation through the platform notification
API, the attention pulse and tab markers (rendered from `SessionAttention`),
and its own focus, reported to the agent.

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
| `Repo.WorktreeAction` | yes | **no** (v6 has no remote worktree actions: `C/remote/source.rs:62-64`) (decision D6) | no |
| `Find.Query`, `Watch`, `WatchOverview` | yes, the host index | yes, the same chats `ListChats` returns today: no narrowing, no widening | no RPC. The phone listing keeps its 30 recent Claude rows (OVERNIGHT 1) |
| `Find.Rank` | yes | no | no |
| `Attention.Watch`, `SetFront`, `Visit`, `Ack` | yes | yes, scoped to this host's catalog workspaces (a laptop viewing mini chats is told about them, as v6 does through its mirror panes) | no (APNs unchanged) |
| `Hosts.Watch` | yes | no (relay is local-owner only, Stage 4) | no |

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
`~/gt-gate`, with the installed launchd agent (not one started from a
terminal), as for Stage 4 `relay_bench`. One extra run from the laptop
through the relay to the mini is recorded alongside.

**How.** `stage7_bench`, an `#[ignore]` integration test run with
`--ignored` on the gate machine, against an isolated agent root. It runs v6's
direct path and the agent path in one process tree, interleaved, 50
iterations each after 5 warm-ups, and prints p50 and p95.

| Path | Direct (today) | Through the agent | Bar |
|---|---|---|---|
| Git status, largest checkout, clean | `collect_repo_status_with` in process | `WatchCheckout` first snapshot at the client | agent p95 ≤ direct p95 + 10 ms |
| Git status change | touch a file, next due collect | delta received at the client after the same collect | added p95 ≤ 5 ms over the collect |
| Diff, largest changed file | `collect_file_diff` | `GetDiff` | agent p95 ≤ direct p95 + 10 ms |
| Find open, 10,000 entries | `read_local_chat_index` (refresh + clone) + `attach_facts` + filter | `Query` first page (200) | agent p95 ≤ direct p95 |
| Find keystroke | in-memory filter of the cloned `Vec` | `Query{text}` first page | agent p95 ≤ 30 ms |
| Query during an index update | n/a | `Query` while a walk publishes | state mutex held ≤ 1 ms per query; query p95 within 10% of the idle case |
| Remote Find (laptop → mini) | `ListChats` + local filter | relayed `Query` first page | recorded; agent ≤ direct |

Missing a bar blocks the cutover slice for that path (2 for repo, 4 for
Find). The numbers go in that slice's PR.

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
  goes only to streams whose visible workspaces contain that session. The
  client redraws that tab marker; no `refresh_windows`, no Shell notify.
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
- **Per event:** O(1) attention work per chat event (v6 scans 70 panes and
  every task every 200 ms). O(bytes) title scan per PTY read. No catalog or
  task-store write per event; the front-task acknowledgement is one write per
  focus change (v6: a call per 200 ms tick, N3).

### 3.5 Budget tests

- **Agent idle CPU budget** (master plan): `agent_idle_cpu_budget`, headless,
  40 workspaces, 10,000 transcripts, a 10,000-event chat, ten settled idle
  seconds, in two cases: zero subscribers, and the settled demand of a
  70-pane client with hidden panes unsubscribed. It asserts, in CI and on the
  gate machine: zero full-index clones, zero catalog writes, zero legacy
  remote polls without subscribers, and the scheduled work per active feed
  above. It asserts process CPU time (from `getrusage`) under a ceiling set at
  twice the baseline measured on the gate machine in slice 0, recorded in the
  test. A last-unsubscribe case with an older remote host fails if its
  polling continues.
- **Desktop idle redraw budget:** the unchanged 71-pane
  `idle_redraw_tests::big_workspace_attention_pulse_budget` after slices 2, 4,
  5 and 6, plus a Stage 7 assertion in the same fixture: zero `Repo`, `Find`
  or `Attention` requests from hidden panes in the ten idle seconds.
- Both results are recorded together in the slice 7 PR.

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
- busy and closed chats: carried by `Attention` snapshots and the catalog's
  tab metadata, replacing `chat_snapshot` polling.

Each stream lives while a view that needs it is visible: the open remote
workspace for its catalog rows, workers and repo feeds; the Find sidebar for
`Find`. The local agent's relay multiplexes them on one HTTP/2 connection per
host, under the 256-stream cap.

**Older host agents.** For a host without `repo_feed_v1`, `find_v1` or
`attention_v1`, the local agent serves the same stream to the client by
polling that host's existing RPCs, **only while subscribed**: one shared
schedule per `(host, feed)` at v6's 3 s cadence (`GitStatus` at the status
reducer cadence), cancelled on the last unsubscribe. Find on a host without
`find_v1` shows **Update agent** (a full-list-only agent cannot serve paged
search). Mutations and runtime actions need the host's current capability.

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
| 0 | Re-pin and baseline | Merge `origin/v6`, re-pin every reference, confirm Stages 3, 4, 6 and 1(a–d) are in, report any §1.6 row still present. Pick the largest checkout on the gate machine. Record v6 baselines for §3.2 and the agent idle CPU baseline. Confirm whether 1(d) already tracks PTY titles | none (measurement PR or checkpoint note) |
| 1 | Agent `Repo` feeds | `A/repo_feed.rs`: `CheckoutFeed` with the `C/status.rs` reducer, worktree collection, branches, diff, review, aggregate review, `WorktreeAction` with the moved checks. Capability `repo_feed_v1`. `GitStatus` and `GitDiff` stay for older clients | `repo_feed_shared_by_two_clients` (one collect, one delta each); `repo_feed_last_unsubscribe_stops_git` (process counter); `repo_feed_cadence_matches_v6` (reducer intervals for dirty, clean, focused, input, wake); `repo_feed_no_change_no_delta`; `repo_feed_slow_subscriber_reset`; `repo_diff_stale_revision_aborted`; `worktree_action_keeps_task_protection` (remove of a task worktree refused as today); principal table rows for `Repo` |
| 2 | GPUI repo cutover | `owner.rs` `CollectStatus` and review → `Repo`; G1 clock deleted; G5 → `SetDemand`; `git_view.rs` worktrees and actions → feed and `WorktreeAction`; review crate → `Review`/`AggregateReview`; task form → `ListBranches`; Work overview → `WatchBranches`; G12 from catalog; G13 from agent session metadata; G15 deleted. Guard (below). Bench bar for repo | `gpui_repo_guard` (§5.1); `git_sidebar_hidden_holds_no_stream`; `inactive_workspace_no_repo_stream`; `work_overview_hidden_no_branch_stream`; `repo_bench` (gate machine, recorded) |
| 3 | Agent `Find` service | Partitioned snapshot, `Query`, `Watch`, `WatchOverview`, `Rank`; facts and task links joined on the agent; phone listing and history from the snapshot (F16, F17). `ListChats` unchanged in this slice | `find_query_never_walks` (walk counter stays 0 across 100 queries); `find_query_releases_mutex` (an update and an admission lookup proceed while a slow query filters); `find_paged_large` (10,000 entries, 200 per page, stable across an update by revision); `find_cursor_gap_reset`; `find_watch_changed_ids_only`; `find_missed_watch_event_recovered_by_safety_walk`; `find_burst_coalesced` (100 file events → one update); `phone_listing_no_walk`; `find_rank_owner_only` |
| 4 | GPUI Find cutover; `ListChats` retired | `find_sidebar.rs`, `data.rs`, Work load, strip titles, overview, picker recents and remote Find → `Find`; F14 Codex limits → `GetPlanLimits`; GPUI index, `attach_facts` and preview readers deleted; `ListChats` handler → "Update GitTerm". Guard. Bench bar for Find | `gpui_find_guard`; `list_chats_retired_update_required`; `find_hidden_sidebar_no_stream`; `strip_titles_without_index`; `find_bench` (gate machine, recorded) |
| 5 | Mirrors | Host `WatchWorkerSummaries`; local `Hosts.Watch` and the older-host poller on demand; GPUI M1–M8 deleted and replaced by relayed streams tied to visible remote views; `task_host_mirror.rs` loop made event-driven | `remote_views_hidden_no_streams`; `older_host_poll_only_while_subscribed` (and stops on last unsubscribe); `remote_rename_and_loss` (same host identity, stale marking); `incompatible_capability_update_agent`; `credential_rotation_reattaches` (Stage 4 relay); `stale_destructive_request_refused` (a worktree remove at an old revision gets `Aborted`); `task_mirror_no_poll_sleep` (no timer wakes with an idle stream) |
| 6 | Attention | `AttentionService` with `NeedsYouNotifier`, PTY title tracker, `SetFront`, `Visit`, `Ack`, `Watch`, parked-return notices, front-task acknowledgement; GPUI N1–N9 and N12 deleted; `UNUserNotificationCenter` presenter in GPUI; tab markers and pulse from `SessionAttention` | `attention_timing_parity` (the three existing `attention_notifications` tests replayed through the service with the same clock); `attention_front_from_any_device`; `attention_dedupe_across_focus_and_reconnect`; `attention_replay_expiry`; `parked_return_bypasses_notifier`; `front_task_ack_once_per_change`; `hidden_chat_no_attention_ingest`; `gpui_attention_guard` |
| 7 | Audit | Agent-down trace of the repo, Find, mirror and notification UI against isolated roots (`GITTERM_V6_CONFIG_DIR`, `GITTERM_V6_AGENT_CONFIG_DIR`, `GITTERM_GPUI_CONFIG_DIR`); both idle budgets; Done checklist ticks | `stage7_agent_down_trace`: no collection job, watcher, subprocess or delivery loop starts in GPUI, with a negative control (a test build re-enabling one deleted poll must fail it); `agent_idle_cpu_budget`; the 71-pane budget |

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
- **mirrors:** no `std::thread::Builder` or `Runtime` construction in
  `remote_*.rs`; no timer loop in `remote_workspaces.rs`,
  `task_host_mirror.rs` or `remote_catalog.rs`.
- **attention:** no `NeedsYouNotifier`, `post_notification_script`,
  `post_needs_you_notification` or `osascript`.

`C/attention_notifications.rs`'s posting functions (`post_*`,
`needs_you_notification_script`) move to the root crate (`src/`), which the
agent and the retired Iced binary share, so the GPUI build cannot link them
and Iced still compiles. The notifier and title classifiers stay in core.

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
3. **Hidden views do no work.** The Work overview's branch rows refresh only
   while shown (v6: every 60 s hidden), and refresh on show if older than
   15 s. Remote mirrors are no longer polled while no remote view is open (v6:
   every 3 s from launch). The active workspace's status is still collected
   while the Git sidebar is hidden, at v6's 15 s floor, as in v6.
4. **Status cadence is per checkout across clients.** Two clients on one
   checkout share one collection at the fastest cadence either would get. A
   single client sees v6's cadence.
5. **Notifications come from GitTerm, not from `osascript`.** macOS asks once
   for permission to show GitTerm's notifications, and they appear under
   GitTerm's name and icon, not Script Editor's. Clicking one brings GitTerm
   forward; it does not select the tab (as v6, no tab focus).
6. **Missed notices are replayed.** A needs-you notice raised while the client
   was disconnected is shown on reconnect if it is unacknowledged, still
   raised and under 10 minutes old (master plan). v6 lost it.
7. **Launch grace is from agent start.** Restarting GitTerm no longer opens a
   5 s window in which edges are swallowed, because the agent's state
   survives; an agent restart does. Timing, repeat and suppression rules are
   otherwise v6's.
8. **Attention and unread state are per host.** Visiting a chat on one
   desktop clears its unread marker on the other. v6 had one desktop per host,
   so a single-desktop setup sees no change.
9. **`ListChats` is retired.** An older GitTerm searching a Stage 7 host gets
   "Update GitTerm". A Stage 7 GitTerm searching an older host gets "Update
   agent".
10. **Relevance ranking uses the agent's key** (decision D5). If the key is
    only in the app's shell environment today, ranking is off until it is set
    for the agent.

Kept as v6: status reducer constants; no git file watchers; Find coverage
(Claude, Codex, Pi), order and matching; the watcher floor and 60 s safety
walk; preview limits; phone listing (30 recent Claude chats); phone push
rules; notification labels, grace, repeat and front suppression; the
attention pulse; no remote worktree actions.

## 7. Decisions

Every item is technical and recommended; none needs the owner before
building. Marked *coordinator* where the coordinator confirms, *owner* where
the owner should be told.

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
   remote Find (moved) and older Macs (told to update). *Coordinator.*
5. **D5 · Relevance ranking runs on the agent**, with `TYPESAFE_API_KEY`
   read from the agent's launch environment, or from a host credential if
   Stage 4's credential store has a slot for it. A client never holds the key.
   *Owner: tell her the key must be available to the launchd agent.*
6. **D6 · No remote worktree actions.** A shared bearer gets repo reads only,
   as v6. MACS-EDIT-EACH-OTHER covers workspaces, not worktree removal. Adding
   remote worktree actions later is one row in §2.7. *Coordinator.*
7. **D7 · `notifications.needs_you` is a host setting** read from
   `HostSettings` by the agent, because the agent decides. A per-device mute
   can come later. *Coordinator.*
8. **D8 · GPUI presents through `UNUserNotificationCenter` in process.** No
   helper process. A bundled GPUI asks for authorization once at first
   notice. An unbundled dev build (no bundle ID) logs "notifications need the
   bundled app" once and presents nothing. *Owner: tell her about the one-time
   macOS permission prompt (behaviour change 5).*
9. **D9 · The agent tracks PTY titles** (OSC 0/2) for attention, unless slice
   0 finds 1(d) already does. Clients do not report titles. *Coordinator.*
10. **D10 · Notice replay window is 10 minutes**, for still-raised,
    unacknowledged notices. *Coordinator.*
11. **D11 · Attention and unread are per host**, not per device (behaviour
    change 8). *Coordinator.*

Out of scope: git file watchers; full-text transcript search; Antigravity and
OpenCode in Find (not in v6's index); remote worktree actions; a per-device
notification mute; notification click-to-tab; surviving agent restarts for
notices.
