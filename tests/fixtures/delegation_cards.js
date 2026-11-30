// Real card rendering and IPC; no agent or running GitTerm is involved.
(() => {
  const results = [];
  const check = (name, ok) => results.push((ok ? 'PASS ' : 'FAIL ') + name);
  const calls = [];
  window.ipc = { postMessage: (message) => calls.push(JSON.parse(message)) };
  window.__setTabId(1, 'default', { model: 'default' }, false);
  const record = (id, kind, state, extra = {}) => ({
    delegation_id: id, kind, brief: 'Check result delivery',
    child: { runner: kind === 'implement' ? 'task_session' : 'codex_consult', model: 'test-model' },
    status: { state, ...(state === 'failed' ? { message: 'Stopped at the time limit' } : {}) },
    created_at: '2026-11-01T10:00:00Z', updated_at: '2026-11-01T10:01:00Z',
    result: state === 'failed' ? undefined : kind === 'review'
      ? { findings: { verdict: 'needs_changes', summary: 'Review is ready.', structured: true, findings: [{ id: 'F1', severity: 'P1', title: 'A finding', body: 'Details' }] } }
      : { handoff: { summary: 'Result is ready.', decisions: [], next_steps: [], blockers: [] } },
    ...extra,
  });
  const append = (d, held = false) => {
    window.__appendEvent({ kind: 'delegation', delegation: d, held });
    return [...document.querySelectorAll('.dlg')].find((node) => node.dataset.delegationId === d.delegation_id);
  };
  const send = (card) => [...card.querySelectorAll('button')].find((button) => button.textContent === 'Send to Claude');
  try {
    {
      const id = 'worker-fold';
      const worker = record(id, 'implement', 'running');
      window.__appendEvent({ kind: 'delegation_anchor', delegation_id: id });
      const card = append(worker);
      const header = card.querySelector('summary');
      check('new worker starts collapsed', !card.open);
      // Use the real summary default action, including clicks on its text.
      if (card.open) header.click();
      card.querySelector('.dlg-kind').click();
      check('worker header text opens its body', card.open && card.querySelector('.dlg-body').getBoundingClientRect().height > 0);
      append({ ...worker, status: { state: 'blocked' } });
      check('blocked update keeps the same open card node', card === document.querySelector('[data-delegation-id="worker-fold"]') && card.open);
      header.click();
      check('blocked worker header closes full report', !card.open && !card.querySelector('.dlg-body').checkVisibility());
      for (const state of ['running', 'blocked', 'completed']) {
        append({ ...worker, status: { state } });
        window.__insertComposerText('draft');
        check(state + ' update and typing preserve closed worker', !card.open);
      }
      const replay = () => {
        window.__resetConversation();
        window.__replay([{ kind: 'delegation_anchor', delegation_id: id }, { kind: 'delegation', delegation: { ...worker, status: { state: 'blocked' } } }]);
        return document.querySelector('[data-delegation-id="worker-fold"]');
      };
      let rebuilt = replay();
      check('closed blocked worker stays closed after reset and replay', !rebuilt.open);
      if (!rebuilt.open) rebuilt.querySelector('summary').click();
      rebuilt = replay();
      check('opened worker stays open after reset and replay', rebuilt.open);
      rebuilt.querySelector('summary').click();
      window.__revealRosterItem('dlg:' + id);
      check('roster reveal opens worker', rebuilt.open);
      const review = append(record('fold-review', 'review', 'running'));
      check('review still starts open', review.open);
      window.__appendEvent({ kind: 'delegation', delegation: record('host-open', 'implement', 'running'), worker_open: true });
      const restored = document.querySelector('[data-delegation-id="host-open"]');
      check('host restores open choice in a new card after page eviction', restored.open);
      restored.querySelector('summary').click();
      window.__appendEvent({ kind: 'delegation', delegation: record('host-open', 'implement', 'blocked'), worker_open: true });
      check('stale host update cannot override a newer local close', !restored.open);
      check('worker click publishes closed choice to host', calls.some((call) => call.type === 'worker_card_open' && call.delegationId === 'host-open' && call.open === false));
      restored.querySelector('summary').click();
      append(record('host-open', 'implement', 'completed', { dismissed_at: '2026-11-01T10:02:00Z' }));
      check('dismissed worker closes', !restored.open);
      const consult = append(record('fold-consult', 'consult', 'running'));
      check('consult still starts open', consult.open);
    }
    {
      const long = append(record('long-head', 'implement', 'running', { child: { runner: 'task_session', model: 'model · in ' + 'very-long-worktree-name-'.repeat(8) } }));
      const head = long.querySelector('summary').getBoundingClientRect();
      const stateEl = long.querySelector('.dlg-state').getBoundingClientRect();
      check('a long worker head keeps the state inside the card', stateEl.right <= head.right + 0.5 && stateEl.width > 0);
    }
    for (const kind of ['review', 'consult', 'implement']) {
      const d = record('delivered-' + kind, kind, 'completed', { delivered: true });
      const card = append(d);
      check(kind + ' delivered is muted text with no send button',
        [...card.querySelectorAll('.dlg-note')].some((note) => note.textContent === 'sent to chat ✓') && !send(card));
      if (kind === 'review') check('delivered review disables finding selection', card.querySelector('input[type=checkbox]')?.disabled);
    }
    const blocked = append(record('blocked-record', 'implement', 'blocked', { delivered: true }));
    check('blocked delivered worker retains record and sent text', blocked.textContent.includes('sent to chat ✓') && !send(blocked));
    const legacy = append(record('legacy-record', 'consult', 'completed', { delivered_at: '2026-11-01T10:01:00Z' }));
    check('legacy timestamp renders sent text', legacy.textContent.includes('sent to chat ✓') && !send(legacy));
    const failed = append(record('failed-record', 'consult', 'failed', { delivered: true }));
    check('failure delivery shows sent text and preserves error', failed.textContent.includes('sent to chat ✓') && failed.textContent.includes('Stopped at the time limit'));
    const manual = append(record('manual-record', 'consult', 'completed'));
    check('undelivered card retains enabled manual button (automatic off or parent gone)', send(manual) && !send(manual).disabled);
    send(manual).click();
    check('manual button sends IPC', calls.some((call) => call.type === 'delegation_send' && call.delegationId === 'manual-record'));
    const pending = record('pending-record', 'consult', 'completed');
    const held = append(pending, true);
    check('busy chat shows disabled queued button', [...held.querySelectorAll('button')].some((button) => button.disabled && button.textContent.includes('Queued')));
    append({ ...pending, delivered: true });
    check('turn-end update replaces queued button with sent text', held.textContent.includes('sent to chat ✓') && ![...held.querySelectorAll('button')].some((button) => button.textContent.includes('Queued')));
    const undeliveredFailure = append(record('unsent-failure', 'review', 'failed'));
    check('failed undelivered card offers manual send', !!send(undeliveredFailure));
    const progress = append(record('progress-record', 'consult', 'running'));
    check('progress has no send button or sent text', !send(progress) && !progress.textContent.includes('sent to chat ✓'));
    check('rendering cards never sends automatically from JavaScript', calls.filter((call) => call.type === 'delegation_send').length === 1);
    // TRU-239: a delivered result keeps its roster row with its run time;
    // only the newest finished rows stay.
    const rows = () => [...document.querySelectorAll('#roster .ro-row')];
    check('delivered review keeps a roster row with its run time',
      rows().some((row) => row.className.includes('done') && row.textContent.includes('1 finding') && row.textContent.includes('1m')));
    for (let i = 0; i < 12; i++) {
      append(record('old-' + i, 'consult', 'completed', {
        delivered: true,
        created_at: '2026-10-0' + (i % 9 + 1) + 'T09:00:0' + (i % 10) + 'Z',
        updated_at: '2026-10-0' + (i % 9 + 1) + 'T09:05:0' + (i % 10) + 'Z',
      }));
    }
    const finishedRows = rows().filter((row) => !row.className.includes('running') && !row.className.includes('queued') && !row.className.includes('waiting'));
    check('roster keeps only the newest 10 finished delegations', finishedRows.length === 10);
    check('a running delegation stays in the roster', rows().some((row) => row.className.includes('running')));
  } catch (error) {
    results.push('FAIL ' + error.stack);
  }
  for (const card of document.querySelectorAll('.dlg')) card.open = true;
  const result = document.createElement('pre');
  result.id = 'card-test-result';
  result.textContent = results.join('\n');
  document.body.appendChild(result);
})();
