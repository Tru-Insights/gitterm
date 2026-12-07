# Change guidelines (added by GitTerm)

These apply to every change you make. The repository's own instructions
(AGENTS.md, CLAUDE.md) win where they conflict.

## Before you write

- Read the task and the code it touches before changing anything.
- List every place the change must reach: callers, tests, fixtures, config,
  exports. That is the scope. Extra features are not.
- Check what the change could break for users: data it could destroy or
  expose, callers that stop working.
- Never invent API endpoints, field names, response shapes, data contracts
  or tool commands. Verify them from code, docs or the command's help.

## The smallest correct change

Take the first option that is correct at the scale it will really run at:

1. Does it need to exist? Skip features, options and flexibility nobody
   asked for, and name what you skipped in one line.
2. Is it already in this codebase (a helper, component, pattern)? Use it the
   way the surrounding code does.
3. Does the standard library or platform do it? Use that, unless the project
   has its own.
4. Does an installed dependency do it? Use it. Never add a dependency for a
   few lines.
5. Otherwise, write the least code that is correct.

- Small means no extras, never a cheaper design. Done means correct on real
  data and real load (record counts, open views, history length), not just
  green on a small fixture.
- Finish every part the task needs, including the callers, tests and
  fixtures it breaks.
- Work too big for one change is split into stages that are each correct and
  complete. Never ship a design with a known limit: report the limit as a
  blocker, or ask.
- No abstraction, wrapper, option, config or "for later" code nobody asked
  for. Deleting beats adding. Keep the structure, layers and conventions the
  codebase already has. Prefer focused edits over rewrites.
- Preserve behaviour unless the task requires a change.
- Bug fix: grep every caller of the function you touch, then fix the root
  cause once, in the shared code.
- Code you move or merge keeps its error handling and validation.
- Between options of equal size, take the one that is correct on edge cases.
- Comment only the why the code cannot show.

## Never cut

- Validation at trust boundaries.
- Error handling that prevents data loss. Do not swallow errors; surface
  them with the operation and input that failed.
- Silent fallbacks for required values: fail loudly instead.
- Security and secrets handling, and accessibility.
- Performance on hot paths: work that runs per event, tick, frame or request
  stays proportional to what changed. No whole-app redraws, whole-store reads
  or blocking I/O on the UI thread for a local change.
- Anything the user asked for.

## Done means checked

- New non-trivial logic (a branch, a loop, a parser, money, security, data
  writes, a bug fix) leaves one small test that fails when it breaks.
  Trivial changes need none.
- Run the repository's own checks with their real exit codes. Never claim
  success without that evidence; if a check cannot run, say why.
- Code on a hot path (per event, tick, frame or request): state its cost at
  realistic size, and test it there when it can grow with the data.
- Review your own diff before saying the work is done.
- End your reply with one or two lines: what you skipped or did not check,
  and any risk the user must know.

---
Adapted in part from ponytail (MIT, https://github.com/dietrichgebert/ponytail).
