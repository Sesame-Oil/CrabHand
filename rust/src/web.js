const params = new URLSearchParams(location.search);
const queryToken = params.get('token');
const token = queryToken || (/^#[0-9a-f]{64}$/.test(location.hash) ? location.hash.slice(1) : '')
  || sessionStorage.getItem('freehand-rs-token');
if (queryToken) {
  sessionStorage.setItem('freehand-rs-token', queryToken);
  history.replaceState(null, '', location.pathname);
}
const sessions = document.querySelector('#sessions');
const status = document.querySelector('#status');
const log = document.querySelector('#events');
const live = document.querySelector('#live');
const task = document.querySelector('#task');
const run = document.querySelector('#run');
const send = document.querySelector('#send');
const stop = document.querySelector('#stop');
const retry = document.querySelector('#retry');
const diff = document.querySelector('#diff');
const undo = document.querySelector('#undo');
let after = 0;
let busy = false;
let steerable = false;
let activeSession = null;
let wait = 0;
let snapshotBusy = false;
let wanted = '';
async function api(path, method = 'GET', data) {
  const res = await fetch(path, { method, cache: 'no-store', headers: {
    'x-freehand-token': token, ...(data ? { 'content-type': 'application/json' } : {}),
  }, body: data ? JSON.stringify(data) : undefined });
  if (res.status === 204) return {};
  const value = await res.json();
  if (!res.ok) throw Error(value.error || `HTTP ${res.status}`);
  return value;
}
function add(text) {
  const item = document.createElement('pre');
  item.textContent = text;
  log.append(item);
  if (log.children.length > 256) log.firstElementChild.remove();
}
function controls() {
  send.disabled = (busy && !steerable) || snapshotBusy;
  send.textContent = busy && steerable ? "Send steering message" : "Run";
  diff.disabled = undo.disabled = busy || snapshotBusy || !sessions.value;
  stop.disabled = !busy;
  retry.disabled = snapshotBusy || busy || !sessions.value || !sessions.selectedOptions[0]?.dataset.pending;
}
sessions.onchange = () => { wanted = sessions.value; controls(); };
async function poll() {
  try {
    const next = await api(`/api/status?after=${after}`);
    document.body.dataset.ready = "true";
    busy = next.busy;
    steerable = next.steerable;
    activeSession = next.active_session;
    const old = wanted;
    sessions.replaceChildren(new Option('New session', ''));
    for (const s of next.sessions) {
      const option = new Option(s.title || s.id, s.id);
      if (s.unfinished) option.dataset.pending = 'yes';
      sessions.append(option);
    }
    sessions.value = old;
    if (!sessions.value) sessions.selectedIndex = 0;
    for (const e of next.events) {
      after = e.sequence;
      if (e.type === 'user') add(`You: ${e.text}`);
      if (e.type === 'text_delta') {
        live.hidden = false;
        if (live.textContent.length < 64000) live.textContent += e.text;
      }
      if (e.type === 'text') add(e.text);
      if (e.type === 'transport_fallback') add(e.reason);
      if (e.type === 'snapshot_error') add(e.message);
      if (e.type === 'tool_start') add(`Running ${e.name}`);
      if (e.type === 'retry') { wait = e.retry_at; add(`${e.reason}. Retrying in ${Math.ceil(e.wait_s)}s.`); }
      if (['model_call', 'text', 'result', 'transport_fallback'].includes(e.type)) {
        live.textContent = '';
        live.hidden = true;
        wait = 0;
      }
      if (e.type === 'result' && e.error) add(e.error);
    }
    status.textContent = wait ? `Retry in ${Math.max(0, Math.ceil(wait - Date.now() / 1000))}s` : busy ? 'Running…' : 'Ready';
    controls();
  } catch (e) { status.textContent = e.message; }
  setTimeout(poll, 1000);
}
async function submit(pending) {
  try {
    if (busy && steerable && !pending) {
      await api('/api/steer', 'POST', { session: activeSession, text: task.value });
      task.value = '';
      return;
    }
    const result = await api('/api/run', 'POST', { text: task.value, session: sessions.value || null, retry: pending });
    wanted = activeSession = result.session;
    steerable = result.steerable;
    if (!pending) task.value = '';
    busy = true;
    controls();
  } catch (e) { add(e.message); }
}
run.onsubmit = e => { e.preventDefault(); submit(false); };
retry.onclick = () => submit(true);
stop.onclick = async () => { try { await api('/api/stop', 'POST'); } catch (e) { add(e.message); } };
async function snapshot(restore) {
  const session = sessions.value;
  if (!session || busy || snapshotBusy) return;
  if (restore && !window.confirm('Undo the last recorded turn’s file changes? The conversation will stay.')) return;
  snapshotBusy = true;
  controls();
  try {
    if (restore) {
      await api('/api/snapshots/undo', 'POST', { session });
      add('Undid the last recorded file changes.');
    } else {
      const result = await api(`/api/snapshots?session=${encodeURIComponent(session)}`);
      add((result.patch || 'No included file changes.') + (result.truncated ? '\n[Diff truncated]' : ''));
    }
  } catch (e) { add(e.message); }
  finally { snapshotBusy = false; controls(); }
}
diff.onclick = () => snapshot(false);
undo.onclick = () => snapshot(true);

const panel = document.querySelector('#workbench');
const display = text => {
  const pre = document.createElement('pre');
  pre.textContent = text;
  panel.replaceChildren(pre);
};
const button = (name, select) => {
  const item = document.createElement('button');
  item.type = 'button';
  item.textContent = name;
  item.onclick = select;
  return item;
};
async function workbench(action, path = '') {
  panel.hidden = false;
  try {
    if (action === 'files') {
      const state = await api(`/api/workbench/files?path=${encodeURIComponent(path)}`);
      panel.replaceChildren();
      const header = document.createElement('h2');
      header.textContent = state.path || 'Workspace files';
      panel.append(header);
      const entries = document.createElement('ul');
      panel.append(entries);
      const addEntry = (name, select) => {
        const row = document.createElement('li');
        row.append(button(name, select));
        entries.append(row);
      };
      if (path) addEntry('Parent folder', () => workbench('files', path.split(/[\\/]/).slice(0, -1).join('/')));
      for (const f of state.files) {
        addEntry(f.kind === 'directory' ? `${f.name}/` : f.name,
          () => workbench(f.kind === 'directory' ? 'files' : 'file', f.path));
      }
      if (state.truncated) panel.append(document.createTextNode('Showing up to 600 entries.'));
    } else if (action === 'file') {
      const result = await api(`/api/workbench/file?path=${encodeURIComponent(path)}`);
      display(result.text + (result.truncated ? '\n[Preview truncated]' : ''));
      panel.prepend(button('Back to files', () => workbench('files', path.split(/[\\/]/).slice(0, -1).join('/'))));
    } else if (action === 'git') {
      display((await api('/api/workbench/git')).status);
    } else if (action === 'history') {
      if (!sessions.value) { display('Choose a saved session first.'); return; }
      const result = await api(`/api/history?session=${encodeURIComponent(sessions.value)}`);
      display(result.messages.map(m => `${m.role}: ${m.text}`).join('\n\n') || 'No saved messages.');
    } else if (action === 'health') {
      const service = await api('/api/ping');
      display(`Rust service online · ${service.busy ? 'Running a turn' : 'Idle'}`);
    }
  } catch (e) { display(e.message); }
}
for (const key of ['files', 'git', 'history', 'health']) {
  document.querySelector(`#${key}`).onclick = () => workbench(key);
}
window.freehandDesktop?.onCommand((command, value) => {
  if (command === 'workbench') workbench(value);
  if (command === 'new') { wanted = ''; sessions.value = ''; task.focus(); }
  if (command === 'find') sessions.focus();
});

poll();
