# TRU-150 · Stage 6 implementation: PRs, chat facts, phone policy and MCP

**TRU-150 · Implementation plan, revision 2 (plan only)**

Revision 2 answers the plan review (verdict PROCEED WITH CHANGES) and the
coordinator's STAGE6-CALLS. The main changes:

- R, F and L are staged separately and activated together in one step. That
  step also archives R and switches the root (§2.1).
- GPUI's reads move to agent RPCs in slice 2, before the transfer (§5).
- More agent writers in the desktop root are listed (§1.8).
- The PR polling budget is restated in process spawns and round time (§4).
- The F fence has a bounded hold (§2.3).
- The rollback text, principal table, wire, behaviour list and decisions are
  corrected.

Slices are renumbered (§5): the deletion slice the review calls slice 5 is
now **slice 7**.

The source of record is Stage 6 of the agent-only master plan
(`AGENT-ONLY-master-plan.md` at `dcf7b315`), with its Principal model, Store
handoff and Done checklist. This plan also builds on:

- the Stage 4 plan, revision 2 (`AGENT-ONLY-stage-4-implementation.md`). It
  assigns `github-accounts.json`, the PR and phone-delivery settings consumers
  and the removal of the frozen catalog selection fields to Stage 6;
- the Stage 5 plan in this tree (`.plans/AGENT-ONLY-stage-5-implementation.md`).
  It defers the coupled task/PR/delivery journal and the versioned task
  projection and delta stream to Stage 6;
- the owner decisions AGENT-ONLY, AGENT-OWNS-ALL, PHONE-DEFAULTS-HOST,
  PHONE-MODES, PHONE-WAKE-MODE, OVERNIGHT 12-14, PI-CHATS, CATALOG-PRINCIPALS,
  MACS-EDIT-EACH-OTHER, WORKER-SURVIVES-RESTART and STAGE6-CALLS in
  `docs/agent-only.md`.

This plan does not restate those documents.

**Line references** are pinned to the assigned Stage 4 base, `f77e7f7c`.
Iced references use `iced-final-v6` (`e56894b2`). Slice 0 records the base
check, stage gaps and measurement status below.

