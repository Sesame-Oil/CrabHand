const token = location.hash.slice(1);
const sessions = document.querySelector('#sessions');
const status = document.querySelector('#status');
const log = document.querySelector('#events');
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
      if (e.type === 'text') add(e.text);
      if (e.type === 'transport_fallback') add(e.reason);
      if (e.type === 'snapshot_error') add(e.message);
      if (e.type === 'tool_start') add(`Running ${e.name}`);
      if (e.type === 'retry') { wait = e.retry_at; add(`${e.reason}. Retrying in ${Math.ceil(e.wait_s)}s.`); }
      if (e.type === 'model_call' || e.type === 'result') wait = 0;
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

poll();
