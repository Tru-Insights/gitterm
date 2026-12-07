// Task controls stay disabled across card renders and chat busy-state changes.
// Run without a browser: node tests/iced-chat/tasks-read-only.mjs
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';
const source = fs.readFileSync(new URL('../../assets/agent_chat.html', import.meta.url), 'utf8');
function section(start, end) {
  const offset = source.indexOf(start);
  assert(offset >= 0);
  return source.slice(offset, source.indexOf(end, offset));
}
function element(tag, cls, text) {
  return { tag, cls, text, children: [], disabled: false,
    set innerHTML(_) { this.children = []; },
    appendChild(child) { this.children.push(child); return child; },
    addEventListener() {},
    querySelectorAll(tag) { return this.children.filter(child => child.tag === tag); },
  };
}
const card = { data: { delegation_id: 'fixture', status: { state: 'failed' } },
  root: {}, kindEl: {}, whatEl: {}, stateEl: {}, body: element('div') };
const worker = { ...card, data: { ...card.data, kind: 'implement' }, body: element('div') };
const reviewBtn = { disabled: false, title: 'Original review title' };
const context = vm.createContext({ window: {}, reviewBtn, cards: new Map([['review', card], ['worker', worker]]),
  el: element, busy: false, closeReview() {},
  state: d => d.status.state, isWorker: d => d.kind === 'implement',
  kindLabel: () => 'Review', childModel: () => 'model', targetText: () => 'target',
  stateText: () => 'failed', findingsOf: () => null,
  workerState: () => 'blocked', workerHead: () => 'Worker', workerWhat: () => 'task',
  renderWorkerBody() {},
});
vm.runInContext(section('  const reviewButtonTitle', '  function setReviewAvailable'), context);
vm.runInContext(section('  function renderCard(', '  function renderResult'), context);
vm.runInContext(section('  function refreshCardSend(', '  function sendCard'), context);
context.window.__setTasksReadOnly(true);
assert.equal(reviewBtn.disabled, true);
assert.match(reviewBtn.title, /read-only here/);
for (const current of [card, worker]) {
  const actions = current.body.children.find(child => child.cls === 'dlg-actions');
  assert(actions.querySelectorAll('button').length >= 3);
  for (const button of actions.querySelectorAll('button')) {
    assert.equal(button.disabled, true);
    assert.match(button.title, /read-only here/);
  }
  context.current = current;
  vm.runInContext('refreshCardSend(current); renderCard(current); refreshCardSend(current)', context);
  assert.equal(current.sendBtn.disabled, true);
}
context.window.__setTasksReadOnly(false);
assert.equal(reviewBtn.disabled, false);
assert.equal(reviewBtn.title, 'Original review title');
assert.equal(card.sendBtn.disabled, false);
console.log('Iced task read-only controls passed');
