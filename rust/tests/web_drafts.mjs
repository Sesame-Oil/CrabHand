// Run with node --test tests/web_drafts.mjs. Hold browser requests open to exercise composer races offline.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';

const script = new vm.Script(readFileSync(new URL('../src/web.js', import.meta.url), 'utf8'));

function browser() {
  const elements = new Map();
  const element = () => ({ value: '', hidden: true, selectedOptions: [], replaceChildren() {}, focus() {} });
  const document = {
    addEventListener() {}, createElement: element,
    getElementById(id) {
      if (!elements.has(id)) elements.set(id, element());
      return elements.get(id);
    },
  };
  const sandbox = vm.createContext({
    document, window: {}, location: { search: '', hash: '' }, history: { replaceState() {} },
    sessionStorage: { getItem() {}, setItem() {}, removeItem() {} }, URLSearchParams, Option: function () {},
    fetch: () => new Promise(() => {}), setTimeout() {}, clearTimeout() {}, setInterval() {},
  });
  script.runInContext(sandbox);
  const run = code => vm.runInContext(code, sandbox);
  run(`selected = 'first'; task.value = '내 초안'; controls()`);
  return { run, sandbox };
}

test('Enter cannot discard images through text-only steering; explicit queue still sends them', async () => {
  const { run, sandbox } = browser();
  const requests = [];
  sandbox.api = async (url, method, data) => {
    requests.push({ url, data });
    return { session: 'first', queue_id: 5 };
  };
  run(`activeSessions.first = { steerable: true }; pictures = [{name: 'attached'}]; controls()`);
  assert.equal(run(`$('send').disabled`), true);
  run(`task.onkeydown({ key: 'Enter', preventDefault() {} })`);
  assert.equal(requests.length, 0);
  await run('submit(false, true)');
  assert.equal(requests[0].url, '/api/run');
  assert.equal(requests[0].data.images[0].name, 'attached');
  assert.equal(requests[0].data.queue, true);
});

for (const failure of ['save', 'load', 'project']) {
  test(`failed ${failure} keeps the draft attached to its original session`, async () => {
    const { run, sandbox } = browser();
    sandbox.api = async (url, method) => {
      if (failure === 'save' || method !== 'POST') throw Error('offline');
      return {};
    };
    await assert.rejects(run(failure === 'project' ? `openWorkspace('second')` : `switchSession('second')`), /offline/);
    assert.equal(run('workspace'), '');
    assert.equal(run('draftData().session'), 'first');
    assert.equal(run('task.value'), '내 초안');
    assert.equal(run('task.disabled'), false);
    assert.equal(run('sessions.value'), 'first');
  });
}

test('a pending submission cannot clear another session or accept attachments', async () => {
  const { run, sandbox } = browser();
  let finish;
  sandbox.api = url => url === '/api/run' ? new Promise(resolve => { finish = resolve; }) : {};
  const sent = run('submit(false)');
  assert.equal(run('task.readOnly'), true);
  assert.equal(run(`$('attachment').disabled`), true);
  await run(`switchSession('second')`);
  assert.equal(run('selected'), 'first');
  finish({ session: 'first' });
  await sent;
  assert.equal(run('task.readOnly'), false);
  assert.equal(run('task.value'), '');
});
