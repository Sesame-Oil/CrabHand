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

test('model search combines the connection name with the unmodified model ID', () => {
  const { run } = browser();
  assert.ok(run(`modelMatches('team nova', 'vendor/nova', 'Team gateway')`));
  assert.ok(!run(`modelMatches('team nova', 'vendor/nova', 'Personal')`));
});

test('an older settings reply never relabels the composer after switching session', async () => {
  const { run, sandbox } = browser();
  let finish;
  sandbox.api = () => new Promise(resolve => { finish = resolve; });
  const earlier = run('refreshModel()');
  sandbox.api = async () => ({ model: 'nova', connection_name: 'Work' });
  await run(`selected = 'second'; refreshModel()`);
  finish({ model: 'nova', connection_name: 'Personal' });
  await earlier;
  assert.equal(run(`$('model-picker').textContent`), 'nova · Work');
});

test('image fitting leaves small originals untouched and rejects over 20 MB before decoding', async () => {
  const { run, sandbox } = browser();
  sandbox.file = { type: 'image/png', name: 'test.png', size: 1500 };
  assert.equal(await run('fitImage(file, 1500)'), sandbox.file);
  sandbox.file.size = 20_000_001;
  await assert.rejects(run('fitImage(file, 1500)'), /20 MB/);
});

test('a paste waits behind a large drop and uses the session image budget', async () => {
  const { run, sandbox } = browser();
  const blobs = [], revoked = [];
  sandbox.api = async () => ({ image_max_bytes: 1200 });
  sandbox.URL = { createObjectURL: () => 'blob:local', revokeObjectURL: url => revoked.push(url) };
  sandbox.Image = class { naturalWidth = 5000; naturalHeight = 1000; async decode() {} };
  sandbox.document.createElement = () => ({
    getContext: () => ({ drawImage() {} }),
    toBlob(resolve, type) {
      assert.equal(type, 'image/png');
      blobs.push(this.width);
      resolve({ size: this.width > 3000 ? 4800 : 1100 });
    },
  });
  sandbox.FileReader = class { readAsDataURL(blob) { this.result = 'data:,' + blob.size; this.onload(); } };
  run(`addFiles([{ type: 'image/png', name: 'first', size: 5000000 }])`);
  const pending = run(`addFiles([{ type: 'image/jpeg', name: 'second', size: 900 }])`);
  assert.equal(run(`$('send').disabled`), true);
  await pending;
  assert.equal(run(`pictures.map(file => file.data).join(',')`), '1100,900');
  assert.match(run('attachmentLabel(pictures[0])'), /5.00 MB → 2 KB/);
  assert.deepEqual(blobs, [4096, 1966]);
  assert.deepEqual(revoked, ['blob:local']);
  assert.equal(run(`$('send').disabled`), false);
});

test('image previews download the prepared bytes under the correct extension and reject other URLs', async () => {
  const { run, sandbox } = browser();
  const links = [];
  sandbox.document.createElement = tag => ({
    setAttribute() {}, append(...nodes) { this.children = nodes; }, click() { if (tag === 'a') links.push(this); },
  });
  assert.equal(run(`imageFilename('folder/name.JPEG', 'jpeg')`), 'name.JPEG');
  assert.throws(() => run(`imageActions({}, 'https://example.invalid/pic.png')`), /Unsupported/);
  run(`globalThis.bar = imageActions({}, pictureUrl('iVBORw0KGgo='), 'folder/test.webp')`);
  await run('bar.children[1].onclick()');
  assert.equal(links[0].download, 'test.png');
  assert.equal(links[0].href, 'data:image/png;base64,iVBORw0KGgo=');
  await run('bar.children[0].onclick()');
  assert.match(run('bar.children[2].textContent'), /Save image instead/);
});

test('image copy provides PNG to the clipboard and releases its canvas', async () => {
  const { run, sandbox } = browser();
  const canvas = { getContext: () => ({ drawImage() {} }), toBlob(callback, type) { callback({ type }); } };
  sandbox.document.createElement = tag => tag === 'canvas' ? canvas : {
    setAttribute() {}, append(...nodes) { this.children = nodes; },
  };
  sandbox.ClipboardItem = class { constructor(data) { this.data = data; } };
  let copy;
  sandbox.navigator = { clipboard: { async write([item]) { copy = await item.data['image/png']; } } };
  run(`globalThis.bar = imageActions({ decode() {}, naturalWidth: 32, naturalHeight: 10 }, pictureUrl('/9j/'))`);
  await run('bar.children[0].onclick()');
  assert.equal(copy.type, 'image/png');
  assert.equal(canvas.width, 0);
  assert.equal(run('bar.children[2].textContent'), 'Image copied');
});

test('closed session picker summarizes activity and the menu keeps pins and pending flags', () => {
  const { run, sandbox } = browser();
  sandbox.Option = function (text, value) { Object.assign(this, { text, value, dataset: {} }); };
  run(`sessions.replaceChildren = (...items) => sessions.options = items;
    rows = [{id:'first', title:'Work', pinned:true}, {id:'other', unfinished:true}, {id:'old', archived:true}];
    activeSessions = {first:{}}; sessionOptions(new Set(['other']))`);
  assert.equal(run(`$('session-activity').textContent`), '1 running · 1 unread');
  assert.equal(run('sessions.options.length'), 3);
  assert.equal(run('sessions.options[1].text'), 'Running · ★ Work');
  assert.equal(run('sessions.options[2].text'), 'Unread · other');
  assert.equal(run('sessions.options[2].dataset.pending'), 'yes');
  run(`activeSessions = {}; sessionOptions(new Set())`);
  assert.equal(run(`$('session-activity').hidden`), true);
  assert.equal(run('sessions.title'), '');
});

function messageBrowser() {
  const { run, sandbox } = browser();
  sandbox.document.createElement = tag => ({
    tag, children: [], setAttribute() {},
    append(...nodes) { this.children.push(...nodes); },
    replaceChildren(...nodes) { this.children = nodes; },
    get childElementCount() { return this.children.length; },
  });
  return { run, sandbox };
}

test('history groups images and expandable text files above the message without interpreting markup', () => {
  const { run, sandbox } = messageBrowser();
  sandbox.text = 'Review\n\na.txt\n```\n<tag>\n```\n\n\nb.rs\n```\nmain()\n```';
  const item = run(`sentMessage({text, images:[pictureUrl('iVBORw0KGgo=')]})`);
  assert.equal(item.children[1].className, 'sent-attachments');
  const [photo, first, second] = item.children[1].children;
  assert.equal(photo.children[0].className, 'zoom-image');
  assert.equal(first.children[0].textContent, 'a.txt');
  assert.equal(first.children[1].textContent, '<tag>');
  assert.equal(second.children[0].textContent, 'b.rs');
  assert.equal(item.children[2].textContent, 'Review');
  sandbox.plain = 'Code example:\n```js\nlet a;\n```\n\nunfinished.txt\n```\npart';
  assert.equal(run('splitSentFiles(plain).text'), sandbox.plain);
});

test('live images load in order without an empty bubble, even if a preview fails', async () => {
  const { run, sandbox } = messageBrowser();
  sandbox.api = async url => {
    if (url === '/api/history/image?session=first&key=ok') return { data: 'iVBORw0KGgo=' };
    throw Error('unavailable');
  };
  const item = run(`sentMessage({session:'first', text:'', image_keys:['bad','ok']})`);
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(item.children.length, 2);
  assert.equal(item.children[1].children[0].textContent, 'Image unavailable');
  assert.equal(item.children[1].children[1].children[0].className, 'zoom-image');
});
