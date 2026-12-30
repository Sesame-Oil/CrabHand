// The browser retains view state; the loopback backend owns projects, sessions, and turn execution.
// Keeping the two separate lets users navigate away from a conversation while its turn continues.
const $ = id => document.getElementById(id);
const fromUrl = new URLSearchParams(location.search).get('token')
  || (/^#[0-9a-f]{64}$/.test(location.hash) ? location.hash.slice(1) : '');
const initialView = new URLSearchParams(location.hash.slice(1));
const token = fromUrl || sessionStorage.getItem('freehand-rs-token');
if (fromUrl) {
  sessionStorage.setItem('freehand-rs-token', fromUrl);
  history.replaceState(null, '', location.pathname + (initialView.has('session') || initialView.has('workspace')
    ? location.hash : ''));
}
const sessions = $('sessions');
const task = $('task');
const status = $('status');
const log = $('events');
const live = $('live');
const panel = $('workbench');
const attachmentList = $('attachments');
const queueList = $('queued');
let selected = '';
let busy = false;
let notifyMode = 'bell';
let thinkingMode = 'titles';
let reasoningBlock = null;
let activeSessions = {};
let steerable = false;
let after = 0;
let waitUntil = 0;
let activity = '';
const pendingSignIns = new Map();
let snapshotBusy = false;
let pictures = [];
let pendingFiles = 0;
let changingSession = false;
let draftRevision = 0;
let draftTimer;
let writeDraft = Promise.resolve();
let toolOutput;
let rows = [];
let sessionMenuKey;
let workspace = '';
let switchingProject = false;
let sending = false;
let returningDraft = false;
let returnTried = null;
let deferredEvents = [];
const partialReplies = new Map();
let suggestionEnabled = false;
let titleEnabled = false;
let completionVersion = 0;
const pageOpenedAt = Date.now() / 1000;
const marked = new Map();
let findText = '';
let findIndex = -1;

const pathQuery = value => encodeURIComponent(value || '');
async function request(path, method = 'GET', data, place = workspace) {
  return fetch(path, { method, cache: 'no-store', headers: {
    'x-freehand-token': token, ...(data ? { 'content-type': 'application/json' } : {}),
    ...(place ? { 'x-freehand-workspace': pathQuery(place) } : {}),
  }, body: data ? JSON.stringify(data) : undefined });
}
async function api(path, method = 'GET', data, place) {
  const res = await request(path, method, data, place);
  if (res.status === 204) return {};
  const value = await res.json();
  if (!res.ok) throw Error(value.error || ('HTTP ' + res.status));
  return value;
}
function button(name, action) {
  return literalButton(tr(name), action);
}
function literalButton(name, action) {
  const item = document.createElement('button');
  item.type = 'button';
  item.textContent = name;
  item.onclick = async () => {
    try { await action(); } catch (e) { status.textContent = e.message; }
  };
  return item;
}
function pre(text) {
  const item = document.createElement('pre');
  item.textContent = text;
  return item;
}
function render(text) {
  const item = document.createElement('article');
  item.innerHTML = markdown(text);
  item.addEventListener('click', e => {
    const file = e.target.closest('[data-file]');
    if (file) workbench('file', file.dataset.file);
    const copy = e.target.closest('.code-copy');
    if (copy) navigator.clipboard?.writeText(copy.closest('pre')?.innerText || '');
  });
  return item;
}
function add(text, formatted = false) {
  appendEntry(formatted ? render(text) : pre(text));
}
function appendEntry(entry) {
  log.append(entry);
  if (log.childElementCount > 256) log.firstElementChild.remove();
}
function draftLocked() {
  return changingSession || sending || switchingProject || returningDraft;
}
function controls() {
  busy = Object.hasOwn(activeSessions, selected);
  steerable = activeSessions[selected]?.steerable === true;
  const locked = draftLocked();
  const enabled = !(snapshotBusy || pendingFiles || locked);
  task.readOnly = locked;
  $('attachment').disabled = locked;
  sessions.disabled = $('projects').disabled = locked || !!pendingFiles;
  const pending = activeSessions[selected]?.pending_model;
  $('send').disabled = !enabled || (busy && !pending && (!steerable || pictures.length > 0));
  $('send').textContent = tr(pending ? 'Queue for next turn' : busy ? 'Send steering message' : 'Run');
  $('queue').hidden = !busy || !!pending;
  $('queue').disabled = !enabled;
  $('stop').disabled = !busy;
  $('retry').disabled = !enabled || busy || !sessions.selectedOptions[0]?.dataset.pending;
  $('diff').disabled = $('undo').disabled = !enabled || busy || !selected;
}
function draftData(session = selected) {
  return { session: session || null, text: task.value, images: pictures.slice() };
}
window.freehandCaptureDraft = () => ({ workspace, draft: draftData() });
window.freehandSaveDrafts = async () => {
  clearTimeout(draftTimer);
  await (changingSession ? writeDraft : remember(draftData()));
};
window.freehandServiceUpdate = () => {
  status.textContent = 'The service will update when running tasks finish.';
};
function saveView() {
  const view = new URLSearchParams();
  if (workspace) view.set('workspace', workspace);
  if (selected) view.set('session', selected);
  const hash = view.toString() ? '#' + view.toString() : '';
  if (location.hash !== hash) history.replaceState(null, '', location.pathname + hash);
}
const draftBackupKey = (id, place) => 'freehand-rs-draft:' + JSON.stringify([place, id || '']);
function stageDraft(data, place) {
  const key = draftBackupKey(data.session, place);
  // Keep the most recent keystrokes even if navigation cancels the debounced request.
  try { sessionStorage.setItem(key, JSON.stringify({ text: data.text, images: data.images })); }
  catch (_) {
    try { sessionStorage.setItem(key, JSON.stringify({ text: data.text })); } catch (_) { /* quota */ }
  }
  return sessionStorage.getItem(key);
}
function remember(data, place = workspace) {
  const key = draftBackupKey(data.session, place);
  const backup = stageDraft(data, place);
  writeDraft = writeDraft.catch(() => {}).then(async () => {
    const result = await api('/api/draft', 'POST', data, place);
    if (sessionStorage.getItem(key) === backup) sessionStorage.removeItem(key);
    return result;
  });
  return writeDraft;
}
function editedDraft() {
  returnTried = null;
  $('suggestion').hidden = true;
  clearTimeout(draftTimer);
  const data = draftData(), place = workspace;
  stageDraft(data, place);
  draftTimer = setTimeout(() => remember(data, place).catch(e => { status.textContent = e.message; }), 180);
}
async function auxiliary(id) {
  const place = workspace;
  if (titleEnabled) api('/api/suggestion', 'POST', { session: id, kind: 'title' }, place).catch(() => {});
  if (!suggestionEnabled || task.value || pictures.length || id !== selected) return;
  const response = await api('/api/suggestion', 'POST', { session: id }, place);
  if (place === workspace && id === selected && !task.value && !pictures.length && response.text) {
    $('suggestion').textContent = response.text;
    $('suggestion').hidden = false;
  }
}
function fillSuggestion() {
  if (draftLocked() || $('suggestion').hidden || task.value) return false;
  task.value = $('suggestion').textContent;
  editedDraft();
  task.focus();
  return true;
}
$('suggestion').onclick = () => task.focus();
function mergeDraft(text, images = []) {
  if (text) task.value = [text, task.value].filter(Boolean).join('\n\n');
  pictures = [...images, ...pictures];
  renderAttachments();
  editedDraft();
  controls();
}
function pictureUrl(data) {
  const type = data.startsWith('/9j/') ? 'jpeg' : data.startsWith('R0lG') ? 'gif'
    : data.startsWith('UklG') ? 'webp' : 'png';
  return `data:image/${type};base64,${data}`;
}
function renderAttachments() {
  attachmentList.replaceChildren(...pictures.flatMap((file, i) => {
    const label = attachmentLabel(file);
    const preview = literalButton(label, () => openImage(pictureUrl(file.data), file.name));
    preview.title = 'Preview image';
    const remove = button('Remove', () => {
      if (draftLocked()) return;
      pictures.splice(i, 1); renderAttachments(); editedDraft(); controls();
    });
    remove.title = 'Remove ' + label;
    return [preview, remove];
  }));
}
function imageFilename(name, type) {
  const base = (name || 'image').split(/[\\/]/).pop().replace(/[\x00-\x1f:*?"<>|]/g, '_');
  const ext = type === 'jpeg' ? 'jpg' : type;
  if (base.toLowerCase().endsWith('.' + ext) || (type === 'jpeg' && /\.jpeg$/i.test(base))) return base;
  return (base.replace(/\.(png|jpe?g|webp|gif)$/i, '') || 'image') + '.' + ext;
}
async function clipboardPng(image) {
  await image.decode();
  const { naturalWidth: w, naturalHeight: h } = image;
  if (w * h > 40_000_000) throw Error('Image exceeds 40 MP. Save it instead.');
  const canvas = document.createElement('canvas');
  try {
    canvas.width = w; canvas.height = h;
    canvas.getContext('2d').drawImage(image, 0, 0);
    const png = await new Promise(resolve => canvas.toBlob(resolve, 'image/png'));
    if (!png) throw Error('Could not copy this image.');
    return png;
  } finally { canvas.width = canvas.height = 0; }
}
function imageActions(image, url, name) {
  const type = /^data:image\/(png|jpeg|webp|gif);base64,/.exec(url)?.[1];
  if (!type) throw Error('Unsupported image preview');
  const actions = document.createElement('div');
  actions.className = 'buttons';
  const note = document.createElement('span');
  note.setAttribute('role', 'status');
  const copy = button('Copy image', async () => {
    try {
      if (!navigator.clipboard?.write || typeof ClipboardItem === 'undefined') throw Error();
      // Start the write on the click itself; some browsers drop user activation after decoding.
      await navigator.clipboard.write([new ClipboardItem({ 'image/png': clipboardPng(image) })]);
      note.textContent = 'Image copied';
    } catch (_) { note.textContent = 'Could not copy. Use Save image instead.'; }
  });
  const save = button('Save image', () => {
    const link = document.createElement('a');
    link.download = imageFilename(name, type);
    link.href = url;
    link.click();
  });
  actions.append(copy, save, note);
  return actions;
}
function openImage(url, name) {
  const dialog = $('image-preview');
  const photo = document.createElement('img');
  photo.alt = name || 'Attached image';
  photo.src = url;
  const actions = imageActions(photo, url, name);
  actions.append(button('Close', () => dialog.close()));
  dialog.replaceChildren(actions, photo);
  dialog.onclose = () => dialog.replaceChildren();
  dialog.showModal();
}
function imagePreview(url, name) {
  const photo = document.createElement('img');
  photo.src = url;
  photo.alt = name || 'Attached image';
  const zoom = button('', () => openImage(url, name));
  zoom.className = 'zoom-image';
  zoom.title = 'Preview image';
  zoom.append(photo);
  return [zoom, imageActions(photo, url, name)];
}
// Text uploads already travel as filename + fenced text. Leave ordinary Markdown and incomplete fences intact.
function splitSentFiles(text) {
  const files = [];
  const pattern = /(^|\n\n)([^\n/\\`]{1,255})\n```\n([\s\S]*?)\n```(?=\n|$)/g;
  const body = text.replace(pattern, (whole, gap, name, content) => {
    if (!/\.[^\s.]+$/.test(name) && !/^[\w-]+$/.test(name)) return whole;
    files.push({ name, content });
    return gap;
  });
  return { text: files.length ? body.trim() : text, files };
}
function sentMessage(message) {
  const item = document.createElement('article');
  const label = document.createElement('strong');
  label.textContent = 'You';
  item.append(label);
  const { text, files } = splitSentFiles(message.text || '');
  const group = document.createElement('div');
  group.className = 'sent-attachments';
  for (const url of message.images || []) {
    const card = document.createElement('div');
    card.append(...imagePreview(url));
    group.append(card);
  }
  for (const key of message.image_keys || []) {
    const card = document.createElement('div');
    card.textContent = 'Loading image…';
    group.append(card);
    api('/api/history/image?session=' + pathQuery(message.session) + '&key=' + pathQuery(key))
      .then(file => card.replaceChildren(...imagePreview(pictureUrl(file.data))))
      .catch(() => { card.textContent = 'Image unavailable'; });
  }
  for (const file of files) {
    const card = document.createElement('details');
    const title = document.createElement('summary');
    title.textContent = file.name;
    card.append(title, pre(file.content));
    group.append(card);
  }
  if (group.childElementCount) item.append(group);
  if (text) item.append(pre(text));
  return item;
}
function renderHistory(messages, target) {
  target.replaceChildren(...messages.map(message => {
    if (message.role === 'user') return sentMessage(message);
    if (message.role === 'assistant') return render(message.text);
    const item = document.createElement('article');
    const label = document.createElement('strong');
    label.textContent = 'Bash';
    item.append(label, pre(message.text));
    return item;
  }));
}
async function switchSession(id, save = true, place = workspace) {
  if (sending || returningDraft || changingSession || pendingFiles || (switchingProject && place === workspace)) return;
  if (id === selected && place === workspace && save) return;
  clearTimeout(draftTimer);
  draftRevision += 1;
  changingSession = true;
  $('suggestion').hidden = true;
  $('completion').hidden = true;
  completionVersion += 1;
  task.disabled = true;
  controls();
  try {
    // Keep the old draft and its destination together until both sides of the handoff succeed.
    if (save) await remember(draftData());
    const data = await api('/api/draft?session=' + pathQuery(id), 'GET', undefined, place);
    const history = id ? await api('/api/history?session=' + pathQuery(id), 'GET', undefined, place) : null;
    const backup = sessionStorage.getItem(draftBackupKey(id, place));
    if (backup) Object.assign(data, JSON.parse(backup));
    if (workspace !== place) {
      workspace = place;
      activeSessions = {};
      partialReplies.clear();
      $('session-activity').hidden = true;
      sessions.title = '';
      sessionMenuKey = undefined;
      after = 0;
      panel.hidden = true;
      sessions.replaceChildren(new Option(tr('New session'), ''));
    }
    if (selected !== id) marked.delete(selected);
    selected = id;
    drawQuestions();
    refreshModel();
    waitUntil = 0;
    activity = '';
    queueList.replaceChildren();
    task.value = data.text || '';
    pictures = Array.isArray(data.images) ? data.images : [];
    saveView();
    if (backup) remember(draftData()).catch(e => { status.textContent = e.message; });
    renderAttachments();
    log.replaceChildren();
    live.textContent = '';
    live.hidden = true;
    toolOutput = null;
    if (id) {
      renderHistory(history.messages, log);
      const partial = partialReplies.get(id);
      if (partial) {
        live.textContent = partial;
        live.hidden = false;
      }
    }
  } finally {
    sessions.value = selected;
    changingSession = false;
    task.disabled = false;
    controls();
  }
}
sessions.onchange = () => switchSession(sessions.value).catch(e => { status.textContent = e.message; });
function appendStream(node, text) {
  // Avoid joining all the preceding text nodes for each incoming token.
  if (!node.firstChild) node.append(document.createTextNode(''));
  const tail = node.firstChild;
  if (tail.length < 64000) tail.appendData(text.slice(0, 64000 - tail.length));
}
function onEvent(e) {
  if (e.sequence <= after) return;
  if (sending && !selected) {
    if (deferredEvents.length < 256) deferredEvents.push(e);
    return;
  }
  after = e.sequence;
  if (e.type === 'result' && e.at >= pageOpenedAt && !document.hasFocus() && notifyMode === 'system') {
    const title = rows.find(row => row.id === e.session)?.title || 'Freehand';
    const done = e.status === 'done';
    const body = done ? 'Session completed' : e.error || 'Session stopped';
    if (window.freehandDesktop?.notify) {
      window.freehandDesktop.attention();
      window.freehandDesktop.notify(title, body, e.session, {
        ok: done, dark: document.documentElement.dataset.theme === 'dark', lang: document.documentElement.lang,
      });
    } else if (window.Notification?.permission === 'granted') {
      new Notification(title, { body, tag: e.session });
    }
  }
  // Keep the visible conversation live until the destination is ready. A background
  // response isn't in saved history yet, so retain its bounded preview until it finishes.
  if (e.type === 'text_delta') {
    const previous = partialReplies.get(e.session) || '';
    if (previous.length < 64000) partialReplies.set(e.session, previous + e.text.slice(0, 64000 - previous.length));
    if (partialReplies.size > 16) partialReplies.delete(partialReplies.keys().next().value);
  } else if (['model_call', 'retry', 'text', 'result', 'transport_fallback'].includes(e.type)) {
    partialReplies.delete(e.session);
  }
  if (e.type === 'question' || e.type === 'answered' || e.type === 'result') {
    if (activeSessions[e.session]) activeSessions[e.session].question = e.group || null;
    if (selected === e.session) drawQuestions();
  }
  if (!selected || e.session !== selected) return;
  if (['model_call', 'retry', 'text', 'result', 'transport_fallback'].includes(e.type)) {
    waitUntil = 0;
    activity = '';
    live.textContent = '';
    live.hidden = true;
  }
  const phase = {reasoning_delta: 'Thinking…', text_delta: 'Writing…', tool_start: 'Running tool…',
    tool_end: 'Running…', answered: 'Running…'}[e.type];
  if (phase) { waitUntil = 0; activity = phase; }
  if (e.type !== 'reasoning_delta') reasoningBlock = null;
  if (e.type === 'reasoning_delta' && thinkingMode === 'full') {
    if (!reasoningBlock?.isConnected) {
      reasoningBlock = pre('');
      log.append(reasoningBlock);
    }
    appendStream(reasoningBlock, e.text);
  }
  if (e.type === 'user') appendEntry(sentMessage(e));
  if (e.type === 'text_delta') {
    live.hidden = false;
    appendStream(live, e.text);
  }
  if (e.type === 'text') add(e.text, true);
  if (e.type === 'tool_start') {
    const step = document.createElement('details');
    const title = document.createElement('summary');
    title.textContent = e.args?.description || 'Running ' + e.name;
    toolOutput = pre('');
    step.append(title, toolOutput);
    log.append(step);
  }
  if (e.type === 'tool_output' && toolOutput) appendStream(toolOutput, e.text);
  if (e.type === 'tool_end' && toolOutput) {
    toolOutput.textContent = e.result;
    if (!/\[exit 0(?: · \d+\.\d+s)?\]$/.test(e.result)) toolOutput.parentElement.open = true;
    toolOutput = null;
  }
  if (e.type === 'retry') { waitUntil = e.retry_at; add(e.reason + ' · Retrying in ' + Math.ceil(e.wait_s) + 's'); }
  if (e.type === 'snapshot_error') add(e.message);
  if (e.type === 'result' && e.error) add(e.error);
  if (e.type === 'result' && e.model_error) add(e.model_error);
  if (e.type === 'result' && e.status === 'done') auxiliary(e.session).catch(() => {});
}
async function returnQueuedDraft() {
  if (returningDraft || sending || changingSession || switchingProject || pendingFiles || !selected) return;
  const id = selected, place = workspace;
  const draft = draftData();
  const key = JSON.stringify([place, id, draft.text.length, draft.images.length]);
  if (key === returnTried) return;
  returningDraft = true;
  controls();
  try {
    await window.freehandSaveDrafts();
    if (id !== selected || place !== workspace) return;
    const result = await api('/api/queue/return', 'POST', draft, place);
    if (result.claimed && id === selected && place === workspace) {
      task.value = result.draft.text;
      pictures = result.draft.images;
      renderAttachments();
    }
  } catch (error) {
    returnTried = key;
    add(error.message);
  } finally {
    returningDraft = false;
    controls();
  }
}
const questionDrafts = new Map();
let displayedGroup;
function drawQuestions(force = false) {
  const host = $('questions');
  const session = selected, place = workspace;
  const group = activeSessions[session]?.question;
  const key = JSON.stringify([place, session]);
  let draft = questionDrafts.get(key);
  if (group && group.request_id !== draft?.group.request_id) {
    draft = { group, answers: group.questions.map(() => '') };
    questionDrafts.set(key, draft);
  }
  if (!group && !draft?.answers.some(Boolean)) {
    host.hidden = true;
    host.replaceChildren();
    displayedGroup = null;
    questionDrafts.delete(key);
    return;
  }
  const identity = JSON.stringify([key, draft.group.request_id, group?.wait ?? 'ended']);
  if (!force && displayedGroup === identity) return;
  displayedGroup = identity;
  host.hidden = false;
  const label = group?.wait ? tr('Waiting for your answer') : tr('Answer questions');
  host.replaceChildren(group && !group.wait ? tr('Running…') + ' · ' + label : label);
  draft.group.questions.forEach(({ question, options }, i) => {
    const fieldset = document.createElement('fieldset');
    const legend = document.createElement('legend');
    legend.textContent = question;
    const input = document.createElement('input');
    input.placeholder = tr('Your answer');
    input.value = draft.answers[i];
    const choices = options.map(option => {
      const choice = button('', () => { input.value = option; input.oninput(); });
      choice.textContent = option;
      return choice;
    });
    input.oninput = () => {
      draft.answers[i] = input.value;
      choices.forEach((choice, n) => choice.setAttribute('aria-pressed', String(input.value === options[n])));
    };
    input.oninput();
    fieldset.append(legend, ...choices, input);
    host.append(fieldset);
  });
  const send = async skip => {
    if (session !== selected || workspace !== place || draft.sending || questionDrafts.get(key) !== draft) return;
    if (!skip && draft.answers.some(a => !a.trim())) throw Error(tr('Choose or type an answer for every question'));
    draft.sending = true;
    try {
      if (group) {
        await api('/api/answer', 'POST', {session, request_id: group.request_id, answers: draft.answers, skip}, place);
      } else if (!skip) {
        mergeDraft(draft.group.questions.map((q, i) => q.question + '\n' + draft.answers[i]).join('\n\n'), []);
      }
      if (questionDrafts.get(key) === draft) questionDrafts.delete(key);
      if (place === workspace && activeSessions[session]?.question?.request_id === draft.group.request_id) {
        activeSessions[session].question = null;
      }
      drawQuestions();
    } finally { draft.sending = false; }
  };
  host.append(button(group ? 'Send answers' : 'Add answers to draft', () => send(false)),
    button('Skip group', () => send(true)));
}
function sessionOptions(unread) {
  const activity = $('session-activity');
  const running = Object.keys(activeSessions).length;
  const counts = [running && `${running} ${tr('running')}`, unread.size && `${unread.size} ${tr('unread')}`];
  const summary = counts.filter(Boolean).join(' · ');
  activity.hidden = !summary;
  if (activity.textContent !== summary) activity.textContent = summary;
  sessions.title = summary;
  const menu = rows.filter(row => !row.archived || row.id === selected).map(row => {
    const elapsed = activeSessions[row.id]?.elapsed_s;
    const duration = Number.isFinite(elapsed)
      ? ` ${Math.floor(elapsed / 60)}:${String(elapsed % 60).padStart(2, '0')}` : '';
    const state = Object.hasOwn(activeSessions, row.id) ? `${tr('Running')}${duration} · `
      : unread.has(row.id) ? tr('Unread') + ' · ' : '';
    return [row.id, state + (row.pinned ? '★ ' : '') + (row.title || row.id), !!row.unfinished];
  });
  const key = JSON.stringify([selected, menu]);
  if (key === sessionMenuKey) return;
  sessionMenuKey = key;
  const options = [new Option(tr('New session'), '')];
  for (const [id, label, pending] of menu) {
    const option = new Option(label, id);
    if (pending) option.dataset.pending = 'yes';
    options.push(option);
  }
  sessions.replaceChildren(...options);
  sessions.value = selected;
  if (sessions.selectedIndex < 0) sessions.selectedIndex = 0;
}
async function poll() {
  const place = workspace;
  try {
    const next = await api('/api/status?after=' + after, 'GET', undefined, place);
    if (place !== workspace) return;
    document.body.dataset.ready = 'true';
    activeSessions = next.active_sessions || {};
    rows = next.sessions.sort((a, b) => Number(b.pinned) - Number(a.pinned)
      || (b.last_message ?? b.updated) - (a.last_message ?? a.updated));
    const unread = new Set(next.unread_sessions || []);
    sessionOptions(unread);
    drawQuestions();
    for (const e of next.events) onEvent(e);
    const queued = (next.queued || []).filter(row => row.session === selected);
    queueList.replaceChildren(...queued.map(row => button('Remove queued: ' + (row.text.slice(0, 48) || 'Image'), async () => {
      if (draftLocked() || pendingFiles || selected !== row.session || workspace !== place) return;
      returningDraft = true;
      controls();
      try {
        const draft = await api('/api/queue/remove', 'POST', { id: row.id });
        task.value += (task.value ? '\n' : '') + draft.text;
        pictures.push(...draft.images);
        renderAttachments(); editedDraft();
      } finally { returningDraft = false; controls(); }
    })));
    controls();
    if (next.returned?.includes(selected)) await returnQueuedDraft();
    else returnTried = null;
    const row = rows.find(row => row.id === selected);
    if (row && unread.has(row.id) && !busy && !changingSession && document.hasFocus()
        && marked.get(row.id) !== row.calls) {
      marked.set(row.id, row.calls);
      api('/api/activity', 'POST', { session: row.id }, place)
        .then(refreshInbox).catch(() => marked.delete(row.id));
    }
    status.textContent = waitUntil ? 'Retry in ' + Math.max(0, Math.ceil(waitUntil - Date.now() / 1000)) + 's'
      : activeSessions[selected]?.question?.wait ? tr('Waiting for your answer')
      : busy ? tr(activity || 'Running…') : tr('Ready');
    const pendingModel = activeSessions[selected]?.pending_model;
    if (pendingModel) status.textContent += ' · Next turn: ' + pendingModel;
  } catch (e) { status.textContent = e.message; }
  finally { setTimeout(poll, 1000); }
}
async function stream() {
  const place = workspace;
  try {
    const response = await request('/api/events?after=' + after, 'GET', undefined, place);
    if (!response.ok || !response.body) return;
    const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
    let carry = '';
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      if (place !== workspace) { await reader.cancel(); break; }
      carry += value;
      const records = carry.split('\n\n');
      carry = records.pop();
      for (const record of records) {
        const line = record.split('\n').find(part => part.startsWith('data: '));
        if (line) onEvent(JSON.parse(line.slice(6)));
      }
    }
  } catch (_) {
    // The status request also carries events while the connection is being re-established.
  } finally { setTimeout(stream, 1000); }
}
async function submit(pending, queued = false) {
  if (draftLocked() || pendingFiles || snapshotBusy) return;
  // Enter bypasses form button disabling. Steering cannot carry images; explicit queueing can.
  if (!pending && !queued && $('send').disabled) return;
  sending = true;
  completionVersion += 1;
  $('completion').hidden = true;
  $('suggestion').hidden = true;
  controls();
  try {
    const previous = selected;
    clearTimeout(draftTimer);
    if (busy && !pending && activeSessions[selected]?.pending_model) queued = true;
    if (busy && steerable && !pending && !queued) {
      await api('/api/steer', 'POST', { session: selected, text: task.value });
    } else {
      const result = await api('/api/run', 'POST', {
        text: task.value, session: selected || null, retry: pending, queue: queued, images: pending ? [] : pictures,
      });
      selected = result.session;
      if (previous !== selected) refreshModel();
      saveView();
      if (!result.queue_id) activeSessions[selected] = { steerable: result.steerable ?? steerable };
    }
    if (!pending) {
      task.value = '';
      pictures = [];
      renderAttachments();
      await remember(draftData(previous));
    }
    controls();
  } catch (e) { status.textContent = e.message; }
  finally {
    sending = false;
    const events = deferredEvents;
    deferredEvents = [];
    for (const event of events) onEvent(event);
    controls();
  }
}
$('run').onsubmit = e => { e.preventDefault(); submit(false); };
$('retry').onclick = () => submit(true);
$('queue').onclick = () => submit(false, true);
$('stop').onclick = () => api('/api/stop?session=' + pathQuery(selected), 'POST')
  .catch(e => { status.textContent = e.message; });
async function completeInput() {
  const node = $('completion');
  const version = ++completionVersion;
  const end = task.selectionStart;
  const piece = task.value.slice(0, end).match(/(?:^|\s)([@/][^\s]*)$/)?.[1];
  if (!piece) { node.hidden = true; return; }
  const data = await api('/api/completions?q=' + pathQuery(piece));
  if (version !== completionVersion) return;
  node.replaceChildren(...data.results.map(value => button(value, () => {
    const insert = value.startsWith('@') ? '@' + (value.includes(' ') ? '"' + value.slice(1) + '"' : value.slice(1)) : value;
    task.setRangeText(insert + ' ', end - piece.length, end, 'end');
    node.hidden = true;
    completionVersion += 1;
    editedDraft();
    task.focus();
  })));
  node.hidden = !data.results.length;
}
task.oninput = () => { editedDraft(); completeInput().catch(() => {}); };
task.onkeydown = e => {
  if (!e.isComposing && e.key === 'Escape') {
    completionVersion += 1;
    $('completion').hidden = true;
    $('suggestion').hidden = true;
  }
  if (!e.isComposing && (e.key === 'Tab' || e.key === 'ArrowRight') && fillSuggestion()) {
    e.preventDefault();
    return;
  }
  if (!e.isComposing && e.key === 'Tab' && !$('completion').hidden && $('completion').firstElementChild) {
    e.preventDefault();
    $('completion').firstElementChild.click();
    return;
  }
  if (e.isComposing || e.key !== 'Enter' || e.shiftKey) return;
  e.preventDefault();
  submit(false, e.ctrlKey || e.metaKey);
};
function imageSize(n) {
  return n >= 1e6 ? (n / 1e6).toFixed(2) + ' MB' : Math.ceil(n / 1000) + ' KB';
}
function attachmentLabel(file) {
  const size = file.originalSize > file.size ? imageSize(file.originalSize) + ' → ' + imageSize(file.size)
    : file.size ? imageSize(file.size) : '';
  return (file.name || 'Image') + (size ? ' · ' + size : '');
}
async function fitImage(file, limit) {
  if (file.size > 20_000_000) throw Error(file.name + ' exceeds 20 MB');
  if (!/^image\/(jpeg|png|gif|webp)$/.test(file.type)) throw Error('Unsupported image: ' + file.name);
  if (file.size <= limit) return file;
  const url = URL.createObjectURL(file);
  const image = new Image();
  const canvas = document.createElement('canvas');
  try {
    image.src = url;
    await image.decode();
    const { naturalWidth: width, naturalHeight: height } = image;
    if (width * height > 40_000_000) throw Error(file.name + ' exceeds 40 MP');
    const type = file.type === 'image/jpeg' ? 'image/jpeg' : 'image/png';
    let scale = Math.min(1, 4096 / Math.max(width, height));
    for (let i = 0; i < 8; i++) {
      canvas.width = Math.max(1, Math.round(width * scale));
      canvas.height = Math.max(1, Math.round(height * scale));
      const ctx = canvas.getContext('2d');
      ctx.imageSmoothingQuality = 'high';
      ctx.drawImage(image, 0, 0, canvas.width, canvas.height);
      const copy = await new Promise(resolve => canvas.toBlob(resolve, type, 0.9));
      if (!copy) break;
      if (copy.size <= limit) return copy;
      scale *= Math.min(0.9, 0.96 * Math.sqrt(limit / copy.size));
    }
    throw Error('Cannot resize ' + file.name + ' to ' + imageSize(limit));
  } finally {
    canvas.width = canvas.height = 0;
    URL.revokeObjectURL(url);
  }
}

// Serialize drops and pastes so a small file cannot overtake a resize or bypass the attachment count.
let attachmentWork = Promise.resolve();
function addFiles(files) {
  if (draftLocked()) return;
  const revision = draftRevision;
  pendingFiles += 1;
  controls();
  attachmentWork = attachmentWork.then(() => readFiles(files, revision))
    .catch(e => { status.textContent = e.message; })
    .finally(() => {
      pendingFiles -= 1;
      if (revision === draftRevision) { renderAttachments(); editedDraft(); }
      controls();
    });
  return attachmentWork;
}
async function readFiles(files, revision) {
  let budget;
  for (const file of files) {
    if (revision !== draftRevision) return;
    if (file.type.startsWith('image/')) {
      if (pictures.length >= 8) throw Error('Attach at most eight images');
      budget ??= (await api('/api/settings?session=' + pathQuery(selected))).image_max_bytes || 4_000_000;
      const blob = await fitImage(file, budget);
      const data = await new Promise((resolve, reject) => {
        const reader = new FileReader();
        reader.onload = () => resolve(String(reader.result).split(',', 2)[1]);
        reader.onerror = () => reject(reader.error);
        reader.readAsDataURL(blob);
      });
      if (revision !== draftRevision) return;
      pictures.push({ name: file.name, data, size: blob.size, originalSize: file.size });
    } else {
      if (file.size > 4_000_000) throw Error(file.name + ' exceeds 4 MB');
      const value = new TextDecoder('utf-8', { fatal: true }).decode(await file.arrayBuffer());
      if (value.includes('\0') || value.length > 200_000) throw Error('Cannot attach ' + file.name + ' as text');
      if (revision !== draftRevision) return;
      const fence = String.fromCharCode(96).repeat(3);
      task.value += '\n\n' + file.name + '\n' + fence + '\n' + value + '\n' + fence + '\n';
    }
  }
}
$('attachment').onchange = e => { addFiles(Array.from(e.target.files)); e.target.value = ''; };
task.ondragover = e => { if (e.dataTransfer.types.includes('Files')) e.preventDefault(); };
task.ondrop = e => { if (e.dataTransfer.files.length) { e.preventDefault(); addFiles(Array.from(e.dataTransfer.files)); } };
task.onpaste = e => { if (e.clipboardData.files.length) { e.preventDefault(); addFiles(Array.from(e.clipboardData.files)); } };

function display(text) { panel.replaceChildren(pre(text)); }
function sessionAction(action, data = {}) {
  return api('/api/sessions', 'POST', { session: selected, action, ...data });
}
function download(name, contents, type) {
  const url = URL.createObjectURL(new Blob([contents], { type }));
  const link = document.createElement('a');
  link.href = url;
  link.download = name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(url), 10000);
}
async function snapshots(restore) {
  if (!selected || busy || snapshotBusy) return;
  panel.hidden = false;
  snapshotBusy = true;
  controls();
  try {
    if (restore) {
      if (!window.confirm('Undo the last recorded turn’s file changes?')) return;
      await api('/api/snapshots/undo', 'POST', { session: selected });
      display('Undid the last recorded file changes.');
    } else {
      const result = await api('/api/snapshots?session=' + pathQuery(selected));
      panel.replaceChildren();
      if (result.patch) {
        const view = document.createElement('div');
        view.innerHTML = diffHtml(result.patch);
        panel.append(view);
      } else display('No included file changes.');
    }
  } catch (e) { display(e.message); }
  finally { snapshotBusy = false; controls(); }
}
$('diff').onclick = () => snapshots(false);
$('undo').onclick = () => snapshots(true);
async function search(trash) {
  const browser = $('browser');
  const host = trash ? panel : browser;
  if (!trash) { panel.hidden = true; browser.hidden = false; }
  const input = document.createElement('input');
  input.type = 'search';
  input.placeholder = tr(trash ? 'Find deleted sessions' : 'Projects, sessions and conversations');
  input.setAttribute('aria-label', input.placeholder);
  const results = document.createElement('section');
  host.replaceChildren(button('Close', () => { host.hidden = true; }), input, results);
  const catalog = trash ? null : await projects();
  let changes = 0;
  const update = async (offset = 0) => {
    const revision = ++changes;
    const query = input.value.trim();
    const data = await api(`/api/search?trash=${trash}&browse=true&offset=${offset}&q=` + pathQuery(query));
    if (revision !== changes || !input.isConnected) return;
    const groups = new Map();
    results.replaceChildren();
    function group(path, name) {
      if (groups.has(path)) return groups.get(path);
      const list = document.createElement('ul');
      if (trash) results.append(list);
      else {
        const details = document.createElement('details');
        const heading = document.createElement('summary');
        heading.textContent = name;
        details.open = Boolean(query) || path === workspace;
        details.append(heading, button('Open project', () => openWorkspace(path)), list);
        results.append(details);
      }
      groups.set(path, list);
      return list;
    }
    for (const row of data.hits) {
      const item = document.createElement('li');
      const label = (row.pinned ? '★ ' : '') + (row.title || row.id) + (row.archived ? ' (archived)' : '');
      item.append(literalButton(label, async () => {
        if (trash) await sessionAction('restore', { session: row.id });
        else if (row.workspace !== workspace) await openWorkspace(row.workspace);
        if (workspace === row.workspace) await switchSession(row.id);
      }));
      if (trash) item.append(button('Permanently delete…', async () => {
        const title = window.prompt('Type the session ID to permanently delete: ' + row.id);
        if (title === null) return;
        await sessionAction('purge', { session: row.id, title });
        await update();
      }));
      if (row.snippet) item.append(' ' + row.snippet);
      group(row.workspace, row.project).append(item);
    }
    if (catalog && !offset) for (const project of catalog.projects) {
      const name = project.name || project.path;
      if (name.toLowerCase().includes(query.toLowerCase())) {
        group(project.path === catalog.cwd ? '' : project.path, name);
      }
    }
    if (!groups.size) results.append(tr('No matches'));
    if (offset) results.append(button('Previous', () => update(Math.max(0, offset - 40))));
    if (data.more) results.append(button('Next', () => update(offset + data.hits.length)));
  };
  let timer;
  input.oninput = () => {
    changes++;
    clearTimeout(timer);
    timer = setTimeout(() => {
      if (input.isConnected) update().catch(e => { status.textContent = e.message; });
    }, 150);
  };
  input.focus();
  await update();
}
async function manage() {
  if (!selected) { display('Choose a saved session first.'); return; }
  const row = rows.find(value => value.id === selected);
  const title = document.createElement('input');
  title.value = row?.title || '';
  title.placeholder = tr('Session title');
  panel.replaceChildren(title,
    button('Rename', async () => { await sessionAction('rename', { title: title.value }); }),
    button(row?.pinned ? 'Unpin' : 'Pin', async () => { await sessionAction('pin', { on: !row?.pinned }); }),
    button(row?.archived ? 'Unarchive' : 'Archive', async () => { await sessionAction('archive', { on: !row?.archived }); }),
    button('Fork', async () => { const fork = await sessionAction('fork'); await switchSession(fork.id); }),
    button('Move to Trash', async () => {
      if (busy || !window.confirm('Move this session to Trash?')) return;
      await remember({ session: selected, text: '', images: [] });
      await sessionAction('delete');
      await switchSession('', false);
    }),
    ...['md', 'html'].map(format => button('Export ' + format.toUpperCase(), async () => {
      const file = await sessionAction('export', { format });
      download('freehand-' + selected + '.' + format, file.contents, 'text/plain;charset=utf-8');
    })),
    button('Context', async () => display(JSON.stringify(await sessionAction('context'), null, 2))),
    button('Rewind', rewindPanel));
}

async function rewindPanel() {
  if (!selected || busy) throw Error('Choose an idle session');
  const session = selected, place = workspace;
  const current = () => session === selected && place === workspace && !busy;
  const action = (action, data = {}) => api('/api/sessions', 'POST', { session, action, ...data }, place);
  const info = await action('snapshots');
  if (!current()) return;
  const turn = document.createElement('select');
  turn.setAttribute('aria-label', 'Conversation turn');
  turn.replaceChildren(...info.turns.map(row =>
    new Option((row.archived ? 'Archived · ' : '') + (row.text || 'Image'), row.turn)));
  const snapshot = document.createElement('select');
  snapshot.setAttribute('aria-label', 'File snapshot');
  snapshot.replaceChildren(new Option(tr('Select a file snapshot'), ''), ...info.snapshots.map(row =>
    new Option(new Date(row.time * 1000).toLocaleString() + ' · ' + row.label, row.id)));
  const files = document.createElement('div');
  const chosen = new Set();
  async function loadFiles() {
    chosen.clear();
    files.replaceChildren();
    const id = snapshot.value;
    if (!id) return;
    const { files: preview } = await action('snapshot-paths', { title: id });
    if (id !== snapshot.value || !current()) return;
    for (const { path, conflict, keeps_edits, blocked } of preview) {
      const row = document.createElement('label');
      const check = document.createElement('input');
      check.type = 'checkbox';
      check.disabled = blocked;
      check.checked = !blocked;
      if (!blocked) chosen.add(path);
      check.dataset.conflict = conflict;
      check.value = path;
      check.onchange = () => { if (check.checked) chosen.add(path); else chosen.delete(path); };
      row.append(check, path + (blocked ? ' · Cannot restore this path' : conflict ? ' · Overwrites your changes'
        : keeps_edits ? ' · Keeps your changes' : ''));
      files.append(row, document.createElement('br'));
    }
  }
  snapshot.onchange = () => loadFiles().catch(error => { status.textContent = error.message; });
  turn.onchange = () => {
    const number = Number(turn.value);
    snapshot.value = info.snapshots.find(row => Number.isInteger(row.turn) && row.turn >= number)?.id || '';
    chosen.clear();
    files.replaceChildren();
    if (snapshot.value) files.append(button('Check affected files', loadFiles));
  };
  async function refresh() {
    if (!current()) return;
    await switchSession(session, false);
    await rewindPanel();
  }
  async function restore(what) {
    if (!current()) return;
    if (what !== 'code' && turn.value === '') throw Error('Choose a conversation turn');
    if (what !== 'conversation' && (!snapshot.value || !chosen.size)) throw Error('Choose at least one file');
    const forcePaths = what === 'conversation' ? []
      : [...files.querySelectorAll('[data-conflict="true"]:checked')].map(check => check.value);
    const warning = forcePaths.length ? 'Restore anyway? Your overlapping edits will be replaced, with a recovery copy.'
      : 'Rewind the selected changes?';
    if (!window.confirm(warning)) return;
    await window.freehandSaveDrafts();
    if (!current()) return;
    const rewound = await action('rewind', { what, turn: Number(turn.value), title: snapshot.value || null,
      paths: [...chosen], force_paths: forcePaths });
    await refresh();
    if (current() && (rewound.text || rewound.images?.length)) {
      mergeDraft(rewound.text, rewound.images);
      await window.freehandSaveDrafts();
      task.focus();
    }
  }
  panel.replaceChildren(turn, snapshot, files, button('Preview selected snapshot', async () => {
    if (!snapshot.value) throw Error('Choose a file snapshot');
    const result = await action('diff', { title: snapshot.value });
    const detail = document.createElement('div');
    detail.innerHTML = diffHtml(result.patch);
    files.append(detail);
  }), ...[['Conversation only', 'conversation'], ['Files only', 'code'], ['Conversation and files', 'both']]
    .map(([label, what]) => button(label, () => restore(what))), button('Fork after this turn', async () => {
    if (!current() || turn.value === '') return;
    const fork = await action('fork', { turn: Number(turn.value) });
    if (current()) await switchSession(fork.id);
  }));
  if (info.recover_conversation) panel.append(button('Put conversation back', async () => {
    await window.freehandSaveDrafts();
    if (!current()) return;
    await action('put-back', { what: 'conversation' }); await refresh();
  }));
  if (info.recover_files) panel.append(button('Put files back', async () => {
    if (!current()) return;
    await action('put-back', { what: 'code' }); await refresh();
  }));
  if (turn.options.length) turn.onchange();
}
function theme(value) {
  document.documentElement.dataset.theme = value === 'system'
    ? (matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light') : value;
}
async function projects() {
  const data = await api('/api/projects', 'GET', undefined, '');
  const picker = $('projects');
  picker.replaceChildren(...data.projects.map(row => new Option(
    (row.standalone ? 'No project · ' + row.path.split(/[\\/]/).pop().slice(0, 6) : row.name || row.path)
      + (row.busy ? ' · Running' : ''), row.path === data.cwd ? '' : row.path
  )));
  picker.value = workspace;
  return data;
}
async function openWorkspace(path, save = true) {
  if (draftLocked() || pendingFiles || path === workspace) return;
  switchingProject = true;
  controls();
  try {
    await switchSession('', save, path);
    const available = await projects();
    const current = available.projects.find(row => row.path === (workspace || available.cwd));
    if (current) window.freehandDesktop?.rememberFolder(current.standalone ? null : current.path);
  } finally {
    $('projects').value = workspace;
    switchingProject = false;
    controls();
  }
}
function editProject(action, path) {
  return api('/api/projects', 'POST', { action, path }, '');
}
$('projects').onchange = e => openWorkspace(e.target.value).catch(error => { status.textContent = error.message; });
$('open-project').onclick = async () => {
  try {
    const path = window.freehandDesktop?.pickFolder
      ? await window.freehandDesktop.pickFolder() : window.prompt(tr('Project folder'));
    if (path) await openWorkspace((await editProject('open', path)).path);
  } catch (e) { status.textContent = e.message; }
};
$('rename-project').onclick = async () => {
  try {
    const available = await projects();
    const path = workspace || available.cwd;
    const project = available.projects.find(row => row.path === path);
    if (!project || project.standalone) throw Error(tr('Choose an open project'));
    const name = window.prompt(tr('Project display name (folder will not move)'), project.name);
    if (name === null) return;
    await api('/api/projects', 'POST', { action: 'rename', path, name }, '');
    await projects();
  } catch (e) { status.textContent = e.message; }
};
$('no-project').onclick = () => editProject('standalone').then(result => openWorkspace(result.path))
  .catch(e => { status.textContent = e.message; });
async function workspacePanel() {
  const { workspaces } = await api('/api/workspaces', 'GET', undefined, '');
  const list = document.createElement('ul');
  for (const item of workspaces) {
    const row = document.createElement('li');
    const size = `${item.files} files · ${item.bytes.toLocaleString()} bytes`;
    row.append(pre(`${item.path}\n${size}${item.truncated ? ' (partial)' : ''}`));
    if (item.owners.length) row.append(pre(item.owners.map(owner =>
      (owner.trash ? 'Trash · ' : '') + (owner.title || owner.id) + ' · ' + owner.id).join('\n')));
    const change = async (action, destination) => {
      const operation = action === 'move' ? 'moving files' : 'workspace removal';
      const confirm = window.prompt(`Type ${item.id} to confirm ${operation}`);
      if (confirm === null) return;
      const done = await api('/api/workspaces', 'POST', { action, id: item.id, confirm, destination }, '');
      if (action === 'move') await openWorkspace(done.path);
      else if (workspace === item.path) await openWorkspace('', false);
      await projects();
      await workbench('workspaces');
    };
    if (!item.owners.length) row.append(button('Remove orphan workspace…', () => change('remove')));
    if (item.owners.length <= 1 && !item.owners.some(owner => owner.trash)) {
      row.append(button('Move files to new project…', () => {
        const dest = window.prompt('Absolute path for the new project (must not exist)');
        if (dest?.trim()) return change('move', dest.trim());
      }));
    }
    list.append(row);
  }
  panel.replaceChildren(pre('Standalone workspaces'), list);
}

async function scriptPanel() {
  const place = workspace;
  const endpoint = '/api/workbench/scripts';
  const { items } = await api(endpoint);
  if (place !== workspace) return;
  const list = document.createElement('div');
  const actions = document.createElement('div');
  const edits = [];
  const add = (item = {}) => {
    const row = document.createElement('div');
    const name = field('Name', item.name || '');
    const command = field('Command', item.command || '');
    const edit = { name: name.input, command: command.input, setup: Boolean(item.setup), row };
    edits.push(edit);
    row.append(name.wrap, command.wrap, button('Remove script', () => row.remove()));
    list.append(row);
  };
  items.forEach(add);
  actions.append(...items.map((item, script) => button('Run ' + item.name, async () => {
    if (place !== workspace) return;
    const terminal = await api('/api/workbench/terminals', 'POST',
      { action: 'start', script, text: item.command }, place);
    if (place === workspace) await terminalPanel(terminal.id);
  })), button('Add script', () => add()), button('Save scripts', async () => {
    if (place !== workspace) return;
    const items = edits.filter(row => row.row.isConnected).map(row => ({
      name: row.name.value, command: row.command.value, setup: row.setup,
    }));
    await api(endpoint, 'POST', { items }, place);
    await scriptPanel();
  }));
  panel.replaceChildren(pre('Project scripts only run when you choose Run.'), list, actions);
}

async function compactionPanel() {
  const place = workspace, id = selected;
  const global = await api('/api/settings');
  const saved = id ? await sessionAction('compaction') : {};
  if (place !== workspace || id !== selected) return;
  const target = document.createElement('select');
  target.setAttribute('aria-label', 'Context settings target');
  target.append(new Option('Default for new sessions', 'global'));
  if (id) { target.append(new Option('This session', 'session')); target.value = 'session'; }
  const form = document.createElement('section');
  const fields = [['Start at (tokens)', 'threshold_tokens'], ['Headroom (tokens)', 'reserve_tokens'],
    ['Keep recent (tokens)', 'keep_recent_tokens']];
  const draw = () => {
    const data = (target.value === 'session' ? saved.compaction : global.compaction) || {};
    const enabled = field('Fixed-threshold compaction', '', 'checkbox');
    enabled.input.checked = data.enabled === true;
    const sizes = fields.map(([label, key]) => {
      const item = field(label, data[key] ?? '', 'number');
      item.input.min = 1; return item;
    });
    const overrides = document.createElement('textarea');
    overrides.setAttribute('aria-label', 'Per-model compaction overrides');
    overrides.value = JSON.stringify(data.model_overrides || {}, null, 2);
    form.replaceChildren(enabled.wrap, ...sizes.map(item => item.wrap), pre('Model overrides (JSON)'), overrides,
      button('Save context settings', async () => {
        if (place !== workspace || id !== selected) return;
        const compaction = { enabled: enabled.input.checked, model_overrides: JSON.parse(overrides.value) };
        fields.forEach(([, key], i) => {
          compaction[key] = sizes[i].input.value ? Number(sizes[i].input.value) : null;
        });
        if (target.value === 'session') {
          await sessionAction('compaction', { compaction });
          saved.compaction = compaction;
        } else {
          await api('/api/settings', 'POST', { key: 'compaction', value: compaction });
          global.compaction = compaction;
        }
        status.textContent = 'Context settings saved';
      }));
  };
  target.onchange = draw;
  panel.replaceChildren(target, form);
  draw();
}

const shortcutDefaults = { new: 'Mod+N', switcher: 'Mod+K', settings: 'Mod+,', files: 'Alt+1',
  git: 'Alt+2', terminal: 'Alt+3', tasks: 'Alt+4', health: 'Alt+5' };
let webShortcuts = { ...shortcutDefaults };
let modelPreferences = {};
function shortcutsPanel() {
  const entries = Object.keys(shortcutDefaults).map(key => [key, field(key, webShortcuts[key])]);
  panel.replaceChildren(pre('Use Mod for Ctrl on Windows/Linux or Command on macOS. Example: Mod+Shift+K.'),
    ...entries.map(([, item]) => item.wrap), button('Restore defaults', () => {
      for (const [key, item] of entries) item.input.value = shortcutDefaults[key];
    }), button('Save shortcuts', async () => {
      const keys = Object.fromEntries(entries.map(([key, item]) => [key, item.input.value.trim()]));
      await api('/api/settings', 'POST', { key: 'rust_web_shortcuts', value: keys });
      await window.freehandDesktop?.setShortcuts(keys);
      webShortcuts = keys;
      status.textContent = 'Shortcuts saved';
    }));
}

async function saveModelPreference(connection, model, favorite) {
  const state = modelPreferences[connection] || { recent: [], favorites: [] };
  if (favorite) state.favorites = state.favorites.includes(model) ? state.favorites.filter(id => id !== model)
    : [model, ...state.favorites].slice(0, 50);
  else state.recent = [model, ...state.recent.filter(id => id !== model)].slice(0, 20);
  const value = { ...modelPreferences, [connection]: state };
  await api('/api/settings', 'POST', { key: 'rust_model_preferences', value });
  modelPreferences[connection] = state;
}

let modelRequest = 0;
async function refreshModel() {
  const version = ++modelRequest, id = selected, place = workspace;
  const picker = $('model-picker');
  picker.textContent = 'Choose model';
  try {
    const data = await api('/api/settings?session=' + pathQuery(id));
    if (version !== modelRequest || id !== selected || place !== workspace) return;
    const source = data.connection_name || (id ? 'Session connection' : 'Default connection');
    if (data.model) picker.textContent = data.model + ' · ' + source;
  } catch (_) { /* The picker can retry if the session is temporarily unavailable. */ }
}
$('model-picker').onclick = () => workbench('models');

function modelMatches(query, model, source) {
  const text = (model + ' ' + source).toLowerCase();
  return query.toLowerCase().trim().split(/\s+/).every(word => text.includes(word));
}

async function setSessionModel(data) {
  const id = selected, place = workspace;
  const result = await sessionAction('model', data);
  if (id !== selected || place !== workspace) return;
  if (result.pending) {
    activeSessions[id] = { ...activeSessions[id], pending_model: result.model };
    controls();
  }
  refreshModel();
  status.textContent = (result.pending ? 'Next turn: ' : 'Using ') + result.model;
}
async function modelPanel() {
  const place = workspace, id = selected;
  const [{ connections }, settings] = await Promise.all([api('/api/connections'),
    api('/api/settings?session=' + pathQuery(id))]);
  if (id !== selected || place !== workspace) return;
  const profiles = document.createElement('select');
  profiles.setAttribute('aria-label', 'Model connection');
  const source = settings.connection_name || (id ? 'Session connection' : 'Default connection');
  profiles.append(new Option(source + ' · In use', ''),
    ...connections.map(row => new Option(row.name, row.id)));
  profiles.value = '';
  const filter = field('Find a model or connection, or enter a model ID');
  const list = document.createElement('section');
  let extra = [];
  const choose = async (model, connection = profiles.value) => {
    if (!model.trim() || place !== workspace || id !== selected) return;
    if (id) await setSessionModel({ model, connection: connection || undefined });
    else {
      if (connection) await api('/api/connections', 'POST', { operation: 'activate', id: connection });
      await api('/api/settings', 'POST', { key: 'model', value: model });
    }
    if (place !== workspace || id !== selected) return;
    if (!id) refreshModel();
    await saveModelPreference(connection || settings.connection_id || '', model, false);
    if (!id) status.textContent = 'Using ' + model;
    if (place === workspace && id === selected && panel.contains(profiles)) await modelPanel();
  };
  const draw = () => {
    const connection = profiles.value;
    const query = filter.input.value.trim();
    list.replaceChildren();
    const show = (profile, target, name, models) => {
      const key = target || settings.connection_id || '';
      const preferences = modelPreferences[key] || { favorites: [], recent: [] };
      const seen = new Set();
      const all = [...(profile?.models || []), ...models];
      for (const [title, group] of [['Favorites', preferences.favorites], ['Recent', preferences.recent],
        ['All models', all]]) {
        const filtered = [...new Set(group)].filter(model => model && !seen.has(model)
          && modelMatches(query, model, name)).slice(0, 100);
        if (!filtered.length) continue;
        const heading = document.createElement('h3');
        heading.textContent = tr(title) + ' · ' + name;
        list.append(heading);
        for (const model of filtered) {
          seen.add(model);
          const row = document.createElement('div');
          row.append(button(model + ' · ' + name, () => choose(model, target)),
            button(preferences.favorites.includes(model) ? 'Remove favorite' : 'Star', async () => {
              await saveModelPreference(key, model, true); draw();
            }));
          list.append(row);
        }
      }
    };
    const profile = connections.find(row => row.id === (connection || settings.connection_id));
    show(profile, connection, connection ? profile.name : source,
      [connection ? profile.config?.model : settings.model, ...extra]);
    // Search saved lists without contacting other services. Only an explicit row selection switches accounts.
    if (!connection && query) {
      for (const row of connections) {
        if (row !== profile) show(row, row.id, row.name, [row.config?.model]);
      }
    }
  };
  profiles.onchange = () => { extra = []; draw(); };
  filter.input.oninput = draw;
  panel.replaceChildren(profiles, filter.wrap, button('Use typed model', () => choose(filter.input.value.trim())),
    button('Load available models', async () => {
      const connection = profiles.value;
      const query = connection ? 'connection=' + pathQuery(connection) : 'session=' + pathQuery(id);
      const result = await api('/api/models?' + query);
      if (profiles.value !== connection || id !== selected || place !== workspace) return;
      extra = result.models.map(row => row.slug); draw();
    }), list);
  draw();
}

async function settings() {
  const id = selected, place = workspace;
  const data = await api('/api/settings?session=' + pathQuery(id));
  if (id !== selected || place !== workspace) return;
  panel.replaceChildren();
  const set = (key, value) => {
    if (id !== selected || place !== workspace) return Promise.resolve();
    if (id && key === 'reasoning_effort') return setSessionModel({ effort: value });
    return api('/api/settings', 'POST', { key, value });
  };
  const choose = (label, key, options, current) => {
    const wrapper = document.createElement('label');
    const select = document.createElement('select');
    select.replaceChildren(...options.map(value => new Option(tr(value), value)));
    select.value = current;
    select.onchange = () => set(key, select.value).catch(e => { status.textContent = e.message; });
    wrapper.append(tr(label) + ' ', select, ' ');
    panel.append(wrapper);
    return select;
  };
  const language = choose('Language', 'web_language', ['auto', 'en', 'ko'], data.web_language || 'auto');
  [tr('Auto'), 'English', '한국어'].forEach((name, i) => { language.options[i].text = name; });
  language.onchange = async () => {
    try {
      await set('web_language', language.value);
      localize(language.value);
      drawQuestions(true);
      await settings();
    } catch (e) { status.textContent = e.message; }
  };
  const appearances = choose('Theme', 'web_theme', ['system', 'light', 'dark'], data.web_theme || 'system');
  appearances.addEventListener('change', () => theme(appearances.value));
  const thinking = choose('Reasoning summaries', 'show_thinking', ['titles', 'full', 'off'],
    data.show_thinking || 'titles');
  thinking.addEventListener('change', () => { thinkingMode = thinking.value; });
  const notify = choose('Notifications', 'notify', ['bell', 'system', 'off'], data.notify || 'bell');
  notify.onchange = async () => {
    try {
      if (notify.value === 'system' && !window.freehandDesktop?.notify) {
        if (!window.Notification || await Notification.requestPermission() !== 'granted') {
          throw Error('Allow notifications in the browser first');
        }
      }
      await set('notify', notify.value);
      notifyMode = notify.value;
    } catch (error) { notify.value = notifyMode; status.textContent = error.message; }
  };
  const effort = choose('Effort', 'reasoning_effort', data.efforts, data.reasoning_effort);
  effort.disabled = data.efforts.length === 0;
  for (const [label, key, fallback] of [
    ['Proactive questions', 'request_user_input', true],
    ['Progress updates', 'progress_updates', true], ['Auto resume after plan limit', 'auto_resume_usage_limit', true],
    ['File snapshots', 'snapshots', true], ['Next question (one additional model request)', 'next_question', false],
    ['Automatic session titles (one additional model request)', 'session_titles', false],
  ]) {
    const wrapper = document.createElement('label');
    const input = document.createElement('input');
    input.type = 'checkbox';
    input.checked = key === 'session_titles' ? data[key] === 'auto' : data[key] ?? fallback;
    input.onchange = () => set(key, key === 'session_titles' ? (input.checked ? 'auto' : 'off') : input.checked)
      .then(() => {
        if (key === 'session_titles') titleEnabled = input.checked;
        if (key === 'next_question') suggestionEnabled = input.checked;
      }).catch(e => { status.textContent = e.message; });
    wrapper.append(input, tr(label) + ' ');
    panel.append(wrapper);
  }
  const model = document.createElement('input');
  model.value = data.model || '';
  model.placeholder = tr('Model ID');
  model.setAttribute('list', 'available-models');
  const matches = document.createElement('datalist');
  matches.id = 'available-models';
  panel.append(model, matches, button('List models', async () => {
    const data = await api('/api/models?session=' + pathQuery(selected));
    matches.replaceChildren(...data.models.map(row => new Option(row.display_name || row.slug, row.slug)));
  }), button('Set model', async () => {
    if (selected) await setSessionModel({ model: model.value });
    else { await set('model', model.value); refreshModel(); }
    await settings();
  }));
  panel.append(button('Connections', connectionsPanel), button('Model favorites and recent', modelPanel),
    button('Context settings', compactionPanel), button('Keyboard shortcuts', shortcutsPanel),
    button('Workspaces and storage', workspacePanel), button('Project scripts', scriptPanel));
  panel.append(button(data.trusted ? 'Stop trusting project instructions' : 'Trust project instructions', async () => {
    await api('/api/trust', 'POST', { trusted: !data.trusted }); await settings();
  }));
  const budget = field('Maximum session cost (USD)', data.max_cost_usd ?? '', 'number');
  budget.input.min = '0';
  budget.input.step = '0.01';
  panel.append(budget.wrap, button('Save budget', () => set('max_cost_usd',
    budget.input.value === '' ? null : Number(budget.input.value))));
}
function field(label, value = '', type = 'text') {
  const wrap = document.createElement('label');
  const input = document.createElement('input');
  input.type = type;
  input.value = value;
  wrap.append(tr(label) + ' ', input);
  return { wrap, input };
}
function signIn(service) {
  if (pendingSignIns.has(service)) return pendingSignIns.get(service);
  const allow_plaintext = service === 'copilot'
    && window.confirm('Allow the official SDK to store the Copilot sign-in?');
  if (service === 'copilot' && !allow_plaintext) return;
  const request = api('/api/auth', 'POST', { action: 'login', service, allow_plaintext })
    .then(() => refreshModel()).finally(() => pendingSignIns.delete(service));
  pendingSignIns.set(service, request);
  return request;
}
async function connectionsPanel(pick) {
  const data = await api('/api/connections');
  const picker = document.createElement('select');
  picker.replaceChildren(...data.connections.map(row => new Option(
    row.name + (row.id === data.active ? ' · Default' : ''), row.id
  )), new Option(tr('New connection'), ''));
  picker.value = pick ?? data.active;
  picker.onchange = () => connectionsPanel(picker.value).catch(e => { status.textContent = e.message; });
  const stored = data.connections.find(row => row.id === picker.value);
  const current = stored?.config || {};
  const name = field('Name', stored?.name);
  const endpoint = field('API base', current.api_base || '');
  const model = field('Model', current.model || '');
  const key = field('API key', '', 'password');
  key.input.autocomplete = 'off';
  const protocol = document.createElement('select');
  protocol.replaceChildren(...['openai-responses', 'openai-chat', 'anthropic', 'copilot'].map(value => new Option(value, value)));
  protocol.value = current.provider || 'openai-responses';
  const auth = document.createElement('select');
  auth.replaceChildren(...['auto', 'api_key', 'chatgpt', 'google', 'none'].map(value => new Option(value, value)));
  auth.value = current.auth || 'auto';
  const models = document.createElement('textarea');
  models.placeholder = 'Saved model IDs, one per line';
  models.value = (stored?.models || []).join('\n');
  const change = (operation, fields = {}) => api('/api/connections', 'POST', { operation, id: picker.value || null, ...fields });
  const advanced = document.createElement('details');
  const summary = document.createElement('summary');
  summary.textContent = 'Advanced connection and model options (JSON)';
  const options = document.createElement('textarea');
  options.setAttribute('aria-label', 'Advanced connection and model options');
  const { provider, auth: mode, api_base, model: slug, ...extra } = current;
  options.value = JSON.stringify(extra, null, 2);
  options.rows = 8;
  advanced.append(summary, options, pre('model_options: model ID → context_window, max_output_tokens, '
    + 'image_max_bytes (1024–4000000), reasoning_effort, request_extra, service_tier'));
  const save = async () => {
    const advancedConfig = JSON.parse(options.value.trim() || '{}');
    if (!advancedConfig || typeof advancedConfig !== 'object' || Array.isArray(advancedConfig)) {
      throw Error('Enter a JSON object');
    }
    const config = { ...advancedConfig, provider: protocol.value, auth: auth.value,
      api_base: endpoint.input.value.trim() || null,
      model: model.input.value.trim() || null };
    const reply = await change('save', { name: name.input.value, config, key: key.input.value || null });
    key.input.value = '';
    refreshModel();
    await connectionsPanel(reply.id);
  };
  panel.replaceChildren(picker, name.wrap, protocol, auth, endpoint.wrap, model.wrap, key.wrap, advanced,
    button('Save', save));
  if (stored) panel.append(models,
    button('Save model list', () => change('models', { models: models.value.split(/\r?\n/) })),
    button('Load model list', async () => {
      const reply = await api('/api/models?live=true&connection=' + pathQuery(picker.value));
      models.value = reply.models.map(row => row.slug).join('\n');
    }),
    button('Make default', async () => {
      await change('activate'); refreshModel(); await connectionsPanel(picker.value);
    }),
    ...(selected ? [button('Use in this session', async () => {
      await setSessionModel({ connection: picker.value });
    })] : []),
    button('Delete connection', async () => {
      if (window.confirm('Delete this saved connection?')) { await change('delete', { confirm: true }); await connectionsPanel(); }
    }));
  for (const [label, service] of [['ChatGPT', 'chatgpt'], ['GitHub Copilot', 'copilot']]) {
    panel.append(button('Sign in to ' + label, () => signIn(service)),
      button('Sign out of ' + label, async () => {
        if (pendingSignIns.has(service)) throw Error('Sign-in is still in progress');
        await api('/api/auth', 'POST', { action: 'logout', service });
        await refreshModel();
      }));
  }
}
async function toolsPanel() {
  const reply = await api('/api/tools');
  const servers = document.createElement('ul');
  const skills = document.createElement('ul');
  const action = (action, name, fields = {}) => api('/api/tools', 'POST', { action, name, ...fields });
  for (const row of reply.servers) {
    const item = document.createElement('li');
    item.append(literalButton(row.name, async () => {
      const result = await api('/api/tools?server=' + pathQuery(row.name));
      item.append(pre(result.tools.map(tool => tool.name + ' · ' + (tool.description || '')).join('\n')));
    }), button('Remove', async () => {
      if (window.confirm('Remove ' + row.name + '?')) {
        await action('mcp-remove', row.name, { confirm: true }); await toolsPanel();
      }
    }));
    servers.append(item);
  }
  const name = field('MCP server name');
  const url = field('HTTP URL');
  const command = field('Stdio executable');
  const args = field('Stdio arguments as JSON');
  const add = button('Save MCP server', async () => {
    const spec = url.input.value ? { url: url.input.value } : {
      command: command.input.value, args: args.input.value ? JSON.parse(args.input.value) : [],
    };
    await action('mcp-save', name.input.value, { spec }); await toolsPanel();
  });
  const skillName = field('User skill name');
  const contents = document.createElement('textarea');
  contents.placeholder = 'SKILL.md';
  for (const skill of reply.skills) {
    const item = document.createElement('li');
    item.textContent = skill.name + ' · ' + skill.description;
    if (skill.personal) item.append(button('Edit', async () => {
      const data = await action('skill-read', skill.name);
      skillName.input.value = skill.name;
      contents.value = data.text;
      contents.focus();
    }));
    skills.append(item);
  }
  const importSkill = document.createElement('input');
  importSkill.type = 'file';
  importSkill.accept = '.md';
  importSkill.onchange = async () => {
    const file = importSkill.files[0];
    if (file && file.size <= 256000) contents.value = await file.text();
  };
  panel.replaceChildren(servers, name.wrap, url.wrap, command.wrap, args.wrap, add, skills, skillName.wrap, contents, importSkill,
    button('Save skill', async () => {
      const replace = reply.skills.some(row => row.personal && row.name === skillName.input.value);
      if (replace && !window.confirm('Replace this skill?')) return;
      await action('skill-save', skillName.input.value, { text: contents.value, confirm: replace }); await toolsPanel();
    }),
    button('Remove skill', async () => {
      if (!window.confirm('Remove this skill?')) return;
      await action('skill-remove', skillName.input.value, { confirm: true }); await toolsPanel();
    }));
}
function reviewFeedback(path, source, place) {
  const action = button('Add feedback to draft', () => {
    const selection = window.getSelection();
    const quote = source?.contains(selection?.anchorNode) && source.contains(selection?.focusNode)
      ? selection.toString().slice(0, 4000) : '';
    const note = window.prompt('Review feedback (adds to your draft without sending)');
    if (!note?.trim() || place !== workspace || draftLocked()) return;
    const quoted = quote ? quote.split('\n').map(line => '> ' + line).join('\n') + '\n' : '';
    const reference = 'Review: ' + path + '\n' + quoted;
    task.setRangeText((task.value ? '\n\n' : '') + reference + note, task.value.length, task.value.length, 'end');
    editedDraft();
    task.focus();
  });
  action.onmousedown = event => event.preventDefault();
  return action;
}

async function gitReview(view, place) {
  const call = (action, fields) => api('/api/workbench/git', 'POST', { action, ...fields }, place);
  const previous = view.firstChild;
  const { files, truncated } = await call('changes');
  if (place !== workspace || !view.isConnected || view.firstChild !== previous) return;
  const list = document.createElement('ul');
  const detail = document.createElement('section');
  const actions = document.createElement('div');
  actions.className = 'buttons';
  let revision = 0, saving = false;
  const chosen = new Set();
  const batch = (label, action) => button(label, async () => {
    if (saving || place !== workspace || !view.isConnected) return;
    const paths = [...new Set([...chosen].flatMap(file => action === 'unstage' && file.from && file.index === 'R'
      ? [file.path, file.from] : [file.path]))];
    if (!paths.length) throw Error('Choose changed files first');
    if (action === 'discard' && !window.confirm('Discard unstaged changes?\n\n' + paths.join('\n'))) return;
    saving = true;
    try {
      await call(action, { paths, confirm: action === 'discard' });
      if (view.isConnected && place === workspace) await gitReview(view, place);
    } finally { saving = false; }
  });
  for (const file of files) {
    const row = document.createElement('li');
    const check = document.createElement('input');
    check.type = 'checkbox';
    check.setAttribute('aria-label', 'Select ' + file.path);
    check.onchange = () => { if (check.checked) chosen.add(file); else chosen.delete(file); };
    const untracked = file.index === '?';
    const show = async staged => {
      const current = ++revision;
      const fields = staged && file.from ? { paths: [file.path, file.from] } : { path: file.path };
      const result = await call('diff', { ...fields, staged, untracked });
      if (current !== revision || place !== workspace || !detail.isConnected) return;
      const patch = document.createElement('div');
      if (result.status) patch.innerHTML = diffHtml(result.status);
      else patch.textContent = 'No textual difference.';
      const title = document.createElement('h3');
      title.textContent = (staged ? 'Staged · ' : 'Working tree · ') + file.path;
      detail.replaceChildren(title, button('Preview file', () => workbench('file', file.path)),
        reviewFeedback(file.path, patch, place), patch);
      if (result.truncated) detail.append(pre('Diff truncated.'));
    };
    const code = (file.index + file.worktree).trim();
    const name = file.from ? file.from + ' → ' + file.path : file.path;
    row.append(check, button(code + ' · ' + name, () => show(file.worktree === ' ' && file.index !== ' ')));
    if (!untracked && file.index !== ' ' && file.worktree !== ' ') row.append(button('Staged diff', () => show(true)));
    list.append(row);
  }
  if (!files.length) list.append(pre('Working tree clean.'));
  else actions.append(batch('Stage selected', 'stage'), batch('Unstage selected', 'unstage'),
    batch('Discard unstaged…', 'discard'));
  view.replaceChildren(list, actions, detail);
  if (truncated) view.append(pre('Changed file list truncated.'));
}

async function gitPanel() {
  const place = workspace;
  const endpoint = '/api/workbench/git';
  const output = document.createElement('section');
  const initial = await api(endpoint, 'GET', undefined, place);
  if (place !== workspace) return;
  output.append(pre(initial.status));
  const controls = document.createElement('div');
  controls.className = 'buttons';
  const git = async (action, fields = {}) => {
    const reply = await api(endpoint, 'POST', { action, ...fields }, place);
    if (['diff', 'show'].includes(action)) {
      const diff = document.createElement('div');
      diff.innerHTML = diffHtml(reply.status);
      output.replaceChildren(diff);
    } else {
      output.replaceChildren(pre(reply.status || (await api(endpoint, 'GET', undefined, place)).status));
    }
  };
  const withValue = (label, action, field, promptText) => button(label, () => {
    const value = window.prompt(promptText);
    if (value?.trim()) return git(action, { [field]: value });
  });
  for (const [label, key] of [
    ['Status', 'status'], ['Branches', 'branches'], ['Worktrees', 'worktrees'], ['Remotes', 'remotes'],
    ['Diff', 'diff'], ['Stashes', 'stash-list'], ['Stash', 'stash'], ['Pop stash', 'stash-pop'],
    ['Fetch', 'fetch'], ['Fast-forward pull', 'pull'],
  ]) controls.append(button(label, () => git(key)));
  const pullRequest = async (action, fields = {}) => {
    const reply = await api(endpoint, 'POST', { action, ...fields }, place);
    const url = new URL(reply.url);
    if (url.protocol !== 'https:') throw Error('The pull request address is invalid');
    const link = document.createElement('a');
    link.href = url.href;
    link.target = '_blank';
    link.rel = 'noreferrer';
    link.textContent = reply.created === true ? 'Open created pull request' : reply.created === false
      ? 'Open GitHub compare page' : 'Open pull request';
    output.replaceChildren(link);
  };
  const prForm = () => {
    const title = field('Title (blank to use commit details)');
    title.input.maxLength = 300;
    const description = document.createElement('textarea');
    description.setAttribute('aria-label', 'Pull request description');
    description.placeholder = 'Pull request description';
    description.maxLength = 20000;
    const message = field('Commit all changes first (optional commit message)');
    message.input.maxLength = 10000;
    const create = button('Create on GitHub', async () => {
      const confirm = message.input.value.trim() ? 'Commit all changes, push the branch and create a pull request?'
        : 'Create a pull request and push this branch if needed?';
      if (place !== workspace || !window.confirm(confirm)) return;
      create.disabled = true;
      try {
        await pullRequest('create-pr', { title: title.input.value, body: description.value,
          message: message.input.value, confirm: true });
      } finally { create.disabled = false; }
    });
    output.replaceChildren(title.wrap, description, message.wrap, create);
    title.input.focus();
  };
  const setRemote = async action => {
    const name = window.prompt('Git remote name');
    const url = name && window.prompt('Git remote URL');
    if (url) await git(action, { name, url });
  };
  controls.prepend(button('Review changes', () => gitReview(output, place)));
  controls.append(button('Staged diff', () => git('diff', { staged: true })),
    withValue('Stage file', 'stage', 'path', 'File relative to this folder'),
    withValue('Unstage file', 'unstage', 'path', 'File relative to this folder'),
    withValue('Commit', 'commit', 'message', 'Commit message'),
    withValue('Inspect commit', 'show', 'name', 'Commit or reference'),
    withValue('Switch branch', 'switch', 'name', 'Existing branch'),
    withValue('Create branch', 'branch', 'name', 'New branch'),
    withValue('Merge branch', 'merge', 'name', 'Branch to merge'),
    withValue('Delete merged branch', 'delete-branch', 'name', 'Merged branch to delete'),
    button('Push', async () => {
      const plan = await api(endpoint, 'POST', { action: 'push-target' }, place);
      if (workspace === place && window.confirm(`Push ${plan.branch} to ${plan.remote}/${plan.destination}?`)) {
        return git('push', { confirm: true, target: plan.target });
      }
    }),
    button('Create pull request…', prForm),
    button('Prepare pull request', () => pullRequest('pr')),
    button('View pull request', () => pullRequest('view-pr')),
    button('Add remote', () => setRemote('remote-add')),
    button('Change remote URL', () => setRemote('remote-set')),
    button('Remove remote', () => {
      const name = window.prompt('Git remote name');
      if (name && window.confirm('Remove this remote?')) return git('remote-remove', { name, confirm: true });
    }),
    button('Create worktree', async () => {
      const branch = window.prompt('New worktree branch');
      if (!branch?.trim()) return;
      const state = await api('/api/projects', 'GET', undefined, '');
      const result = await api('/api/projects', 'POST', { action: 'worktree', path: workspace || state.cwd, branch });
      await openWorkspace(result.path);
    }), button('Remove clean worktree', async () => {
      const path = window.prompt('Path of the linked worktree to remove');
      if (!path || !window.confirm('Remove this clean worktree?')) return;
      await api('/api/projects', 'POST', { action: 'remove-worktree', path, confirm: true });
      await projects();
      await git('worktrees');
    }));
  panel.replaceChildren(controls, output);
  await gitReview(output, place);
}
function previewFile(result, path) {
  if (result.kind === 'image') {
    panel.replaceChildren(...imagePreview(result.url, path));
  } else if (result.kind === 'pdf') {
    panel.replaceChildren(button('Open PDF', () => {
      const bytes = Uint8Array.from(atob(result.data), char => char.charCodeAt(0));
      const url = URL.createObjectURL(new Blob([bytes], { type: 'application/pdf' }));
      window.open(url, '_blank', 'noopener,noreferrer');
      setTimeout(() => URL.revokeObjectURL(url), 60000);
    }));
  } else if (Array.isArray(result.rows)) {
    const table = document.createElement('table');
    for (const row of result.rows) {
      const tr = table.insertRow();
      for (const cell of row) tr.insertCell().textContent = cell;
    }
    panel.replaceChildren(table);
  } else if (/\.md$/i.test(path)) panel.replaceChildren(render(result.text || ''));
  else display((result.text || '') + (result.truncated ? '\n[Preview truncated]' : ''));
  if (/\.html?$/i.test(path) && result.kind === 'text') {
    panel.prepend(button('Preview HTML', () => {
      const frame = document.createElement('iframe');
      frame.setAttribute('sandbox', '');
      frame.title = 'HTML file preview';
      frame.style.width = '100%';
      frame.style.height = '30rem';
      frame.srcdoc = result.text;
      panel.append(frame);
    }));
  }
}

function previewActions(path) {
  const actions = document.createElement('div');
  actions.className = 'buttons';
  const run = (action, fields = {}) => api('/api/workbench/file-action', 'POST', { path, action, ...fields });
  actions.append(button('Back to files', () => workbench('files', path.split(/[\\/]/).slice(0, -1).join('/'))),
    button('Download', async () => {
      const reply = await request('/api/workbench/download?path=' + pathQuery(path));
      if (!reply.ok) throw Error((await reply.json()).error || 'Download failed');
      download(path.split(/[\\/]/).pop(), await reply.blob(), 'application/octet-stream');
    }), button('Open in app', () => run('open')), button('Show in folder', () => run('reveal')),
    button('Copy path', async () => navigator.clipboard.writeText((await run('path')).path)));
  if (window.freehandDesktop?.platform === 'darwin') actions.append(button('Open in Preview', () => run('preview')));
  const editor = document.createElement('select');
  editor.setAttribute('aria-label', 'Editor');
  editor.replaceChildren(...[['code', 'VS Code'], ['cursor', 'Cursor'], ['windsurf', 'Windsurf'], ['zed', 'Zed']]
    .map(([value, label]) => new Option(label, value)));
  actions.append(editor, button('Open in editor', () => run('editor', { editor: editor.value })));
  return actions;
}

function findInConversation(direction = 1) {
  const matches = [...log.children].filter(node => findText && node.textContent.toLowerCase().includes(findText));
  log.querySelector('[data-found]')?.removeAttribute('data-found');
  if (!matches.length) return tr('No matches');
  findIndex = (findIndex + direction + matches.length) % matches.length;
  const chosen = matches[findIndex];
  chosen.dataset.found = '';
  if (chosen.tagName === 'DETAILS') chosen.open = true;
  chosen.scrollIntoView({ block: 'center' });
  return `${findIndex + 1} of ${matches.length}`;
}

function conversationSearch() {
  panel.hidden = false;
  const search = field('Find in conversation', findText, 'search');
  const count = document.createElement('span');
  const move = direction => { count.textContent = findInConversation(direction); };
  search.input.oninput = () => { findText = search.input.value.toLowerCase(); findIndex = -1; move(1); };
  search.input.onkeydown = event => { if (event.key === 'Enter') move(event.shiftKey ? -1 : 1); };
  panel.replaceChildren(search.wrap, button('Previous', () => move(-1)), button('Next', () => move(1)), count);
  search.input.focus();
  search.input.select();
}
async function usage() {
  const data = await api('/api/usage');
  const total = document.createElement('p');
  total.textContent = data.sessions + ' sessions · ' + data.input_tokens + ' input tokens · ' + data.output_tokens
    + ' output tokens · $' + data.cost_usd.toFixed(2) + (data.unpriced_calls ? ' · some calls have no price' : '');
  const table = document.createElement('table');
  const header = table.insertRow();
  for (const text of ['Tool', 'Model', 'Input', 'Output', 'Estimated cost']) header.insertCell().textContent = text;
  for (const row of data.groups) {
    const tr = table.insertRow();
    for (const value of [
      row.tool, row.model, row.usage.input_tokens, row.usage.output_tokens, '$' + row.usage.cost_usd.toFixed(2),
    ]) tr.insertCell().textContent = value;
  }
  panel.replaceChildren(total, table, button('Codex account limits', () => planLimits(false)));
}
async function refreshInbox() {
  const data = await api('/api/activity', 'GET', undefined, '');
  const counts = [data.running && `${data.running} running`, data.unread && `${data.unread} unread`];
  $('tasks').textContent = ['Inbox', ...counts.filter(Boolean)].join(' · ');
  return data;
}
async function inbox() {
  const [data, catalog] = await Promise.all([refreshInbox(), projects()]);
  const list = document.createElement('ul');
  for (const row of data.sessions) {
    const item = document.createElement('li');
    const state = row.running ? 'Running' : row.unread ? 'Unread' : row.status.replaceAll('_', ' ');
    item.append(literalButton(row.title || row.id, async () => {
      await openWorkspace(row.workspace === catalog.cwd ? '' : row.workspace);
      await switchSession(row.id);
    }), ` ${row.project} · ${state}`);
    if (row.can_mark) item.append(button(row.unread ? 'Mark read' : 'Mark unread', async () => {
      const place = row.workspace === catalog.cwd ? '' : row.workspace;
      await api('/api/activity', 'POST', { session: row.id, unread: !row.unread }, place);
      if (place === workspace && selected === row.id) marked.set(row.id, row.calls);
      await inbox();
    }));
    list.append(item);
  }
  panel.replaceChildren(button('Refresh', inbox));
  if (list.childElementCount) panel.append(list);
  else panel.append(document.createTextNode('No sessions yet.'));
}
async function planLimits(fresh) {
  const data = await api('/api/limits' + (fresh ? '?fresh=true' : ''));
  const heading = document.createElement('p');
  heading.textContent = 'Codex account limits' + (data.plan ? ' · ' + data.plan : '') + ' · ' + data.source;
  const account = document.createElement('p');
  account.textContent = 'These limits belong to the account signed in to Codex, which may differ from CrabHand.';
  const manage = document.createElement('a');
  manage.textContent = 'Manage plan usage';
  manage.href = data.manage;
  manage.target = '_blank';
  manage.rel = 'noreferrer';
  panel.replaceChildren(heading, account, manage, button('Refresh', () => planLimits(true)),
    button('Back to usage', usage));
  for (const window of data.windows || []) {
    const row = document.createElement('p');
    const duration = window.minutes ? `${Math.round(window.minutes / 60 * 10) / 10} h` : window.id;
    const reset = window.resets_at ? ' · resets ' + new Date(window.resets_at * 1000).toLocaleString() : '';
    row.textContent = `${duration} · ${window.used_percent}% used${reset}`;
    panel.append(row);
  }
  if (data.reset_credits) {
    const row = document.createElement('p');
    const expires = data.reset_credits.next_expiry;
    row.textContent = `${data.reset_credits.available} earned reset credits` +
      (expires ? ' · next expiry ' + new Date(expires * 1000).toLocaleString() : '');
    panel.append(row);
  }
  const automation = data.reset_automation || {};
  const auto = document.createElement('input');
  auto.type = 'checkbox';
  auto.checked = automation.enabled === true;
  auto.disabled = data.state !== 'ok' && !auto.checked;
  const label = document.createElement('label');
  label.append(auto, ' Automatically use earned Codex reset credits in the last 5 minutes before expiry');
  const note = document.createElement('p');
  note.setAttribute('role', 'status');
  const outcomes = {
    reset: 'A credit was used.', alreadyRedeemed: 'This credit was already used.',
    nothingToReset: 'Codex found no limits to reset.', noCredit: 'Codex found no available credit.',
  };
  note.textContent = automation.last ? 'Last attempt: ' + (outcomes[automation.last.outcome] || '') :
    'Only while the CrabHand terminal or web backend is running. Turn off and back on to select a different Codex account.';
  auto.onchange = async () => {
    const enabled = auto.checked;
    if (enabled && !window.confirm('Use earned reset credits automatically before they expire for the current Codex account?')) {
      auto.checked = false;
      return;
    }
    auto.disabled = true;
    try {
      const saved = await api('/api/limits/reset-automation', 'POST', { enabled, confirmed: enabled });
      auto.checked = saved.enabled === true;
      note.textContent = auto.checked ? 'Automatic redemption is on for the current Codex account.' :
        'Automatic redemption is off.';
    } catch (err) {
      auto.checked = !enabled;
      note.textContent = err.message;
    } finally {
      auto.disabled = data.state !== 'ok' && !auto.checked;
    }
  };
  panel.append(label, note);
  if (data.state !== 'ok') {
    const detail = document.createElement('p');
    detail.textContent = data.detail || 'Install the Codex CLI to read the plan limits.';
    if (data.login) detail.textContent += ' Sign in with ' + data.login + '.';
    panel.append(detail);
  }
  if (data.can_install) panel.append(button('Install Codex CLI', async () => {
    if (!window.confirm('Install the Codex CLI globally with npm?')) return;
    const result = await api('/api/limits', 'POST', { confirmed: true });
    if (!result.ok) throw Error(result.detail);
    await planLimits(true);
  }));
}
function webPreview() {
  const port = field('Local port', '', 'number');
  port.input.min = '1';
  port.input.max = '65535';
  const frame = document.createElement('iframe');
  frame.title = 'Local web preview';
  frame.setAttribute('sandbox', 'allow-scripts allow-forms');
  frame.style.display = 'block';
  frame.style.width = '100%';
  frame.style.height = '30rem';
  panel.replaceChildren(port.wrap, button('Open preview', () => {
    const value = Number(port.input.value);
    if (!Number.isInteger(value) || value < 1 || value > 65535) throw Error('Enter a port between 1 and 65535');
    frame.src = 'http://127.0.0.1:' + value;
    if (!frame.isConnected) panel.append(frame);
  }), button('Mobile width', () => { frame.style.width = 'min(100%,390px)'; }), button('Desktop width', () => {
    frame.style.width = '100%';
  }));
  port.input.focus();
}
async function terminalPanel(selectedId) {
  const place = workspace;
  const endpoint = '/api/workbench/terminals';
  const reply = await api(endpoint);
  if (place !== workspace) return;
  const picker = document.createElement('select');
  picker.replaceChildren(new Option('Select terminal', ''), ...reply.terminals.map((row, i) =>
    new Option('Terminal ' + (i + 1) + (row.running ? '' : ' · Exited'), row.id)));
  const id = selectedId || reply.terminals.at(-1)?.id || '';
  picker.value = id;
  picker.onchange = () => terminalPanel(picker.value).catch(e => { status.textContent = e.message; });
  const bar = document.createElement('div');
  bar.className = 'buttons';
  const command = (action, fields = {}) => api(endpoint, 'POST', { action, id, ...fields }, place);
  bar.append(picker, button('New terminal', async () => {
    const session = await command('start');
    await terminalPanel(session.id);
  }));
  panel.replaceChildren(bar);
  if (!id) return;
  const node = document.createElement('div');
  node.className = 'terminal';
  node.tabIndex = 0;
  node.setAttribute('aria-label', 'Terminal input and output');
  panel.append(node);
  bar.append(button('Close terminal', async () => { await command('stop'); node.textContent = 'Terminal closed'; }));
  let outbound = Promise.resolve();
  const input = text => {
    outbound = outbound.catch(() => {}).then(() => command('send', { text }));
    outbound.catch(e => { status.textContent = e.message; });
  };
  const screen = new FreehandTerminal.Screen(24, 80, input);
  node.onkeydown = e => {
    const value = FreehandTerminal.keyInput(e, screen);
    if (value) { e.preventDefault(); input(value); }
  };
  node.onpaste = e => {
    e.preventDefault();
    const value = e.clipboardData.getData('text');
    input(screen.bracketedPaste ? '\x1b[200~' + value + '\x1b[201~' : value);
  };
  const bounds = new ResizeObserver(() => {
    if (!node.isConnected || place !== workspace) { bounds.disconnect(); return; }
    const cols = Math.max(10, Math.min(500, Math.floor(node.clientWidth / 8.5)));
    const rows = Math.max(4, Math.min(250, Math.floor(node.clientHeight / 20)));
    screen.resize(rows, cols);
    FreehandTerminal.render(screen, node);
    command('resize', { cols, rows }).catch(() => {});
  });
  bounds.observe(node);
  let cursor = 0;
  const refresh = async () => {
    if (!node.isConnected || place !== workspace) { bounds.disconnect(); return; }
    try {
      const reply = await api(endpoint + '?id=' + pathQuery(id) + '&after=' + cursor, 'GET', undefined, place);
      cursor = reply.after;
      if (reply.text) {
        screen.write(reply.text);
        FreehandTerminal.render(screen, node);
      }
      if (reply.running) setTimeout(refresh, 180);
      else { bounds.disconnect(); bar.append('Exited' + (reply.exit_code === null ? '' : ' · ' + reply.exit_code)); }
    } catch (e) { bounds.disconnect(); status.textContent = e.message; }
  };
  refresh();
  node.focus();
}
async function workbench(action, path = '') {
  panel.hidden = false;
  try {
    if (action === 'files') {
      const state = await api('/api/workbench/files?path=' + pathQuery(path));
      panel.replaceChildren();
      const header = document.createElement('h2');
      header.textContent = state.path || 'Workspace files';
      panel.append(header);
      const entries = document.createElement('ul');
      panel.append(entries);
      const picked = new Set();
      const addEntry = (name, select) => {
        const row = document.createElement('li');
        row.append(literalButton(name, select));
        entries.append(row);
      };
      if (path) addEntry('Parent folder', () => workbench('files', path.split(/[\\/]/).slice(0, -1).join('/')));
      for (const file of state.files) {
        addEntry(file.name + (file.kind === 'directory' ? '/' : ''),
          () => workbench(file.kind === 'directory' ? 'files' : 'file', file.path));
        if (file.kind === 'file') {
          const toggle = document.createElement('input');
          toggle.type = 'checkbox';
          toggle.setAttribute('aria-label', 'Select ' + file.name);
          toggle.onchange = () => { if (toggle.checked) picked.add(file.path); else picked.delete(file.path); };
          entries.lastElementChild.prepend(toggle);
        }
      }
      panel.append(button('Copy selected files to project', async () => {
        if (!picked.size) throw Error('Choose files to copy');
        const destination = window.prompt('Path of an open project');
        if (destination) {
          const result = await api('/api/workbench/copy-files', 'POST', { destination, paths: [...picked] });
          panel.append(document.createTextNode(result.copied + ' files copied.'));
        }
      }));
    } else if (action === 'file') {
      try { previewFile(await api('/api/workbench/file?path=' + pathQuery(path)), path); }
      catch (problem) { display(problem.message); }
      panel.prepend(previewActions(path));
    } else if (action === 'git') {
      await gitPanel();
    } else if (action === 'terminal') {
      await terminalPanel();
    } else if (action === 'history') {
      if (!selected) { display('Choose a saved session first.'); return; }
      const result = await api('/api/history?session=' + pathQuery(selected));
      renderHistory(result.messages, panel);
    } else if (action === 'health') {
      const service = await api('/api/ping');
      display('Rust service online · ' + (service.busy ? 'Running a turn' : 'Idle'));
    } else if (action === 'tasks') {
      await inbox();
    } else if (action === 'search' || action === 'trash' || action === 'find') {
      await search(action === 'trash');
    } else if (action === 'models') await modelPanel();
    else if (action === 'settings') await settings();
    else if (action === 'manage') await manage();
    else if (action === 'workspaces') await workspacePanel();
    else if (action === 'tools') await toolsPanel();
    else if (action === 'usage') await usage();
    else if (action === 'preview') webPreview();
  } catch (e) { display(e.message); }
}
for (const key of [
  'files', 'git', 'history', 'health', 'tasks', 'search', 'settings', 'manage', 'trash', 'terminal', 'tools', 'usage',
  'preview',
]) {
  $(key).onclick = () => workbench(key);
}
window.freehandDesktop?.onCommand((command, value) => {
  if (command === 'workbench') workbench(value);
  else if (command === 'new') switchSession('').then(() => task.focus());
  else if (command === 'findtext') conversationSearch();
  else if (command === 'findnext' || command === 'findprev') {
    status.textContent = findInConversation(command === 'findprev' ? -1 : 1);
  }
  else if (command === 'sidebar') panel.hidden = !panel.hidden;
  else if (command === 'session' && value) switchSession(value).catch(e => { status.textContent = e.message; });
  else if (command === 'find' || command === 'settings') workbench(command);
  else if (command === 'folder' && value) {
    editProject('open', value).then(done => openWorkspace(done.path)).catch(e => { status.textContent = e.message; });
  }
});
api('/api/settings').then(data => {
  localize(data.web_language);
  theme(data.web_theme || 'system');
  notifyMode = data.notify || 'bell';
  thinkingMode = data.show_thinking || 'titles';
  webShortcuts = { ...shortcutDefaults, ...(data.rust_web_shortcuts || {}) };
  modelPreferences = data.rust_model_preferences || {};
  if (data.rust_web_shortcuts) window.freehandDesktop?.setShortcuts(webShortcuts).catch(() => {});
  suggestionEnabled = data.next_question === true;
  titleEnabled = data.session_titles === 'auto';
}).catch(() => {});
document.addEventListener('keydown', e => {
  if (e.isComposing || e.defaultPrevented || $('image-preview').open) return;
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'f') {
    e.preventDefault(); conversationSearch(); return;
  }
  const chord = (e.metaKey || e.ctrlKey ? 'Mod+' : '') + (e.altKey ? 'Alt+' : '')
    + (e.shiftKey ? 'Shift+' : '') + e.key.toUpperCase();
  const command = Object.keys(webShortcuts).find(key => webShortcuts[key] === chord);
  if (!command || e.repeat) return;
  e.preventDefault();
  if (command === 'new') switchSession('').then(() => task.focus()).catch(e => { status.textContent = e.message; });
  else workbench(command === 'switcher' ? 'search' : command);
});
async function restoreView() {
  const catalog = await projects();
  let folder = initialView.get('workspace');
  if (!folder && !initialView.has('session')) folder = await window.freehandDesktop?.lastFolder();
  if (folder && catalog.projects.some(row => row.path === folder) && folder !== catalog.cwd) {
    await openWorkspace(folder, false);
  }
  try { await switchSession(initialView.get('session') || '', false); }
  catch (_) { await switchSession('', false); }
}
restoreView().catch(e => { status.textContent = e.message; });
refreshInbox().catch(() => {});
setInterval(() => refreshInbox().catch(() => {}), 15000);
poll();
stream();