**When implementation can start.** Slices 0 to 5 start once 1(b), Stage 2,
Stage 3, Stage 4 and Stage 5 are on `v6` (the master plan's list). Slice 6 (Q)
and slice 7 (the deletions and guard) also need 1(d). Deleting pane delivery
(D4) and the client MCP token feed (B4) is safe only when no chat or terminal
runs in GPUI (decision O4).

**Where Stage 6 touches earlier stages.**

- **Stage 4.** Stage 6 reuses Stage 4's handoff machinery unchanged: the
  `state_handoff.rs` helpers, the receipt states, the staging rename, the
  `stage4-floor.json` client floor and the `gitterm-stage4-stores` handshake
  list. It adds five handoff names to that list. Stage 6 consumers read the
  `HostSettings` snapshot in place of `settings.json` on the desktop root
  (§1.8 X6). Stage 6 also removes the frozen catalog selection fields (Stage 4
  §7.6), but only after handoff P is `active`.
- **Stage 5.** The PR owner and plan-limit writer run inside the Stage 5
  executor under the same task lease. Stage 6 leaves the Stage 5 commit edges,
  receipts and Resume path unchanged. Stage 5 deferred the coupled
  task/PR/delivery journal to Stage 6, and this plan does not build one
  (§2.5): PR, delivery and task stores stay separate files, each with its own
  idempotent receipt, so no cross-file transaction is needed.
- **Stage 3.** On macOS, PR discovery, worker discovery and backfill use the
  catalog in the agent root (`A/task_host.rs:419-428`,
  `C/work/pr_watch.rs:325-334,1252,1847-1852`). On other targets, these
  consumers keep the v6 legacy sources (O13). See the other catalog
  consumers in §1.8 X4.
- **1(b) round 6** fixed the Usage routing pin (L3) and **Index older
  chats** (F3). Both calls are present on this base in `465484e0`.
  Slice 2 uses the existing calls.

## 1. Inventory (done is measured against this list)

`S/` is `gpui/crates/shell/src/`, `C/` is `crates/gitterm-core/src/`, `A/` is
`src/agentd/`, and `B/` is `crates/gitterm-browser/src/`. The **desktop root**
is `config_paths::desktop_config_dir()` (`~/.config/gitterm-v6`). The
**agent root** is the agent's `store_dir`. The **services root** is
`ServiceContext::state_root()`. The agent builds it from the desktop root
(`A/task_host.rs:335`).

**The main finding.** 1(b) moved the PR loop, worker PR discovery, auto-tell,
fact writes, worker plan-limit writes and the browser into the agent process.
It did not move them into the agent root. `AgentTaskHost::start` builds
`ServiceContext::production(root, ..)` from the desktop root
(`A/task_host.rs:335`). `LivePrs` uses `services.state_root()`
(`C/work/pr_watch.rs:268-336`), and `browser_profile_dir` is
`<state_root>/browser-profile` (`C/preview/service.rs:408-415`). So today the
agent writes all of these stores in the **desktop** root, and Stage 6 moves
them. Some stores are already in the agent root:

- tasks (`TaskLeases::open`, `A/task_host.rs:325`);
- `mcp-tokens.json` (`A/mcp_credentials.rs:10`);
- `deliveries.json` (`A/local_host.rs:296`, rooted at `store_dir` by
  `server.rs:3214`);
- `phones.json` and `phone-host.json` (`A/phone_http.rs:136-140`, under the
  lease root).

### 1.1 PR watch, PR actions and GitHub accounts

| ID | Where | Process | Today | Stage 6 destination |
|---|---|---|---|---|
| P1 | `A/pr_watch.rs:10-42` (`run`), `:107-120` (worker scan, 5 s), `:121-201` (watch loop: 200 ms while a poll is due, else ≤5 s, `C/work/pr_watch.rs:379-388`); started at `A/task_host.rs:408-431,610-625` | agent | Agent PR owner on the **desktop** root | Same loop on the agent root (R/F/L activation) |
| P2 | `C/work/pr_watch.rs:564,872,1065,1165,1187,1391,1446` (`pr-watch.json`), `:1090` (`pr-actions.json`), `:1028,1503` (`merge-plans/`), `:1029,1123,1547-1563` (`github-accounts.json`), `:137-167` (discovery inputs: task store, catalog, accounts, `chat-meta/`, `merge-plans/`) | core, run by the agent | Whole-file `pr-watch.json` save after each poll publish | Agent root. Saves coalesced to one per poll round (§4) |
| P3 | `C/work/pr_watch.rs:1232-1299` (`poll_worker_jobs_cached`), `:276,336-339` (constructor default and explicit task-store path, set by the agent from the leased store at `A/task_host.rs:327,417-418`) | agent | A changed task file or catalog event admits a scan that reloads the whole task store with `TaskStore::load_shared` (`C/work/pr_watch.rs:1252-1254,1269-1296`) | In-process task revisions from the executor (§4) |
| P4 | `C/find_watch.rs:153-157` | core, PR owner's watch registration (`C/work/pr_watch.rs:418`) | Watches desktop `chat-meta/`, `merge-plans/`, `github-accounts.json` and `pr-watch.json` | Watches the agent root |
| P5 | `S/pr_live.rs:174-228` (`install`; non-test forces a mirror at `:181-182`), `:604-702` (confirm, execute, control forward), `:2506-2550` (`local_fact_writes`, `forward`, `accept_snapshot`) | GPUI | Mirror of the agent's `pr_watch_json` | **Slice 2:** reads `WatchPrs` (§3). Keeps forwarding actions. Slice 7 deletes the mirror code |
| P6 | `S/pr_live.rs:75` (`save_watch`), `:796-870` (`scan_workers`), `:871` (`mark_told`), `:904-946` (local `note_live_prs`, merge-plan write `:933`), `:1083-1100` (`read_accounts`), `:1157-1292` (`auto_tells`, `auto_tell_pr_news`; called each tick from `S/lib.rs:961`, returns early on mirror at `S/pr_live.rs:1223-1230`), `:233-292,335` (fixture loops, `cfg(test)`) | GPUI | Dead in shipped builds behind the mirror check, but compiled and linked | Deleted. Guarded (slice 7) |
| P7 | `S/work_sidebar.rs:2813` | GPUI | Reads desktop `github-accounts.json` directly | **Slice 2:** accounts come from the `WatchPrs` snapshot |
| P8 | `S/task_host.rs:1731-1792` (`merge_plan_set` writing desktop `merge-plans/`) | GPUI | Reachable only from GPUI's own task MCP ingress, which is unbound in shipped builds (`S/task_host.rs:770-813` are `cfg(test)`) | Deleted (slice 7) |
| P9 | `C/task_host/exec/effects.rs:884-885,931,954` | core, run by the agent executor | `merge_plan_set` and `merge_plan_get` resolve the root chat from desktop `chat-meta/` | Agent root |
| P10 | `src/config.rs:67-74`; `src/main.rs:7402,24230`; `src/work_prs.rs` | Iced | Reads accounts; polls worker PRs on Tick when writable | Historical. Fenced (§2.3) |
| P11 | `C/work/pr_actions.rs:142` | core | The error text says "fix github-accounts.json" | Names the agent-root path |

`github-accounts.json` has **no GitTerm writer**. Every match is a read. The
owner edits it by hand (decision O1).

### 1.2 Chat facts (`chat-meta/`)

All writes go through `chat_facts::runtime::write_facts`
(`C/chat_facts/runtime.rs:532-554`), plus `merge_plan::write_atomically` in
both `note_live_prs` copies. `facts_dir` is `C/chat_facts.rs:619`.

| ID | Where | Process | Today | Stage 6 destination |
|---|---|---|---|---|
| F1 | `C/work/pr_watch.rs:1926` (`Command::Note` → `note_live_prs` `:1409`), `:1933-1958` (`Command::FlushFacts` → `flush_live`, `C/chat_facts/runtime.rs:908`), `C/work/pr_watch.rs:1741-1767` (`read_pr_index` → `catch_up_workspace_prs_with_inputs`, `runtime.rs:1111`), `C/work/pr_watch.rs:1345` (`record_worker_prs`, `runtime.rs:1260`), `C/work/pr_watch.rs:1352-1358` (parent bootstrap file) | core, run by the agent | Writes desktop `chat-meta/` | Agent root (R/F/L activation) |
| F2 | `C/chat_facts/runtime.rs:564,713` (`ensure_issue_keys_backup`, `recompute_issue_keys`) | core, run by the agent | `chat-meta.bak-issue-keys-*` beside `chat-meta/` | Agent root. Existing backups are copied to recovery |
| F3 | `S/sessions.rs:3489-3537` (**Index older chats** → `HostAction.IndexOlderChats`, `A/task_host.rs:774-783`, `C/work/pr_watch.rs:1821-1907`, `C/chat_facts/runtime.rs:2145`) | GPUI and agent | Round 6 ships the agent backfill route | Slice 2 uses that call |
| F4 | `S/chat.rs:1034-1095` (`flush_live`; forwards when `LivePrs` is a mirror, writes locally when the global is absent), `S/chat.rs:1868` (pane `created_prs` → `note_live_prs`, forwarded) | GPUI | The local fallback is reachable when `LivePrs` is not installed | Fallback deleted in slice 7. After 1(d) the agent derives both from its own chats |
| F5 | `S/find_sidebar.rs:3565-3586` (`catch_up_workspace_index`), `S/data.rs:1693,1108` (`read_live_chat_index`, reached through `TaskSource::resolve` `:131`) | GPUI | Gated by `local_fact_writes` or the mirror | Deleted (slice 7) |
| F6 | `S/workspace_config.rs:1218-1228` (`read_iced_chat_index` → `attach_facts`), called from `S/sessions.rs:1683`, `S/data.rs:1110`, `S/chat/background.rs:354` | GPUI read | Reads desktop facts to decorate the chat index | **Slice 2:** `ListChatFacts` by chat ID (§3). Stage 7 replaces the whole index |
| F7 | `src/main.rs:16376,16471,16534,24230` | Iced | `flush_live`, `backfill_claude`, catch-up and worker PRs. Only catch-up checks `is_read_only()` | Historical. Fenced |
| F8 | `src/worker_prs.rs` (`scan_one`) | core, run by the agent | `worker-pr-scans/` records which delegation scans already ran | Agent root (R/F/L activation) |

Cadence today: the agent catch-up runs inside each PR refresh. Worker PR scan
runs every 5 s, gated by stamps. Backfill is the explicit button, in batches of
`BACKFILL_BATCH`.

### 1.3 Plan limits

| ID | Where | Process | Today | Stage 6 destination |
|---|---|---|---|---|
| L1 | `C/task_host/exec/launch.rs:61` (`PlanLimitsState::load`), `:1504-1539` (`poll_worker_plan_limits`, saves to `services().state_root()`), `C/task_host/exec/runs.rs:622` (`policy()` reads the file), `A/task_executor.rs:340,390` | core, run by the agent | Agent reads and writes desktop `plan-limits.json` | Agent root (R/F/L activation) |
| L2 | `S/task_host.rs:1006-1007` (state exists only when `!task_read_only`), `S/task_host_launch.rs:2034-2139` (`save_live_plan_limits`, `update_live_plan_limits`) | GPUI | Shipped GPUI is always read-only (`S/task_host_mirror.rs:28-33`; takeover is `cfg(test)`, `:481-493`), so this is dead | Deleted (slice 7) |
| L3 | `S/lib.rs:5948-6000` → `HostAction.SetRoutingPin` (`A/task_executor.rs:443-450`). The local fixture path is `S/task_host_launch.rs:2111-2119` (`routing_pin_changed`) | GPUI and agent | Round 6 ships the agent routing pin route | Slice 2 uses that call |
| L4 | `S/lib.rs:5937-5946` (`refresh_usage_limits` reads desktop `plan-limits.json`), `S/lib.rs:5855-5881` (Codex limits read from provider rollouts), `S/task_host.rs:1383-1393,2615` (MCP `plan_limits` effect, dead) | GPUI | Direct file read | **Slice 2:** `GetPlanLimits` snapshot. Slice 7 uses the agent's existing Codex readings and deletes the desktop rollout reader and dead MCP effect. Provider parsing moves in Stage 7 (O6) |
| L5 | `src/main.rs:9105` (`save_plan_limits`) | Iced | Writer | Historical. Fenced |

### 1.4 Delivery: auto-tell, task results, pane delivery and phone

| ID | Where | Process | Today | Stage 6 destination |
|---|---|---|---|---|
| D1 | `A/local_host.rs:296,343,1977` (`deliveries.json`) | agent | Agent root | Kept in place |
| D2 | `C/work/pr_watch_delivery.rs:21-36` (`pr-deliveries.json`), loaded at `A/pr_watch.rs:157` from `live.root` | core, run by the agent | Desktop root | Agent root (handoff R) |
| D3 | `C/tasks/store.rs:1470-1494` (`agent_outbox`) | core, run by the agent | Agent task store (1(b)) | Kept in place |
| D4 | Agent: `A/local_host.rs:684` (`set_pane_chats`), `:749` (`deliver_to_pane`), `A/mcp_proxy.rs:25` (`AppConnection.panes`), `A/server.rs:1053-1054`, `A/pr_watch.rs:146-154` (pane recipients). GPUI: `S/task_host_mirror.rs:790-994` (writes `pane-deliveries.json` in the desktop root, `:878,994`), `S/task_host_agent.rs:372,433`. Proto: `PaneChats`, `DeliverToPane`, `PaneDeliveryResult` (`agent.proto:616,642,796`) | agent + **GPUI, live** | The agent asks GPUI to type a result into an app-hosted pane. GPUI keeps the only receipt ledger | Retired in slice 6 after 1(d). The ledger is resolved into agent receipts once (handoff Q) |
| D5 | `S/task_host_delivery.rs:44-172,403` (`deliver_results`, `chat_turn_ended`, `flush_chat`), gated by `delivers()` `:139`; `S/task_host_agent.rs:672` (`reserve_agent_delivery`) | GPUI | Dead: always read-only in shipped builds | Deleted (slice 7) |
| D6 | `A/phone_http.rs:130-160` (listener, lease, `phones.json` in the agent root), `:59-66` (one-time import from the desktop root), `A/server.rs:823-886` (wiring), `C/remote/phone/phone_push.rs:201-347` and `A/server.rs:879-884` (APNs), `A/keep_awake.rs:7-60`, `A/server.rs:3321` (sleep prevention) | agent | Done by 1(b). Phone policy is the agent's `config.json` (`A/server.rs:839`) | Kept. Re-checked by the guard |
| D7 | `S/phone.rs:517-636`, `S/local_agent.rs:85-93,271-315` | GPUI | Phone panel: List, Create pairing, Revoke and enable toggle over gRPC. No bind, file or push | Kept (client UI) |
| D8 | `S/notifications.rs:474-490,646`; `C/attention_notifications.rs:115-146`; `src/main.rs:15146,23838` | GPUI and Iced decide and present | Desktop "needs you" notifications | **Stage 7** (decision O9). Not changed here |

### 1.5 Managed browser, MCP binds, credentials and the proxy

| ID | Where | Process | Today | Stage 6 destination |
|---|---|---|---|---|
| B1 | `A/task_host.rs:290-327` (binds under the lease; `LoopbackEphemeral` is `cfg(test)`, `:298-306`), `A/config.rs:23-25,52-88` (`127.0.0.1:8798`/`:8799`, loopback only) | agent | Agent binds task and browser MCP. Either bind failure fails `AgentTaskHost::start` | A failed browser bind disables only `browser_mcp`. A failed task bind disables worker launches (§3.1, behaviour change 8) |
| B2 | `A/mcp_credentials.rs:10-110` (`mcp-tokens.json`, 0600, `.mcp-tokens.lock`), `A/task_host.rs:333-353`, `A/task_executor.rs:75-76` (worker env) | agent | Agent-issued, agent root | Kept |
| B3 | `A/mcp_proxy.rs:42-84` (proxy bind and per-process bearer), `A/local_host.rs:846-857` (proxy URLs in Claude chats), `A/browser_host.rs:19-95` (browser admission) | agent | Agent proxy reaches only agent backends in shipped builds (`mcp_proxy.rs:163-198`) | Kept |
| B4 | `A/mcp_proxy.rs:90-133` (`validate_hello` rejects app MCP URLs in non-test), `:199-` (`cfg(test)` forward to an app backend); `TaskHostHello` MCP fields (`agent.proto:620-627`), `A/local_host.rs:1628-1631` (`register`); the agent-to-app `TaskMcp` event (`agent.proto:641`) consumed by `S/task_host_agent.rs:383-405` (`from_local_owner`) | agent + GPUI | App registration is test-only. **The agent still sends its task and browser MCP URLs and tokens to the desktop client** | Slice 7: the test branch is deleted and the agent stops sending service tokens to clients. A `TaskHostHello` with MCP fields gets a specific conflict |
| B5 | `C/preview/service.rs:408-415`; `B/browser_control.rs:1042-1090` (Chrome launch, `--user-data-dir`), `:4063-4067` | core and browser crate, run by the agent | Profile in the **desktop** root | Agent root (handoff B) |
| B6 | `S/task_host.rs:770-813` (test MCP hosts), `S/task_host_mirror.rs:486-615` (`resume_task_host`, `resume_browser_host`, `cfg(test)`), `S/task_host_agent.rs:83-100` (`start_agent_link`, invoked at `S/task_host.rs:1082`, sends empty servers), `S/browser.rs:30-70` (`LocalHost`, `cfg(test)`), `S/task_host.rs:1184-1208` (`Host::Local`, `cfg(test)`) | GPUI | Dead or test-only. The test code keeps `gitterm_browser` launch and bind in GPUI's dependency graph | Deleted (slice 7). Tests move to agent fixtures |
| B7 | `S/lifetime.rs:155-165,723` (`check_desktop_browser` → `B/browser_control.rs:3932-3962`) | GPUI | Read-only check that desktop `browser-profile` is released | **Slice 2:** removed from GPUI. The agent's handoff B quiescence check replaces it |
| B8 | `src/main.rs:21210-21243`; `C/task_mcp.rs:574-592` (`GITTERM_TASK_MCP_TOKEN` or random) | Iced | Binds its own browser and task MCP with its own profile | Historical. Fenced |
| B9 | `S/task_host.rs:721-726` (`ServiceContext::preview`), `C/preview/service.rs:278` (`TaskMcpNamespace::fresh`); preview-scoped executor roots `C/task_host/exec/runs.rs:535,586`, `effects.rs:806-814`; `B/browser_mcp.rs:3412` (Preview ignores `browser.json`) | GPUI Preview | Preview task services in the GPUI process | Isolated Preview agent (slice 4, decision O5) |

### 1.6 Catalog cleanup assigned by Stage 4

| ID | Where | Destination |
|---|---|---|
| K1 | Frozen catalog selection fields `active_workspace`, `active_tab`, `collapsed_issue_groups`, `collapsed_repo_groups` (Stage 4 §2.1, §7.6) | Dropped from the active catalog schema once handoff P is `active`. Their bytes stay in the Stage 4 source backup |

### 1.7 Assigned to other stages

- Desktop notification decisions (D8) and provider transcript discovery,
  including the Usage page's Codex rollout read (L4): **Stage 7**.
- The GPUI log server (`S/task_host.rs:841`, unauthenticated preview-log HTTP):
  **Stage 8** content.
- Phone creation actions: none exist. Any later one uses the same service
  APIs and grants.

### 1.8 Other agent reads and writes on the services root

These are the remaining `state_root()` uses on agent paths. The slice 1 test
"nothing in the services root" can pass only once each of them has an
explicit root.

| ID | Where | Today | Owner stage and destination |
|---|---|---|---|
| X1 | `C/delegations.rs:1212-1216` (`log_path`, `delegations/<id>.jsonl`), set for a run by `C/task_host/exec/runs.rs:331` (`codex_run`); reported as `log_path` by `delegation_record` (`C/delegations.rs:1304`, called at `C/task_host.rs:643`) | Agent-started Codex runs append their log in the desktop root | **Stage 6.** New runs use the work root, so they switch at R/F/L activation. A run in flight at the switch keeps its open file. Logs from earlier runs stay where they are as history. `delegation_record` names the file that exists: the agent root first, then the desktop root (decision O12). Never copied |
| X2 | `recordings/`: `A/browser_host.rs:30` (browser recordings), `B/browser_recording.rs:59-64` (`Recordings::new`), `A/server.rs:824-827` (the phone listener serves them; falls back to `desktop_root/recordings` when there is no task host), `C/remote/phone/phone_http.rs:1129` (`/api/recordings/<name>`). `A/phone_http.rs:314,499` are test fixtures | Desktop root | **Stage 6, handoff B.** Renamed with the profile (decision O2). The phone listener takes the browser root from the task host. With no task host, recordings report "unavailable" and no longer fall back to the desktop root. The fixtures follow the code |
| X3 | `B/browser_mcp.rs:664` (`BrowserEngine::from_shared_config(services.state_root(), ..)`, reads `browser.json`, TRU-177, once at start) | Desktop `browser.json`. No GitTerm writer: the owner edits it by hand | **Stage 6, handoff B.** Copied verbatim into the agent root. The source stays as history. After B is `active` the agent reads the agent-root file. The owner is told, as for O1 |
| X4 | `A/task_panel.rs:405-409` → `C/task_host/create.rs:86-110` (`task_workspace_gh_account`), `C/task_host/exec/launch.rs:827-834` (workspace environment), `C/task_host/exec/effects.rs:816-823` (`saved_workspaces`), and `C/remote/phone/agent_host.rs:369-403,502-505,862-870` (phone catalog consumers) | Task callers use the catalog through `A/task_host.rs:1116-1127`. Phone uses the catalog installed at `A/server.rs:860-869`. The PR owner uses the catalog on macOS and the desktop workspace file elsewhere (`A/task_host.rs:419-431,897-914`) | **Stage 3** (catalog). See O13 for non-macOS |
| X5 | `C/task_host/exec/effects.rs:474` → `C/task_host/create.rs:17-42` (`saved_task_worktree_root`) | The activated host settings supply `task_worktree_root`. Before activation the desktop setting supplies it. The default path is `<desktop root>/worktrees` | **Stage 4** owns the setting (it comes from `HostSettings`). **Stage 6, slice 1** makes the worktree root explicit. The default path stays `~/.config/gitterm-v6/worktrees/`, because existing worktrees are registered in their repositories and task rows hold their absolute paths (decision O11). Nothing moves |
| X6 | Settings read from the services root: `C/task_host/exec/runs.rs:630-640` (`settings()`), `A/task_executor.rs:84-86,351-362` (launch settings), `:343` (`delegations.auto_tell`), `A/task_host.rs:390-392` (`agent_presets`), `A/pr_watch.rs:162-163` (`pr_watch.auto_tell`), `C/remote/phone/agent_host.rs:433-442` (`host_chat_defaults`) | Launch settings, presets and both auto-tell consumers already use the activated host view through the Stage 4 settings reader, with desktop fallback before activation. Phone chat defaults read the desktop file | `HostSettings` snapshot. **Stage 4** owns launch settings and presets, and slice 0 confirms them. **Stage 6, slice 1** owns `pr_watch.auto_tell`, `delegations.auto_tell` and the phone's chat defaults (O10) |
| X7 | `C/task_host/exec/mod.rs:205` (`task_store_root` starts as the services root; `:218` replaces it with the lease root) | Initial value only | **Stage 6, slice 1:** initialised from the lease root, with no services-root default |

**Phone-delivery settings consumers** (Stage 4 assigned them to Stage 6). The
agent has exactly one: `host_chat_defaults`
(`C/remote/phone/agent_host.rs:433-442`). It gives a phone-started chat its
default model, effort and permission mode from desktop `settings.json`.
Phone pairing and push use the agent configuration (`A/phone_http.rs:75-98`,
`A/server.rs:823-839,871-886`). The wake-policy callback uses the catalog
policy when present and the agent `config.json` otherwise
(`A/server.rs:846-856`). Slice 1 re-points `host_chat_defaults` to
the `HostSettings` snapshot. A missing snapshot gives defaults, as a missing
file does today. A refused snapshot is still logged.

Done means:

- every GPUI row is deleted or re-pointed to the service in §3, each with its
  slice's test;
- every agent row writes only the agent root, or the explicit root its row
  names (X5);
- every Iced row is covered by the fence test.

## 2. One-time transfer

### 2.1 Handoffs, activation and the root switch

There are five handoffs, run by the Stage 4 state writer. Each handoff has its
own `staged` receipt.

| Handoff | Sources (desktop root) | Destination (agent root) | Source afterwards |
|---|---|---|---|
| **R: PR state** | `pr-watch.json`, `pr-actions.json`, `pr-deliveries.json`, `merge-plans/`, `github-accounts.json` | the same names | Moved to `stage6-archive/<receipt>/` after activation |
| **F: chat facts** | `chat-meta/`; `worker-pr-scans/`; `chat-meta.bak-issue-keys-*` | `chat-meta/`; `worker-pr-scans/`; backups to `stage6-recovery/` | Kept in place, historical |
| **L: plan limits** | `plan-limits.json` | `plan-limits.json` | Kept in place, historical |
| **B: browser** | `browser-profile/`, `recordings/`, `browser.json` | the same names | Profile and recordings renamed into the agent root (O2). `browser.json` copied, source kept |
| **Q: pane receipts** | `pane-deliveries.json` | Merged into `deliveries.json` as final receipts | Kept in place, historical. Slice 6, after 1(d) |

**R, F and L activate in one step.** R, F and L are staged separately and can
be retried separately. None of them becomes `active` alone. Activation runs
once all three are `staged`. It happens under the §2.3 fence, in this order:

1. Re-verify each staged source digest. Copy into staging any F file that
   changed (§2.3).
2. Rename all three destinations into place and sync the parent directory.
3. Add `r`, `f` and `l` to the floor.
4. Write one group receipt `rfl` that names the three staged receipts and
   their digests, and mark it `active`. This single fsynced rename is the
   commit point. R, F and L are active exactly when `rfl` is.
5. Archive R's sources into `stage6-archive/<receipt>/`.
6. Restart the PR owner, fact writers, plan-limit writer and new delegation
   logs (X1) on the agent root.

The agent chooses its work root at start from `rfl` alone. A crash before
step 4 restarts on the desktop root with R's sources still in place, and the
staging can be resumed. A crash between steps 4 and 6 restarts on the agent
root and finishes the archive, which is idempotent. **R is never archived
while the owner could restart on the desktop root.** If F or L fails after R
is staged, R stays staged, its sources stay in place, and the owner keeps
running on the desktop root.

**B activates on its own**, and the browser controller switches with B, not
with R, F and L. The browser has no tie to PR or fact state. Its fence
already closes the controller, and its receipt alone picks the browser root
(profile, recordings and `browser.json`).

**Q** activates on its own in slice 6, after 1(d).

**Rollback.** If a pre-Stage-6 agent is started by mistake on the desktop
root, it finds R's files archived. It rebuilds its watch from discovery,
including the fact files F leaves in place. Each PR's first snapshot is then a
baseline: `WatchedPr::absorb` marks everything that snapshot shows as reported
and returns no news (`C/prs.rs:712-736`). So the rolled-back agent stays
quiet. Archiving is what makes this true. With the old `pr-watch.json` in
place, its stale snapshots would turn every change since the transfer into
news. Because `github-accounts.json` is archived too, the rolled-back agent
polls every repo as gh's active account. A repo that needs another account
shows a PR error; it does not re-tell anything. F and L have no outward side
effect, so their sources stay in place as history.

### 2.2 Backup, atomicity and unknown fields

- **Writer lock.** All handoffs run on the Stage 4 writer under
  `.stage4-state.lock` in the agent root, on a blocking thread, with no catalog
  or registry lock held while waiting.
- **Staging and activation** follow Stage 4 §2.2: write into
  `stage6-staging/<handoff>-<id>/`, fsync, then write a `staged` receipt. The
  receipt records the source identity (dev, inode) and each file's size,
  mtime and SHA-256. Activation then renames into place, syncs the parent,
  adds to the floor and marks the receipt `active`. For R, F and L the
  `active` mark is the `rfl` group receipt (§2.1). Readers use a store only
  when it is `active`. Source and destination roots must be separate, with no
  link (`state_lock::separate_agent_root`).
- **Bytes are copied verbatim.** The transfer never parses and rewrites a
  file, so unknown fields survive the move. Later saves keep v6's behaviour:
  `ChatFacts` keeps unknown keys (`C/chat_facts.rs:102-103`), while
  `WatchFile` (`C/prs.rs:768`) and `PlanLimitsFile` (`C/plan_limits.rs:1674`)
  do not, and never did.
- **Facts validity.** A fact file that fails `load_facts`, or a merge plan
  that fails `read_plan`, is copied unchanged and listed in the receipt, as
  `verify_changed` already skips it (`C/work/pr_watch.rs:197-225`). Partial
  issue-key backups and `.chat-meta.issue-keys-incomplete-*` go to
  `stage6-recovery/` and are never read as active facts.
- **Backup.** R's archive is its backup. F, L and Q sources stay in place, and
  the receipt records their digests. Stage 4 backs up none of these files, so
  there is no second full-tree copy.
- **Browser.** The profile and `recordings/` move by same-volume directory
  rename. A cross-volume agent root is refused with an actionable error, and
  both stay where they are. Cache directories are not special-cased.
- **Q merge.** Each `pane-deliveries.json` entry carries the agent's delivery
  ID. It becomes a final `deliveries.json` receipt with its recorded outcome,
  so the agent never re-sends it. An entry that names no known delivery is
  kept in the receipt as provenance only.

### 2.3 Fencing old writers, per handoff

Every handoff takes the source `.task-host.lock` before the final read. The
agent process already holds it through the 1(b)/Stage 4 handle. That stops
Iced (P10, F7, L5, B8) with its existing busy error. GPUI names handoffs in
`gitterm-stage4-stores` as follows:

- **Slice 2's GPUI is the first to name `r`, `f`, `l` and `b`.** It is the
  first build that reads none of those stores from disk.
- **Slice 6's GPUI adds `q`.** It needs 1(d), because a GPUI that names `q`
  must host no pane that could receive a delivery.

Before a handoff activates, the agent ends any local session that does not
name it, and it refuses such sessions afterwards. The generic floor check in
the GPUI launcher (Stage 4 slice 2) covers the case where the agent is down.

| Handoff | Live writers today | Fence before the final read |
|---|---|---|
| R, F, L (one activation) | Agent PR owner (watch, actions, deliveries, facts, `merge_plan_set` through the executor); agent fact writers (F1, F2, P9); agent plan-limit writer (L1); new delegation logs (X1). The owner hand-edits accounts | Below |
| B | Chrome started by the agent's `BrowserController`; recordings started by browser tools | Stop browser MCP admission, stop any recording, and close the controller. Require `verify_profile_released` (`B/browser_control.rs:3932-3962`). If a live Chrome holds `SingletonLock`, show "Close the GitTerm browser to finish moving it" and retry later. The browser subsystem stays unavailable until B is active |
| Q | **GPUI only**, without a lock, on receipt of `DeliverToPane` | The agent stops issuing `DeliverToPane`, waits up to 10 s for outstanding `PaneDeliveryResult`, then ends every local session that does not name `q`. A disconnected GPUI receives no delivery, so it cannot write the ledger |

**The R/F/L fence in detail.** This replaces revision 1, which held the
executor mutex for the whole copy.

1. **Pre-copy, no lock held.** While the owner runs, stage R, F and L.
   Copying F means every fact file. Each staged file records its size, mtime
   (nanoseconds), inode and SHA-256.
2. **Stop the PR owner, without the executor mutex.** Cancel it. It stops at
   its next `poll_checkpoint` (`C/prs.rs:932-941`). Await `LivePrs::finish`
   (`A/pr_watch.rs:39-41`). Task commands keep running during this step.
3. **Hold the executor mutex** so that `PrWatchAction`, `merge_plan_set`,
   plan-limit saves and new Codex runs queue behind the handoff. Under the
   mutex, and only under it, the agent:
   - drains `PlanLimitsState::begin_save`;
   - re-stats every staged source and re-hashes and re-copies only the files
     whose size, mtime or inode changed;
   - re-digests `github-accounts.json`. If the owner edited it, that is a
     retryable conflict and nothing activates;
   - runs activation steps 2 to 4 of §2.1, then releases the mutex.

   Steps 5 and 6 (archive and restart) run after the release.

**Maximum hold time: 2 s** at the slice 0 counts. The cost under the mutex is
one `stat` per fact file, plus copies of the files changed since the
pre-copy (normally none, because the writers are stopped), three renames,
the floor write and the group receipt. Slice 0 measures the stat pass over the
fixture's fact count. If the measured hold exceeds 2 s, slice 5 reports a
blocker rather than shipping it.

A handoff that cannot fence shows its reason and leaves its store inactive.
The other stores and subsystems keep running.

### 2.4 Second run and triggers

- An `active` receipt for the same canonical source returns at once without
  reading the source (Stage 4 §2.3). A `staged` receipt resumes. A different
  source or an unknown state is refused.
- Edits to the historical files after activation are never re-imported. The
  agent reports divergence once per start. There is no `--replace`.
- A second run of R/F/L finds `rfl` active and R's sources archived, and does
  nothing.
- **Triggers.** The first local-owner handshake of a GPUI that names the
  handoff runs it, with the "Moving PR and chat data" state and retry: R/F/L
  first, then B, and from slice 6 also Q. Headless hosts run
  `gitterm-v6-agent state-activate`, which now includes R/F/L and B. Q needs no
  GPUI: on a headless host the ledger is read as-is, because no GPUI is
  connected to write it.

### 2.5 Coupled mutations

The master plan asks the 1(b) task lease to cover coupled task, PR and
delivery mutations. These already run in one process under that lease. Each
store has its own idempotent receipt:

- the PR cursor and told marks (`mark_told`, `C/work/pr_watch.rs:1385`);
- pending entries in `pr-deliveries.json`;
- `deliveries.json`;
- the task outbox.

A crash between two of them replays by receipt, which `AutoTell::tick` and
the outbox already do. No cross-file journal is added. An uncertain earlier
result, such as a delivery reserved but not acknowledged, is finished or
marked conflicted by the existing receipt checks before anything is sent
again.

## 3. Wire contract

All changes are additive in `proto/gitterm/agent/v6/agent.proto`. No existing
field, number or RPC changes. Old phones and old remote Macs keep every RPC
they use today. An old local GPUI gets "Update app" once a Stage 6 handoff it
does not name is active (§2.3).

### 3.1 Capabilities and services

New `Handshake` capabilities, each advertised only when served:
`prs_v2`, `chat_facts_v1`, `plan_limits_v1`. `pr_watch` stays.

- **`WatchPrs(WatchPrsRequest { resume_revision, page_size })`** streams a
  paged initial snapshot, then ordered deltas. Deltas carry:
  - PR rows, keyed by PR ID and grouped by repo;
  - merge plans, keyed by root chat;
  - accounts;
  - a `facts_changed { chat_ids }` list;
  - the PR error;
  - backfill progress, if 1(b)'s backfill call reports progress here.

  Page size is capped at 200 rows. `resume_revision` is
  `{ agent_epoch, seq }`. `agent_epoch` is a random value chosen at each agent
  start. A cursor with another epoch (from before an agent restart), or a
  `seq` older than the agent keeps, gets a `reset` followed by a fresh paged
  snapshot.

  **Amendment (coordinator 12-16).** Alongside the repo-keyed rows, carry
  the v6 Work sidebar's workspace placement, ordered root-chat groups and
  their ordered PR IDs, and the active GitHub login used for PR approval and
  confirmation. The agent derives these from the existing v6 discovery and
  polling results.
- **`ListChatFacts(ListChatFactsRequest { chat_ids })`** returns facts for at
  most 500 chat IDs. It replaces F6's file reads. Stage 7 replaces it with
  paged Find. **Amendment (coordinator 12-16 standing rule).** For saved
  facts without a transcript, carry the existing file path and modification
  time used by Work to construct the attribution entry.
- **`GetPlanLimits`** returns the policy report and the file projection from
  the agent's in-memory state. It replaces L4's file read.
- **The routing pin and Index older chats** use the calls 1(b) round 6 ships.
  Stage 6 adds no second path. §3.3 applies to whatever calls carry them.
- **`HostAction.PrWatchAction { command_json }`** stays for confirm,
  execute, control, review, note and flush. `Note` and `FlushFacts` from a
  client are accepted for compatibility. After 1(d) the agent produces them
  itself from its own chats.
- **`WatchTasksEvent.pr_watch_json`** stays populated for subscribers that
  do not send the new additive `WatchTasksRequest.pr_deltas = true`. It is
  coalesced to at most one per second, so old Macs see PR changes up to 1 s
  later.
- **Subsystem readiness.** `HandshakeResponse` gains
  `repeated SubsystemStatus { name, ready, reason, error }` for `tasks`, `prs`,
  `facts`, `plan_limits`, `browser`, `task_mcp`, `browser_mcp` and `phone`.
  - `reason` is a fixed code: `port_in_use`, `profile_busy`,
    `moving_data`, `update_required` or `unavailable`.
  - `error` is the full text, which may name paths and ports.
  - Readiness also has an **update event**:
    `WatchTasksEvent.subsystems` carries the whole list (eight entries)
    whenever any entry changes, and never otherwise.
  - A `browser_mcp` bind error disables only `browser_mcp`.
  - A `task_mcp` bind error makes `task_mcp` not ready and blocks worker
    launches, because workers need the task MCP. Tasks, PRs, facts and plan
    limits keep running.

### 3.2 Rejected and retired calls

- `TaskHostHello` with a non-empty MCP URL or token: `FailedPrecondition`
  "Update GitTerm to use the agent's task and browser services". The branch
  exists in `validate_hello`; it becomes the only one.
- `PaneChats` and `PaneDeliveryResult` after slice 6: `FailedPrecondition`
  "Pane delivery is retired; results go to the agent chat". Unknown legacy
  fields on reads are accepted and ignored.
- From slice 7 the agent no longer emits the `TaskMcp` event (B4). Its proto
  message stays, unused, for old clients.

### 3.3 Authorization per principal

Principals follow the master plan and CATALOG-PRINCIPALS. "Shared bearer" is
another of the owner's Macs. Stage 6 gives the shared bearer no new power.

| Operation | Local owner | Desktop shared bearer | Paired phone | MCP caller |
|---|---|---|---|---|
| `WatchPrs` | yes | no | no | no (tools only) |
| `ListChatFacts`, chat in a catalog workspace | yes | no | no | no |
| `ListChatFacts`, chat outside every catalog workspace | yes | no | no RPC. The phone's own chat list keeps listing and attaching these chats with what it shows today (OVERNIGHT 1) | no |
| PR confirm, execute, control, review (`HostAction.PrWatchAction`) | yes | no | no | no |
| Routing pin (1(b)'s call) | yes | **no**: local owner only | no | no |
| `GetPlanLimits` | yes | no | no | `plan_limits` tool, read only |
| Index older chats (1(b)'s call) | yes | **no**: local owner only | no | no |
| `SubsystemStatus` (Handshake and update event) | name, ready, reason, error | no | no | no |
| `state-activate`, handoff retry | yes | no | no | no |
| `merge_plan_set` / `merge_plan_get` | n/a | n/a | no | yes, within the caller's own chat tree (existing caller admission) |
| Browser tools, `html_preview` | `BrowserUi` as today | no | no | yes, through `browser_host` admission (`A/browser_host.rs:30-58`) |
| Phone list, attach, start, pair, revoke | as 1(b) | as 1(b) | as 1(b), PHONE-MODES tiers | no |

An MCP credential (`mcp-tokens.json` or the proxy bearer) carries no PR
action, settings, pin or catalog authority. A phone credential carries none
of the authorities above. A proxy from a local socket cannot raise either.
Slice 2 preserves the v6 local-owner checks on `HostAction`, `BrowserUi` and
`WatchTasks` (O14). Each new PR or fact read gets a shared-bearer test that
checks refusal or an empty result for data outside the catalog. Shared
bearers receive no legacy PR index.

**Amendment (coordinator 12-16).** Readiness is local-owner only. The phone
API remains at its v6 surface. The new GPUI read projections also use the
existing local-owner boundary and grant no additional remote access.

## 4. R4 budgets at real size

Sizes: 70 panes, about 40 workspaces, thousands of chats and fact files, a
10,000-event chat and the 23.7 MB task store (Stage 5 fixture). The 12-16
owner-size counts for the synthetic fixture are in the slice 0 record.
Workers never read `~/.config/gitterm-v6`.

**PR polling: v6's code and cadence, moved and not changed** (STAGE6-CALLS).

- **Cadence.** 120 s per open-workspace PR, 600 s parked, 30 s while checks
  are pending (`C/prs.rs:44-50`).
- **Process spawns per PR.** Every read is a separate `gh api` process with a
  20 s timeout (`GH_TIMEOUT`, `C/prs.rs:52`). `fetch_pr_using`
  (`C/prs.rs:1555-1666`) reads in sequence:
  1. the pull;
  2. check runs;
  3. statuses;
  4. branch protection;
  5. rules;
  6. reviews;
  7. issue comments;
  8. review comments.

  That is **8 spawns for an open PR** with a head and base (two fewer for
  each missing ref) and **1 for a merged or closed one**. The reads send
  ETags, so a 304 costs no rate limit (`C/prs.rs:11-12`). It still costs a
  process.
- **Spawns per account.** Each round adds one spawn per account:
  `gh auth token --user` for a mapped account, or `gh api user` for gh's
  active one (`C/prs.rs:1740-1752`).
- **Round time.** The v6 owner admits up to 25 due PRs per round
  (`C/work/pr_live.rs:268-311`). Within that batch, `poll` takes accounts,
  PRs and reads sequentially (`C/prs.rs:1727-1784`). A round of N admitted
  open PRs over A accounts takes about (A + 8·N)·t, where t is the wall
  time of one `gh` invocation. Once `POLL_DEADLINE` (90 s) is reached, it
  finishes the current PR and counts the remaining admitted PRs as
  `skipped`. Both admission deferrals and deadline skips wait for a later
  round.
- **Slice 0 measures the v6 behavior** on the synthetic owner-size PR set
  with a controlled, seeded `gh` stub on PATH (O15). It records spawns,
  median and p95 timings, round duration, deferrals and deadline skips at
  about 150 due PRs, and the steady-state rate with a backlog. Slice 3 checks
  the same read sequence and cadence against this baseline.
- **Pass mark.** Stage 6 is within noise of v6. If it is worse, that is a
  blocker. If it is equal, optimisation (fewer reads per PR, parallel reads, a
  GraphQL batch) is out of scope.

The PR owner's own work around the polls:

- An idle owner with no due PR wakes at most every 5 s and does O(1) work: no
  directory listing, no file read, and no `stat` beyond watch-token checks. It
  lists `chat-meta/` and `merge-plans/` only when the watch token for those
  directories changes.
- After startup, the worker PR scan reads no task-store file (P3). The
  executor hands it the changed task IDs and revision in process, so the work
  per task commit is proportional to the tasks that changed, not to the
  23.7 MB store.
- Auto-tell recipients are recomputed when chat activity changes, not rebuilt
  from every chat at each wake (`A/pr_watch.rs:140-155`).

**Persistence.** No whole-store write per event.

- `pr-watch.json`: one save per poll round (all PRs that came due together),
  plus one per explicit user action. Today it can save after each publish.
- Facts: one file per affected chat, written on turn end, a PR note or a
  worker PR, never per chat event. Transcript catch-up stays incremental by
  `TranscriptInputs`, so a 10,000-event chat is not rescanned on each turn.
- `plan-limits.json`: one save per changed reading, single flight.
- `pr-deliveries.json` and `deliveries.json`: one write per delivery batch.
- PR events never write `tasks.json`.

**Publication and fan-out.** Today each PR change encodes the whole PR
snapshot, including the chat index with facts for every chat, and sends it to
every `WatchTasks` subscriber. With thousands of chats that is megabytes per
change. With `WatchPrs`:

- one changed PR is one row delta (a few KB) per subscriber;
- a fact change sends chat IDs only, and a client re-queries only the IDs it
  shows;
- a reconnect gets a paged snapshot (≤200 rows per page) or a reset;
- the legacy `pr_watch_json` goes only to subscribers without
  `pr_deltas`, at most once per second;
- readiness events are sent only when a subsystem changes: eight entries,
  under 1 KB;
- GPUI updates only the affected Work sidebar row, task row or PR card. No
  `refresh_windows`. The 71-pane
  `idle_redraw_tests::big_workspace_attention_pulse_budget` passes unchanged;
- APNs sends stay one push per phone per notable event, with the existing
  debounce.

**Delivery with the desktop closed.** Auto-tell, the outbox and phone delivery
run in the agent with no clients connected. A recipient that is not attached
keeps its pending delivery, which is retried by receipt.

**Transfer cost.** Off the main thread, linear in files.

- F's pre-copy copies every fact file once, with no lock held.
- The executor mutex is held for at most 2 s (§2.3).
- B is one rename each for the profile and `recordings/`.

Slice 0 records bytes, file counts, the pre-copy duration and the
stat-pass duration on the fixture. Slice 5 checks the end-to-end transfer
stays under 10 s and the hold under 2 s. A breach is reported as a blocker,
not shipped.

## 5. Slices, in order

Each slice lists the tests that fail if it is reverted. Revision 2 renumbers
the slices:

| Rev. 2 | Rev. 1 | Content |
|---|---|---|
| 0 | 0 | Preconditions, re-pin, measurements |
| 1 | 1 | Explicit roots and settings consumers |
| 2 | 2 (+ the reads from 5) | Additive wire and GPUI read cutover |
| 3 | 3 | Incremental agent internals |
| 4 | new | Isolated Preview agent |
| 5 | 4 (R, F, L, B) | Transfer |
| 6 | 4 (Q) + 5 (pane delivery) | Q and pane-delivery retirement, needs 1(d) |
| 7 | 5 | Deletions and guard only, needs 1(d) |
| 8 | 6 | Agent-down behaviour and release proof |

**0. Preconditions, re-pin and measurements.** Merge `origin/v6` (never
rebase). Confirm that 1(b) (with round 6) and Stages 2 to 5 are ancestors,
and that Stage 4's `state_handoff.rs` and floor exist. Note whether 1(d) has
merged: slices 6 and 7 wait for it. Re-pin §1. Confirm the Stage 3 rows (X4)
and the Stage 4 rows (X5, X6) and report any gap. On the coordinator's
fixture, measure:

- PR count, `pr-watch.json` size, the PR polling numbers (§4) on v6;
- fact file count and bytes, and the stat-pass time over all fact files;
- `browser-profile/` and `recordings/` sizes;
- whether the agent root and the desktop root share a volume;
- what Preview binds and spawns today (B9).

Record the numbers and any changed rows in the PR. No code.

### Slice 0 record for the assigned base

- `f77e7f7c` contains the Stage 3 merge (`a763d239`), Stage 4 slice 2C
  (`6b76574f`), Stage 5 (`d24a3eb8`), Stage 2(a–c)
  (`031813f7`, `c8f87e0c`, `ec61aa77`) and 1(a–d)
  (`682e3fad`, `daf78067`, `3a4208fc`, `b6cb8775`). Round 6 of
  1(b) is present at `465484e0`. Stage 4's
  `src/agentd/state_handoff.rs` and
  `crates/gitterm-core/src/stage4.rs:23` (`stage4-floor.json`) are present.
  The shared `origin/v6` at inspection was `dfd2fba8`. The inventory uses
  the assigned base, which includes `v6` through `a763d239`.
- **Stage 3 platform behavior.** PR discovery, worker scans and **Index
  older chats** receive a legacy `workspaces.json` source on non-macOS through
  `A/task_host.rs:419-431,897-914`. The Stage 3 catalog handle is installed
  on macOS (`A/server.rs:3215-3230,3267-3269`). The separate non-macOS
  host workspace listing also retains its legacy source
  (`A/server.rs:381-398`). The coordinator confirmed the legacy
  non-macOS sources on 12-16 (O13).
- **Stage 4 check.** X5 resolves the configured worktree root from the host
  snapshot after handoff D. X6 launch settings and presets use the same
  snapshot after D. Both auto-tell consumers also use the Stage 4 settings
  reader on this base. Phone chat defaults use `desktop_store::read_settings`,
  which already prefers a published host snapshot and falls back to the
  desktop settings file when there is no snapshot (`C/desktop_store.rs:1117-1123`).
  The Stage 4 host snapshot is installed on macOS (`A/server.rs:3215-3251`).
  The non-macOS task settings reader
  falls back to desktop settings (`A/task_executor.rs:351-362`).
- **Slice 2 authorization decision.** `PrWatchAction` is part of
  `HostAction` (`agent.proto:720,741`). The shipped GPUI forwards it through
  `HostAction` (`S/pr_live.rs:2416-2419`). The base and `origin/v6` require
  local owner for `TaskControl`, `HostAction`, `BrowserUi` and `WatchTasks`
  (`A/server.rs:915-1012` on the base). On 12-16 the coordinator confirmed
  these checks and denied outside-catalog facts and the legacy PR index to
  shared bearers (§3.3, O14).
- **Static limits and polling evidence.** The polling implementation in
  `C/prs.rs` and `C/work/pr_live.rs` matches the checked `origin/v6` files
  byte for byte. This gives code parity for the cadence and request sequence.
  Round timings and skipped counts require the owner-size fixture.
- **Preview, from source.** GPUI creates the Preview task services in
  process (`S/task_host.rs:721-726`). The Preview log listener binds to an
  ephemeral loopback address (`S/task_host.rs:833-846`). The in-process
  browser and task MCP listeners are test-only
  (`S/task_host.rs:770-813`). Opening a Claude Preview pane can spawn its
  existing chat agent (`S/chat.rs:741-762`,
  `S/chat/preview_agent.rs:162-177`). Source inspection covers Preview
  under the instruction to leave the app closed.
- **Synthetic owner-size fixture (12-16).** Generated under `/private/tmp`
  using the saved shapes in `WorkspaceConfig`, `WatchFile` and `ChatFacts`.
  It contains 45 workspaces, 170 repos, 905 PRs, a 2,000,000-byte
  `pr-watch.json` and three synthetic account mappings.
- **Facts.** 601 files, 264,332 bytes. Over ten passes, the file stat pass
  took 1.82–2.01 ms (median 1.87 ms) and the pre-copy took 52.82–57.08 ms
  (median 55.19 ms). Every copy was checked for byte equality outside the
  timing. These are filesystem timings for the fixture.
- **Browser and recordings.** The profile has three sparse files totaling
  1,900,000,000 logical bytes and zero allocated file blocks. Its directory
  rename took 0.064 ms. The empty recordings directory renamed in 0.042 ms.
  The three-recording case totaled 6,000,000 logical bytes and renamed in
  0.043 ms. The source and destination shared device 16777234 and the moved
  files kept their inodes. These are scratch-root volume and rename checks.
- **Controlled polling benchmark (12-16).** The scratch harness ran the
  unchanged v6 `work::pr_live::poll_reads` and `prs::poll` against the
  905-PR fixture. A PATH-first `gh` stub allowed only the fixture's read
  paths and synthetic account token lookups. It served canned JSON and
  supported conditional 304s without network access. A Python PRNG seeded
  by `150:<round>:<invocation ordinal>` sampled a piecewise
  uniform sleep from 150–600 ms with a 300 ms population median. The
  observed per-invocation percentiles below run from entry into the stub
  through response output. Round times include process launch and exit.

  | Path and fixture inputs | Admitted | Polled | Deferred by cap | Deadline skips | gh processes | Stub median / p95 | Round |
  |---|---:|---:|---:|---:|---:|---:|---:|
  | Owner, 150 | 25 | 23 | 125 | 2 | 186 | 427 / 676 ms | 90.03 s |
  | Direct poll, 150 | 150 | 22 | 0 | 128 | 179 | 437 / 710 ms | 93.01 s |
  | Owner, 905 (round 1) | 25 | 24 | — | 1 | 193 | 426 / 704 ms | 92.36 s |
  | Owner, 905 (round 2) | 25 | 22 | — | 3 | 177 | 446 / 732 ms | 94.71 s |
  | Owner, 905 (round 3) | 25 | 21 | — | 4 | 169 | 454 / 723 ms | 92.55 s |
  | Owner, 905 (round 4) | 25 | 21 | — | 4 | 169 | 457 / 706 ms | 91.23 s |
  | Owner, 905 (round 5) | 25 | 21 | — | 4 | 169 | 454 / 714 ms | 91.55 s |

  Each completed open PR used eight API processes. Each round also used
  1–3 account-token processes. The first round used one additional
  `gh --version` discovery process. The five owner rounds used 877 spawns
  over 462.41 s, about 6,828 spawns/hour with a continuously due backlog
  and the owner's 200 ms delay between rounds. GitHub latency and actual
  rate-limit consumption: not measurable with stub.

**1. Explicit roots and settings consumers.**

- Add an explicit **work root** to `LivePrs`, `AutoTell`, the plan-limit
  load, save and policy read (L1), the task effects (`merge_plan_set`/`get`),
  the fact writers, the find watch registration and the Codex run log (X1).
- Add an explicit **browser root** to `browser_profile_dir`, recordings (X2)
  and the engine config read (X3).
- Add an explicit **worktree root** (X5), and initialise `task_store_root`
  from the lease (X7).

The work and browser roots are still passed the desktop root, and the
worktree root keeps its path. Remove those uses of
`ServiceContext::state_root()`. Re-point the X6 settings consumers Stage 6
owns, including the phone's `host_chat_defaults`, to the `HostSettings`
snapshot.

Tests:

- `work_root_is_explicit`: a fixture where the services root, work root and
  browser root all differ. Every PR, fact, limits, delivery, delegation log,
  profile, recording and engine-config access lands in its own root, and
  nothing lands in the services root.
- A source guard that lists the remaining `state_root()` uses, which are
  preview-scoped only with a reason each, so any new use fails.
- `phone_start_uses_host_settings`: desktop `settings.json` names model A,
  `HostSettings` names model B, and a phone-started chat uses B. With no
  snapshot it uses the defaults.
- `auto_tell_reads_host_settings`: `pr_watch.auto_tell` and
  `delegations.auto_tell` follow the snapshot, not the desktop file.

**2. Additive wire and GPUI read cutover.**

- **Agent:** capabilities, `WatchPrs` (with the epoch cursor),
  `ListChatFacts`, `GetPlanLimits`, subsystem readiness with its update
  event, scoped bind failures, `pr_deltas` on `WatchTasks`, coalescing of the
  legacy mirror, and the principal checks.
- **GPUI:** move every read of a Stage 6 store to the agent:
  - PR state from `WatchPrs` instead of the `pr_watch_json` mirror (P5);
  - accounts from the `WatchPrs` snapshot (P7);
  - chat facts from `ListChatFacts` (F6);
  - Usage limits from `GetPlanLimits` (L4);
  - B7's desktop profile check removed.
- **Pin and backfill:** the Usage pin and **Index older chats** use 1(b)
  round 6's calls, with no second path.

This GPUI is the first to name `r`, `f`, `l` and `b` (§2.3). The old local
code paths stay compiled but unused until slice 7.

Tests:

- `gpui_reads_no_stage6_file`: an isolated GPUI against a fixture agent, with
  the desktop `chat-meta/`, `plan-limits.json`, `github-accounts.json` and
  `pr-watch.json` made unreadable. The Work sidebar, chat index and Usage
  page still render from the RPCs.
- `pr_delta_one_row`: one PR change gives one row and no index.
- `facts_changed_scoped`.
- `watch_prs_epoch_reset`: a cursor from before an agent restart gets a
  `reset` and a fresh snapshot.
- `legacy_pr_watch_json`: a subscriber without `pr_deltas` still gets the full
  snapshot, at most once per second.
- `stage6_principals`: each row of §3.3. The shared bearer is denied the pin
  and backfill, the phone and MCP caller are denied, and the local owner is
  the positive control for readiness.
- `subsystem_bind_error_scoped`: an occupied fixture browser MCP port leaves
  `tasks` and `prs` ready and `browser_mcp` unavailable, and an update event
  fires when the port frees. An occupied fixture task MCP port leaves `prs`
  ready and worker launch refused.
- `routing_pin_round_trip` and `backfill_runs_in_agent`, if 1(b) did not ship
  them.

**3. Incremental agent internals (R4).** In-process task revisions for the
worker scan, event-driven recipients, coalesced watch saves. Polling is not
touched.

Tests:

- `pr_owner_reads_no_task_file`: after startup, 100 task commits cause zero
  task-store reads by the PR owner.
- `idle_pr_owner_no_listing`: ten idle minutes with no due PR give zero
  directory listings, using the existing listing counter.
- `one_watch_write_per_round`: 20 PRs due together give one `pr-watch.json`
  write.
- `poll_reads_unchanged`: the per-PR `gh` read list and order equal v6's, on
  the stub client.
- The 71-pane budget.

Slice 3 implementation uses the executor's committed task revisions with
the changed task and delegation rows. The PR owner shares each immutable
revision without copying the document or reopening `tasks.json`. Startup
and catalog changes admit the existing catch-up scan; ordinary commits
queue the affected worker delegations. A chat activity transition updates
recipient eligibility, and ordinary transcript events do not rebuild the
recipient list. These paths leave the 70 panes and the 10,000-event
transcript untouched. Existing safety checks can stat previously known
facts and plans to recover missed events. An unchanged directory needs no
listing. A poll round saves one watch file, and a delivery acknowledgement
batch saves once with all confirmed receipts. The GitHub read order,
admission and intervals use the existing polling code.

**4. Isolated Preview agent (B9, decision O5).** GPUI Preview stops building
task services in its own process (`S/task_host.rs:721-726`). Instead it
starts `gitterm-v6-agent` on its own scratch root and connects to it as the
local owner, as Stage 4 does for Preview settings. That agent binds only
ephemeral loopback ports, has its own `mcp-tokens.json` and never opens the
real agent root, desktop root or `browser-profile`. The preview-scoped
executor roots (`runs.rs:535,586`, `effects.rs:806-814`) become that agent's
roots.

Slice 4 keeps the existing Preview write policy. GPUI copies the readable
legacy task seed into a fresh scratch directory and connects to the child
using its owner token. The child's RPCs are limited to Preview task access.
Task creation is exercised against an explicitly marked disposable checkout
inside the scratch root. Plain Preview keeps imported tasks inert, and the
child skips production PR polling, worker recovery and delivery. It watches
one parent pipe for exit. Startup and task seed I/O run off the GPUI thread,
and the task projection uses the existing revision stream. Starting or
closing this one child adds no per-pane or per-chat-event work.

Tests:

- `preview_runs_isolated_agent`: Preview with `GITTERM_V6_CONFIG_DIR` pointing
  at a scratch directory starts a child agent on the scratch root. A task
  created in Preview appears in that agent's store. Nothing is written
  outside the scratch root, ports 8798 and 8799 are not bound, and no task
  MCP listener exists in the GPUI process.
- `preview_agent_exits_with_preview`: quitting Preview leaves no agent
  process and no listener.

**5. Transfer: R, F, L and B.** R, F and L staged separately and activated in
one step (§2.1), using the fence in §2.3. B on its own. Receipts, archive,
floor names, root switch. K1 cleanup once P is `active`.

Slice 5 puts the R archive on the desktop volume so the archive operation
is a rename even when the agent's files are on a different volume. It uses
the existing Stage 4 receipt structure with member digests and the final
copy manifest in the receipt's extension fields. Copies preserve the
source mtime used by chat history. Legacy local task links advertise the
same store floor as the local-owner session. B's pending receipt keeps its
listeners closed through a retry or restart. The agent reuses the existing
task revision subscription across R/F/L; it performs no task-store scan in
the hold. The only new work on GPUI is a one-time check during startup.

Tests:

- `import_r_archives_sources`: sources are archived only after `rfl` is
  active. Bytes are identical at the destination and unknown top-level keys
  are present.
- `rfl_waits_for_f`: R is staged and F's copy fails. Nothing activates, R's
  sources are still at the desktop root, the owner runs on the desktop root,
  and a retry activates all three.
- `rfl_crash_points`: a crash before the group receipt restarts on the
  desktop root with R in place. A crash after it restarts on the agent root
  and finishes the archive.
- `f_hold_copies_only_changes`: a fact file edited between pre-copy and fence
  is the only file re-copied, and the mutex hold stays under 2 s at the
  fixture count.
- `import_f_keeps_unknown_and_corrupt`: a fact file with an unknown key and a
  corrupt one both arrive byte-identical, and the corrupt one is listed.
- `import_l`.
- `import_b_rename`: the profile and `recordings/` are renamed and
  `browser.json` is copied.
- `import_b_waits_for_chrome`: a live `SingletonLock` keeps B pending and the
  browser subsystem not ready.
- `import_*_interrupted`, at staged and after rename.
- `stage6_second_run_noop`: byte-identical stores, with the source made
  unreadable.
- `stage6_old_writers_fenced`: Iced gets busy, and a slice-1 GPUI is ended and
  then refused. A pre-Stage-6 agent is started on the archived desktop root,
  with **populated** fact files that link watched PRs and a stub `gh` that
  reports new comments and checks. It discovers and polls those PRs, takes
  each first snapshot as a baseline, and tells nothing.
- `root_switch_atomic`: no PR, fact, limits or new delegation-log write goes
  to the desktop root after `rfl` is active.
- `delegation_log_spans_switch`: a run that started before the switch keeps
  its desktop log, a new run logs in the agent root, and `delegation_record`
  names the existing file for each.
- `accounts_edit_conflict`: an edit to `github-accounts.json` between the
  pre-copy and activation is retried.
- `task_command_waits_for_hold`: a task command issued during the hold
  completes after it.
- `k1_fields_dropped_after_p`.

**6. Q and pane-delivery retirement (needs 1(d)).**

- Handoff Q (§2.1, §2.2).
- The agent stops issuing `DeliverToPane`, deletes pane delivery (D4's agent
  half), and rejects `PaneChats` and `PaneDeliveryResult`.
- GPUI deletes D4's half and its ledger writer.
- This GPUI adds `q` to `gitterm-stage4-stores`.

Slice 6 imports the existing pane ledger by delivery ID. It keeps an id
with no matching agent delivery as provenance in the Q receipt. A known
receipt with an uncertain `held` outcome becomes a final failed delivery
with the recorded detail, so neither the task outbox nor PR auto-tell can
submit that prompt again. The agent accepts acknowledgements for known
outstanding IDs only during the ten-second drain. The floor then closes
older local sessions before the final ledger read. This runs once per
handoff and removes pane snapshot and result traffic from ordinary chat work.

Tests:

- `import_q_no_resend`: a ledger receipt prevents re-delivery of that
  delivery ID.
- `pane_delivery_rejected`.
- `q_fence_waits_for_results`: an outstanding `PaneDeliveryResult` within
  10 s is recorded, and a later one is refused.

**7. Deletions and guard (needs 1(d)).** Retire the desktop implementations
after the agent reads from slice 2 are in use. Add a guard for the shipped
client.

During the deletion pass, the old credential event exposed two independent
inputs. The per-link browser caller generation belongs in `ReplayDone`, and
updates to the task-host startup error stay on the same local-owner stream.
Neither event needs a service endpoint or secret. Older agents' events can
still supply the caller generation to the decoder, which drops the credentials.

Live desktop terminal launches used the browser token from the old event.
The managed launch request carries an additive browser integration flag. Only
the local macOS owner can set it. The owning agent supplies browser credentials
to the child environment and restricts attaching to that PTY to the local owner.
It uses the existing per-terminal caller identity and browser admission checks.
The turn-snapshot maintenance job also used the old facts directory to find
historical checkouts. `ListChatFacts` now supplies those checkout paths on
request over its existing local-owner gate. GPUI retains its snapshot cleanup
cadence and passes the existing workspace plus recorded checkout paths to the
maintenance job without opening the facts directory.

- **GPUI deletes** P5's mirror code, P6, P8, F4's fallback, F5, F6's file
  read, L2, L4's file read and the dead MCP effect, D5, and B6.
- **The agent** stops the `TaskMcp` event and deletes the `cfg(test)`
  app-backend branch of the proxy.
- Exercise ownership in agent tests. GPUI fixtures use agent RPCs or
  synthetic RPC responses for client behavior.

**Plain Preview (coordinator 12-16).** With no Live owner, saved chat facts,
pull requests, merge plans and plan limits show **Not available in Preview
without the agent**. Remove the historical desktop readers. The isolated
Preview task child stays on scratch data. There is no seed projection or
new read path for these services.

**Browser install (coordinator 12-16, #511).** Preserve inherited Chrome and
complete shutdown even if the browser profile is still held. The catalog
backup skips a live profile and GPUI has no lifetime browser gate. Handoff B
leaves browser tools unavailable until the user releases the profile and
the move can resume.

**The guard** extends the 1(b) task and phone guards. It fails if the shipped
GPUI graph contains any of these symbols:

- `LivePrs::save_watch`, `write_facts`, `backfill_claude`,
  `catch_up_workspace_prs`, `record_worker_prs`;
- `PlanLimitsState`, `PlanLimitsFile::save`, `merge_plan::write_plan`;
- `write_atomically` on `pane-deliveries.json`;
- `BrowserController::launch`, `task_mcp::prepare*`, `browser_mcp::prepare*`,
  `fresh_token`, `ListenerBind`.

It also fails on any GPUI use of these file names: `pr-watch.json`,
`pr-actions.json`, `pr-deliveries.json`, `plan-limits.json`,
`github-accounts.json`, `chat-meta`, `worker-pr-scans`, `merge-plans`, `pane-deliveries.json`,
`browser-profile`, `recordings`, `browser.json`, `delegations` or
`mcp-tokens.json`. Preview is covered, because slice 4 moved its task
services out. A negative control (a planted call) shows the guard fails.

Tests:

- the guard;
- `no_tokens_to_client`: a local GPUI session receives no MCP URL or token;
- `client_closed_parity`: with GPUI closed, PR discovery works, a worker PR
  attaches to its parent, auto-tell reaches an idle agent chat once, a task
  result is delivered once, and a phone push is sent.

**8. Agent-down behaviour and release proof.**

- An isolated GPUI launch and quit with no agent creates no task, PR, fact,
  limits, delivery, recording or phone file, no localhost listener and no
  browser process.
- GPUI shows the last PR and task state as stale, and disables PR actions,
  the pin and backfill with an actionable status.
- Then run:
  - mixed versions (old remote Mac, old phone);
  - port conflicts on 8798, 8799 and the phone port;
  - restart after each migration write;
  - mobile cold start and revocation;
  - cross-caller credential isolation;
  - legacy backend forwarding rejected;
  - the §4 scale runs, including the PR polling comparison with v6, with the
    desktop focused, unfocused and closed.
- Run build, test, lint and format with real exit codes.

### Stage 6 code review record (2026-12-25)

The review of `3dff7e16` found five regressions. A negative-control build
with the fixes disabled exited 101 with the six failures listed below.

| Finding | Fix | Regression test and failure without the fix |
|---|---|---|
| The PR owner's last index release stopped the per-home index for the life of the agent. | Keep an index registration through the Work handoff and release it at task-owner shutdown. Verify a failed activation's receipt independently of the writer queue and relaunch the old PR owner when no move committed. | `stage6_pr_watch_and_chat_list_survive_move_and_writer_refusal` exercises a full writer queue and successful retry with an isolated home. Without the hold, polling reports `Local index owner stopped`. The test also requires a fresh PR runtime and a successful ListChats refresh after each result. |
| Handoff B used live device equality for saved directory identities. | Use the macOS saved-directory rule at both the source and a partially installed destination. Check the current volume against the live agent-root device. | `import_b_resumes_with_renumbered_devices_and_refuses_replacement` fails on the already moved profile under strict device equality. It also requires the move to refuse a replacement inode and resume with the original recordings directory. |
| Cancelling a local request could cancel the runtime half of the Work or browser handoff. | Run each activation in an agent-owned task. The transfer lock stays with that task until the runtime switch and cleanup finish. Retries and shutdown wait for it. | `stage6_work_survives_caller_drop_during_pr_stop` loses the transfer lock on disconnect without the fix. `stage6_browser_survives_caller_drop_during_activation` leaves the live recordings path under the desktop root when the caller leaves as the floor rises. |
| Claude and ACP snapshot recorders opened with the historical facts path. | Resolve facts from the live Work owner on each read. Keep the registered Claude checkout grants in force. | `stage6_live_snapshot_recorder_reads_checkout_facts_after_move` captures a first turn before the switch and adds a second checkout after it. The frozen-path control produces zero turns for the second checkout. |
| F omitted the worker PR scan markers. | Move `worker-pr-scans/` in F and add it to the retired client path guard. | `import_f_keeps_worker_pr_scan_markers` misses the markers without the F inventory entry. The guard's planted path also requires a violation for `worker-pr-scans`. |

The `precopy_920_small_files` fixture timed only `Pending::precopy` on this
Mac, under a temporary directory with 900 small JSON facts and 20 empty scan
markers. It took **7.370 s** with a file and directory `sync_all` per file,
and **3.791 s** after batching the directory flushes. Each file still syncs
before rename. Changed directories sync once, children first, and the
staging root syncs before the receipt is saved. This keeps the receipt
behind the same durability boundary and meets the 5 s budget.

The merged Stage 4 runtime audit exposed a second startup after P had
removed `active_workspace` from the catalog response. The shared client
decoder now supplies the legacy index only in its typed projection.
`wire_catalog_accepts_retired_workspace_selection` covers the missing
field, preserves an explicit legacy selection, and rejects an invalid
one. The audit exercises reconnect and offline quit against the rebuilt
agent. Applying incremental catalog deltas still decodes only changed rows.

### Slice 8 release record

- [x] Cold Live launch and quit, with the agent absent. The existing Stage 4
  audit child takes the production catalog startup path on GPUI's test
  platform. `stage6_cold_live_has_no_agent_effects` checks that the waiting
  window opens and closes with zero agent-owned file writes, Internet socket
  binds, listeners or subprocess attempts. Its negative control plants a
  write for each service family, attempts a bind and a listen, and attempts to
  start a harmless subprocess. The tracer records and refuses those attempts
  before creating a listener or starting a process.
- [x] Disconnect and reconnect. The PR stream retains its last rows while it
  reconnects. Work labels them stale and disables PR controls, including any
  open confirmation. The task rail retains the last task store and labels it
  stale. Usage and both backfill entry points disable agent actions until the
  link returns. The status tells the user to start or reconnect the agent.
  `stage6_open_pr_confirmation_stays_visible_and_disables_submission`,
  `tru150_pr_watch_mirror_stream_and_controls_never_write_local_pr_files`,
  `stage6_task_rail_keeps_last_agent_rows_and_marks_them_stale`,
  `round6_usage_pin_uses_agent_result` and
  `tru150_mirror_find_and_backfill_leave_pr_facts_to_agent` exercise these
  paths and the in-process action guards.
- [x] Mixed-version protocol fixtures. `stage6_legacy_pr_watch_json_and_deltas`
  checks old local-owner WatchTasks and current WatchPrs publications.
  `stage6_subsystem_bind_error_scoped` exercises the current WatchTasks
  request and the shared-bearer refusal for local PR and limits data.
  `protocol_one_default_http_responses` and
  `protocol_one_history_payload_shape_is_legacy_page_payloads` pin the
  old phone response shapes. The local floor and missing-capability cases
  are covered by `launcher_floor_refuses_before_mounting` and
  `tru150_pr_watch_capability_missing_never_claims_local_writer`.
- [x] Scoped port conflicts with disposable loopback ports.
  `stage6_either_occupied_port_leaves_the_other_service_running` covers
  both MCP roles. `occupied_address_retries_with_backoff_and_stops_on_disable`
  covers the phone listener.
- [x] Restart after each publication. The R/F/L and B fixture uses the real
  staging, receipt, rename, floor and archival operations.
  `stage6_restarts_after_each_work_and_browser_publication` stops after each
  publication, reopens the writer and floor from disk, checks service-root
  selection and verifies all migrated and archived bytes.
  `stage6_q_restarts_after_each_publication` covers Q's floor, staged ledger,
  staged receipt, delivery update and active receipt.
  `stage6_import_q_no_resend` verifies the delivered result is never replayed.
- [x] Phone cold start and revocation.
  `agent_host_cold_start_and_revocation_over_protocol_one` constructs a
  mobile client from the saved pairing, loads agent-owned workspaces and chat
  history, revokes an open phone, then rejects a cold client with the same
  saved credential. `first_bind_imports_the_final_desktop_registry` covers
  stale legacy grants during cutover.
- [x] Caller and forwarding boundaries.
  `live_browser_mcp_two_callers_write_and_refuse_foreign_owner_and_bearer`
  exercises two principals with fake Chrome and rejects foreign access.
  `revoked_caller_is_unknown_until_reissued_and_other_callers_survive`,
  `no_tokens_to_client` and `legacy_backend_forwarding_rejected` cover
  task caller revocation, GPUI's hello and the legacy proxy.
- [x] Automated §4 scale coverage.
  `stage6_pr_backlog_matches_v6_process_budget` drives the real CLI polling
  path against a read-only `gh` stub with 150 due PRs across three accounts.
  It checks v6's 25-PR cap, eight reads per open PR, one identity lookup per
  account, cadence, deadline configuration and conditional reads after the
  backlog drains. `stage6_poll_reads_unchanged` pins the call order.
  `stage6_idle_pr_owner_no_listing`, `stage6_pr_owner_reads_no_task_file`
  and `stage6_one_watch_write_per_round` cover idle work, the synthetic
  824-task disk image at approximately 23.7 MB, and persistence.
  `roster_and_pr_snapshot_budgets_at_live_scale`,
  `big_workspace_attention_pulse_budget`,
  `stage6_pr_delta_one_row_and_epoch_reset` and `stage6_facts_changed_scoped`
  cover desktop fan-out and wire publication. `f_hold_copies_only_changes`
  checks the 601-file transfer and the 2 s hold ceiling;
  `f_move_stays_under_the_ceiling` checks the 10 s end-to-end ceiling and runs
  alone in the release gate, because parallel tests' disk writes slow it.
  `precopy_920_small_files` records the larger filesystem run.
- [x] Release gate on this Mac. Agent build, root and GPUI format checks,
  full root, GPUI and mobile suites, and default, Excalidraw and mobile
  Clippy with `-D warnings` exited 0. The suites used the agent rebuilt
  from this checkout. The new proofs also ran with `TMPDIR` below
  `/tmp` through the macOS symlink. The first full GPUI run and the
  isolated reproduction exited 101 in
  `tru274_w6a_bg101_bottom_browser_caller_is_labelled_and_removed`.
  The fixture now restores its pane before the retained session and dock
  render again. The caller-removal assertion is unchanged. The isolated
  rerun and the full retry exited 0. Both
  `repeated_atomic_config_saves_never_restart_stream_or_dirty_unrelated_domains`
  and `occupied_address_retries_with_backoff_and_stops_on_disable`
  also passed in isolation.

The polling source files `prs.rs` and `work/pr_live.rs` match v6 at
`72d91f7c` byte for byte. On the symlinked-temp fixture the first round had
204 processes including CLI discovery, and each subsequent round had 203.
The 150 initial due PRs drained in six rounds. The seventh repeated the
first 25 with 200 conditional reads. The local, no-delay stub rounds took
0.876–1.274 s. The native latency comparison is a separate live check below.
The 920-file pre-copy took 5.089 s on the first run and 4.753 s on the
isolated repeat. The asserted 601-file end-to-end and hold ceilings passed.
`tru150_agent_idle_sixty_second_budget` ran against 1,700 transcripts and
recorded zero parses, git calls, task parses and document clones, with
58.055 ms combined blocking work over 60 seconds.

The connection change uses the existing link notification. It redraws only
the visible command surface whose availability changed, and keeps the task
rail's inputs and projection. Work reads PR availability through the existing
visible-view poll. A disconnect compares one status bit and performs no
PR row clone, task-store scan or transcript read in the new path. The cost
of the new availability work is the same with 70 panes and 10,000 chat
events. The task switch still uses the existing owner and roster projection.

#### Coordinator live checks

Use a disposable macOS login on a test Mac, two disposable desktop roots for
the two versions and an empty GPUI presentation root for each. Set
`GITTERM_V6_CONFIG_DIR` and `GITTERM_GPUI_CONFIG_DIR` to those absolute
scratch paths. Use that login's own agent config directory and a private token
file with mode 0600. Set `bind_addr`, `task_mcp_bind_addr` and
`browser_mcp_bind_addr` in its `config.json` to three unused high loopback
ports. Start the fixture agent in a dedicated terminal with
`target/debug/gitterm-v6-agent serve --name stage6-fixture`. Activate the
scratch catalog with `gitterm-v6-agent catalog-activate` and follow
`gitterm-v6-agent state-activate --gpui-root PATH --yes` using the
disposable presentation path. Build GPUI with
`nice -n 10 scripts/cargo.sh build --manifest-path gpui/Cargo.toml -j 3`
and start `gpui/target/debug/gitterm-gpui --live`. Keep both PIDs from the
launch terminals. Use the native menus and stop or restart only processes
started for the rehearsal.

1. **AppKit startup and quit.** Quit the fixture desktop, stop the fixture
   agent from its terminal, and snapshot the scratch trees with `find`.
   Start GPUI with `--live` and check `lsof -a -p PID -iTCP -sTCP:LISTEN`
   for its PID while the waiting window is open. Capture
   `ps -axo pid,ppid,command` before and during launch, then press Cmd+Q
   and compare the scratch paths.
   Expect a retry window, no listener or browser process, normal AppKit
   termination, and no new files for the agent-owned services.
2. **Native disconnect and reconnect.** Start both fixture processes, open
   Work with an open PR confirmation, and show a saved task in the task rail.
   Stop the fixture agent from its terminal. In Work and the task rail,
   verify the previous rows and stale messages. Attempt the open confirmation,
   the Usage routing pin, and Index older chats in Find and Work. Expect
   disabled controls and instructions to reconnect. Start the same agent
   again and verify refreshed rows, cleared stale messages and available
   controls after the connection and PR snapshot return.
3. **Installed old remote Mac and phone.** Make the fixture agent's shared
   listener reachable on the isolated test network. On a second Mac running
   the pre-Stage-6 client, add that test endpoint and share token in Machines,
   select the remote test workspace, and attach its seeded chat. Expect the
   supported remote catalog and chat flows to work. The shared token must
   receive no local-owner PR index, subsystem data, or MCP credentials.
   For the legacy PR projection, run a compatible older desktop as local
   owner before raising the Stage 6 floor, open Work and trigger a seeded PR
   refresh. Expect the full legacy update within the 1 s coalescing interval.
   Start an old paired phone application from a terminated state and open an
   agent-owned chat. Pair a current phone, open the same chat, then revoke
   only the current phone in the pairing panel. Expect the old phone to
   retain access. Expect the current phone's socket to close and a fresh
   launch with its saved credential to require pairing again. With the
   desktop closed, complete one fixture chat turn and confirm the paired
   phone receives one push. This part verifies actual device and APNs
   behavior with the coordinator's test signing and provisioning.
4. **Inherited Chrome and native recording.** On the test login, start the
   scratch browser before activating B and leave its profile open. Start the
   Stage 6 agent and activate B. Expect a message to close the browser, the
   existing browser to stay open, and the other services to remain available.
   Quit the fixture browser normally and retry B. Verify the same profile and
   recordings in the agent root, and verify a new recording can be opened
   through the agent.
5. **PR timing with native focus.** Use the §5 slice 0 synthetic data
   (45 workspaces, 170 repositories, 905 PRs, three account mappings) and the
   same seeded-latency `gh` stub for both versions. Put the stub first on the
   polling owner's PATH in each launch terminal. Restore identical scratch
   seed files at each start with 150 PRs due. Record API and identity
   processes, median and p95 latency, round duration, admission deferrals,
   deadline skips and five-round backlog throughput. Run v6 with Work
   focused and then with a different application focused. Run Stage 6 in
   both focus states and with GPUI closed while the agent continues running.
   Expect eight reads per open PR, one per closed or merged read, at most 25
   admissions, the 90 s deadline behavior and timing within the noise of the
   repeated v6 runs. The release test verifies process and admission counts
   independently of AppKit scheduling or network timing.

## 6. Behaviour changes versus v6

1. **PR, fact, plan-limit, browser and new delegation-log files move to the
   agent root.** The desktop copies become history, and editing them changes
   nothing. Logs of earlier delegations stay where they are, and
   `delegation_get` still finds them.
2. **`github-accounts.json` and `browser.json` are edited in the agent
   root** (O1). The PR error text names the new path. The owner is told.
3. **Pane delivery is gone.** Results and PR news go to agent-hosted chats
   only. After 1(d) there are no app-hosted panes, so nothing is lost.
4. **Clients no longer receive task or browser MCP tokens.** Nothing in GPUI
   needs them after 1(d).
5. **The managed browser moves** (O2), with its sign-ins and recordings. It
   stays open if inherited. Handoff B waits for the user to close it, and
   browser tools are unavailable until B is active. The old path is empty
   after the move.
6. **PR updates on the wire are deltas** for new local-owner clients.
   Compatible local-owner clients without `pr_deltas` receive a full snapshot
   **delayed up to 1 s** by coalescing. Shared bearers receive no PR index
   under §3.3.
7. **Task commands pause during the transfer**, while the executor mutex is
   held for the R/F/L activation: at most 2 s. PR polling stops from the
   owner's stop to the restart on the agent root.
8. **MCP bind failures are scoped.** A `browser_mcp` bind failure disables
   only the browser. Today any bind failure fails `AgentTaskHost::start`
   (`A/task_host.rs:290-327`). A `task_mcp` bind failure still blocks worker
   launches, but no longer stops PRs, facts or plan limits.
9. **Each Stage 6 install is one-way.** A GPUI that does not name an active
   handoff is refused. A rolled-back agent stays quiet (§2.1) but polls as
   gh's active account.

## 7. Decisions

O1 to O10 are coordinator calls made after the plan review (STAGE6-CALLS in
`docs/agent-only.md`). O11 and O12 come from revision 2's new rows and are
technical; the coordinator confirms them.

1. **O1 · `github-accounts.json`:** a hand-edited file in the agent root.
   `browser.json` is treated the same way (X3). **Tell the owner.**
2. **O2 · Browser profile:** move it by same-volume rename, together with
   `recordings/`, after the Chrome quiescence check.
3. **O3 · Where to fix the pin and Index older chats:** moot. 1(b) round 6
   fixes both, and slice 2 uses its calls.
4. **O4 · 1(d):** only slice 6 (Q) and slice 7 (deletions and guard) wait for
   1(d).
5. **O5 · Preview mode's task services:** an isolated Preview agent
   (slice 4).
6. **O6 · Usage provider parsing:** remains in Stage 7. The Usage page
   consumes the Stage 6 agent's existing limits snapshot.
7. **O7 · Issue-key backup directories** go to the agent's
   `stage6-recovery/`, not active facts. Agreed.
8. **O8:** not a decision. Scoped bind failures are part of the design (§3.1,
   behaviour change 8).
9. **O9 · Desktop notification decisions stay in Stage 7.** Agreed.
10. **O10 · Settings consumers** read the Stage 4 `HostSettings` snapshot.
    Agreed, and extended to the phone's chat defaults (`host_chat_defaults`,
    §1.8).
11. **O11 · The worktree root does not move.** It becomes explicit (X5), and
    its default stays `~/.config/gitterm-v6/worktrees/`. Moving it would break
    every registered worktree and the task rows that point at them.
    *Technical.*
12. **O12 · Delegation logs are not copied.** New runs log in the agent root.
    Earlier logs stay as history, and `delegation_record` names whichever
    file exists. Copying a log a live Codex run still appends to would lose
    its tail. *Technical.*
13. **O13 · Non-macOS sources (coordinator 12-16).** Keep v6 workspace and
    settings inputs for PR discovery, worker discovery and backfill behind
    the existing macOS and non-macOS cfg branches. The catalog and
    `HostSettings` work in this slice applies to macOS.
14. **O14 · Authorization (coordinator 12-16).** PR mutations and
    `BrowserUi` stay local-owner only. Shared bearers receive no facts
    outside the catalog and no legacy PR index.
15. **O15 · Fixture and polling (coordinator 12-16).** Generate the
    owner-size fixture in a scratch directory. Benchmark with a seeded
    latency stub and synthetic responses. Keep the v6 cadence and read
    sequence.

Out of scope:

- a cross-store journal (§2.5);
- a `--replace` re-import;
- an accounts or browser-config editor;
- PR polling optimisation;
- Find and transcript discovery (Stage 7);
- the log server (Stage 8).
