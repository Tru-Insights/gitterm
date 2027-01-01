Static change guidelines.

# Documents for this work (added by GitTerm)

- Working notes for this work (status, plans, scratch) go in `@HOME@/docs`. When the folder above it is a git repo with a remote, GitTerm commits and pushes it there, so keep secrets out of it.
- Workspace: `Example workspace`.
- Workspace repos: `/code/example-api`.
- No decisions repo is set for this work: put decisions the team should see where the repository you change keeps them, following its conventions, through a PR.
- GitTerm's chat shows markdown tables as tables, and they paste into Slack as tables: use a table for items that share several attributes.
- Workspace checkpoint: `@HOME@/docs/checkpoint.md` (exists). Keep this page short and use it only for standing decisions, the queue, and open PRs shared across chats.
- This chat's notes: `@HOME@/docs/chats/@UID@.md` (not written yet). `/checkpoint` writes this chat's notes. `/resume` reads them, then the workspace checkpoint. Read both at the start of the chat and after a clear or compaction.
Rewrite the notes each time without appending. Keep them under 8 KB. Never put passwords or keys in them.
Start with four lines in this order: `title:`, `status: open` or `status: done`, `next:`, `updated:`. Then use these sections: Asked for, Decisions and limits, Done, Running, Next step, Where to look. Record exactly what each approval covered.
To see other chats' unfinished work, read the first four lines of each file in `docs/chats/`. Edit another chat's notes only if the user hands that work over.


# Starting Codex in GitTerm (added by GitTerm)

In GitTerm, start Codex workers with GitTerm's task tools: `delegate_task` for implementation, `consult_request` for advice and `review_request` for code review. To work in another repository or an existing worktree of this workspace, pass `checkout` (or, for `delegate_task`, `repo` to make a new worktree from that repository); pass `time_limit_minutes` and `effort` when the job needs them. Do not run `codex exec` in a background shell: GitTerm cannot see those runs, so the user cannot follow or stop them.
Check `plan_limits` before starting workers or reviewers.
