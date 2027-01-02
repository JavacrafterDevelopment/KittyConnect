/* Portside page. Commands go to the host through window.ipc; the host answers
   by calling window.onHost with a whole-state snapshot after every change. */

'use strict';

const $ = (id) => document.getElementById(id);
const BOOT = window.BOOT || { version: 'dev', tailcat: '?', os: /Mac/i.test(navigator.platform || '') ? 'macos' : 'windows' };
/* "windows" or "macos": the stylesheet hides what only one of them has. */
const MAC = BOOT.os === 'macos';
document.documentElement.dataset.os = BOOT.os || 'windows';

const darkMql = window.matchMedia ? window.matchMedia('(prefers-color-scheme: dark)') : null;
let themePref = ['auto', 'light', 'dark'].includes(BOOT.theme)
  ? BOOT.theme
  : (localStorage.getItem('kc.theme') || 'auto');
if (!['auto', 'light', 'dark'].includes(themePref)) themePref = 'auto';
let systemTheme = (BOOT.systemTheme === 'dark' || BOOT.systemTheme === 'light')
  ? BOOT.systemTheme
  : (darkMql && darkMql.matches ? 'dark' : 'light');

function applyTheme() {
  const resolved = themePref === 'auto' ? systemTheme : themePref;
  document.documentElement.dataset.theme = resolved;
  document.querySelectorAll('[data-theme-opt]').forEach((btn) => {
    const on = btn.dataset.themeOpt === themePref;
    btn.classList.toggle('on', on);
    btn.setAttribute('aria-checked', on ? 'true' : 'false');
  });
  const note = $('theme-sys-note');
  if (note) {
    const sysLabel = systemTheme === 'dark' ? 'Dark' : 'Light';
    note.textContent = themePref === 'auto'
      ? `Auto · currently ${sysLabel}`
      : `Using ${themePref === 'dark' ? 'Dark' : 'Light'} theme`;
  }
}

applyTheme();
if (darkMql) {
  const onMqlChange = (e) => {
    systemTheme = e.matches ? 'dark' : 'light';
    applyTheme();
  };
  if (darkMql.addEventListener) darkMql.addEventListener('change', onMqlChange);
  else if (darkMql.addListener) darkMql.addListener(onMqlChange);
}
document.querySelectorAll('[data-theme-opt]').forEach((btn) => {
  btn.addEventListener('click', () => {
    const next = btn.dataset.themeOpt;
    if (!['auto', 'light', 'dark'].includes(next)) return;
    themePref = next;
    try { localStorage.setItem('kc.theme', themePref); } catch (_) {}
    applyTheme();
    post({ cmd: 'theme.set', theme: themePref });
  });
});

function post(msg) {
  if (window.ipc) window.ipc.postMessage(JSON.stringify(msg));
  else demo(msg);
}

function esc(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
}

function size(n) {
  if (n < 1024) return `${n} B`;
  const u = ['KB', 'MB', 'GB', 'TB'];
  let i = -1;
  do { n /= 1024; i++; } while (n >= 1024 && i < u.length - 1);
  return `${n.toFixed(n < 10 ? 1 : 0)} ${u[i]}`;
}

function pct(done, total) {
  return total > 0 ? Math.min(100, Math.round((done / total) * 100)) : 100;
}

function ext(name) {
  const base = name.split('/').pop();
  const i = base.lastIndexOf('.');
  return i > 0 && base.length - i <= 5 ? base.slice(i + 1) : 'file';
}

function nameHtml(name) {
  const i = name.lastIndexOf('/');
  return i < 0 ? esc(name) : `<span class="dir">${esc(name.slice(0, i + 1))}</span>${esc(name.slice(i + 1))}`;
}

/* Only touch the DOM when the content actually changed, so hover and scroll
   positions survive the frequent progress snapshots.
   The "checked 12s ago" times move by a second between snapshots, so they
   are left out of the comparison and patched in place instead; otherwise
   every peer row was rebuilt several times a second, losing hover and the
   odd click, and the row jumped as the text changed. */
const lastHtml = new Map();
const AGO_RE = / data-at="(-?\d+)">[^<]*</g;
function setHtml(el, html, patch = false) {
  const key = html.replace(AGO_RE, '><');
  if (lastHtml.get(el) === key) {
    const ats = [...html.matchAll(AGO_RE)].map((m) => m[1]);
    el.querySelectorAll('[data-at]').forEach((n, i) => {
      if (ats[i] == null || n.dataset.at === ats[i]) return;
      n.dataset.at = ats[i];
      const t = ago(Number(ats[i]));
      if (n.textContent !== t) n.textContent = t;
    });
    return;
  }
  lastHtml.set(el, key);
  if (!patch) { el.innerHTML = html; return; }
  const t = document.createElement('template');
  t.innerHTML = html;
  morphChildren(el, t.content);
}

/* setHtml(el, html, true): change only what differs, keeping the nodes.
   Cards (.sess) play their fade-in when they're added, so rebuilding a list
   with innerHTML replayed it on every card each time any ping or count in it
   changed: the whole Hub page blinked and slid a few times a minute, hover
   dropped and a click landing mid-rebuild was lost. Children with a data-key
   are matched by it, so a card that's really new still fades in; the rest
   by position and tag. The result is the same DOM as innerHTML gives. */
function morphChildren(from, to) {
  const keyed = new Map();
  for (const n of from.childNodes) if (n.nodeType === 1 && n.hasAttribute('data-key')) keyed.set(n.getAttribute('data-key'), n);
  let cur = from.firstChild;
  for (const nu of [...to.childNodes]) {
    const key = nu.nodeType === 1 ? nu.getAttribute('data-key') : null;
    let old = null;
    if (key != null) {
      old = keyed.get(key) || null;
      if (old && old.nodeName !== nu.nodeName) old = null;
      if (old) keyed.delete(key);
    } else if (cur && cur.nodeType === nu.nodeType && cur.nodeName === nu.nodeName
      && !(cur.nodeType === 1 && cur.hasAttribute('data-key'))) {
      old = cur;
    }
    if (!old) { from.insertBefore(nu, cur); continue; }
    if (old === cur) cur = cur.nextSibling; else from.insertBefore(old, cur);
    morphNode(old, nu);
  }
  while (cur) { const next = cur.nextSibling; from.removeChild(cur); cur = next; }
}

function morphNode(old, nu) {
  if (old.nodeType !== 1) {
    if (old.nodeValue !== nu.nodeValue) old.nodeValue = nu.nodeValue;
    return;
  }
  for (const a of [...old.attributes]) if (!nu.hasAttribute(a.name)) old.removeAttribute(a.name);
  for (const a of nu.attributes) if (old.getAttribute(a.name) !== a.value) old.setAttribute(a.name, a.value);
  // A rebuilt checkbox shows what the markup says, whatever was clicked.
  if (old.nodeName === 'INPUT' && old.checked !== nu.hasAttribute('checked')) old.checked = nu.hasAttribute('checked');
  morphChildren(old, nu);
}

function speed(bps) {
  return bps > 0 ? `${size(bps)}/s` : '';
}

/* "5 min ago", "3 h ago", "2 days ago": for Last seen. */
function agoText(secs) {
  const s = Math.max(0, Math.round(secs));
  if (s < 60) return 'just now';
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  const d = Math.floor(s / 86400);
  return d === 1 ? 'yesterday' : `${d} days ago`;
}

function ago(at) {
  const s = Math.max(0, Math.round(Date.now() / 1000 - at));
  if (s < 5) return 'checked just now';
  if (s < 60) return `checked ${s}s ago`;
  return `checked ${Math.floor(s / 60)} min ago`;
}

/* Relay or direct, with the round trip from the last 30-second check.
   `who` names the far end in the tooltip. Returns '' while nothing is known. */
function linkPill(link, who = 'your friend') {
  if (!link || link.path === 'unknown') return '';
  const direct = link.path === 'direct';
  const rtt = link.rtt != null ? ` · <span class="rtt">${link.rtt} ms</span>` : '';
  const at = link.checkedAgo != null ? Math.round(Date.now() / 1000 - link.checkedAgo) : null;
  const how = direct
    ? `Direct peer-to-peer connection to ${who}${link.endpoint ? ` (${link.endpoint})` : ''}`
    : `Going through a TailCat relay to ${who}. Still end-to-end encrypted; it switches to direct if it can.`;
  return `<span class="linkpill ${direct ? 'direct' : 'relay'}" title="${esc(how)}">`
    + `<span class="dot"></span>${direct ? 'Direct' : 'Relay'}${rtt}`
    + (at != null ? ` <span class="ago" data-at="${at}">${ago(at)}</span>` : '')
    + '</span>';
}

// Keeps "checked 12s ago" honest between snapshots.
setInterval(() => {
  document.querySelectorAll('[data-at]').forEach((el) => { el.textContent = ago(Number(el.dataset.at)); });
}, 5000);

/* Everyone connected to something you opened, by name, each with Direct or
   Relay as they report it through the tunnel. */
function peersHtml(peers, empty) {
  const rows = peers.map((p) => {
    const at = Math.round(Date.now() / 1000 - p.checkedAgo);
    const link = linkPill({ path: p.path, rtt: p.rtt, checkedAgo: p.checkedAgo }, p.name)
      || `<span class="meta">Connecting… <span class="ago" data-at="${at}">${ago(at)}</span></span>`;
    // On a relay: ask them to reconnect, which tries for a direct path from scratch.
    const retry = p.path !== 'relay' ? ''
      : p.retrying ? '<span class="meta">Retrying…</span>'
        : `<button class="btn small" data-peer-retry="${esc(p.id)}" title="Ask ${esc(p.name)}'s Portside to reconnect and try for a direct connection. Whatever they're doing through it drops for a moment.">Retry direct</button>`;
    return `
      <div class="person">
        <span class="avatar" style="--h:${hue(p.name)}">${esc(initials(p.name))}</span>
        <span class="person-name">${esc(p.name)}</span>
        <span class="grow"></span>
        ${retry}${link}
      </div>`;
  }).join('');
  return `
    <div class="peers">
      <div class="peers-head"><span class="field-label">Connected</span><span class="meta">${peers.length || ''}</span></div>
      ${rows || `<div class="peers-empty">${esc(empty)}</div>`}
    </div>`;
}

/* The name of whoever you joined, next to how you're connected to them, and
   on a relay a button to reconnect and try for a direct path. */
function hostHtml(name, link, fallback, retryAttr = '') {
  const who = name ? `<span class="hostname">${esc(fallback.label)} <b>${esc(name)}</b></span>` : '';
  const retry = retryAttr && link && link.path === 'relay'
    ? `<button class="btn small" ${retryAttr} title="Reconnect and try for a direct connection. Whatever is using it drops for a moment.">Retry direct</button>`
    : '';
  return who + linkPill(link, name || fallback.who) + retry;
}

function show(el, on) { el.classList.toggle('on', !!on); }
function hide(el, hidden) { el.classList.toggle('hide', !!hidden); }

const PILL = {
  share: { off: ['', 'Off'], starting: ['busy', 'Starting'], live: ['ok', 'Sharing'], error: ['bad', 'Stopped'] },
  recv:  { off: ['', 'Off'], starting: ['busy', 'Connecting'], live: ['ok', 'Connected'], error: ['bad', 'Failed'] },
  host:  { off: ['', 'Closed'], starting: ['busy', 'Opening'], live: ['ok', 'Open'], error: ['bad', 'Stopped'] },
  join:  { off: ['', 'Off'], starting: ['busy', 'Reaching'], live: ['ok', 'Connected'], unreachable: ['bad', 'Not reached'], error: ['bad', 'Failed'] },
  mount: { off: ['', 'Stopped'], starting: ['busy', 'Starting'], live: ['ok', 'Sharing'], error: ['bad', 'Stopped'] },
};

function pill(id, kind, st) {
  const [cls, text] = PILL[kind][st] || PILL[kind].off;
  const el = $(id);
  el.className = `pill ${cls}`;
  el.querySelector('.pill-text').textContent = text;
}

/* ------------------------------------------------------------------ tabs */

document.querySelectorAll('.chip[data-page]').forEach((chip) => {
  chip.addEventListener('click', () => page(chip.dataset.page));
});

let curPage = 'hub';
// Keybinds as the app last said (see Settings → Keybinds).
let kb = { labels: {}, config: {}, global: false, supported: false };
function page(name) {
  if (name !== 'settings') stopMicTest();
  curPage = name;
  document.querySelectorAll('.chip[data-page]').forEach((c) => c.classList.toggle('on', c.dataset.page === name));
  document.querySelectorAll('.page').forEach((p) => p.classList.toggle('on', p.id === `page-${name}`));
  post({ cmd: 'page', page: name });
}

/* ------------------------------------------------------------- window */

document.querySelectorAll('.winbtn').forEach((b) => {
  b.addEventListener('click', () => post({ cmd: 'window', action: b.dataset.win }));
});

/* The whole masthead is draggable except the controls sitting on it. */
$('top').addEventListener('mousedown', (e) => {
  if (e.button !== 0 || e.target.closest('button, a, input')) return;
  post({ cmd: 'window', action: 'drag' });
});
$('top').addEventListener('dblclick', (e) => {
  if (!e.target.closest('button, a, input')) post({ cmd: 'window', action: 'maximize' });
});

document.querySelectorAll('.grip').forEach((grip) => {
  grip.addEventListener('mousedown', (e) => {
    if (e.button !== 0) return;
    e.preventDefault();
    post({ cmd: 'resize', dir: grip.dataset.dir });
  });
});

/* -------------------------------------------------------------- logs */

document.querySelectorAll('.logbox').forEach((box) => {
  box.innerHTML = `
    <button class="log-toggle">
      <svg class="chev" width="10" height="10" viewBox="0 0 10 10" fill="none"><path d="M2 3.5 5 6.5 8 3.5" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/></svg>
      <span class="log-label">TailCat log</span>
      <span class="log-last">Nothing yet</span>
    </button>
    <div class="log-body"></div>`;
  box.querySelector('.log-toggle').addEventListener('click', () => box.classList.toggle('open'));
});

function renderLog(name, lines) {
  const box = document.querySelector(`.logbox[data-log="${name}"]`);
  const body = box.querySelector('.log-body');
  const atBottom = body.scrollHeight - body.scrollTop - body.clientHeight < 8;
  box.querySelector('.log-last').textContent = lines.length ? lines[lines.length - 1].replace(/^#\s*/, '') : 'Nothing yet';
  setHtml(body, lines.length ? lines.map(esc).join('\n') : '<span class="meta">TailCat output shows up here.</span>');
  if (atBottom) body.scrollTop = body.scrollHeight;
}

/* ------------------------------------------------------ copy and paste */

/* One Copy code button everywhere. A code always goes out in backticks:
   Discord (and Slack, Telegram) would otherwise turn the underscores in it
   into italics and drop them, breaking the code. Portside ignores the
   backticks when it's pasted back in. Addresses (127.0.0.1:…) copy as they are. */
function copyCode(text, code) {
  post({ cmd: 'copy', text: code ? '`' + text + '`' : text, code });
}

document.querySelectorAll('[data-copy]').forEach((b) => {
  b.addEventListener('click', () => {
    const text = $(b.dataset.copy).textContent.trim();
    if (!text) return;
    copyCode(text, !!b.dataset.code);
    b.classList.add('flash');
    setTimeout(() => b.classList.remove('flash'), 700);
  });
});

document.querySelectorAll('[data-paste]').forEach((b) => {
  b.addEventListener('click', () => post({ cmd: 'paste', target: b.dataset.paste }));
});

/* ------------------------------------------------------------------- hub */

/* The hub: who's in it, what you can invite them to, invites you got, saved
   hubs, and every connection in the app. The codes behind invites are made by
   the app itself; the page only says which thing and to whom. */
const HUB_OFF = {
  st: 'off', mode: 'off', error: '', notice: '', name: '', id: '', kind: 'temporary', expiresIn: null, savedHere: false,
  canSave: false, making: null, code: null, me: 0, members: [], invites: [], offers: [], showInHub: [], sent: '',
  reconnecting: false, link: { path: 'unknown' }, log: [], saved: [], prompt: null,
};
const HUB_PILL = { starting: ['busy', 'Connecting'], live: ['ok', 'Connected'] };
const KIND_LABEL = { voip: 'Voice room', file: 'File share', port: 'Ports', game: 'Game server', mount: 'Folder' };
const KIND_A = { voip: 'a voice room', file: 'a file share', port: 'some ports', game: 'a game server', mount: 'a shared folder' };
let hubState = HUB_OFF;
/* People ticked to invite (by hub id); none ticked means everyone. */
const hubPicked = new Set();
/* Invites already shown as a toast, so each pops up once. */
const toasted = new Set();
let toastInvite = null;
let lastInvitables = [];

/* "3 days 4 h", "2 weeks 1 day", "45 min". */
function timeLeft(secs) {
  const w = Math.floor(secs / 604800), d = Math.floor((secs % 604800) / 86400), h = Math.floor((secs % 86400) / 3600);
  const parts = [];
  if (w) parts.push(`${w} week${w === 1 ? '' : 's'}`);
  if (d) parts.push(`${d} day${d === 1 ? '' : 's'}`);
  if (h && !w) parts.push(`${h} h`);
  if (!parts.length) parts.push(`${Math.max(1, Math.round(secs / 60))} min`);
  return parts.join(' ');
}

function when(secs) {
  return new Date(Date.now() + secs * 1000).toLocaleString(undefined,
    { weekday: 'short', month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' });
}

/* ----------------------------------------------- start: name, kind, wheels */

let hubKind = 'temporary';
document.querySelectorAll('#hub-kind .seg-btn').forEach((b) => b.addEventListener('click', () => setHubKind(b.dataset.kind)));

function setHubKind(kind) {
  hubKind = kind;
  document.querySelectorAll('#hub-kind .seg-btn').forEach((b) => {
    b.classList.toggle('on', b.dataset.kind === kind);
    b.setAttribute('aria-checked', String(b.dataset.kind === kind));
  });
  hide($('hub-save-panel'), kind !== 'saved');
  $('hub-kind-desc').textContent = kind === 'saved'
    ? 'Kept on this PC with the same code until it expires. Open it again any time; anyone in it who saves it can open it too.'
    : 'A new code every time. Closing it deletes it.';
  if (kind === 'saved') requestAnimationFrame(() => WHEELS.forEach((w) => setWheel(w, wheelVals[w.dataset.wheel], false)));
}

/* Weeks, days and hours, each a column you scroll or click, like a clock's
   timer. Up to 13 weeks, at least an hour. */
const ITEM_H = 34;
const WHEELS = [...document.querySelectorAll('#hub-wheels .wheel')];
const wheelVals = { weeks: 1, days: 0, hours: 0 };

function wheelValue(el) {
  return Math.max(0, Math.min(Number(el.dataset.max), Math.round(el.scrollTop / ITEM_H)));
}

function markWheel(el) {
  const v = wheelValue(el);
  el.querySelectorAll('.wheel-item').forEach((i) => i.classList.toggle('on', Number(i.dataset.v) === v));
}

function setWheel(el, v, smooth) {
  wheelVals[el.dataset.wheel] = v;
  el.scrollTo({ top: v * ITEM_H, behavior: smooth ? 'smooth' : 'auto' });
  markWheel(el);
  updateUntil();
}

function wheel(name) {
  return WHEELS.find((w) => w.dataset.wheel === name);
}

/* Once a column stops: 13 weeks is the most, an hour the least. */
function settleWheels() {
  WHEELS.forEach((w) => { wheelVals[w.dataset.wheel] = wheelValue(w); });
  if (wheelVals.weeks === 13 && (wheelVals.days || wheelVals.hours)) {
    setWheel(wheel('days'), 0, true);
    setWheel(wheel('hours'), 0, true);
  }
  if (!wheelVals.weeks && !wheelVals.days && !wheelVals.hours) setWheel(wheel('hours'), 1, true);
  updateUntil();
}

function hubSecs() {
  return wheelVals.weeks * 604800 + wheelVals.days * 86400 + wheelVals.hours * 3600;
}

function updateUntil() {
  const secs = Math.min(hubSecs(), 13 * 604800);
  $('hub-until').textContent = `Kept until ${when(secs)}. Up to 13 weeks.`;
}

WHEELS.forEach((el) => {
  const max = Number(el.dataset.max);
  el.innerHTML = '<div class="wheel-pad"></div>'
    + Array.from({ length: max + 1 }, (_, i) => `<div class="wheel-item" data-v="${i}">${i}</div>`).join('')
    + '<div class="wheel-pad"></div>';
  let t = 0;
  el.addEventListener('scroll', () => {
    markWheel(el);
    clearTimeout(t);
    t = setTimeout(settleWheels, 120);
  });
  el.addEventListener('click', (e) => {
    const it = e.target.closest('.wheel-item');
    if (it) setWheel(el, Number(it.dataset.v), true);
  });
  el.addEventListener('keydown', (e) => {
    const step = { ArrowUp: -1, ArrowDown: 1 }[e.key];
    if (!step) return;
    e.preventDefault();
    setWheel(el, Math.max(0, Math.min(max, wheelValue(el) + step)), true);
    setTimeout(settleWheels, 250);
  });
});
updateUntil();

$('hub-host').addEventListener('click', () => {
  post({ cmd: 'hub.host', name: $('hub-name').value, kind: hubKind, secs: hubKind === 'saved' ? hubSecs() : 0 });
});
$('hub-join').addEventListener('click', () => post({ cmd: 'hub.join', code: $('hub-code').value }));
$('hub-code').addEventListener('keydown', (e) => { if (e.key === 'Enter') $('hub-join').click(); });

/* In-app confirmation popup (native window.confirm silently returns false on macOS WKWebView). */
let confirmResolve = null;
function closeConfirm(ok) {
  const fn = confirmResolve;
  confirmResolve = null;
  hide($('confirm-modal'), true);
  if (fn) fn(!!ok);
}
function askConfirm(text, { title = 'Confirm', ok = 'Continue', danger = false } = {}) {
  if (confirmResolve) closeConfirm(false);
  $('confirm-title').textContent = title;
  $('confirm-text').textContent = text;
  const okBtn = $('confirm-ok');
  okBtn.textContent = ok;
  okBtn.className = `btn ${danger ? 'danger' : 'primary'}`;
  hide($('confirm-modal'), false);
  okBtn.focus();
  return new Promise((resolve) => { confirmResolve = resolve; });
}
$('confirm-ok').addEventListener('click', () => closeConfirm(true));
$('confirm-cancel').addEventListener('click', () => closeConfirm(false));
$('confirm-modal').addEventListener('click', (e) => { if (e.target === $('confirm-modal')) closeConfirm(false); });
window.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && confirmResolve) { e.preventDefault(); closeConfirm(false); }
});

/* Leave (joined) or delete (a temporary hub of ours: closing it deletes it). */
$('hub-leave').addEventListener('click', async () => {
  if (hubState.mode === 'host' && hubState.members.length > 1
    && !await askConfirm('Delete your hub? Everyone in it is disconnected, and its code stops working.', { title: 'Delete hub?', ok: 'Delete hub', danger: true })) return;
  post({ cmd: 'hub.leave' });
});
$('voip-show-hub').addEventListener('change', (e) => post({ cmd: 'hub.show', kind: 'voip', on: e.target.checked }));

/* ------------------------------------------------------------- delete */

let deleting = null;
function openDelete(id, name, here, mine) {
  deleting = id;
  $('hub-del-title').textContent = `Delete ${name || 'this hub'}?`;
  $('hub-del-text').textContent = (mine
    ? 'Delete for me removes it from this PC, its key too, and your code from everyone\'s address book. '
    : '')
    + (here
      ? 'Delete for everyone also deletes it for everyone in it right now. Anyone not in it keeps theirs until it expires.'
      : 'To delete it for everyone, open or join it first: it reaches everyone in it.');
  hide($('hub-del-me'), !mine);
  $('hub-del-all').disabled = !here;
  hide($('hub-del-modal'), false);
}
function closeDelete() {
  deleting = null;
  hide($('hub-del-modal'), true);
}
$('hub-del-me').addEventListener('click', () => { post({ cmd: 'hub.delete', id: deleting, everyone: false }); closeDelete(); });
$('hub-del-all').addEventListener('click', async () => {
  const id = deleting;
  if (!id || !await askConfirm('Delete it for everyone in it now? This can\'t be undone.', { title: 'Delete for everyone?', ok: 'Delete for everyone', danger: true })) return;
  post({ cmd: 'hub.delete', id, everyone: true });
  closeDelete();
});
$('hub-del-cancel').addEventListener('click', closeDelete);
$('hub-del-modal').addEventListener('click', (e) => { if (e.target === $('hub-del-modal')) closeDelete(); });

/* ------------------------------------------------------------- members */

function pathLabel(p) {
  if (p.path === 'host') return '<span class="meta">Host</span>';
  return linkPill({ path: p.path, rtt: p.rtt }, p.name) || '<span class="meta">Connecting…</span>';
}

function hubMembersHtml(h) {
  if (!h.members.length) return '<div class="peers-empty">Connecting…</div>';
  return h.members.map((m) => {
    const me = m.id === h.me;
    const kick = h.mode === 'host' && !me && !m.host
      ? `<button class="btn small ghost" data-hub-kick="${m.id}" title="Disconnect ${esc(m.name)} from the hub. They could join again with the code.">Remove</button>`
      : '';
    return `
      <div class="person" data-key="${m.id}">
        <span class="avatar" style="--h:${hue(m.name)}">${esc(initials(m.name))}</span>
        <span class="api-text">
          <span class="person-name">${esc(m.name)}${me ? ' <span class="meta">(you)</span>' : ''}${m.host ? ' <span class="meta">· host</span>' : ''}</span>
          ${m.activity && m.activity.app ? `<span class="person-activity" title="From the game, through Portside's game API">Playing ${esc(m.activity.app)}${m.activity.text ? ` · ${esc(m.activity.text)}` : ''}</span>` : ''}
        </span>
        <span class="grow"></span>
        ${kick}${me && h.mode === 'host' ? '' : pathLabel(m)}
      </div>`;
  }).join('');
}

/* Who an invite goes to: ticked people, or everyone. */
function hubPicksHtml(h) {
  const others = h.members.filter((m) => m.id !== h.me);
  if (!others.length) return '<div class="peers-empty">Nobody else is here yet.</div>';
  return `<div class="picks">${others.map((m) => `
    <label class="pick-chip${hubPicked.has(m.id) ? ' on' : ''}">
      <input type="checkbox" data-hub-pick="${m.id}"${hubPicked.has(m.id) ? ' checked' : ''}>
      <span class="avatar small" style="--h:${hue(m.name)}">${esc(initials(m.name))}</span>${esc(m.name)}
    </label>`).join('')}</div>
    <p class="set-desc">${hubPicked.size ? 'Only the people ticked get invites.' : 'Nobody ticked: invites go to everyone.'}</p>`;
}

function hubInvitablesHtml(h, items) {
  const others = h.members.filter((m) => m.id !== h.me);
  if (!items.length) {
    return '<div class="peers-empty">Open something first: a voice room, a file share, a port, a game server or a folder. It shows up here to invite people to.</div>';
  }
  const picked = others.filter((m) => hubPicked.has(m.id)).length;
  const label = picked ? `Invite ${picked}` : 'Invite everyone';
  const shown = new Set(h.showInHub || []);
  return items.map((i) => `
    <div class="invitable">
      <span class="kind kind-${i.kind}">${esc(KIND_LABEL[i.kind] || i.kind)}</span>
      <span class="invitable-title">${esc(i.title)}</span>
      <span class="grow"></span>
      <label class="hub-show" title="Everyone in the hub sees it while it's open, people who join later too"><input type="checkbox" class="switch" data-hub-show="${esc(i.kind)}"${shown.has(i.kind) ? ' checked' : ''}> Show in hub</label>
      <button class="btn small primary" data-hub-invite="${esc(i.what)}"${others.length ? '' : ' disabled title="Nobody else is in the hub yet"'}>${label}</button>
    </div>`).join('');
}

/* What others have open ("Open to hub"), to join with one press. */
function offersHtml(list) {
  return list.map((o) => `
    <div class="sess invite" data-key="${o.from}:${esc(o.oid)}">
      <div class="sess-head">
        <span class="avatar small" style="--h:${hue(o.name)}">${esc(initials(o.name))}</span>
        <span class="kind kind-${o.kind}">${esc(KIND_LABEL[o.kind] || o.kind)}</span>
        <span class="sess-title"><b>${esc(o.name)}</b>${o.title ? `: ${esc(o.title)}` : ''}</span>
        <span class="grow"></span>
        <button class="btn small primary" data-offer-from="${o.from}" data-offer-oid="${esc(o.oid)}" data-offer-kind="${o.kind}">Join</button>
      </div>
    </div>`).join('');
}

function inviteText(inv) {
  return `<b>${esc(inv.from)}</b> invited you to ${esc(KIND_A[inv.kind] || 'something')}${inv.title ? `: “${esc(inv.title)}”` : ''}`;
}

function invitesHtml(list) {
  if (!list.length) return '<div class="empty">No invites. When someone in your hub invites you, it shows up here (and pops up on any tab).</div>';
  return list.map((inv) => `
    <div class="sess invite" data-key="${inv.id}">
      <div class="sess-head">
        <span class="avatar small" style="--h:${hue(inv.from)}">${esc(initials(inv.from))}</span>
        <span class="sess-title">${inviteText(inv)}</span>
        <span class="grow"></span>
        <button class="btn small primary" data-inv-join="${inv.id}">Join</button>
        <button class="btn small ghost" data-inv-dismiss="${inv.id}">Dismiss</button>
      </div>
    </div>`).join('');
}

/* ---------------------------------------------------------- saved hubs */

function hitsHtml(hits) {
  return hits.map((x) => `
    <div class="person">
      <span class="avatar" style="--h:${hue(x.host)}">${esc(initials(x.host))}</span>
      <span class="person-name"><b>${esc(x.host)}</b> has it open <span class="meta">· ${x.members} ${x.members === 1 ? 'person' : 'people'}</span></span>
      <span class="grow"></span>
      <button class="btn small primary" data-scan-join="${esc(x.code)}">Join</button>
    </div>`).join('');
}

/* Which saved hub's ⋯ menu is open. */
let tileMenu = null;

/* A saved hub's tile. The one you're in holds everything about it: whether
   it's open, its code, who's in it with their ping, and Close (or Leave).
   Delete is behind ⋯, so it isn't pressed by accident. */
function savedTile(s, h) {
  const sc = s.scan;
  const here = s.here && h.mode !== 'off';
  const prompt = h.prompt && h.prompt.id === s.id ? h.prompt : null;
  const busy = sc && sc.running;
  const updated = s.updatedAgo != null ? ` · book updated ${s.updatedAgo < 120 ? 'just now' : `${timeLeft(s.updatedAgo)} ago`}` : '';
  const meta = `<span class="meta">${timeLeft(s.expiresIn)} left · ${s.people} saved it${updated}</span>`;
  const more = `
    <div class="tile-more">
      <button class="btn small ghost more-btn" data-saved-more="${s.id}" title="More" aria-label="More">⋯</button>
      ${tileMenu === s.id ? `<div class="tile-menu"><button class="menu-item danger" data-saved-del="${s.id}" data-saved-name="${esc(s.name)}" data-saved-here="${here ? 1 : ''}">Delete…</button></div>` : ''}
    </div>`;
  let head, body = '';
  if (here) {
    const host = h.mode === 'host';
    const [cls, text] = h.reconnecting ? ['busy', 'Reconnecting'] : h.st === 'live' ? ['ok', host ? 'Hosting' : 'Connected'] : ['busy', 'Connecting'];
    head = `
      <span class="sess-title">${esc(s.name)}</span>
      <span class="pill ${cls}"><span class="dot"></span><span class="pill-text">${text}</span></span>
      ${!host && h.st === 'live' ? linkPill(h.link, 'whoever has it open') : ''}
      ${meta}
      <span class="grow"></span>
      <button class="btn small danger" data-tile-close="${host ? 'close' : 'leave'}">${host ? 'Close' : 'Leave'}</button>
      ${more}`;
    body = (host && h.code ? `
      <div class="sess-code">
        <code class="code">${esc(h.code)}</code>
        <div class="row">
          <button class="btn small primary" data-copytext="${esc(h.code)}" data-code="1">Copy code</button>
          <span class="meta">Friends join with this code. It's the same every time this hub is opened by you.</span>
        </div>
      </div>` : '')
      + `<div class="peers"><div class="peers-head"><span class="field-label">In the hub</span><span class="meta">${h.members.length || ''}</span></div>${hubMembersHtml(h)}</div>`;
  } else {
    head = `
      <span class="sess-title">${esc(s.name)}</span>
      ${meta}
      <span class="grow"></span>
      <button class="btn small primary" data-saved-open="${s.id}"${busy ? ' disabled' : ''}>Open</button>
      <button class="btn small" data-saved-scan="${s.id}"${busy ? ' disabled' : ''}>Scan</button>
      ${more}`;
    // Whoever is found shows at once, while the rest are still looked at.
    const still = busy ? `<p class="meta">Still checking ${sc.total - sc.checked} more…</p>` : '';
    if (prompt) {
      // Open found it already online: join them (your own copy only opens
      // when nobody has it open; two open copies would join up anyway).
      body = `<p class="okline">It's already online. Join them:</p>${hitsHtml(prompt.hits)}${still}
        <div class="row"><button class="btn small ghost" data-prompt-cancel="1">Cancel</button></div>`;
    } else if (sc && sc.opening) {
      body = `<p class="okline">Please wait while it looks for anyone hosting it. Checking to see if this hub is already online… This can take some time. (${sc.checked} of ${sc.total})</p>`;
    } else if (sc && sc.running) {
      body = sc.hits.length ? hitsHtml(sc.hits) + still
        : `<p class="meta">Looking for whoever has it open… This can take some time. (${sc.checked} of ${sc.total})</p>`;
    } else if (sc) {
      body = sc.hits.length ? hitsHtml(sc.hits)
        : `<p class="meta">${sc.total
          ? 'Nobody has it open right now. Press Open to open it: anyone who opens it after you finds you, and if someone opens a copy of their own at the same time, the two join up by themselves.'
          : 'Nobody else has saved it yet.'}</p>`;
    }
    if (sc && sc.learned && !sc.opening) {
      body += `<p class="okline">Its address book caught up: ${sc.learned} new ${sc.learned === 1 ? 'person' : 'people'}.</p>`;
    }
  }
  return `<div class="sess saved-tile${here ? ' live' : ''}" data-key="${esc(s.id)}"><div class="sess-head">${head}</div>${body}</div>`;
}

function savedHtml(h) {
  return h.saved.map((s) => savedTile(s, h)).join('');
}

/* The last run's crash note. */
let crashNote = null;
$('crash-copy').addEventListener('click', () => {
  if (crashNote && navigator.clipboard) navigator.clipboard.writeText(crashNote).catch(() => {});
  $('crash-copy').textContent = 'Copied';
});
$('crash-dismiss').addEventListener('click', () => {
  hide($('crash-banner'), true);
  post({ cmd: 'crash.dismiss' });
});

/* ------------------------------------------------------------ saved rooms */

let histState = null;
/* The password box: 'new' (make a saved room in a hub), 'unlock' / 'create' /
   'reset' (this PC's copy of the saved room we're in), 'open' / 'fresh'
   (open a saved room again from the list). */
let histMode = null;
let histOpenId = null;
let histHub = null;
let histWasBusy = false;
/* Saved rooms we've already asked about since joining (so Cancel sticks). */
const histAsked = new Set();

/* A note in the room's chat: whether this saved room is kept on this PC. */
function histNoteHtml(v, chObj) {
  const r = (v.hist || {}).room;
  if (!r) return '';
  const where = r.hubName ? `Saved room in ${esc(r.hubName)}.` : 'A saved room.';
  let text;
  if (!r.inHub) text = `${where} You haven't saved its hub, so nothing is kept on this PC. People here who have the hub keep what you write, as a guest. Save the hub in the Hub tab to keep it yourself.`;
  else if (!r.open) text = `${where} Not kept on this PC. <button type="button" class="dc-link-btn" data-hist-keep="1">Keep it</button>`;
  else if (chObj.ttl) text = `${where} Disappearing messages are on in this channel, so nothing here is saved.`;
  else text = `${where} Kept on this PC, encrypted with your password, for as long as the hub lasts${r.expiresIn != null ? ` (${timeLeft(r.expiresIn)})` : ''}. Files, photos and videos aren't saved.`;
  // Whose messages aren't being kept (yet), so it's never silent.
  const sv = v.saving || {};
  const names = (l) => l.map(esc).join(', ');
  const notes = [];
  if ((sv.quiet || []).length) {
    notes.push(`${names(sv.quiet)} ${sv.quiet.length === 1 ? 'isn\'t' : 'aren\'t'} in this hub: their messages are kept here as a guest's, but not on ${sv.quiet.length === 1 ? 'their own PC' : 'their own PCs'}.`);
  }
  if ((sv.untrusted || []).length) {
    notes.push(`Waiting for ${names(sv.untrusted)}'s key from the hub's address book: their messages are held and kept once it arrives.`);
  } else if (sv.waiting) {
    notes.push(`${sv.waiting} message${sv.waiting === 1 ? '' : 's'} waiting to be kept.`);
  }
  const extra = notes.map((n) => `<p class="dc-e2e-note hist-note">⚠️ ${n}</p>`).join('');
  return `<p class="dc-e2e-note hist-note">💾 ${text}</p>${extra}`;
}

/* The saved rooms on this PC, on the VOIP page: Open, or Remove. */
function renderSavedRooms(hs) {
  const rooms = (hs && hs.rooms) || [];
  hide($('voip-saved'), !rooms.length);
  const offers = hubState && hubState.mode !== 'off' ? (hubState.offers || []) : [];
  setHtml($('voip-saved-list'), rooms.map((r) => {
    const live = offers.find((o) => o.kind === 'voip' && o.room === r.id);
    const openBadge = live ? ` · Open (${esc(live.name)})` : '';
    return `
      <div class="person hist-room">
        <span class="avatar hist-av">#</span>
        <span class="grow"><span class="name">${esc(r.name)}</span>
          <span class="meta">${esc(r.hubName)} · ${timeLeft(r.expiresIn)} left${openBadge}</span></span>
        <button class="btn small primary" data-hist-room="${esc(r.id)}" data-hist-name="${esc(r.name)}">Open</button>
        <button class="btn small ghost" data-hist-remove="${esc(r.id)}" data-hist-name="${esc(r.name)}">Remove</button>
      </div>`;
  }).join(''), true);
}

const HIST_TEXT = {
  new: ['Make a saved room', 'Pick the hub to save it to. It lasts as long as the hub does. Then set a password: your copy of the room is encrypted on this PC with it (AES-256, with Argon2id so guessing it is slow). Everyone who joins sets their own. It can\'t be recovered, so pick one you\'ll remember.', 'Create room'],
  unlock: ['Unlock this saved room', 'You kept this room on this PC before. Type its password to keep it and catch up on what you missed.', 'Unlock'],
  create: ['Keep this saved room?', 'Set a password to keep this room\'s messages on this PC, encrypted with it (AES-256, with Argon2id so guessing it is slow). It\'s only for your copy; nobody else needs it. It can\'t be recovered, so pick one you\'ll remember.', 'Keep it'],
  reset: ['Forgot the password?', 'Set a new one. Your old copy on this PC is deleted, and the people in the room send you theirs.', 'Set password'],
  open: ['Open saved room', 'Type this room\'s password to open it.', 'Open'],
  fresh: ['Forgot the password?', 'Set a new one. Your old copy on this PC is deleted and the room starts again; the others fill it in when they join.', 'Open'],
};
const HIST_NEW_PASS = new Set(['new', 'create', 'reset', 'fresh']);

function openHist(mode, id, name) {
  histMode = mode;
  if (id !== undefined) histOpenId = id;
  const [title, desc, ok] = HIST_TEXT[mode];
  $('hist-title').textContent = name && (mode === 'open' || mode === 'fresh') ? `${title}: ${name}` : title;
  $('hist-desc').textContent = desc;
  const twice = HIST_NEW_PASS.has(mode);
  hide($('hist-pass2'), !twice);
  hide($('hist-forgot'), !(mode === 'unlock' || mode === 'open'));
  $('hist-cancel').textContent = mode === 'create' ? 'Not now' : 'Cancel';
  $('hist-ok').textContent = ok;
  $('hist-ok').disabled = false;
  $('hist-pass').value = '';
  $('hist-pass2').value = '';
  $('hist-err').textContent = '';
  hide($('hist-weak'), true);
  const hubs = (histState && histState.hubs) || [];
  hide($('hist-hubs'), mode !== 'new');
  if (mode === 'new') {
    if (!hubs.some((h) => h.id === histHub)) histHub = hubs.length ? hubs[0].id : null;
    setHtml($('hist-hubs'), hubs.length ? hubs.map((h) => `
      <label class="hist-hub">
        <input type="radio" name="hist-hub" value="${esc(h.id)}"${h.id === histHub ? ' checked' : ''}>
        <span class="grow">${esc(h.name)}</span>
        <span class="meta">${timeLeft(h.expiresIn)} left</span>
      </label>`).join('') : '<p class="meta">You haven\'t saved a hub on this PC yet. Start or join one in the Hub tab and save it, then make a saved room in it.</p>');
    $('hist-ok').disabled = !hubs.length;
  }
  post({ cmd: 'hist.dismiss' });
  hide($('hist-modal'), false);
  setTimeout(() => $('hist-pass').focus(), 0);
}

function closeHist() {
  histMode = null;
  $('hist-pass').value = '';
  $('hist-pass2').value = '';
  hide($('hist-modal'), true);
}

/* Follows the state: busy while Argon2id runs, the error, closing when
   done; and asks about a saved room we've just joined. */
function renderHistModal(hs) {
  if (!hs) return;
  const r = hs.room;
  if (!r) histAsked.clear();
  if (histMode) {
    const busy = !!hs.busy;
    if (histWasBusy && !busy && !hs.error) {
      histWasBusy = false;
      return closeHist();
    }
    histWasBusy = busy;
    if (r && r.open && ['unlock', 'create', 'reset'].includes(histMode)) return closeHist();
    $('hist-ok').disabled = busy || (histMode === 'new' && !(hs.hubs || []).length);
    if (busy) $('hist-ok').textContent = hs.busy === 'create' ? 'Setting it…' : 'Unlocking…';
    else $('hist-ok').textContent = HIST_TEXT[histMode][2];
    if (hs.error) $('hist-err').textContent = hs.error;
    return;
  }
  // Joined a saved room in one of our hubs: keep it? (Once per room.)
  if (r && r.inHub && !r.open && !r.declined && !hs.busy && !histAsked.has(r.id)) {
    histAsked.add(r.id);
    openHist(r.saved ? 'unlock' : 'create');
  }
}

/* Any password is allowed; a short or all-digit one is called weak. */
function renderWeak() {
  const p = $('hist-pass').value;
  const below = (histState && histState.weakBelow) || 8;
  const weak = HIST_NEW_PASS.has(histMode) && p.length > 0 && (p.length < below || /^\d+$/.test(p));
  hide($('hist-weak'), !weak);
}
$('hist-pass').addEventListener('input', renderWeak);
$('hist-hubs').addEventListener('change', (e) => {
  if (e.target.name === 'hist-hub') histHub = e.target.value;
});
$('hist-form').addEventListener('submit', (e) => {
  e.preventDefault();
  if (!histMode || (histState && histState.busy)) return;
  const pass = $('hist-pass').value;
  if (HIST_NEW_PASS.has(histMode)) {
    if (!pass) { $('hist-err').textContent = 'Type a password.'; return; }
    if (pass !== $('hist-pass2').value) { $('hist-err').textContent = 'The two don\'t match.'; return; }
  } else if (!pass) return;
  switch (histMode) {
    case 'new':
      if (!histHub) return;
      post({ cmd: 'voip.host', room: $('voip-room-name').value.trim() || 'Hangout', hub: histHub, password: pass });
      break;
    case 'unlock': post({ cmd: 'hist.unlock', password: pass }); break;
    case 'create': case 'reset': post({ cmd: 'hist.create', password: pass }); break;
    case 'open': post({ cmd: 'hist.open', id: histOpenId, password: pass }); break;
    case 'fresh': post({ cmd: 'hist.open', id: histOpenId, password: pass, fresh: true }); break;
  }
  histWasBusy = true;
  $('hist-ok').disabled = true;
  $('hist-err').textContent = '';
  $('hist-pass').value = '';
  $('hist-pass2').value = '';
});
$('hist-cancel').addEventListener('click', () => {
  if (['unlock', 'create', 'reset'].includes(histMode)) post({ cmd: 'hist.skip' });
  closeHist();
});
$('hist-modal').addEventListener('click', (e) => { if (e.target === $('hist-modal')) $('hist-cancel').click(); });
$('hist-forgot').addEventListener('click', () => {
  openHist(histMode === 'open' ? 'fresh' : 'reset');
});

document.addEventListener('click', async (e) => {
  const t = e.target;
  if (t.closest('[data-hist-keep]')) {
    const r = histState && histState.room;
    if (r) openHist(r.saved ? 'unlock' : 'create');
    return;
  }
  const room = t.closest('[data-hist-room]');
  if (room) {
    const id = room.dataset.histRoom;
    const name = room.dataset.histName;
    const inOther = voipState && voipState.st !== 'off' && voipState.st !== 'ended';
    if (inOther && !await askConfirm('Leave the room you\'re in to open this one?', { title: 'Leave current room?', ok: 'Leave & open' })) return;
    return openHist('open', id, name);
  }
  const rm = t.closest('[data-hist-remove]');
  if (rm) {
    const id = rm.dataset.histRemove;
    const name = rm.dataset.histName || 'this room';
    if (await askConfirm(`Remove ${name} from this PC? Your copy of its messages is deleted. Others keep theirs.`, { title: `Remove ${name}?`, ok: 'Remove', danger: true })) {
      post({ cmd: 'hist.remove', id });
    }
  }
});

/* One saved message (from this PC's copy of a saved room), shown like any
   other: name and avatar, or grouped under the one before. */
function histRow(v, m, grouped) {
  {
    const reply = m.replyUid ? `
      <div class="dc-reply-ref">
        <span class="dc-reply-author">@${esc(m.replyAuthor || 'Someone')}</span>
        <span class="dc-reply-text">${esc(m.replyText || 'Message')}</span>
      </div>` : '';
    const body = m.text ? `<div class="dc-msg-body">${formatMarkdown(m.text, v.members)}${m.edited ? '<span class="dc-edited">(edited)</span>' : ''}</div>` : '';
    const gone = m.gone ? `<div class="dc-msg-body hist-gone"><em>${esc(m.goneText)}</em></div>` : '';
    return `
      <div class="dc-msg hist${grouped ? ' grouped' : ' first'}${m.replyUid ? ' has-reply' : ''}">
        ${reply}
        ${grouped
          ? `<span class="dc-gutter-time">${time(m.ts)}</span>`
          : `<span class="avatar dc-msg-av" style="--h:${hue(m.name)}">${esc(initials(m.name))}</span>
             <div class="dc-msg-head">
               <span class="dc-msg-name" style="--h:${hue(m.name)}">${esc(m.name)}</span>
               ${m.guest ? '<span class="dc-msg-host" title="Not in the hub: kept by the hub members who saw it">Guest</span>' : ''}
               <span class="dc-msg-time">${fullTime(m.ts)}</span>
               ${m.pinned ? '<span class="dc-msg-pin" title="Pinned message">📌</span>' : ''}
             </div>`}
        ${body}${gone}
      </div>`;
  }
}

document.addEventListener('click', (e) => {
  if (tileMenu && !e.target.closest('.tile-more')) {
    tileMenu = null;
    setHtml($('hub-saved'), savedHtml(hubState), true);
  }
});

/* Leaving the hub you're in for another one: say so first. */
async function leaveFirst() {
  if (hubState.mode === 'off') return true;
  return askConfirm('Leave the hub you\'re in?', { title: 'Leave hub?', ok: 'Leave' });
}

/* ------------------------------------------------------------- render */

function renderHub(h, items) {
  hubState = h;
  const on = h.mode !== 'off';
  const saved = h.kind === 'saved';
  const live = on && h.st === 'live';
  hide($('hub-lobby'), on);
  // A temporary hub has its own bar; a saved one lives in its tile.
  hide($('hub-room'), !on || saved);
  hide($('hub-share'), !live);
  $('hub-error').textContent = h.error;
  show($('hub-error'), h.error);
  $('hub-notice').textContent = h.notice;
  show($('hub-notice'), h.notice && !on);
  $('hub-name').placeholder = myName ? `${myName}'s hub` : 'Hub name';
  const making = h.making === 'create';
  $('hub-host').disabled = making;
  $('hub-host').textContent = making ? 'Making its key…' : 'Start hub';
  $('hub-host-meta').textContent = making ? 'A few seconds: it measures the relays once.' : 'You get a code to send your friends.';
  const ids = new Set(h.members.map((m) => m.id));
  [...hubPicked].forEach((id) => { if (!ids.has(id)) hubPicked.delete(id); });
  if (on && !saved) {
    const host = h.mode === 'host';
    $('hub-title').textContent = h.name || 'Hub';
    const [cls, text] = h.reconnecting ? ['busy', 'Reconnecting'] : (HUB_PILL[h.st] || HUB_PILL.starting);
    $('hub-pill').className = `pill ${cls}`;
    $('hub-pill').querySelector('.pill-text').textContent = text;
    $('hub-kind-badge').textContent = 'Temporary';
    setHtml($('hub-link'), h.mode === 'join' && h.st === 'live' ? linkPill(h.link, 'the hub host') : '', true);
    $('hub-leave').textContent = host ? 'Delete hub' : 'Leave hub';
    $('hub-room-code').textContent = h.code || '';
    $('hub-codebox').classList.toggle('on', !!h.code && host);
    setHtml($('hub-members'), hubMembersHtml(h), true);
    $('hub-count').textContent = h.members.length ? `${h.members.length} in it` : '';
  }
  if (live) {
    setHtml($('hub-picks'), hubPicksHtml(h), true);
    setHtml($('hub-invitables'), hubInvitablesHtml(h, items), true);
    $('hub-sent').textContent = h.sent;
  }
  if (!on) hubPicked.clear();
  const offers = on ? h.offers : [];
  hide($('hub-offers-section'), !offers.length);
  $('hub-offer-count').textContent = offers.length ? String(offers.length) : '';
  setHtml($('hub-offers'), offersHtml(offers), true);
  if (histState) renderSavedRooms(histState);
  $('hub-invite-count').textContent = h.invites.length ? String(h.invites.length) : '';
  setHtml($('hub-invites'), invitesHtml(h.invites), true);
  if (tileMenu && !h.saved.some((s) => s.id === tileMenu)) tileMenu = null;
  hide($('hub-saved-section'), !h.saved.length);
  $('hub-saved-count').textContent = h.saved.length ? String(h.saved.length) : '';
  setHtml($('hub-saved'), savedHtml(h), true);
  renderLog('hub', h.log);

  // The oldest invite not answered yet waits in the corner until it is.
  const pending = h.invites.length ? h.invites[h.invites.length - 1] : null;
  if (!pending) hideToast();
  else if (!toastInvite || toastInvite.id !== pending.id) showToast(pending);
}

/* Stays until it's answered: Join, or No. */
function showToast(inv) {
  toastInvite = inv;
  $('toast-avatar').style.setProperty('--h', hue(inv.from));
  $('toast-avatar').textContent = initials(inv.from);
  $('toast-text').innerHTML = inviteText(inv);
  hide($('invite-toast'), false);
}

function hideToast() {
  toastInvite = null;
  hide($('invite-toast'), true);
}

/* Joining a room leaves the room you're in: say so first. */
async function okToJoin(kind) {
  if (kind === 'voip' && voipState && voipState.st !== 'off' && voipState.st !== 'ended') {
    return askConfirm('Leave the room you\'re in to join this one?', { title: 'Leave current room?', ok: 'Leave & join' });
  }
  return true;
}

async function joinInvite(id) {
  const inv = hubState.invites.find((i) => i.id === id);
  if (!inv || !await okToJoin(inv.kind)) return;
  hideToast();
  post({ cmd: 'hub.accept', id });
}

$('toast-join').addEventListener('click', () => { if (toastInvite) joinInvite(toastInvite.id); });
$('toast-dismiss').addEventListener('click', () => {
  if (toastInvite) post({ cmd: 'hub.dismiss', id: toastInvite.id });
  hideToast();
});

$('hub-room').addEventListener('click', async (e) => {
  const kick = e.target.closest('[data-hub-kick]');
  if (kick) {
    const m = hubState.members.find((x) => x.id === Number(kick.dataset.hubKick));
    if (m && await askConfirm(`Remove ${m.name} from the hub?`, { title: `Remove ${m.name}?`, ok: 'Remove', danger: true })) {
      post({ cmd: 'hub.kick', id: m.id });
    }
  }
});
// The Invite card sits outside the temporary hub's bar (a saved hub uses it too).
$('hub-share').addEventListener('click', (e) => {
  const inv = e.target.closest('[data-hub-invite]');
  if (!inv) return;
  const to = hubState.members.filter((m) => m.id !== hubState.me && hubPicked.has(m.id)).map((m) => m.id);
  post({ cmd: 'hub.invite', what: inv.dataset.hubInvite, to });
});
$('hub-share').addEventListener('change', (e) => {
  const sw = e.target.closest('[data-hub-show]');
  if (sw) { post({ cmd: 'hub.show', kind: sw.dataset.hubShow, on: sw.checked }); return; }
  const pick = e.target.closest('[data-hub-pick]');
  if (!pick) return;
  const id = Number(pick.dataset.hubPick);
  if (pick.checked) hubPicked.add(id); else hubPicked.delete(id);
  setHtml($('hub-picks'), hubPicksHtml(hubState), true);
  setHtml($('hub-invitables'), hubInvitablesHtml(hubState, lastInvitables), true);
});
$('hub-invites').addEventListener('click', (e) => {
  const j = e.target.closest('[data-inv-join]');
  if (j) return joinInvite(Number(j.dataset.invJoin));
  const d = e.target.closest('[data-inv-dismiss]');
  if (d) post({ cmd: 'hub.dismiss', id: Number(d.dataset.invDismiss) });
});
$('hub-offers').addEventListener('click', async (e) => {
  const b = e.target.closest('[data-offer-from]');
  if (!b) return;
  const from = Number(b.dataset.offerFrom);
  const oid = b.dataset.offerOid;
  const kind = b.dataset.offerKind;
  if (await okToJoin(kind)) post({ cmd: 'hub.acceptOffer', from, oid });
});
$('hub-saved').addEventListener('click', async (e) => {
  const t = e.target;
  const more = t.closest('[data-saved-more]');
  if (more) {
    tileMenu = tileMenu === more.dataset.savedMore ? null : more.dataset.savedMore;
    return setHtml($('hub-saved'), savedHtml(hubState), true);
  }
  const close = t.closest('[data-tile-close]');
  if (close) {
    if (close.dataset.tileClose === 'close') {
      // Someone in it who saved it takes over, so the others stay in.
      const others = hubState.members.length > 1;
      if (others && !await askConfirm('Close your copy? Someone else in it takes over, so everyone stays in the hub.', { title: 'Close your copy?', ok: 'Close', danger: true })) return;
      return post({ cmd: 'hub.close' });
    }
    return post({ cmd: 'hub.leave' });
  }
  const copy = t.closest('[data-copytext]');
  if (copy) {
    copyCode(copy.dataset.copytext, !!copy.dataset.code);
    copy.classList.add('flash');
    return setTimeout(() => copy.classList.remove('flash'), 700);
  }
  const kick = t.closest('[data-hub-kick]');
  if (kick) {
    const m = hubState.members.find((x) => x.id === Number(kick.dataset.hubKick));
    if (m && await askConfirm(`Remove ${m.name} from the hub?`, { title: `Remove ${m.name}?`, ok: 'Remove', danger: true })) {
      post({ cmd: 'hub.kick', id: m.id });
    }
    return;
  }
  const open = t.closest('[data-saved-open]');
  if (open) {
    const id = open.dataset.savedOpen;
    if (await leaveFirst()) post({ cmd: 'hub.open', id });
    return;
  }
  const scan = t.closest('[data-saved-scan]');
  if (scan) return post({ cmd: 'hub.scan', id: scan.dataset.savedScan });
  const del = t.closest('[data-saved-del]');
  if (del) {
    tileMenu = null;
    return openDelete(del.dataset.savedDel, del.dataset.savedName, !!del.dataset.savedHere, true);
  }
  const join = t.closest('[data-scan-join]');
  if (join) {
    const code = join.dataset.scanJoin;
    if (await leaveFirst()) post({ cmd: 'hub.joinCode', code });
    return;
  }
  if (t.closest('[data-prompt-cancel]')) post({ cmd: 'hub.dismissPrompt' });
});

/* --------------------------------------------------------- connections */

const VIA = {
  official: ['TailCat', 'End-to-end WireGuard encrypted with the hybrid post-quantum handshake'],
  split: ['TailCat (TCP + UDP)', 'Text chat and file sharing use TailCat over TCP; voice and screen share use TailCat over UDP. Both are end-to-end WireGuard encrypted with the hybrid post-quantum handshake.'],
  voip: ['TailCat (UDP)', 'TailCat over UDP (inside Portside) for low-latency voice and games. End-to-end encrypted with the hybrid post-quantum handshake.'],
};

function connHtml(c) {
  const people = c.people.map((p) => `
    <div class="person">
      <span class="avatar" style="--h:${hue(p.name || '?')}">${esc(initials(p.name || '?'))}</span>
      <span class="person-name">${esc(p.name || 'Someone')}</span>
      <span class="grow"></span>
      ${pathLabel(p)}
      ${p.drop ? `<button class="btn small ghost" data-conn-drop="${esc(p.drop)}" data-conn-who="${esc(p.name || 'them')}" title="Disconnect ${esc(p.name || 'them')}">Remove</button>` : ''}
    </div>`).join('');
  const host = c.host ? `<span class="hostname">${c.section === 'File Share' ? 'From' : 'Host'} <b>${esc(c.host)}</b></span>` : '';
  const empty = c.role === 'Hosting' ? '<div class="peers-empty">Nobody connected yet.</div>' : '';
  return `
    <div class="sess conn" data-key="${esc(c.id)}">
      <div class="sess-head">
        <span class="kind">${esc(c.section)}</span>
        <span class="sess-title">${esc(c.title)}</span>
        <span class="meta">${esc(c.role)}</span>
        ${host}${c.link ? linkPill(c.link, c.host || 'them') : ''}
        <span class="grow"></span>
        <span class="via" title="${esc((VIA[c.via] || VIA.official)[1])}">${esc((VIA[c.via] || VIA.official)[0])}</span>
        <button class="btn small danger" data-conn-drop="${esc(c.id)}">${esc(c.dropLabel)}</button>
      </div>
      ${people || (c.role === 'Hosting' ? `<div class="peers">${empty}</div>` : '')}
    </div>`;
}

function renderConnections(rows) {
  $('conn-count').textContent = rows.length ? `${rows.length} open` : '';
  setHtml($('conn-list'), rows.length ? rows.map(connHtml).join('')
    : '<div class="empty">Nothing connected. Whatever you open or join in any tab shows up here.</div>', true);
}

$('conn-list').addEventListener('click', async (e) => {
  const b = e.target.closest('[data-conn-drop]');
  if (!b) return;
  const dropId = b.dataset.connDrop;
  const who = b.dataset.connWho;
  if (who && !await askConfirm(`Disconnect ${who}?`, { title: `Disconnect ${who}?`, ok: 'Disconnect', danger: true })) return;
  post({ cmd: 'conn.drop', id: dropId });
});

/* The VOIP tab's shortcut: send the room to everyone in the hub. */
$('voip-invite-hub').addEventListener('click', () => post({ cmd: 'hub.invite', what: 'voip', to: [] }));

/* ------------------------------------------------------------ file share */

$('share-add-files').addEventListener('click', () => post({ cmd: 'share.addFiles' }));
$('share-add-folder').addEventListener('click', () => post({ cmd: 'share.addFolder' }));
$('share-clear').addEventListener('click', () => post({ cmd: 'share.clear' }));
$('share-start').addEventListener('click', () => post({ cmd: 'share.start' }));
$('share-stop').addEventListener('click', () => post({ cmd: 'share.stop' }));
$('share-done-clear').addEventListener('click', () => post({ cmd: 'share.clearDone' }));
$('pack-guide-toggle').addEventListener('click', () => {
  const open = $('pack-guide').classList.toggle('open');
  $('pack-guide-toggle').setAttribute('aria-expanded', String(open));
});
$('pack-make-btn').addEventListener('click', () => {
  const version = ($('pack-make-ver').value || '').trim() || '1.0';
  const name = ($('pack-make-name').value || '').trim();
  const id = ($('pack-make-id').value || '').trim();
  const ignore = ($('pack-make-ignore').value || '').trim();
  post({ cmd: 'share.createVersionFile', version, name, id, ignore });
});
$('share-packs').addEventListener('click', (e) => {
  const b = e.target.closest('[data-bump-pack]');
  if (b) {
    post({ cmd: 'share.bumpPack', root: b.dataset.bumpPack, version: b.dataset.nextVersion });
  }
});
$('share-files').addEventListener('click', (e) => {
  const b = e.target.closest('[data-remove]');
  if (b) post({ cmd: 'share.remove', id: Number(b.dataset.remove) });
});
$('share-activity').addEventListener('click', (e) => {
  const b = e.target.closest('[data-cancel-xfer]');
  if (b) post({ cmd: 'share.cancelXfer', xfer: Number(b.dataset.cancelXfer) });
});

// The host receives the actual dropped paths; this only lights up the zone.
const drop = $('share-drop');
let dragDepth = 0;
const clearDropHot = () => {
  drop.classList.remove('hot');
  document.querySelector('.dc-app')?.classList.remove('drag-hot');
};
const isFileDrag = (e) => !!(e.dataTransfer && Array.from(e.dataTransfer.types || []).includes('Files'));
window.addEventListener('dragenter', (e) => {
  if (!isFileDrag(e)) return;
  e.preventDefault();
  dragDepth++;
  if (curPage === 'voip' && voipState && (voipState.st === 'starting' || voipState.st === 'live')) {
    document.querySelector('.dc-app')?.classList.add('drag-hot');
  } else {
    drop.classList.add('hot');
    page('files');
  }
});
window.addEventListener('dragleave', () => { if (--dragDepth <= 0) { dragDepth = 0; clearDropHot(); } });
window.addEventListener('dragover', (e) => { if (isFileDrag(e)) e.preventDefault(); });
window.addEventListener('drop', (e) => { e.preventDefault(); dragDepth = 0; clearDropHot(); });

$('recv-connect').addEventListener('click', () => {
  packDeleteChecked.clear();
  post({ cmd: 'recv.connect', code: $('recv-code').value });
});
$('recv-code').addEventListener('keydown', (e) => { if (e.key === 'Enter') $('recv-connect').click(); });
$('recv-stop').addEventListener('click', () => {
  packDeleteChecked.clear();
  post({ cmd: 'recv.stop' });
});
$('recv-refresh').addEventListener('click', () => post({ cmd: 'recv.refresh' }));
$('recv-all').addEventListener('click', () => {
  const deleteRemovedByRoot = {};
  for (const [root, val] of packDeleteChecked.entries()) {
    deleteRemovedByRoot[root] = !!val;
  }
  $('recv-packs').querySelectorAll('[data-pack-del]').forEach((cb) => {
    deleteRemovedByRoot[cb.dataset.packDel] = !!cb.checked;
  });
  post({ cmd: 'recv.getAll', deleteRemovedByRoot });
});
$('recv-open').addEventListener('click', () => post({ cmd: 'recv.openInbox' }));
$('recv-inbox').addEventListener('click', () => post({ cmd: 'recv.openInbox' }));
$('recv-pick-inbox').addEventListener('click', () => post({ cmd: 'downloads.pickInbox' }));
$('recv-reset-inbox').addEventListener('click', () => post({ cmd: 'downloads.resetInbox' }));
$('recv-saved-clear').addEventListener('click', () => post({ cmd: 'recv.clearSaved' }));
$('packs-scan-pc').addEventListener('click', () => post({ cmd: 'packs.scanPc' }));
$('packs-locate-manual').addEventListener('click', () => post({ cmd: 'packs.locateVersionFile' }));
$('tracked-packs').addEventListener('click', (e) => {
  const autoBtn = e.target.closest('[data-tp-autofind]');
  if (autoBtn) { post({ cmd: 'packs.scanPc' }); return; }
  const locBtn = e.target.closest('[data-tp-locate]');
  if (locBtn) { post({ cmd: 'packs.locateVersionFile' }); return; }
  const seedBtn = e.target.closest('[data-tp-seed]');
  if (seedBtn) {
    post({ cmd: 'packs.toggleSeed', key: seedBtn.dataset.tpSeed, autoSeed: seedBtn.dataset.autoSeed !== '1' });
    return;
  }
  const openBtn = e.target.closest('[data-tp-open]');
  if (openBtn) { post({ cmd: 'packs.open', key: openBtn.dataset.tpOpen }); return; }
  const forgetBtn = e.target.closest('[data-tp-forget]');
  if (forgetBtn) { post({ cmd: 'packs.forget', key: forgetBtn.dataset.tpForget }); return; }
  const swBtn = e.target.closest('[data-tp-switch-dir]');
  if (swBtn) { post({ cmd: 'packs.switchDir', key: swBtn.dataset.tpSwitchKey, dir: swBtn.dataset.tpSwitchDir }); }
});
const packDeleteChecked = new Map();
$('recv-packs').addEventListener('change', (e) => {
  const cb = e.target.closest('[data-pack-del]');
  if (cb) packDeleteChecked.set(cb.dataset.packDel, cb.checked);
});
$('recv-packs').addEventListener('click', async (e) => {
  const syncBtn = e.target.closest('[data-sync-pack]');
  if (syncBtn) {
    const root = syncBtn.dataset.syncPack;
    const status = syncBtn.dataset.packStatus;
    const localVer = syncBtn.dataset.localVer;
    const remoteVer = syncBtn.dataset.remoteVer;
    if (status === 'older') {
      const ok = await askConfirm(
        `Your local copy of ${root} is v${localVer}, which is newer than the shared v${remoteVer}. Replace differing files anyway?`,
        { title: 'Sync older version?', ok: 'Sync anyway', danger: true },
      );
      if (!ok) return;
    }
    const deleteRemoved = packDeleteChecked.has(root) ? !!packDeleteChecked.get(root) : true;
    post({ cmd: 'recv.syncPack', root, deleteRemoved });
    return;
  }
  const autoFindBtn = e.target.closest('[data-autofind-pack]');
  if (autoFindBtn) {
    post({ cmd: 'recv.autoFindPack', root: autoFindBtn.dataset.autofindPack });
    return;
  }
  const locateBtn = e.target.closest('[data-locate-pack-ver]');
  if (locateBtn) {
    post({ cmd: 'recv.locatePackVersion', root: locateBtn.dataset.locatePackVer });
    return;
  }
  const pickBtn = e.target.closest('[data-pick-pack-dir]');
  if (pickBtn) {
    post({ cmd: 'recv.pickPackDir', root: pickBtn.dataset.pickPackDir });
    return;
  }
  const openBtn = e.target.closest('[data-open-pack-dir]');
  if (openBtn) {
    post({ cmd: 'recv.openPackDir', root: openBtn.dataset.openPackDir });
  }
});
$('recv-files').addEventListener('click', (e) => {
  const g = e.target.closest('[data-get]');
  if (g) post({ cmd: 'recv.get', id: Number(g.dataset.get) });
  const c = e.target.closest('[data-cancel-recv]');
  if (c) post({ cmd: 'recv.cancel', id: Number(c.dataset.cancelRecv) });
  const r = e.target.closest('[data-reveal]');
  if (r) post({ cmd: 'recv.reveal', id: Number(r.dataset.reveal) });
});
$('recv-saved').addEventListener('click', (e) => {
  const r = e.target.closest('[data-reveal-saved]');
  if (r) post({ cmd: 'recv.revealSaved', id: Number(r.dataset.revealSaved) });
  const cp = e.target.closest('[data-copy-saved]');
  if (cp) post({ cmd: 'recv.copySaved', id: Number(cp.dataset.copySaved) });
  const tg = e.target.closest('[data-toggle-seed]');
  if (tg) post({ cmd: 'swarm.toggleSeed', swarmId: tg.dataset.toggleSeed, paused: tg.dataset.paused !== '1' });
});
$('swarm-seeds').addEventListener('click', (e) => {
  const o = e.target.closest('[data-open-seed]');
  if (o) post({ cmd: 'swarm.openSeed', swarmId: o.dataset.openSeed });
  const cp = e.target.closest('[data-copy-seed]');
  if (cp) post({ cmd: 'swarm.copySeed', swarmId: cp.dataset.copySeed });
  const tg = e.target.closest('[data-toggle-seed]');
  if (tg) post({ cmd: 'swarm.toggleSeed', swarmId: tg.dataset.toggleSeed, paused: tg.dataset.paused !== '1' });
});

const ICON_X = '<svg width="11" height="11" viewBox="0 0 10 10"><path d="M2 2l6 6M8 2L2 8" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/></svg>';
const ICON_DL = '<svg width="13" height="13" viewBox="0 0 16 16" fill="none"><path d="M8 2.5v8M4.6 7.3 8 10.7l3.4-3.4M3 13.5h10" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>';
const ICON_PLAY = '<svg width="13" height="13" viewBox="0 0 16 16" fill="currentColor"><path d="M4.5 2.8v10.4L13 8z"/></svg>';
const ICON_PAUSE = '<svg width="13" height="13" viewBox="0 0 16 16" fill="currentColor"><rect x="4" y="3" width="3" height="10" rx="0.8"/><rect x="9" y="3" width="3" height="10" rx="0.8"/></svg>';
const ICON_COPY_OUT = '<svg width="13" height="13" viewBox="0 0 16 16" fill="none"><rect x="5.5" y="5.5" width="8" height="8" rx="1.4" stroke="currentColor" stroke-width="1.4"/><path d="M10.5 5.5V3.7c0-.7-.5-1.2-1.2-1.2H3.7c-.7 0-1.2.5-1.2 1.2v5.6c0 .7.5 1.2 1.2 1.2h1.8" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/></svg>';
const ICON_FOLDER = '<svg width="13" height="13" viewBox="0 0 16 16" fill="none"><path d="M1.8 4.2c0-.7.5-1.2 1.2-1.2h3l1.5 1.6H13c.7 0 1.2.5 1.2 1.2v6.4c0 .7-.5 1.2-1.2 1.2H3c-.7 0-1.2-.5-1.2-1.2z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/></svg>';

function fmtEta(secs) {
  if (secs == null || !isFinite(secs) || secs <= 0) return '';
  if (secs < 60) return `${secs}s left`;
  const m = Math.floor(secs / 60), s = secs % 60;
  if (m < 60) return s > 0 ? `${m}m ${s}s left` : `${m}m left`;
  const h = Math.floor(m / 60);
  return `${h}h ${m % 60}m left`;
}

function fmtStreams(conns) {
  return conns > 1 ? `${conns} streams` : '';
}

function fmtPeers(peers, directPeers) {
  if (!peers || peers <= 1) return '';
  if (directPeers > 0 && directPeers < peers) return `${peers} peers (${directPeers} direct)`;
  return `${peers} peers`;
}

function fmtPeerList(names, max = 3) {
  if (!Array.isArray(names) || !names.length) return '';
  const list = [];
  const seen = new Set();
  for (const raw of names) {
    const n = String(raw || '').trim();
    if (!n) continue;
    const key = n.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    list.push(n);
  }
  if (!list.length) return '';
  if (list.length <= max) return list.join(', ');
  return `${list.slice(0, max).join(', ')} +${list.length - max} more`;
}

function xferMeta(done, total, spd, conns, eta, peers = 0, directPeers = 0, upSpd = 0, fromPeers = null, uploadTo = null, reusedBytes = 0) {
  const progress = reusedBytes > 0
    ? `${size(done)} of ${size(total)} (${size(reusedBytes)} reused)`
    : `${size(done)} of ${size(total)}`;
  const parts = [progress];
  const upTo = fmtPeerList(uploadTo);
  if (spd) parts.push(upSpd || upTo ? `↓ ${speed(spd)}` : speed(spd));
  if (upSpd && upTo) parts.push(`↑ ${speed(upSpd)} to ${upTo}`);
  else if (upSpd) parts.push(`↑ ${speed(upSpd)}`);
  else if (upTo) parts.push(`seeding to ${upTo}`);
  const fromWho = fmtPeerList(fromPeers);
  if (fromWho) parts.push(`from ${fromWho}`);
  const pr = fmtPeers(peers, directPeers);
  if (pr) parts.push(pr);
  const st = fmtStreams(conns);
  if (st) parts.push(st);
  const et = fmtEta(eta);
  if (et) parts.push(et);
  return parts.join(' · ');
}

function barRowHtml(done, total, retrying = false) {
  const p = pct(done, total);
  return `<div class="bar-row"><div class="bar-wrap live-bar${retrying ? ' retrying' : ''}"><div class="bar" style="width:${p}%"></div></div><span class="xfer-pct">${p}%</span></div>`;
}

function patchFileProgress(msg) {
  const p = pct(msg.done, msg.total);
  if (msg.side === 'share') {
    const row = document.querySelector(`#share-activity [data-xfer="${msg.xfer}"]`);
    if (!row) return;
    const bar = row.querySelector('.bar');
    const wrap = row.querySelector('.bar-wrap');
    const pctEl = row.querySelector('.xfer-pct');
    const metaEl = row.querySelector('.xfer-meta');
    if (bar) bar.style.width = `${p}%`;
    if (wrap) wrap.classList.toggle('retrying', !!msg.retrying);
    if (pctEl) pctEl.textContent = `${p}%`;
    if (metaEl && !msg.retrying) metaEl.textContent = xferMeta(msg.done, msg.total, msg.speed, msg.conns, msg.eta);
  } else if (msg.side === 'recv') {
    const row = document.querySelector(`#recv-files [data-file-id="${msg.id}"]`);
    if (!row) return;
    const bar = row.querySelector('.bar');
    const wrap = row.querySelector('.bar-wrap');
    const pctEl = row.querySelector('.xfer-pct');
    const metaEl = row.querySelector('.file-meta');
    if (bar) bar.style.width = `${p}%`;
    if (wrap) wrap.classList.remove('retrying');
    if (pctEl) pctEl.textContent = `${p}%`;
    if (metaEl) metaEl.textContent = xferMeta(msg.done, msg.total, msg.speed, msg.conns, msg.eta, msg.peers, msg.directPeers, msg.upSpeed, msg.fromPeers, msg.uploadTo, msg.reusedBytes);
  }
}

function packStatusBadge(st) {
  switch (st) {
    case 'unchanged': return '<span class="tag-sm ok file-tag">Unchanged</span>';
    case 'changed': return '<span class="tag-sm info file-tag">Updated</span>';
    case 'new': return '<span class="tag-sm info file-tag">New</span>';
    case 'ignored': return '<span class="tag-sm file-tag">Kept local</span>';
    case 'version': return '<span class="tag-sm info file-tag">Version</span>';
    default: return '';
  }
}

function renderShare(s) {
  const live = s.st === 'live';
  const busy = s.st === 'starting' || live;
  pill('share-pill', 'share', s.st);
  $('share-card').classList.toggle('live', live);
  setHtml($('share-peers'), live ? peersHtml(s.peers, 'Nobody yet. They show up here when they connect.') : '');

  const packs = s.packs || [];
  hide($('share-packs'), !packs.length);
  setHtml($('share-packs'), packs.map((p) => {
    const title = p.name || p.root;
    const badges = [
      `<span class="tag-sm info">v${esc(p.version)}</span>`,
      p.id ? `<span class="tag-sm mono">${esc(p.id)}</span>` : '',
      p.fromZip ? '<span class="tag-sm">from .zip</span>' : '<span class="tag-sm">Versioned folder</span>',
    ].filter(Boolean);
    const bumpBtn = p.canBump
      ? `<button class="btn small ghost" data-bump-pack="${esc(p.root)}" data-next-version="${esc(p.nextVersion)}" title="Update version.kittyconnect in this folder to v${esc(p.nextVersion)}">Bump to v${esc(p.nextVersion)}</button>`
      : '';
    const extra = p.ignore && p.ignore.length ? ` · ignoring ${p.ignore.length} path${p.ignore.length === 1 ? '' : 's'}` : '';
    return `
      <div class="pack-card" data-key="sp-${esc(p.root)}">
        <div class="pack-head">
          <span class="pack-name">${esc(title)}</span>
          ${badges.join('')}
          <span class="grow"></span>
          ${bumpBtn}
        </div>
        <div class="pack-meta">${p.fileCount} file${p.fileCount === 1 ? '' : 's'} · ${size(p.totalSize)}${esc(extra)}${p.fromZip ? ' · receivers sync directly to a folder' : ''}</div>
      </div>`;
  }).join(''), true);

  const totalCount = s.fileCount != null ? s.fileCount : s.files.length;
  const shareRows = s.files.map((f) => `
    <div class="file" data-key="sf-${f.id}">
      <span class="file-ico">${esc(ext(f.name).slice(0, 4))}</span>
      <div class="file-main">
        <span class="file-name" title="${esc(f.name)}">${nameHtml(f.name)}</span>
        <span class="file-meta">${size(f.size)}</span>
      </div>
      <button class="iconbtn danger" data-remove="${f.id}" title="Stop sharing this file">${ICON_X}</button>
    </div>`);
  if (s.filesTruncated) {
    shareRows.push(`
    <div class="file" data-key="sf-trunc">
      <div class="file-main">
        <span class="file-meta">Showing first ${s.files.length.toLocaleString()} of ${totalCount.toLocaleString()} files — all ${totalCount.toLocaleString()} files are included when you share.</span>
      </div>
    </div>`);
  }
  setHtml($('share-files'), shareRows.join(''), true);
  show($('share-files'), totalCount || s.files.length);
  show($('share-foot'), totalCount || s.files.length || s.scanning);
  const scanSuffix = s.scanning ? ' · Scanning…' : '';
  $('share-summary').textContent = `${totalCount.toLocaleString()} file${totalCount === 1 ? '' : 's'} · ${size(s.totalSize)}${scanSuffix}`;

  $('share-code').textContent = s.code || '';
  show($('share-codebox'), live && s.code);

  setHtml($('share-activity'), s.sending.map((t) => {
    const label = t.name.split('/').pop();
    const who = t.peerName ? ` to <b>${esc(t.peerName)}</b>` : '';
    const meta = t.retrying
      ? `Waiting${t.peerName ? ` for ${esc(t.peerName)}` : ''} to reconnect… ${size(t.done)} of ${size(t.total)}`
      : xferMeta(t.done, t.total, t.speed, t.conns, t.eta);
    return `
      <div class="act" data-key="sx-${t.xfer}" data-xfer="${t.xfer}">
        <div class="act-row">
          <span class="act-title">${t.retrying ? 'Paused' : 'Sending'} <b>${esc(label)}</b>${who}</span>
          <span class="grow"></span>
          <button class="iconbtn danger" data-cancel-xfer="${t.xfer}" title="Cancel transfer">${ICON_X}</button>
        </div>
        ${barRowHtml(t.done, t.total, t.retrying)}
        <span class="meta xfer-meta${t.retrying ? ' warn-text' : ''}">${meta}</span>
      </div>`;
  }).join(''), true);

  const completed = s.completed || [];
  hide($('share-done-wrap'), !completed.length);
  $('share-done-count').textContent = completed.length ? `${completed.length}` : '';
  setHtml($('share-done'), completed.map((c, idx) => `
    <div class="file" data-key="sd-${c.id}-${idx}">
      <span class="file-ico ok">${esc(ext(c.name).slice(0, 4))}</span>
      <div class="file-main">
        <span class="file-name" title="${esc(c.name)}">${nameHtml(c.name)}</span>
        <span class="file-meta ok">Downloaded${c.peerName ? ` by ${esc(c.peerName)}` : ''} · ${size(c.size)}</span>
      </div>
    </div>`).join(''), true);

  $('share-error').textContent = s.error;
  show($('share-error'), s.st === 'error' && s.error);
  hide($('share-start'), busy);
  hide($('share-stop'), !busy);
  $('share-sent').textContent = s.sent ? `${s.sent} file${s.sent === 1 ? '' : 's'} sent` : '';
  renderLog('share', s.log);
}

function renderRecvPacks(packs) {
  hide($('recv-packs'), !packs.length);
  if (!packs.length) return;
  setHtml($('recv-packs'), packs.map((p) => {
    const d = p.diff;
    const title = p.name || p.root;
    let cardCls = 'pack-card';
    let verBadge = `<span class="tag-sm info">v${esc(p.version)}</span>`;
    let metaText = `${p.fileCount} file${p.fileCount === 1 ? '' : 's'} · ${size(p.totalSize)}`;
    let missingHtml = '';
    let noteHtml = '';
    let delHtml = '';
    let actionHtml = '';
    let dirHtml = '';

    if (p.error) {
      cardCls += ' warn';
      metaText = p.error;
    } else if (p.unpackingLocal) {
      metaText = 'Unpacking unchanged files from your local .zip (no re-zipping)…';
      actionHtml = '<button class="btn small primary" disabled>Unpacking…</button>';
    } else if (p.syncing) {
      metaText = `Updating pack… ${p.syncRemaining} file${p.syncRemaining === 1 ? '' : 's'} left`;
      actionHtml = '<button class="btn small primary" disabled>Updating…</button>';
    } else if (p.checking || !d) {
      metaText = `Comparing your local files with v${p.version}…`;
      actionHtml = '<button class="btn small" disabled>Checking…</button>';
    } else {
      if (d.status === 'up_to_date') {
        cardCls += ' ok';
        verBadge = `<span class="tag-sm ok">v${esc(d.remoteVersion)} · Up to date</span>`;
      } else if (d.status === 'update') {
        verBadge = d.localVersion
          ? `<span class="tag-sm info">v${esc(d.localVersion)} → v${esc(d.remoteVersion)}</span>`
          : `<span class="tag-sm info">v${esc(d.remoteVersion)} · Update</span>`;
      } else if (d.status === 'repair') {
        cardCls += ' warn';
        verBadge = `<span class="tag-sm warn">v${esc(d.remoteVersion)} · Files differ</span>`;
      } else if (d.status === 'older') {
        cardCls += ' warn';
        verBadge = `<span class="tag-sm warn">v${esc(d.localVersion)} → v${esc(d.remoteVersion)} · Older</span>`;
      } else {
        verBadge = `<span class="tag-sm info">v${esc(d.remoteVersion)} · New pack</span>`;
      }

      if (d.missingPrevDir) {
        cardCls += ' warn';
        missingHtml = `
          <div class="pack-missing-banner">
            <span>Previously at <code>${esc(d.missingPrevDir)}</code>, which isn't there anymore. Did you move it?</span>
            <div class="pack-missing-actions">
              <button class="btn small primary" data-autofind-pack="${esc(p.root)}">Auto-find on PC</button>
              <button class="btn small ghost" data-locate-pack-ver="${esc(p.root)}">Locate version.kittyconnect…</button>
            </div>
          </div>`;
      }

      const parts = [];
      if (d.changedCount) parts.push(`${d.changedCount} changed`);
      if (d.newCount) parts.push(`${d.newCount} new`);
      if (d.removedCount) parts.push(`${d.removedCount} removed`);
      if (d.unchangedCount) parts.push(`${d.unchangedCount} unchanged`);
      if (d.ignoredCount) parts.push(`${d.ignoredCount} kept local`);
      if (d.status === 'up_to_date') {
        metaText = `All ${d.unchangedCount + d.ignoredCount} files match v${d.remoteVersion}. Nothing to download.`;
      } else if (d.savedBytes > 0) {
        metaText = d.downloadBytes > 0
          ? `${parts.join(' · ')} — downloading ${size(d.downloadBytes)}, skipping ${size(d.savedBytes)}`
          : `${parts.join(' · ')} — skipping ${size(d.savedBytes)}`;
      } else {
        metaText = `${parts.join(' · ') || `${p.fileCount} files`} · ${size(d.downloadBytes)}`;
      }

      if (d.localZip && d.localZipUnpackCount > 0) {
        noteHtml = `<div class="pack-note">Found local <code>${esc(d.localZip)}</code> — ${d.localZipUnpackCount} unchanged file${d.localZipUnpackCount === 1 ? '' : 's'} will unpack locally (no re-zipping).</div>`;
      } else if (p.fromZip) {
        noteHtml = '<div class="pack-note">Shared from a <code>.zip</code> — saves directly into this folder (no re-zipping).</div>';
      }

      if (d.removedCount > 0) {
        const checked = packDeleteChecked.has(p.root) ? !!packDeleteChecked.get(p.root) : true;
        const listTitle = (d.removedFiles || []).slice(0, 12).join('\n');
        delHtml = `
          <label class="pack-del-opt" title="${esc(listTitle)}">
            <input type="checkbox" data-pack-del="${esc(p.root)}"${checked ? ' checked' : ''}>
            Remove ${d.removedCount} file${d.removedCount === 1 ? '' : 's'} deleted in v${esc(d.remoteVersion)}
          </label>`;
      }

      dirHtml = `
        <div class="pack-dir">
          <span class="pack-dir-path" title="${esc(d.targetDir)}">${esc(d.targetDir)}</span>
          <button class="btn small ghost" data-locate-pack-ver="${esc(p.root)}" title="Select an existing version.kittyconnect file on your PC">Locate file…</button>
          <button class="btn small ghost" data-pick-pack-dir="${esc(p.root)}" title="Choose where this pack is saved or updated">Choose folder…</button>
          <button class="btn small ghost" data-open-pack-dir="${esc(p.root)}" title="Open this folder">Open</button>
        </div>`;

      const commonAttrs = `data-sync-pack="${esc(p.root)}" data-pack-status="${esc(d.status)}" data-local-ver="${esc(d.localVersion || '')}" data-remote-ver="${esc(d.remoteVersion)}"`;
      if (d.status === 'up_to_date') {
        actionHtml = '<button class="btn small" disabled>Up to date</button>';
      } else if (d.status === 'update') {
        const detail = d.downloadBytes > 0
          ? size(d.downloadBytes)
          : `remove ${d.removedCount} old file${d.removedCount === 1 ? '' : 's'}`;
        actionHtml = `<button class="btn small primary" ${commonAttrs}>Update to v${esc(d.remoteVersion)} (${detail})</button>`;
      } else if (d.status === 'repair') {
        const detail = d.downloadBytes > 0
          ? size(d.downloadBytes)
          : `remove ${d.removedCount} old file${d.removedCount === 1 ? '' : 's'}`;
        actionHtml = `<button class="btn small primary" ${commonAttrs}>Repair (${detail})</button>`;
      } else if (d.status === 'older') {
        actionHtml = `<button class="btn small danger" ${commonAttrs}>Sync older v${esc(d.remoteVersion)} (${size(d.downloadBytes)})</button>`;
      } else {
        actionHtml = `<button class="btn small primary" ${commonAttrs}>Download pack v${esc(d.remoteVersion)} (${size(d.downloadBytes)})</button>`;
      }
    }

    return `
      <div class="${cardCls}" data-key="rp-${esc(p.root)}">
        <div class="pack-head">
          <span class="pack-name">${esc(title)}</span>
          ${verBadge}
          ${p.id ? `<span class="tag-sm mono">${esc(p.id)}</span>` : ''}
          ${p.fromZip ? '<span class="tag-sm">from .zip</span>' : ''}
        </div>
        ${missingHtml}
        ${dirHtml}
        <div class="pack-meta">${esc(metaText)}</div>
        ${noteHtml}
        ${delHtml}
        <div class="pack-actions">${actionHtml}</div>
      </div>`;
  }).join(''), true);
}

function renderTrackedPacks(packs, scanning, scanNote) {
  const scanBtn = $('packs-scan-pc');
  if (scanBtn) {
    scanBtn.disabled = !!scanning;
    scanBtn.textContent = scanning ? 'Scanning…' : 'Scan PC';
  }
  const meta = $('tracked-packs-meta');
  if (meta) {
    const missing = packs.filter((p) => !p.exists).length;
    if (!packs.length) meta.textContent = 'None yet';
    else if (missing) meta.textContent = `${packs.length} (${missing} moved)`;
    else meta.textContent = `${packs.length}`;
  }
  const noteEl = $('tracked-packs-note');
  if (noteEl) {
    noteEl.textContent = scanNote || '';
    hide(noteEl, !scanNote);
  }
  if (!packs.length) {
    setHtml($('tracked-packs'), '<div class="pack-note" data-key="tp-empty">Click <b>Scan PC</b> to auto-find <code>version.kittyconnect</code> folders on your drives (or <b>Locate manually…</b>). Tracked packs auto-update in place and auto-seed to your hub.</div>', true);
    return;
  }
  setHtml($('tracked-packs'), packs.map((p) => {
    const cls = !p.exists ? 'tracked-pack-card missing' : (!p.autoSeed ? 'tracked-pack-card paused' : 'tracked-pack-card');
    let statusTag = '<span class="tag-sm ok">Ready</span>';
    if (!p.exists) {
      statusTag = '<span class="tag-sm warn">Moved / Missing</span>';
    } else if (!p.autoSeed) {
      statusTag = '<span class="tag-sm">Seeding paused</span>';
    } else if (p.indexing) {
      statusTag = '<span class="tag-sm info">Indexing for hub…</span>';
    } else if (p.seedingActive) {
      statusTag = p.seededFiles > 0
        ? `<span class="tag-sm ok">Seeding (${p.seededFiles})</span>`
        : '<span class="tag-sm ok">Auto-seeding</span>';
    }
    const altsHtml = (p.alternates && p.alternates.length)
      ? `<div class="tracked-pack-alts"><span>Also found:</span>${p.alternates.slice(0, 2).map((d) => `<button class="btn small ghost" data-tp-switch-key="${esc(p.key)}" data-tp-switch-dir="${esc(d)}" title="Switch to ${esc(d)}">Use ${esc(d)}</button>`).join('')}</div>`
      : '';
    const actionBtns = !p.exists
      ? `<button class="btn small primary" data-tp-autofind="${esc(p.key)}">Auto-find</button>
         <button class="btn small ghost" data-tp-locate="${esc(p.key)}">Locate…</button>`
      : `<button class="iconbtn" data-tp-seed="${esc(p.key)}" data-auto-seed="${p.autoSeed ? '1' : '0'}" title="${p.autoSeed ? 'Pause hub auto-seeding' : 'Enable hub auto-seeding'}">${p.autoSeed ? ICON_PAUSE : ICON_PLAY}</button>
         <button class="iconbtn" data-tp-open="${esc(p.key)}" title="Open folder">${ICON_FOLDER}</button>`;
    return `
      <div class="${cls}" data-key="tp-${esc(p.key)}">
        <div class="pack-head">
          <span class="pack-name">${esc(p.displayName || p.root)}</span>
          <span class="tag-sm info">v${esc(p.version)}</span>
          ${p.id ? `<span class="tag-sm mono">${esc(p.id)}</span>` : ''}
          ${statusTag}
          <span class="grow"></span>
          ${actionBtns}
          <button class="iconbtn danger" data-tp-forget="${esc(p.key)}" title="Stop tracking (does not delete files)">${ICON_X}</button>
        </div>
        <div class="pack-dir">
          <span class="pack-dir-path" title="${esc(p.dir)}">${esc(p.dir)}</span>
        </div>
        ${altsHtml}
      </div>`;
  }).join(''), true);
}

function renderRecv(r) {
  const on = r.st === 'starting' || r.st === 'live';
  const saved = r.saved || [];
  pill('recv-pill', 'recv', r.reconnecting ? 'starting' : r.st);
  if (r.reconnecting && r.st === 'live') {
    $('recv-pill').querySelector('.pill-text').textContent = 'Reconnecting';
  }
  $('recv-card').classList.toggle('live', r.st === 'live');
  const downloading = r.files.some((f) => ['downloading', 'queued', 'retrying', 'checking'].includes(f.st));
  setHtml($('recv-link'), r.st === 'live'
    ? hostHtml(r.hostName, r.link, { label: 'From', who: 'the sharer' }, downloading ? '' : 'data-recv-retry')
    : '');
  $('recv-code').disabled = on;
  hide($('recv-connect'), on);
  hide($('recv-stop'), !on);
  hide($('recv-refresh'), r.st !== 'live');
  $('recv-refresh').disabled = !!r.refreshing;
  $('recv-error').textContent = r.error;
  show($('recv-error'), r.st === 'error' && r.error);
  $('recv-inbox').textContent = r.inbox;
  $('dl-inbox').textContent = r.inbox;
  $('recv-inbox').title = `Open ${r.inbox}`;
  hide($('recv-reset-inbox'), !r.inboxCustom);
  hide($('dl-reset-inbox'), !r.inboxCustom);

  renderRecvPacks(r.st === 'live' ? (r.packs || []) : []);

  let html = '';
  if (r.st === 'starting') {
    html = '<div class="empty" data-key="re-start">Reaching your friend through TailCat…<br>The first connection can take a few seconds.</div>';
  } else if (r.st === 'live' && !r.files.length) {
    html = '<div class="empty" data-key="re-empty">Connected, but nothing is shared yet.<br>Ask your friend to add files, then press Refresh list.</div>';
  } else {
    html = r.files.map((f) => {
      const dlTitle = f.packStatus === 'changed' ? 'Update' : (f.got ? 'Download again' : 'Download');
      let meta = size(f.size), cls = '', btn = `<button class="iconbtn" data-get="${f.id}" title="${dlTitle}">${ICON_DL}</button>`, bar = '';
      const pTag = f.st === 'idle' && !f.got ? packStatusBadge(f.packStatus) : '';
      if (f.got) { meta = `Downloaded · ${size(f.size)}`; cls = 'ok'; }
      if (f.st === 'queued') {
        meta = 'Waiting…'; cls = '';
        btn = `<button class="iconbtn danger" data-cancel-recv="${f.id}" title="Cancel">${ICON_X}</button>`;
      }
      if (f.st === 'downloading') {
        cls = '';
        meta = xferMeta(f.done, f.total, f.speed, f.conns, f.eta, f.peers, f.directPeers, f.upSpeed, f.fromPeers, f.uploadTo, f.reusedBytes);
        btn = `<button class="iconbtn danger" data-cancel-recv="${f.id}" title="Cancel">${ICON_X}</button>`;
        bar = barRowHtml(f.done, f.total, false);
      }
      if (f.st === 'retrying') {
        meta = f.error || 'Connection dropped. Retrying until cancelled…';
        cls = 'warn-text';
        btn = `<button class="iconbtn danger" data-cancel-recv="${f.id}" title="Cancel">${ICON_X}</button>`;
        bar = barRowHtml(f.done, f.total, true);
      }
      if (f.st === 'checking') {
        meta = 'Checking it matches the sharer\'s copy…'; cls = '';
        btn = `<button class="iconbtn danger" data-cancel-recv="${f.id}" title="Cancel">${ICON_X}</button>`;
      }
      if (f.st === 'error') { meta = f.error; cls = 'bad'; }
      return `
        <div class="file" data-key="rf-${f.id}" data-file-id="${f.id}">
          <span class="file-ico">${esc(ext(f.name).slice(0, 4))}</span>
          <div class="file-main">
            <span class="file-name" title="${esc(f.name)}">${nameHtml(f.name)}${pTag}</span>
            ${bar}
            <span class="file-meta ${cls}">${esc(meta)}</span>
          </div>
          ${btn}
        </div>`;
    }).join('');
  }
  const recvTotalCount = r.fileCount != null ? r.fileCount : r.files.length;
  if (r.st === 'live' && r.filesTruncated) {
    html += `
      <div class="file" data-key="rf-trunc">
        <div class="file-main">
          <span class="file-meta">Showing ${r.files.length.toLocaleString()} of ${recvTotalCount.toLocaleString()} files (active and changed files first) — use the pack card or Update to sync everything.</span>
        </div>
      </div>`;
  }
  setHtml($('recv-files'), html, true);
  show($('recv-files'), html);
  show($('recv-foot'), r.st === 'live' && (recvTotalCount || r.files.length));
  const total = r.totalSize != null ? r.totalSize : r.files.reduce((a, f) => a + f.size, 0);
  $('recv-summary').textContent = `${recvTotalCount.toLocaleString()} file${recvTotalCount === 1 ? '' : 's'} · ${size(total)}`;

  const recvAllBtn = $('recv-all');
  const livePacks = r.st === 'live' ? (r.packs || []) : [];
  if (livePacks.length) {
    const anySyncing = livePacks.some((p) => p.syncing || p.unpackingLocal);
    const anyUpdate = livePacks.some((p) => p.diff && (p.diff.status === 'update' || p.diff.status === 'repair'));
    const allUpToDate = livePacks.every((p) => !p.checking && p.diff && p.diff.status === 'up_to_date')
      && !r.files.some((f) => !f.packStatus);
    if (anySyncing) {
      recvAllBtn.textContent = 'Updating…';
      recvAllBtn.disabled = true;
    } else if (anyUpdate) {
      recvAllBtn.textContent = livePacks.length === 1 ? 'Update' : 'Update all';
      recvAllBtn.disabled = false;
    } else if (allUpToDate) {
      recvAllBtn.textContent = 'Up to date';
      recvAllBtn.disabled = true;
    } else {
      recvAllBtn.textContent = 'Download all';
      recvAllBtn.disabled = false;
    }
  } else {
    recvAllBtn.textContent = 'Download all';
    recvAllBtn.disabled = false;
  }

  hide($('recv-saved-wrap'), !saved.length);
  $('recv-saved-count').textContent = saved.length ? `${saved.length}` : '';
  setHtml($('recv-saved'), saved.map((f) => {
    const to = fmtPeerList(f.uploadTo);
    let stText = f.paused ? 'Seeding paused' : 'Downloaded';
    if (f.seeding) {
      if (to && f.uploadBps) stText = `Seeding to ${to} · ↑ ${speed(f.uploadBps)}`;
      else if (to) stText = `Seeding to ${to}`;
      else if (f.uploadBps) stText = `Seeding · ↑ ${speed(f.uploadBps)}`;
      else stText = 'Seeding';
    }
    const parts = [stText, size(f.size)];
    const seedBtn = f.swarmId
      ? `<button class="iconbtn" data-toggle-seed="${esc(f.swarmId)}" data-paused="${f.paused ? '1' : '0'}" title="${f.paused ? 'Resume seeding to hub' : 'Pause seeding'}">${f.paused ? ICON_PLAY : ICON_PAUSE}</button>`
      : '';
    return `
    <div class="file" data-key="rs-${f.id}">
      <span class="file-ico ok">${esc(ext(f.name).slice(0, 4))}</span>
      <div class="file-main">
        <span class="file-name" title="${esc(f.name)}">${nameHtml(f.name)}</span>
        <span class="file-meta ok">${esc(parts.join(' · '))}</span>
      </div>
      ${seedBtn}
      <button class="iconbtn" data-copy-saved="${f.id}" title="Save a copy to…">${ICON_COPY_OUT}</button>
      <button class="iconbtn" data-reveal-saved="${f.id}" title="Show in folder">${ICON_FOLDER}</button>
    </div>`;
  }).join(''), true);
  renderLog('recv', r.log);
}

function renderSwarm(sw) {
  if (!sw) return;
  if (sw.storage) {
    dl.storage = sw.storage;
    renderDownloadStorage();
  }
  const seeds = sw.seeds || [];
  const activeCount = seeds.filter((s) => s.seeding).length;
  const globalTo = fmtPeerList(sw.uploadTo);
  const uploadingNow = !!(sw.uploadBps || globalTo);

  const seedCard = $('seed-card');
  const seedPill = $('seed-pill');
  if (seedPill) {
    let pCls = 'off', pText = 'Off';
    if (uploadingNow) { pCls = 'live'; pText = 'Uploading'; }
    else if (activeCount > 0 && sw.active) { pCls = 'live'; pText = 'Seeding'; }
    else if (seeds.length > 0 && !sw.active) { pCls = 'off'; pText = 'Hub offline'; }
    else if (seeds.length > 0) { pCls = 'off'; pText = 'Paused'; }
    seedPill.className = `pill ${pCls}`;
    seedPill.querySelector('.pill-text').textContent = pText;
  }
  if (seedCard) seedCard.classList.toggle('live', uploadingNow || (activeCount > 0 && !!sw.active));

  const metaParts = [];
  if (seeds.length) metaParts.push(`${activeCount}/${seeds.length} active`);
  if (sw.uploadBps && globalTo) metaParts.push(`↑ ${speed(sw.uploadBps)} to ${globalTo}`);
  else if (sw.uploadBps) metaParts.push(`↑ ${speed(sw.uploadBps)}`);
  else if (globalTo) metaParts.push(`to ${globalTo}`);
  if (sw.uploadedBytes) metaParts.push(`↑ ${size(sw.uploadedBytes)} shared`);
  $('swarm-seeds-meta').textContent = metaParts.join(' · ');
  $('swarm-seeds-count').textContent = seeds.length ? `${seeds.length}` : '';

  hide($('swarm-seeds-empty'), seeds.length > 0);
  hide($('swarm-seeds'), !seeds.length);
  if (!seeds.length) return;

  // Put actively uploading files at the very top so you can immediately see what is uploading and to whom.
  const ordered = [...seeds].sort((a, b) => {
    const aUp = (a.uploadBps > 0 || (a.uploadTo && a.uploadTo.length)) ? 1 : 0;
    const bUp = (b.uploadBps > 0 || (b.uploadTo && b.uploadTo.length)) ? 1 : 0;
    if (bUp !== aUp) return bUp - aUp;
    if (b.uploadBps !== a.uploadBps) return (b.uploadBps || 0) - (a.uploadBps || 0);
    if (!!b.uploadedBytes !== !!a.uploadedBytes) return (b.uploadedBytes ? 1 : 0) - (a.uploadedBytes ? 1 : 0);
    return (b.uploadedBytes || 0) - (a.uploadedBytes || 0);
  });

  setHtml($('swarm-seeds'), ordered.map((s) => {
    const to = fmtPeerList(s.uploadTo);
    const uploading = !!(s.uploadBps || to);
    const parts = [size(s.size)];
    if (s.source === 'room') parts.push('Room');
    if (s.seeding) {
      if (to && s.uploadBps) parts.push(`Seeding to ${to} · ↑ ${speed(s.uploadBps)}`);
      else if (to) parts.push(`Seeding to ${to}`);
      else if (s.uploadBps) parts.push(`Seeding · ↑ ${speed(s.uploadBps)}`);
      else parts.push('Seeding');
    } else if (s.paused) {
      parts.push('Paused');
    } else {
      parts.push('Idle');
    }
    if (s.uploadedBytes) parts.push(`↑ ${size(s.uploadedBytes)}`);
    return `
      <div class="file${uploading ? ' seed-uploading' : ''}" data-key="sw-${esc(s.swarmId)}">
        <span class="file-ico${s.seeding ? ' ok' : ''}">${esc(ext(s.name).slice(0, 4))}</span>
        <div class="file-main">
          <span class="file-name" title="${esc(s.name)}">${nameHtml(s.name)}</span>
          <span class="file-meta${s.seeding ? ' ok' : ''}">${esc(parts.join(' · '))}</span>
        </div>
        <button class="iconbtn" data-toggle-seed="${esc(s.swarmId)}" data-paused="${s.paused ? '1' : '0'}" title="${s.paused ? 'Resume seeding' : 'Pause seeding'}">${s.paused ? ICON_PLAY : ICON_PAUSE}</button>
        <button class="iconbtn" data-copy-seed="${esc(s.swarmId)}" title="Save a copy to…">${ICON_COPY_OUT}</button>
        <button class="iconbtn" data-open-seed="${esc(s.swarmId)}" title="Show in folder">${ICON_FOLDER}</button>
      </div>`;
  }).join(''), true);
}

/* ------------------------------------------------------------------ ports */

$('host-start').addEventListener('click', () => { pfFrom = 'manual'; post({ cmd: 'port.host', ports: $('host-ports').value, proto: pickedProto.host }); });
$('host-ports').addEventListener('keydown', (e) => { if (e.key === 'Enter') $('host-start').click(); });
document.querySelectorAll('[data-preset]').forEach((b) => {
  b.addEventListener('click', () => {
    const input = $('host-ports');
    if (input.disabled) return;
    const list = input.value.split(/[\s,;]+/).filter(Boolean);
    if (!list.includes(b.dataset.preset)) list.push(b.dataset.preset);
    // Each game's own kind; next to ports of another kind, Both covers them all.
    const want = b.dataset.presetProto || 'tcp';
    setProto('host', list.length === 1 || pickedProto.host === want ? want : 'both');
    input.value = list.join(', ');
  });
});

/* Each open port set and each joined one is its own entry in the lists below
   the forms, with its own status, code, log and Stop. */
const openLogs = new Set();
let lastHosts = 0, lastJoins = 0, lastGameHosts = 0, lastGameJoins = 0;
/* Which Port Forward view the last Host/Join press came from, so its error shows there. */
let pfFrom = 'manual';

function sessLog(id, lines) {
  const last = lines.length ? lines[lines.length - 1].replace(/^#\s*/, '') : 'Nothing yet';
  return `
    <div class="logbox${openLogs.has(id) ? ' open' : ''}" data-sess-log="${id}">
      <button class="log-toggle">
        <svg class="chev" width="10" height="10" viewBox="0 0 10 10" fill="none"><path d="M2 3.5 5 6.5 8 3.5" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/></svg>
        <span class="log-label">TailCat log</span>
        <span class="log-last">${esc(last)}</span>
      </button>
      <div class="log-body">${lines.length ? lines.map(esc).join('\n') : '<span class="meta">TailCat output shows up here.</span>'}</div>
    </div>`;
}

function sessHead(title, kind, st, stopAttr, link = '') {
  const [cls, text] = PILL[kind][st] || PILL[kind].off;
  const stop = st === 'error' ? 'Remove' : (kind === 'host' || kind === 'mount' ? 'Stop' : 'Disconnect');
  return `
    <div class="sess-head">
      <span class="sess-title">${title}</span>
      <span class="pill ${cls}"><span class="dot"></span><span class="pill-text">${text}</span></span>
      ${st === 'live' ? link : ''}
      <span class="grow"></span>
      <button class="btn small ${st === 'error' ? 'ghost' : 'danger'}" ${stopAttr}>${stop}</button>
    </div>`;
}

const PROTO = { tcp: 'TCP', udp: 'UDP', both: 'TCP + UDP' };

function portList(ports, proto) {
  return `Port${ports.length === 1 ? '' : 's'} <b>${ports.join(', ')}</b> <span class="tag-sm">${PROTO[proto] || PROTO.tcp}</span>`;
}

/* The TCP / UDP / Both buttons of the two manual forms. */
const pickedProto = { host: 'tcp', join: 'tcp' };
function setProto(form, proto) {
  pickedProto[form] = proto;
  document.querySelectorAll(`#${form}-proto .seg-btn`).forEach((b) => {
    b.classList.toggle('on', b.dataset.proto === proto);
    b.setAttribute('aria-checked', String(b.dataset.proto === proto));
  });
}
for (const form of ['host', 'join']) {
  $(`${form}-proto`).addEventListener('click', (e) => {
    const b = e.target.closest('[data-proto]');
    if (b) setProto(form, b.dataset.proto);
  });
}

/* One open port (manual) or game server, with its code, who's connected, and
   for Minecraft what friends see. */
function hostCard(h) {
  const g = h.game ? gameInfo(h.game) : null;
  const title = g ? `${esc(g.name)} · port <b>${h.ports[0]}</b>` : portList(h.ports, h.proto);
  // A manual port's code can carry its port numbers, so they fill in when
  // your friend joins (the checkbox, remembered on this PC).
  const withPorts = !g && inclPorts && h.code;
  const code = withPorts ? `kitty:port${h.proto === 'udp' || h.proto === 'both' ? `.${h.proto}` : ''}:${h.ports.join(',')}:${h.code}` : h.code;
  const hint = g
    ? 'Send this code to your friends. They paste it in Port Forward → Game servers → Join.'
    : withPorts
      ? `Send this code to your friend. The port numbers${h.proto === 'udp' || h.proto === 'both' ? ` and ${PROTO[h.proto]}` : ''} are in it.`
      : `Send this code and port ${h.ports.join(', ')} to your friend.${h.proto === 'udp' || h.proto === 'both' ? ` They pick ${h.proto === 'udp' ? 'UDP' : 'Both'} when they join.` : ''}`;
  return `
    <div class="sess${h.st === 'live' ? ' live' : ''}">
      ${sessHead(title, 'host', h.st, `data-stop-host="${h.key}"`)}
      ${h.st === 'starting' ? '<p class="meta">Getting a code from TailCat…</p>' : ''}
      ${h.st === 'live' && h.code ? `
        <div class="sess-code">
          <code class="code">${esc(code)}</code>
          <div class="row">
            <button class="btn small primary" data-copytext="${esc(code)}" data-code="1">Copy code</button>
            ${g ? '' : `<label class="inclports" title="Puts the port numbers in the code, so they fill in by themselves when your friend joins">
              <input type="checkbox" data-incl-ports${inclPorts ? ' checked' : ''}> Include port numbers</label>`}
            <span class="meta">${hint}</span>
          </div>
        </div>` : ''}
      ${h.st === 'live' && h.lanNote ? `<p class="okline">${esc(h.lanNote)}</p>` : ''}
      ${h.st === 'live' ? peersHtml(h.peers, 'Nobody has joined yet. Everyone who does shows up here.') : ''}
      ${h.warn && h.st !== 'error' ? `<p class="warn on">${esc(h.warn)}</p>` : ''}
      ${h.st === 'error' && h.error ? `<p class="err on">${esc(h.error)}</p>` : ''}
      ${sessLog(`h${h.key}`, h.log)}
    </div>`;
}

/* "Include port numbers", remembered on this PC. */
let inclPorts = false;
try { inclPorts = localStorage.getItem('kc-incl-ports') === '1'; } catch (_) { /* no storage */ }
let shownHosts = [], shownHostError = '';

function renderHosts(hosts, error) {
  shownHosts = hosts;
  shownHostError = error;
  const manual = hosts.filter((h) => !h.game && !h.mount);
  const games = hosts.filter((h) => h.game);
  $('host-error').textContent = pfFrom === 'manual' ? error : '';
  show($('host-error'), pfFrom === 'manual' && error);
  $('game-host-error').textContent = pfFrom === 'games' ? error : '';
  show($('game-host-error'), pfFrom === 'games' && error);
  if (manual.length > lastHosts) $('host-ports').value = '';
  if (games.length > lastGameHosts) document.querySelectorAll('#game-list .input.port').forEach((i) => { i.value = ''; });
  lastHosts = manual.length;
  lastGameHosts = games.length;
  const count = (list) => (list.length ? `${list.filter((h) => h.st === 'live').length} open` : '');
  $('host-count').textContent = count(manual);
  $('game-host-count').textContent = count(games);
  setHtml($('host-list'), manual.length ? manual.map(hostCard).join('')
    : '<div class="empty">No ports open. Open one above and it shows up here with its code.</div>');
  setHtml($('game-host-list'), games.length ? games.map(hostCard).join('')
    : '<div class="empty">Not hosting a game. Press Host next to one above.</div>');
}

/* Join: each port typed gets a row where the local port can be changed (if
   that number is busy here). A kitty:port code fills the ports in, and picks
   TCP, UDP or Both. */
$('join-code').addEventListener('input', () => {
  const m = /kitty:port(?:\.(udp|both))?:([\d,]+):/.exec($('join-code').value);
  if (m && !$('join-ports').value.trim()) $('join-ports').value = m[2].split(',').join(', ');
  if (m) setProto('join', m[1] || 'tcp');
  renderMaps();
});
$('join-ports').addEventListener('input', renderMaps);
['join-code', 'join-ports'].forEach((id) => $(id).addEventListener('keydown', (e) => { if (e.key === 'Enter') $('join-start').click(); }));

function joinPorts() {
  const out = [];
  for (const t of $('join-ports').value.split(/[\s,;]+/)) {
    const p = Number(t);
    if (Number.isInteger(p) && p > 0 && p < 65536 && !out.includes(p)) out.push(p);
  }
  return out;
}

function renderMaps() {
  const old = {};
  document.querySelectorAll('#join-maps input').forEach((i) => { old[i.dataset.remote] = i.value; });
  const ports = joinPorts();
  $('join-maps').innerHTML = ports.map((p) => `
    <div class="map">
      <span>Their port <b>${p}</b></span>
      <span class="arrow">→</span>
      <span>your port</span>
      <input class="input small" data-remote="${p}" value="${esc(old[p] || p)}" inputmode="numeric">
    </div>`).join('');
}

$('join-start').addEventListener('click', () => {
  const locals = [...document.querySelectorAll('#join-maps input')].map((i) => Number(i.value) || 0);
  pfFrom = 'manual';
  post({ cmd: 'port.join', code: $('join-code').value, ports: joinPorts().join(','), locals, proto: pickedProto.join, lan: $('join-lan').checked });
});
function sessClick(e) {
  const t = e.target;
  const pr = t.closest('[data-peer-retry]');
  if (pr) return post({ cmd: 'peer.retry', id: pr.dataset.peerRetry });
  const jr = t.closest('[data-join-retry]');
  if (jr) return post({ cmd: 'port.retry', key: Number(jr.dataset.joinRetry) });
  const sh = t.closest('[data-stop-host]');
  if (sh) return post({ cmd: 'port.hostStop', key: Number(sh.dataset.stopHost) });
  const sj = t.closest('[data-stop-join]');
  if (sj) return post({ cmd: 'port.joinStop', key: Number(sj.dataset.stopJoin) });
  const c = t.closest('[data-copytext]');
  if (c) {
    copyCode(c.dataset.copytext, !!c.dataset.code);
    c.classList.add('flash');
    setTimeout(() => c.classList.remove('flash'), 700);
    return;
  }
  const lt = t.closest('.log-toggle');
  if (lt) {
    const box = lt.closest('[data-sess-log]');
    box.classList.toggle('open');
    const key = box.dataset.sessLog;
    if (box.classList.contains('open')) openLogs.add(key); else openLogs.delete(key);
  }
}
['host-list', 'join-list'].forEach((id) => $(id).addEventListener('click', sessClick));
$('host-list').addEventListener('change', (e) => {
  if (!e.target.matches('[data-incl-ports]')) return;
  inclPorts = e.target.checked;
  try { localStorage.setItem('kc-incl-ports', inclPorts ? '1' : '0'); } catch (_) { /* no storage */ }
  renderHosts(shownHosts, shownHostError);
});

/* One joined port set or game server: where to connect, and for Minecraft
   whether the host's world is showing under LAN. */
function joinCard(j) {
  const g = j.game ? gameInfo(j.game) : null;
  const title = g ? `${esc(g.name)}` : portList(j.maps.map((m) => m.remote), j.proto);
  const host = j.hostName ? esc(j.hostName) : 'your friend';
  let body = '';
  if (j.st === 'live') {
    const addrs = j.maps.map((m) => `
        <div class="addr">
          <code>127.0.0.1:${m.local}</code>
          <span class="meta">${g ? (g.lan ? 'or add it as a server by this address' : `connect ${esc(g.name)} to this address`) : `their port ${m.remote}`}${j.lan ? ` · also this PC's network IP, port ${m.local}` : ''}</span>
          <button class="btn small" data-copytext="127.0.0.1:${m.local}">Copy</button>
        </div>`).join('');
    if (g && g.lan) {
      body = j.worlds.length
        ? j.worlds.map((w) => `<p class="okline">Open <b>Multiplayer</b> in Minecraft: \u201c${esc(w.motd)}\u201d is under LAN. Join it from there.</p>`).join('')
        : `<p class="meta">Waiting for ${host} to open their world to LAN. It shows up in your Multiplayer screen as soon as they do.</p>`;
    }
    body += addrs;
  }
  return `
    <div class="sess${j.st === 'live' ? ' live' : ''}">
      ${sessHead(title, 'join', j.st, `data-stop-join="${j.key}"`, hostHtml(j.hostName, j.link, { label: 'Host', who: 'your friend' }, `data-join-retry="${j.key}"`))}
      ${j.st === 'starting' ? '<p class="meta">Reaching your friend through TailCat…</p>' : ''}
      ${j.st === 'unreachable' ? '<p class="warn on">Can\'t reach your friend. Check the code, and that they still have the port open. Portside keeps trying.</p>' : ''}
      ${body}
      ${j.st === 'error' && j.error ? `<p class="err on">${esc(j.error)}</p>` : ''}
      ${sessLog(`j${j.key}`, j.log)}
    </div>`;
}

function renderJoins(joins, error) {
  const manual = joins.filter((j) => !j.game && !j.mount);
  const games = joins.filter((j) => j.game);
  $('join-error').textContent = pfFrom === 'manual' ? error : '';
  show($('join-error'), pfFrom === 'manual' && error);
  $('game-join-error').textContent = pfFrom === 'games' ? error : '';
  show($('game-join-error'), pfFrom === 'games' && error);
  if (manual.length > lastJoins) {
    $('join-code').value = '';
    $('join-ports').value = '';
    renderMaps();
  }
  if (games.length > lastGameJoins) $('game-code').value = '';
  lastJoins = manual.length;
  lastGameJoins = games.length;
  const count = (list) => (list.length ? `${list.filter((j) => j.st === 'live').length} connected` : '');
  $('join-count').textContent = count(manual);
  $('game-join-count').textContent = count(games);
  setHtml($('join-list'), manual.length ? manual.map(joinCard).join('')
    : '<div class="empty">Not connected to any ports. Paste a code above to join one.</div>');
  setHtml($('game-join-list'), games.length ? games.map(joinCard).join('')
    : '<div class="empty">Not in any game. Paste a game code above to join.</div>');
}

/* ----------------------------------------------------------- game servers */

/* One-click games, all on TCP. Minecraft also
   gets its LAN discovery carried through the tunnel (`lan` in the app). */
const GAMES = [
  { id: 'minecraft', name: 'Minecraft: Java Edition', short: 'MC', port: 25565, h: 110, lan: true,
    desc: 'Open your world to LAN on this port. Friends see it under LAN in Multiplayer.' },
  { id: 'terraria', name: 'Terraria / tModLoader', short: 'TR', port: 7777, h: 150,
    desc: 'Host &amp; Play in Terraria. Friends join via IP with the address they get.' },
  { id: 'starbound', name: 'Starbound', short: 'SB', port: 21025, h: 265,
    desc: 'Run your server, then friends join by the address they get.' },
  { id: 'vintagestory', name: 'Vintage Story', short: 'VS', port: 42420, h: 30,
    desc: 'Run your server, then friends join by the address they get.' },
];

function gameInfo(id) {
  return GAMES.find((g) => g.id === id) || { id, name: id, short: id.slice(0, 2).toUpperCase(), port: 0, h: 210, desc: '' };
}

$('game-list').innerHTML = GAMES.map((g) => `
  <div class="game">
    <span class="game-ico" style="--h:${g.h}">${g.short}</span>
    <div class="game-main">
      <span class="game-name">${esc(g.name)}</span>
      <span class="game-desc">${g.desc}</span>
    </div>
    <input class="input small port" data-game-port="${g.id}" inputmode="numeric" maxlength="5" placeholder="${g.port}" title="Port (${g.port} unless you change it)">
    <button class="btn small primary" data-game-host="${g.id}">Host</button>
  </div>`).join('');

$('game-list').addEventListener('click', (e) => {
  const b = e.target.closest('[data-game-host]');
  if (!b) return;
  const g = gameInfo(b.dataset.gameHost);
  const input = document.querySelector(`[data-game-port="${g.id}"]`);
  pfFrom = 'games';
  post({ cmd: 'game.host', game: g.id, port: input.value.trim() || String(g.port) });
});
$('game-list').addEventListener('keydown', (e) => {
  const i = e.target.closest('[data-game-port]');
  if (i && e.key === 'Enter') document.querySelector(`[data-game-host="${i.dataset.gamePort}"]`).click();
});
$('game-join').addEventListener('click', () => {
  pfFrom = 'games';
  post({ cmd: 'game.join', code: $('game-code').value });
});
$('game-code').addEventListener('keydown', (e) => { if (e.key === 'Enter') $('game-join').click(); });
['game-host-list', 'game-join-list'].forEach((id) => $(id).addEventListener('click', sessClick));

/* Port Forward opens on a choice between game servers and manual; the arrow
   goes back to it. */
function pfView(name) {
  for (const v of ['home', 'games', 'manual']) hide($(`pf-${v}`), v !== name);
  hide($('pf-back'), name === 'home');
  $('pf-title').textContent = { home: 'Port Forward', games: 'Game servers', manual: 'Manual port forward' }[name];
  pfFrom = name === 'home' ? pfFrom : name;
}
document.querySelectorAll('[data-pf]').forEach((b) => b.addEventListener('click', () => pfView(b.dataset.pf)));
$('pf-back').addEventListener('click', () => pfView('home'));

function renderPfCounts(hosts, joins) {
  const sum = (h, j) => [h.length && `${h.length} hosting`, j.length && `${j.length} joined`].filter(Boolean).join(' · ');
  $('pf-games-count').textContent = sum(hosts.filter((h) => h.game), joins.filter((j) => j.game));
  $('pf-manual-count').textContent = sum(hosts.filter((h) => !h.game && !h.mount), joins.filter((j) => !j.game && !j.mount));
}

/* ------------------------------------------------------------------- voip */

// Rooms use the name picked when the app opened (the chip, top right).
let voipKind = 'temporary';
document.querySelectorAll('#voip-kind .seg-btn').forEach((b) => b.addEventListener('click', () => setVoipKind(b.dataset.kind)));
function setVoipKind(kind) {
  voipKind = kind;
  document.querySelectorAll('#voip-kind .seg-btn').forEach((b) => {
    b.classList.toggle('on', b.dataset.kind === kind);
    b.setAttribute('aria-checked', String(b.dataset.kind === kind));
  });
  $('voip-kind-desc').textContent = kind === 'saved'
    ? 'Saved to one of your hubs for as long as the hub lasts. Its messages are kept on each member\'s PC, encrypted with their own password, and anyone in the hub can open it again.'
    : 'Nothing is kept: everything stays in memory and is gone when the room ends.';
}
setVoipKind('temporary');
$('voip-host').addEventListener('click', () => {
  if (voipKind === 'saved') return openHist('new');
  post({ cmd: 'voip.host', room: $('voip-room-name').value.trim() || 'Hangout' });
});
$('voip-retry').addEventListener('click', () => post({ cmd: 'voip.retry' }));
$('voip-find-cancel').addEventListener('click', () => post({ cmd: 'voip.findCancel' }));
$('voip-finding').addEventListener('click', (e) => {
  const b = e.target.closest('[data-voip-find-join]');
  if (b) post({ cmd: 'voip.findJoin', code: b.dataset.voipFindJoin });
});
$('voip-move-now').addEventListener('click', () => post({ cmd: 'voip.moveNow' }));
$('voip-join').addEventListener('click', () => {
  post({ cmd: 'voip.join', code: $('voip-code').value });
});
$('voip-code').addEventListener('keydown', (e) => { if (e.key === 'Enter') $('voip-join').click(); });
$('voip-room-name').addEventListener('keydown', (e) => { if (e.key === 'Enter') $('voip-host').click(); });
$('voip-leave').addEventListener('click', () => {
  hide($('voip-invite-modal'), true);
  post({ cmd: 'voip.leave' });
});

let voipState = null;
let activeTextChannel = 1;
let voipCenterView = 'chat'; // 'chat' | 'stage'
let voipMembersOpen = true;
let voipReplyTo = null; // { id, name, text }
let voipEditingId = null;
let voipLastGen = null;
let voipLastTypingSent = 0;
let voipSearchQuery = '';
let voipEmojiTarget = null; // { kind: 'composer' } | { kind: 'react', channel, id }
let voipDevKind = null; // 'input' | 'output'
let voipTcMode = null; // { action: 'add' } | { action: 'edit', id }
let voipVcMode = null; // { action: 'add' } | { action: 'edit', id }
const voipSeenMsg = new Map(); // channelId -> max seen message id
const voipTyping = new Map(); // `${ch}:${id}` -> { channel, name, until }

const VOIP_PILL = { starting: ['busy', 'Connecting'], live: ['ok', 'Connected'] };
const ICON_MIC = '<svg width="16" height="16" viewBox="0 0 16 16" fill="none"><rect x="5.5" y="1.5" width="5" height="8.5" rx="2.5" stroke="currentColor" stroke-width="1.45"/><path d="M3 7.5a5 5 0 0 0 10 0M8 12.5v2" stroke="currentColor" stroke-width="1.45" stroke-linecap="round"/></svg>';
const ICON_MUTED = '<svg width="15" height="15" viewBox="0 0 16 16" fill="none"><rect x="5.5" y="1.5" width="5" height="8.5" rx="2.5" stroke="currentColor" stroke-width="1.45"/><path d="M3 7.5a5 5 0 0 0 10 0M8 12.5v2M2 2l12 12" stroke="currentColor" stroke-width="1.45" stroke-linecap="round"/></svg>';
const ICON_HEADPHONE = '<svg width="16" height="16" viewBox="0 0 16 16" fill="none"><path d="M2.5 10V8a5.5 5.5 0 0 1 11 0v2" stroke="currentColor" stroke-width="1.45"/><rect x="1.8" y="9.5" width="3" height="4.5" rx="1.2" stroke="currentColor" stroke-width="1.45"/><rect x="11.2" y="9.5" width="3" height="4.5" rx="1.2" stroke="currentColor" stroke-width="1.45"/></svg>';
const ICON_DEAF = '<svg width="15" height="15" viewBox="0 0 16 16" fill="none"><path d="M2.5 10V8a5.5 5.5 0 0 1 11 0v2" stroke="currentColor" stroke-width="1.45"/><rect x="1.8" y="9.5" width="3" height="4.5" rx="1.2" stroke="currentColor" stroke-width="1.45"/><rect x="11.2" y="9.5" width="3" height="4.5" rx="1.2" stroke="currentColor" stroke-width="1.45"/><path d="M2 2l12 12" stroke="currentColor" stroke-width="1.45" stroke-linecap="round"/></svg>';
const ICON_VC_SPEAKER = '<svg width="16" height="16" viewBox="0 0 16 16" fill="none"><path d="M2.5 6h2.5l3.5-3v10l-3.5-3H2.5z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><path d="M11 5.5a3.5 3.5 0 0 1 0 5M12.8 3.8a6 6 0 0 1 0 8.4" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/></svg>';
const ICON_CROWN = '<svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor" aria-label="Host"><path d="M2 12.2 1.2 5l3.5 2.7L8 3.2l3.3 4.5L14.8 5 14 12.2H2z"/></svg>';
const ICON_INVITE_SM = '<svg width="13" height="13" viewBox="0 0 20 20" fill="none"><circle cx="8" cy="6.5" r="3" stroke="currentColor" stroke-width="1.7"/><path d="M2.5 16.5c0-2.8 2.4-4.5 5.5-4.5s5.5 1.7 5.5 4.5M15.5 6.5v5M13 9h5" stroke="currentColor" stroke-width="1.7" stroke-linecap="round"/></svg>';
const ICON_GEAR_SM = '<svg width="13" height="13" viewBox="0 0 16 16" fill="none"><path d="M13.2 8H15M2.8 8H1M10.6 12.5l.9 1.56M5.4 3.5l-.9-1.56M10.6 3.5l.9-1.56M5.4 12.5l-.9 1.56" stroke="currentColor" stroke-width="2" stroke-linecap="butt"/><circle cx="8" cy="8" r="3.8" stroke="currentColor" stroke-width="2.1"/></svg>';
const ICON_PENCIL_SM = '<svg width="13" height="13" viewBox="0 0 16 16" fill="none"><path d="M11.4 2.2 13.8 4.6 5.6 12.8 2.5 13.5l.7-3.1 8.2-8.2z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/></svg>';
const ICON_REPLY_SM = '<svg width="14" height="14" viewBox="0 0 16 16" fill="none"><path d="M6.5 4 2.5 7.5 6.5 11M3 7.5h6.5a4 4 0 0 1 4 4V13" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>';
const ICON_PIN_SM = '<svg width="13" height="13" viewBox="0 0 16 16" fill="none"><path d="M6 1.8h4l-.6 4 2.6 2.4v1.3H4V8.2l2.6-2.4zM8 9.5v4.7" stroke="currentColor" stroke-width="1.45" stroke-linejoin="round" stroke-linecap="round"/></svg>';
const ICON_TRASH_SM = '<svg width="13" height="13" viewBox="0 0 16 16" fill="none"><path d="M3 4.5h10M6 4.5V3a1 1 0 0 1 1-1h2a1 1 0 0 1 1 1v1.5M4.5 4.5l.6 8.5a1 1 0 0 0 1 .9h3.8a1 1 0 0 0 1-.9l.6-8.5" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"/></svg>';
const ICON_EYE = '<svg width="13" height="13" viewBox="0 0 16 16" fill="none"><path d="M1.5 8s2.4-4.5 6.5-4.5S14.5 8 14.5 8 12.1 12.5 8 12.5 1.5 8 1.5 8z" stroke="currentColor" stroke-width="1.4"/><circle cx="8" cy="8" r="2" fill="currentColor"/></svg>';

const QUICK_EMOJIS = ['👍', '😂', '❤️', '🔥'];
const EMOJI_PALETTE = [
  '😀', '😂', '🥹', '😍', '😎', '🤔', '😭', '🤯',
  '👍', '👎', '👏', '🙌', '🙏', '🔥', '💯', '✨',
  '❤️', '🧡', '💛', '💚', '💙', '💜', '🎉', '🎊',
  '🎮', '🕹️', '🎧', '🎤', '🖥️', '⚡', '🚀', '🏆',
  '💀', '👀', '🫡', '🤝', '🫶', '😈', '🤡', '🐱',
  '✅', '❌', '⚠️', '📌', '💬', '📎', '🔊', '🛡️',
];

function initials(name) {
  const parts = String(name || '?').trim().split(/\s+/);
  return ((parts[0] || '?')[0] + (parts.length > 1 ? parts[parts.length - 1][0] : '')).toUpperCase();
}

/* Profile pictures: ours, and room members' by id. They come sealed to
   this PC alone (the host can't see them); only plain JPEG base64 gets here. */
let myPic = '';
let pics = {};
function picOf(id) {
  if (id == null) return '';
  return voipState && id === voipState.me ? myPic : (pics[id] || '');
}
function picUrl(b64) {
  return b64 && /^[A-Za-z0-9+/=]+$/.test(b64) ? `url(data:image/jpeg;base64,${b64})` : '';
}
// Added to an avatar's style: the picture over the initials.
function picStyle(id) {
  const u = picUrl(picOf(id));
  return u ? `;background-image:${u};background-size:cover;background-position:center;color:transparent` : '';
}
function setPicEl(el, b64) {
  const u = picUrl(b64);
  el.style.backgroundImage = u;
  el.style.backgroundSize = u ? 'cover' : '';
  el.style.backgroundPosition = u ? 'center' : '';
  el.style.color = u ? 'transparent' : '';
}

function hue(name) {
  let h = 0;
  for (const c of String(name || '')) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  return 195 + (h % 140);
}

function channelName(v, id) {
  const c = (v.channels || []).find((x) => x.id === id);
  return c ? c.name : 'General';
}

function textChannels(v) {
  return v.textChannels && v.textChannels.length ? v.textChannels : [{ id: 1, name: 'general', topic: '' }];
}

/* A conversation is a text channel (its id) or the DMs with someone (minus
   their id): activeTextChannel holds either. */
function convOf(m) { return m.dm != null ? -m.dm : (m.channel || 1); }
function convTarget(conv = activeTextChannel) { return conv < 0 ? { dm: -conv } : { channel: conv }; }

function activeChannelObj(v) {
  if (activeTextChannel < 0) {
    const peer = -activeTextChannel;
    const m = v.members.find((x) => x.id === peer);
    return { id: activeTextChannel, dm: peer, name: m ? m.name : 'Left the room', topic: '', ttl: (v.dmTimers || {})[peer] || 0, gone: !m };
  }
  const list = textChannels(v);
  return list.find((c) => c.id === activeTextChannel) || list[0];
}

/* "5 minutes", "1 hour"...: a disappearing messages timer. */
function timerText(ttl) {
  return { 30: '30 seconds', 300: '5 minutes', 3600: '1 hour', 86400: '24 hours', 604800: '7 days' }[ttl] || `${ttl} seconds`;
}

/* How long a disappearing message has left. */
function leftText(expires) {
  const s = Math.max(0, expires - Math.floor(Date.now() / 1000));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.ceil(s / 60)}m`;
  if (s < 86400) return `${Math.ceil(s / 3600)}h`;
  return `${Math.ceil(s / 86400)}d`;
}

/* The people we have DMs with (or are writing to now), newest first. */
function dmPeers(v) {
  const last = new Map();
  for (const m of v.chat) if (m.dm != null) last.set(m.dm, Math.max(last.get(m.dm) || 0, m.id || 0));
  if (activeTextChannel < 0 && !last.has(-activeTextChannel)) last.set(-activeTextChannel, Infinity);
  return [...last.entries()].sort((a, b) => b[1] - a[1]).map(([id]) => id);
}

/* Opens the DMs with someone. */
function openDm(id) {
  if (!voipState || id === voipState.me) return;
  selectTextChannel(-id);
}

function time(ts) {
  const d = new Date(ts * 1000);
  return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
}

function fullTime(ts) {
  const d = new Date(ts * 1000);
  const now = new Date();
  const sameDay = d.toDateString() === now.toDateString();
  const t = d.toLocaleTimeString([], { hour: 'numeric', minute: '2-digit' });
  return sameDay ? `Today at ${t}` : `${d.toLocaleDateString([], { month: 'short', day: 'numeric' })} ${t}`;
}

/* Safe Discord-style markdown formatting: HTML-escapes everything first, then
   formats fenced code blocks, inline code, bold, italic, strike and @mentions. */
function formatMarkdown(raw, members) {
  if (!raw) return '';
  const blocks = [];
  let s = String(raw).replace(/```(?:\w*\n)?([\s\S]*?)```/g, (_, code) => {
    const idx = blocks.push(`<pre class="dc-codeblock">${esc(code.replace(/\n$/, ''))}</pre>`) - 1;
    return `\u0000B${idx}\u0000`;
  });
  s = esc(s);
  const inlines = [];
  s = s.replace(/`([^`\n]+)`/g, (_, code) => {
    const idx = inlines.push(`<code class="dc-inline-code">${code}</code>`) - 1;
    return `\u0000I${idx}\u0000`;
  });
  s = s.replace(/\*\*([^*\n]+)\*\*/g, '<strong>$1</strong>');
  s = s.replace(/(^|[^*])\*([^*\n]+)\*(?!\*)/g, '$1<em>$2</em>');
  s = s.replace(/~~([^~\n]+)~~/g, '<del>$1</del>');
  // Highlight @everyone and @MemberName mentions
  const names = ['everyone', 'here', ...(members || []).map((m) => m.name)].filter(Boolean);
  if (names.length) {
    const pat = names
      .slice()
      .sort((a, b) => b.length - a.length)
      .map((n) => esc(n).replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))
      .join('|');
    s = s.replace(new RegExp(`@(${pat})(?=\\b|\\s|$|[.,!?:;])`, 'gi'), '<span class="dc-mention">@$1</span>');
  }
  s = s.replace(/\u0000I(\d+)\u0000/g, (_, i) => inlines[Number(i)] || '');
  s = s.replace(/\u0000B(\d+)\u0000/g, (_, i) => blocks[Number(i)] || '');
  return s;
}

/* Sharers' latest previews (blob URLs), sent by the room every few seconds. */
const memberThumbs = new Map();
function onMemberThumb(msg) {
  const old = memberThumbs.get(msg.id);
  if (old) URL.revokeObjectURL(old);
  if (msg.img) memberThumbs.set(msg.id, URL.createObjectURL(new Blob([unb64(msg.img)], { type: 'image/jpeg' })));
  else memberThumbs.delete(msg.id);
  if (voipState) renderVoip(voipState);
}

/* Voice Stage participant tile */
function tile(m, v, speaking) {
  const you = m.id === v.me;
  const icons = m.deaf ? `<span class="ico" title="Deafened">${ICON_DEAF}</span>` : m.muted || m.smuted ? `<span class="ico" title="${m.smuted ? 'Muted by the host' : 'Muted'}">${ICON_MUTED}</span>` : '';
  const top = [];
  if (m.screen) top.push('<span class="tag-sm live">LIVE</span>');
  if (m.host) top.push(`<span class="dc-crown" title="Room Host">${ICON_CROWN}</span>`);
  top.push('<span class="grow"></span>');
  const watching = (v.watching || []).includes(m.id);
  if (m.screen && !you) {
    top.push(`<button class="btn small ${watching ? '' : 'primary'}" data-watch="${m.id}">${watching ? 'Watching' : 'Watch'}</button>`);
  }
  const thumb = m.screen && memberThumbs.get(m.id);
  const seen = m.screen ? `<span class="tile-viewers" title="${m.watchers || 0} watching">${ICON_EYE}${m.watchers || 0}</span>` : '';
  return `
    <div class="tile${thumb ? ' has-thumb' : ''}" data-member="${m.id}" style="--h:${hue(m.name)}" title="Right-click for options">
      ${thumb ? `<img class="tile-thumb" src="${thumb}" alt="">` : ''}
      <div class="tile-top">${top.join('')}</div>
      ${seen}
      <span class="avatar${speaking.includes(m.id) ? ' speaking' : ''}" style="--h:${hue(m.name)}${picStyle(m.id)}">${esc(initials(m.name))}</span>
      <span class="tile-name"><span>${esc(m.name)}${you ? ' (you)' : ''}</span>${icons}</span>
    </div>`;
}

function setVoipView(mode) {
  voipCenterView = mode === 'stage' ? 'stage' : 'chat';
  if (voipState) renderVoip(voipState);
}

function selectTextChannel(chId) {
  activeTextChannel = chId;
  voipCenterView = 'chat';
  voipEditingId = null;
  if (voipReplyTo && voipReplyTo.channel !== chId) clearReply();
  if (voipState) {
    const msgs = voipState.chat.filter((m) => convOf(m) === chId);
    const maxId = msgs.reduce((a, m) => Math.max(a, m.id || 0), 0);
    voipSeenMsg.set(chId, maxId);
  }
  chatPinned = true;
  post({ cmd: 'voip.selectTextChannel', ...convTarget(chId) });
  if (voipState) renderVoip(voipState);
  renderTyping();
  $('voip-text').focus();
}

function setReply(msg) {
  voipReplyTo = { id: msg.id, channel: convOf(msg), name: msg.name, text: msg.text || (msg.file ? `Attachment: ${msg.file.name}` : '') };
  $('voip-reply-who').textContent = msg.name;
  $('voip-reply-preview').textContent = voipReplyTo.text;
  hide($('voip-reply-bar'), false);
  $('voip-text').focus();
}

function clearReply() {
  voipReplyTo = null;
  hide($('voip-reply-bar'), true);
}

function renderChannelTree(v, speaking) {
  const tcs = textChannels(v);
  if (activeTextChannel > 0 && !tcs.some((c) => c.id === activeTextChannel)) activeTextChannel = tcs[0].id;
  // Mark active channel as read
  const activeMsgs = v.chat.filter((m) => convOf(m) === activeTextChannel);
  const activeMax = activeMsgs.reduce((a, m) => Math.max(a, m.id || 0), 0);
  if (voipCenterView === 'chat') voipSeenMsg.set(activeTextChannel, activeMax);

  hide($('voip-tc-add'), !v.isHost || v.st !== 'live' || tcs.length >= 12);
  setHtml($('voip-tchannels'), tcs.map((c) => {
    const active = voipCenterView === 'chat' && c.id === activeTextChannel;
    const seen = voipSeenMsg.get(c.id);
    const unread = !active && seen != null
      ? v.chat.filter((m) => convOf(m) === c.id && !m.system && (m.id || 0) > seen).length
      : 0;
    const editBtn = v.isHost
      ? `<button type="button" class="dc-ch-act" data-tc-edit="${c.id}" title="Edit Channel">${ICON_GEAR_SM}</button>`
      : '';
    return `
      <div class="dc-ch-item${active ? ' active' : ''}${unread ? ' unread' : ''}" data-tc="${c.id}" title="${esc(c.topic || `#${c.name}`)}">
        <span class="dc-ch-ico">#</span>
        <span class="dc-ch-name">${esc(c.name)}</span>
        ${c.ttl ? `<span class="dc-ch-timer" title="Disappearing messages: ${timerText(c.ttl)}">⏱</span>` : ''}
        ${unread ? `<span class="dc-unread-pill">${unread > 99 ? '99+' : unread}</span>` : ''}
        <span class="dc-ch-acts">
          <button type="button" class="dc-ch-act" data-ch-invite="1" title="Invite People">${ICON_INVITE_SM}</button>
          ${editBtn}
        </span>
      </div>`;
  }).join(''));

  // Direct messages: sealed between the two of you.
  const peers = dmPeers(v);
  hide($('voip-dm-cat'), !peers.length);
  setHtml($('voip-dms'), peers.map((id) => {
    const m = v.members.find((x) => x.id === id);
    const name = m ? m.name : ((v.chat.find((x) => x.dm === id && x.from === id) || {}).name || 'Someone');
    const conv = -id;
    const active = voipCenterView === 'chat' && conv === activeTextChannel;
    const seen = voipSeenMsg.get(conv) ?? 0;
    const unread = !active ? v.chat.filter((x) => x.dm === id && !x.system && x.from !== v.me && (x.id || 0) > seen).length : 0;
    return `
      <div class="dc-ch-item dc-dm-item${active ? ' active' : ''}${unread ? ' unread' : ''}${m ? '' : ' gone'}" data-tc="${conv}" title="${m ? `Direct messages with ${esc(name)} (end-to-end encrypted)` : `${esc(name)} left the room`}">
        <span class="avatar small" style="--h:${hue(name)}${m ? picStyle(id) : ''}">${esc(initials(name))}</span>
        <span class="dc-ch-name">${esc(name)}</span>
        ${(v.dmTimers || {})[id] ? '<span class="dc-ch-timer" title="Disappearing messages">⏱</span>' : ''}
        ${unread ? `<span class="dc-unread-pill">${unread > 99 ? '99+' : unread}</span>` : ''}
      </div>`;
  }).join(''));

  const vcs = v.channels && v.channels.length ? v.channels : [{ id: 1, name: 'General' }];
  hide($('voip-vc-add'), !v.isHost || v.st !== 'live' || vcs.length >= 8);
  const mine = v.channel || 1;
  setHtml($('voip-vchannels'), vcs.map((c) => {
    const people = v.members.filter((m) => m.voice && (m.channel || 1) === c.id);
    const here = v.inVoice && c.id === mine;
    const activeStage = voipCenterView === 'stage' && here;
    const editBtn = v.isHost
      ? `<button type="button" class="dc-ch-act" data-vc-edit="${c.id}" title="Edit Voice Channel">${ICON_GEAR_SM}</button>`
      : '';
    const nested = people.length ? `<div class="dc-vc-members">${people.map((m) => {
      const icons = m.deaf ? `<span class="ico" title="Deafened">${ICON_DEAF}</span>`
        : m.muted || m.smuted ? `<span class="ico" title="${m.smuted ? 'Muted by host' : 'Muted'}">${ICON_MUTED}</span>` : '';
      const watching = (v.watching || []).includes(m.id);
      const live = m.screen
        ? `<button type="button" class="dc-vc-live${watching ? ' watching' : ''}" data-watch="${m.id}" title="${watching ? 'Watching stream' : `Watch ${esc(m.name)}'s stream`}">LIVE</button>`
        : '';
      return `
        <div class="dc-vc-member" data-member="${m.id}" title="Right-click for options">
          <span class="avatar${speaking.includes(m.id) ? ' speaking' : ''}" style="--h:${hue(m.name)}${picStyle(m.id)}">${esc(initials(m.name))}</span>
          <span class="dc-vc-mname">${esc(m.name)}</span>
          ${icons}${live}
        </div>`;
    }).join('')}</div>` : '';
    return `
      <div class="dc-vc-group">
        <div class="dc-ch-item${here ? ' in-vc' : ''}${activeStage ? ' active' : ''}" data-vc="${c.id}" title="${here ? 'Open Voice & Streams view' : `Join ${esc(c.name)}`}">
          <span class="dc-ch-ico">${ICON_VC_SPEAKER}</span>
          <span class="dc-ch-name">${esc(c.name)}</span>
          <span class="dc-ch-acts">
            <button type="button" class="dc-ch-act" data-ch-invite="1" title="Invite People">${ICON_INVITE_SM}</button>
            ${editBtn}
          </span>
        </div>
        ${nested}
      </div>`;
  }).join(''));
}

function renderDock(v, speaking) {
  hide($('voip-voice-panel'), !v.inVoice);
  if (v.inVoice) {
    const stateEl = $('voip-vp-state');
    const lbl = $('voip-vp-label');
    if (v.media === 'failed') {
      stateEl.className = 'dc-vp-state bad';
      lbl.textContent = 'UDP Tunnel Failed';
    } else if (v.media === 'lost' || v.media === 'connecting') {
      stateEl.className = 'dc-vp-state warn';
      lbl.textContent = v.media === 'lost' ? 'Reconnecting UDP…' : 'Connecting Voice…';
    } else {
      stateEl.className = 'dc-vp-state';
      lbl.textContent = 'Voice Connected';
    }
    $('voip-vc-sub').textContent = `${channelName(v, v.channel || 1)} / ${v.room || 'Room'}`;
    $('voip-ns-quick').classList.toggle('on', vs.noiseSuppression !== false);
    $('voip-stage-toggle').classList.toggle('on', voipCenterView === 'stage');
    const sharingNow = ss.running || v.sharingNative;
    hide($('ss-stop-dock'), !sharingNow);
  }
  hide($('voip-meterrow'), !v.inVoice);

  const meName = v.name || myName || 'You';
  $('voip-me-avatar').textContent = initials(meName);
  $('voip-me-avatar').style.setProperty('--h', hue(meName));
  setPicEl($('voip-me-avatar'), myPic);
  $('voip-me-avatar').classList.toggle('speaking', speaking.includes(v.me));
  $('voip-me-name').textContent = meName;
  $('voip-me-status').textContent = v.deaf ? 'Deafened' : v.muted ? 'Muted' : v.inVoice ? 'In voice' : 'Online';

  $('voip-mute').innerHTML = v.muted ? ICON_MUTED : ICON_MIC;
  $('voip-mute').title = v.muted ? 'Unmute microphone' : 'Mute microphone';
  $('voip-mute-wrap').classList.toggle('active', !!v.muted);

  $('voip-deaf').innerHTML = v.deaf ? ICON_DEAF : ICON_HEADPHONE;
  $('voip-deaf').title = v.deaf ? 'Undeafen' : 'Deafen';
  $('voip-deaf-wrap').classList.toggle('active', !!v.deaf);

  // Sync Voice Stage floating bar buttons
  hide($('voip-voice-join'), v.inVoice || v.st !== 'live');
  hide($('voip-stage-leave'), !v.inVoice);
  hide($('voip-stage-mute'), !v.inVoice);
  hide($('voip-stage-deaf'), !v.inVoice);
  $('voip-stage-mute').innerHTML = v.muted ? ICON_MUTED : ICON_MIC;
  $('voip-stage-mute').classList.toggle('active', !!v.muted);
  $('voip-stage-deaf').innerHTML = v.deaf ? ICON_DEAF : ICON_HEADPHONE;
  $('voip-stage-deaf').classList.toggle('active', !!v.deaf);
  const sharingNow = ss.running || v.sharingNative;
  $('voip-stage-share').classList.toggle('active-live', !!sharingNow);
  $('voip-stage-share').title = sharingNow ? 'Stop Sharing Screen' : 'Share Your Screen';
}

function renderMessages(v, chObj) {
  const list = $('voip-chat');
  // Do not clobber an active inline message edit while the user is typing in it
  if (voipEditingId != null && list.querySelector('.dc-edit-input') === document.activeElement) return;

  const chId = chObj.id;
  const msgs = v.chat.filter((m) => convOf(m) === chId);
  // A saved room: what's kept from before (the room's own copy shows as usual).
  const hist = !chObj.dm && v.activeTextChannel === chId ? (v.history || []) : [];
  const editChBtn = v.isHost && !chObj.dm
    ? `<button type="button" class="dc-edit-ch-btn" data-tc-edit="${chId}">${ICON_PENCIL_SM}<span>Edit Channel</span></button>`
    : '';
  const topicText = chObj.topic ? ` ${esc(chObj.topic)}` : '';
  const timerNote = chObj.ttl ? `<p class="dc-e2e-note">⏱ Disappearing messages are on: new messages go after ${timerText(chObj.ttl)}, for everyone.</p>` : '';
  const timers = (v.timers && v.timers.length ? v.timers : [0, 300, 3600, 86400, 604800]).slice().sort((a, b) => a - b);
  const welcome = chObj.dm ? `
    <div class="dc-welcome">
      <div class="dc-welcome-badge">🔒</div>
      <h2>${esc(chObj.name)}</h2>
      <p>This is the start of your direct messages with <b>${esc(chObj.name)}</b>. They're end-to-end encrypted:
        only the two of you can read them, not the host or anyone else. They last while you're both in the room.</p>
      ${chObj.gone ? '<p class="dc-e2e-note">They left the room, so you can\'t write to them here any more.</p>' : `
      <p class="dc-e2e-note"><button type="button" class="dc-link-btn" data-verify="${chObj.dm}">Check your safety code</button> with them to be sure nobody's in the middle.</p>
      <label class="dc-dm-timer">Disappearing messages
        <select class="input" id="voip-dm-timer" data-dm-timer="${chObj.dm}">
          ${timers.map((t) => `<option value="${t}"${t === chObj.ttl ? ' selected' : ''}>${t ? timerText(t) : 'Off'}</option>`).join('')}
        </select>
      </label>`}
      ${timerNote}
    </div>
    ${msgs.length ? '<div class="dc-welcome-rule"></div>' : ''}` : `
    <div class="dc-welcome">
      <div class="dc-welcome-badge">#</div>
      <h2>Welcome to #${esc(chObj.name)}!</h2>
      <p>This is the start of the #${esc(chObj.name)} channel.${topicText}</p>
      <p class="dc-e2e-note">🔒 End-to-end encrypted: only the people in this room can read it, not the host's PC.</p>
      ${histNoteHtml(v, chObj)}
      ${timerNote}
      ${editChBtn}
    </div>
    ${msgs.length || hist.length ? '<div class="dc-welcome-rule"></div>' : ''}`;

  const memberById = new Map(v.members.map((m) => [m.id, m]));
  let prev = null;
  // Saved messages and this session's in one timeline, by time (each shows
  // in the reader's own time zone; they're kept in UTC).
  const timeline = hist.concat(msgs).map((m, i) => [m, i]).sort((a, b) => (a[0].ts - b[0].ts) || (a[1] - b[1])).map((x) => x[0]);
  const sameAuthor = (a, b) => (a.hist || b.hist ? a.name === b.name : a.from === b.from);
  const rows = timeline.map((m) => {
    if (m.hist) {
      const g = !!(prev && !prev.system && sameAuthor(prev, m) && !m.replyUid && (m.ts - prev.ts) < 300);
      prev = m;
      return histRow(v, m, g);
    }
    if (m.system) {
      prev = null;
      return `
        <div class="dc-msg system" id="dc-msg-${m.id || 0}">
          <span class="dc-sys-ico">→</span>
          <span>${esc(m.text)}</span>
          <span class="dc-msg-time">${time(m.ts)}</span>
        </div>`;
    }
    const grouped = !!(prev && !prev.system && sameAuthor(prev, m) && !m.replyTo && (m.ts - prev.ts) < 300);
    prev = m;
    const author = memberById.get(m.from);
    const isHostAuthor = author && author.host;
    const mine = m.from === v.me;
    const canDelete = mine || (v.isHost && m.dm == null);
    const pinned = m.pinned === true;

    const replyHtml = m.replyTo ? `
      <div class="dc-reply-ref" data-jump-msg="${m.replyTo}">
        <span class="dc-reply-author">@${esc(m.replyAuthor || 'Someone')}</span>
        <span class="dc-reply-text">${esc(m.replyText || 'Message')}</span>
      </div>` : '';

    const reactionsObj = m.reactions && typeof m.reactions === 'object' ? m.reactions : null;
    const reactionEntries = reactionsObj ? Object.entries(reactionsObj).filter(([, arr]) => Array.isArray(arr) && arr.length) : [];
    const reactionsHtml = reactionEntries.length ? `
      <div class="dc-reactions">
        ${reactionEntries.map(([emoji, ids]) => {
          const reacted = ids.includes(v.me);
          const who = ids.map((id) => (memberById.get(id) || {}).name || 'Member').join(', ');
          return `<button type="button" class="dc-react-chip${reacted ? ' mine' : ''}" data-react-id="${m.id}" data-react-emoji="${esc(emoji)}" title="${esc(who)}"><span>${esc(emoji)}</span><span class="dc-react-cnt">${ids.length}</span></button>`;
        }).join('')}
        <button type="button" class="dc-react-add" data-react-pick="${m.id}" title="Add reaction">+</button>
      </div>` : '';

    const bodyHtml = voipEditingId === m.id
      ? `<form class="dc-edit-form" data-edit-form="${m.id}">
           <input type="text" class="dc-edit-input" value="${esc(m.text || '')}" maxlength="2000" autocomplete="off">
           <span class="dc-edit-hint">escape to <a data-edit-cancel="1">cancel</a> • enter to <a data-edit-save="${m.id}">save</a></span>
         </form>`
      : m.locked
        ? `<div class="dc-msg-body dc-locked">🔒 ${author ? 'Waiting for the key to open this message…' : 'Sent before you came by someone who has left, so it can\'t be opened.'}</div>`
        : (m.text ? `<div class="dc-msg-body">${formatMarkdown(m.text, v.members)}${m.edited ? '<span class="dc-edited">(edited)</span>' : ''}</div>` : '');
    const leftHtml = m.expires ? `<span class="dc-msg-left" title="Disappears ${fullTime(m.expires)}">⏱ ${leftText(m.expires)}</span>` : '';

    const actions = m.id ? `
      <div class="dc-msg-actions">
        ${QUICK_EMOJIS.map((em) => `<button type="button" class="dc-act-btn" data-react-id="${m.id}" data-react-emoji="${em}" title="React ${em}">${em}</button>`).join('')}
        <button type="button" class="dc-act-btn" data-react-pick="${m.id}" title="Add Reaction">+</button>
        <button type="button" class="dc-act-btn" data-msg-reply="${m.id}" title="Reply">${ICON_REPLY_SM}</button>
        <button type="button" class="dc-act-btn" data-msg-pin="${m.id}" data-pinned="${pinned ? '1' : '0'}" title="${pinned ? 'Unpin Message' : 'Pin Message'}">${ICON_PIN_SM}</button>
        ${mine ? `<button type="button" class="dc-act-btn" data-msg-edit="${m.id}" title="Edit Message">${ICON_PENCIL_SM}</button>` : ''}
        ${canDelete ? `<button type="button" class="dc-act-btn danger" data-msg-del="${m.id}" title="Delete Message">${ICON_TRASH_SM}</button>` : ''}
      </div>` : '';

    return `
      <div class="dc-msg${grouped ? ' grouped' : ' first'}${m.replyTo ? ' has-reply' : ''}" id="dc-msg-${m.id || 0}" data-msg-id="${m.id || 0}">
        ${actions}
        ${replyHtml}
        ${grouped
          ? `<span class="dc-gutter-time">${time(m.ts)}</span>`
          : `<span class="avatar dc-msg-av" data-member="${m.from}" style="--h:${hue(m.name)}${(v.members || []).some((x) => x.id === m.from) ? picStyle(m.from) : ''}">${esc(initials(m.name))}</span>
             <div class="dc-msg-head">
               <span class="dc-msg-name" data-member="${m.from}" style="--h:${hue(m.name)}">${esc(m.name)}</span>
               ${isHostAuthor ? '<span class="dc-msg-host">Host</span>' : ''}
               <span class="dc-msg-time">${fullTime(m.ts)}</span>
               ${pinned ? '<span class="dc-msg-pin" title="Pinned message">📌</span>' : ''}
               ${leftHtml}
             </div>`}
        ${grouped && leftHtml ? `<div class="dc-msg-leftrow">${leftHtml}</div>` : ''}
        ${bodyHtml}
        ${m.file && !m.locked ? attachmentHtml(m.file, v, mine ? null : m.name) : ''}
        ${reactionsHtml}
      </div>`;
  }).join('');

  setHtml(list, welcome + rows);
  fillChatImages(list, v.gen);
  if (voipEditingId != null) {
    const inp = list.querySelector('.dc-edit-input');
    if (inp) { inp.focus(); inp.setSelectionRange(inp.value.length, inp.value.length); }
  } else if (chatPinned) {
    list.scrollTop = list.scrollHeight;
  }
}

function renderMembersSidebar(v, speaking) {
  const mv = v.mv || {};
  const connecting = new Map((mv.connecting || []).map((c) => [c.id, c]));
  const settled = v.members.filter((m) => !connecting.has(m.id));
  const inVoice = settled.filter((m) => m.voice);
  const online = settled.filter((m) => !m.voice);
  const waiting = v.members.filter((m) => connecting.has(m.id));

  /* Direct or Relay, with the ping each person's app reports (never an address). */
  const netTag = (m) => {
    if (m.host || !m.path || m.path === 'unknown') return '';
    const label = m.path === 'direct' ? 'Direct' : 'Relay';
    const tip = m.path === 'direct' ? 'Connected to the room directly (peer to peer)' : 'Connected to the room through a TailCat relay';
    return `<span class="dc-net-tag ${m.path}" title="${tip}">${label}${m.rtt != null ? ` · ${m.rtt} ms` : ''}</span>`;
  };

  const row = (m) => {
    const you = m.id === v.me;
    const watching = (v.watching || []).includes(m.id);
    const wait = connecting.get(m.id);
    const icons = m.deaf ? `<span class="ico" title="Deafened">${ICON_DEAF}</span>`
      : m.muted || m.smuted ? `<span class="ico" title="${m.smuted ? 'Muted by host' : 'Muted'}">${ICON_MUTED}</span>` : '';
    let sub = '';
    if (wait) sub = wait.slow ? 'Having trouble connecting' : 'Connecting…';
    else if (m.screen) sub = `Streaming${m.screen.label ? ` ${m.screen.label}` : ''}`;
    else if (m.voice) sub = `In ${channelName(v, m.channel || 1)}`;
    const crown = m.host ? `<span class="dc-crown" title="Room Host">${ICON_CROWN}</span>` : '';
    let action = '';
    if (m.screen && !you) {
      action = `<button type="button" class="dc-vc-live${watching ? ' watching' : ''}" data-watch="${m.id}">${watching ? 'Watching' : 'LIVE'}</button>`;
    } else if (!you && !m.voice && v.inVoice && !wait) {
      action = `<button type="button" class="dc-mem-btn ghost" data-ring="${m.id}" title="Ring ${esc(m.name)} into voice">Ring</button>`;
    }
    if (!you && !wait) action += `<button type="button" class="dc-mem-btn ghost" data-dm-open="${m.id}" title="Message ${esc(m.name)} (end-to-end encrypted)">💬</button>`;
    const tag = wait ? '' : netTag(m);
    return `
      <div class="dc-mem-row${wait ? ' connecting' : ''}${wait && wait.slow ? ' slow' : ''}" data-member="${m.id}" title="Right-click for options">
        <span class="dc-av-wrap">
          <span class="avatar${speaking.includes(m.id) ? ' speaking' : ''}" style="--h:${hue(m.name)}${picStyle(m.id)}">${esc(initials(m.name))}</span>
          <span class="dc-status-dot ${wait ? 'idle' : 'online'}"></span>
        </span>
        <div class="dc-mem-info">
          <div class="dc-mem-top">
            <span class="dc-mem-name">${esc(m.name)}</span>
            ${crown}
          </div>
          ${sub || tag ? `<span class="dc-mem-sub">${tag}${sub && tag ? ' ' : ''}${esc(sub)}</span>` : ''}
        </div>
        <span class="dc-mem-right">${icons}${action}</span>
      </div>`;
  };

  const offRow = (o) => `
      <div class="dc-mem-row offline" title="${esc(o.name)} was last here ${agoText(o.ago)}">
        <span class="dc-av-wrap">
          <span class="avatar" style="--h:${hue(o.name)}">${esc(initials(o.name))}</span>
          <span class="dc-status-dot off"></span>
        </span>
        <div class="dc-mem-info">
          <div class="dc-mem-top"><span class="dc-mem-name">${esc(o.name)}</span></div>
          <span class="dc-mem-sub">Last seen ${agoText(o.ago)}</span>
        </div>
      </div>`;

  const groups = [];
  const group = (title, list, fn = row) => {
    if (list.length) groups.push(`<div class="dc-mem-group"><div class="dc-mem-heading">${title} — ${list.length}</div>${list.map(fn).join('')}</div>`);
  };
  group('In Voice', inVoice);
  group('Online', online);
  group('Connecting', waiting);
  group('Offline', mv.offline || [], offRow);
  setHtml($('voip-members'), groups.join(''));
}

function renderDeviceSelects(v) {
  const fill = (sel, list, current) => {
    const names = (list || []).slice();
    const missing = current && names.length && !names.includes(current);
    const opts = ['<option value="">System default</option>', ...names.map((n) => `<option value="${esc(n)}">${esc(n)}</option>`),
      ...(missing ? [`<option value="${esc(current)}">${esc(current)} (not connected)</option>`] : [])].join('');
    if (sel.dataset.opts !== opts) {
      sel.innerHTML = opts;
      sel.dataset.opts = opts;
    }
    sel.value = current || '';
  };
  fill($('vs-in-dev'), v.inputDevices, v.inputDevice);
  fill($('vs-out-dev'), v.outputDevices, v.outputDevice);
}

/* Mute and deafen sounds: whatever changed it (a button, a keybind, the
   overlay, the host), you hear it. */
let lastMuteState = null;
function muteSounds(v) {
  const now = v.inVoice ? { muted: !!v.muted, deaf: !!v.deaf } : null;
  if (now && lastMuteState && vs.muteSounds !== false) {
    if (now.deaf !== lastMuteState.deaf) tones(now.deaf ? SOUND_DEAFEN : SOUND_UNDEAFEN, true);
    else if (now.muted !== lastMuteState.muted) tones(now.muted ? SOUND_MUTE : SOUND_UNMUTE, true);
  }
  lastMuteState = now;
}

function renderVoip(v) {
  voipState = v;
  renderVoiceState(v);
  muteSounds(v);
  mentionPings(v);
  const inRoom = v.st === 'starting' || v.st === 'live';
  $('page-voip').classList.toggle('in-room', inRoom);
  hide($('voip-lobby'), inRoom);
  hide($('voip-room'), !inRoom);
  $('voip-error').textContent = v.error;
  show($('voip-error'), !inRoom && v.error);
  $('voip-notice').textContent = v.notice;
  show($('voip-notice'), !inRoom && v.notice);
  hide($('voip-retry-row'), inRoom || !v.retry);
  const finding = v.mv && v.mv.finding;
  hide($('voip-finding'), inRoom || !finding);
  if (finding) {
    const hits = finding.hits || [];
    const textEl = $('voip-finding-text');
    if (hits.length) {
      hide($('voip-finding-spin'), true);
      textEl.classList.add('okline');
      textEl.textContent = `${finding.room} is already open. Join them:`;
      hide($('voip-finding-hits'), false);
      setHtml($('voip-finding-hits'), hits.map((x) => {
        const detail = x.members != null ? `${x.members} ${x.members === 1 ? 'person' : 'people'}` : 'in the hub';
        return `
          <div class="person">
            <span class="avatar" style="--h:${hue(x.host)}">${esc(initials(x.host))}</span>
            <span class="person-name"><b>${esc(x.host)}</b> has it open <span class="meta">· ${detail}</span></span>
            <span class="grow"></span>
            <button class="btn small primary" data-voip-find-join="${esc(x.code)}">Join</button>
          </div>`;
      }).join(''), true);
      const rem = Math.max(0, (finding.total || 0) - (finding.checked || 0));
      hide($('voip-finding-still'), !finding.running || rem <= 0);
      if (finding.running && rem > 0) $('voip-finding-still').textContent = `Still checking ${rem} more…`;
    } else {
      hide($('voip-finding-spin'), false);
      hide($('voip-finding-hits'), true);
      hide($('voip-finding-still'), true);
      textEl.classList.remove('okline');
      const prog = finding.total ? ` (${finding.checked || 0} of ${finding.total})` : '';
      textEl.textContent = finding.follow
        ? `The host left ${finding.room}. Looking for where it carries on…${prog}`
        : `Looking for whoever has ${finding.room} open…${prog}`;
    }
  }
  if (!inRoom) {
    voipLastGen = null;
    voipCenterView = 'chat';
    voipSearchQuery = '';
    $('voip-search').value = '';
    hide($('voip-search-clear'), true);
    hide($('voip-search-panel'), true);
    clearReply();
    closeAllVoipPopovers();
    return;
  }

  // Fresh room session: initialize read markers for existing history so old history isn't marked unread.
  if (voipLastGen !== v.gen) {
    voipLastGen = v.gen;
    activeTextChannel = v.activeDm ? -v.activeDm : (v.activeTextChannel || 1);
    voipCenterView = 'chat';
    voipSeenMsg.clear();
    voipTyping.clear();
    clearReply();
    if (activeTextChannel < 0) activeTextChannel = 1;
    for (const c of textChannels(v)) {
      const maxId = v.chat.filter((m) => convOf(m) === c.id).reduce((a, m) => Math.max(a, m.id || 0), 0);
      voipSeenMsg.set(c.id, maxId);
    }
  }

  const roomName = v.room || (v.mode === 'host' ? 'Opening room…' : 'Joining room…');
  $('voip-room-title').textContent = roomName;
  $('voip-search').placeholder = `Search ${roomName}`;
  hide($('voip-starting-banner'), v.st === 'live');
  if (v.st === 'starting') $('voip-starting-text').textContent = v.mode === 'host' ? 'Opening room via TailCat…' : 'Connecting via TailCat…';

  // Dropdown host-only visibility
  const savedHandover = v.mode === 'host' && v.hist && v.hist.room && v.members.length > 1;
  $('voip-dd-leave').textContent = v.mode === 'host' && !savedHandover ? 'End Room' : 'Leave Room';
  hide($('voip-dd-host-sep'), !v.isHost);
  document.querySelectorAll('[data-guild-act="add-tc"], [data-guild-act="add-vc"], [data-guild-act="rename"]').forEach((el) => hide(el, !v.isHost));

  // Invite & Room Connection modal fields (TCP official TailCat + UDP kc-voip)
  const [cls, text] = VOIP_PILL[v.st] || ['busy', 'Connecting'];
  $('voip-pill').className = `pill ${cls}`;
  $('voip-pill').querySelector('.pill-text').textContent = v.st === 'live' && v.mode === 'host' ? 'Hosting' : text;
  setHtml($('voip-link'), v.mode === 'join' && v.st === 'live' ? linkPill(v.link, 'the host') : '');
  const udpMap = { ok: ['ok', v.mode === 'host' ? 'Ready' : 'Connected'], connecting: ['busy', 'Connecting'], lost: ['busy', 'Reconnecting'], failed: ['bad', 'Failed'] };
  const [uCls, uTxt] = udpMap[v.media] || ['busy', 'Connecting'];
  $('voip-udp-pill').className = `pill ${uCls}`;
  $('voip-udp-pill').querySelector('.pill-text').textContent = uTxt;
  setHtml($('voip-media-link'), v.mediaLink ? linkPill(v.mediaLink, 'UDP media') : '');
  $('voip-leave').textContent = v.mode === 'host' && !savedHandover ? 'End room' : 'Leave room';
  $('voip-leave').title = savedHandover ? 'Someone else in the room takes over hosting so everyone stays in' : (v.mode === 'host' ? 'Closes the room for everyone' : '');
  $('voip-room-code').textContent = v.code || '';
  hide($('voip-codebox'), !v.code);

  const speaking = liveSpeaking(v);
  renderChannelTree(v, speaking);
  renderDock(v, speaking);
  renderDeviceSelects(v);
  $('voip-devices').textContent = v.devices || '';

  // Header reflects active view (Text Channel or Voice Stage)
  const chObj = activeChannelObj(v);
  const myChannel = v.channel || 1;
  const anyLive = v.members.some((m) => m.screen);
  const watchingList = (Array.isArray(v.watching) ? v.watching : v.watching != null ? [v.watching] : [])
    .map((id) => v.members.find((m) => m.id === id && m.screen)).filter(Boolean);

  if (voipCenterView === 'stage') {
    $('voip-hdr-icon').innerHTML = ICON_VC_SPEAKER;
    $('voip-ch-title').textContent = channelName(v, myChannel);
    const inChCount = v.members.filter((m) => m.voice && (m.channel || 1) === myChannel).length;
    $('voip-ch-topic').textContent = `${inChCount} in voice · UDP media`;
    hide($('voip-ch-sep'), false);
  } else if (chObj.dm) {
    $('voip-hdr-icon').textContent = '@';
    $('voip-ch-title').textContent = chObj.name;
    $('voip-ch-topic').textContent = `End-to-end encrypted${chObj.ttl ? ` · ⏱ ${timerText(chObj.ttl)}` : ''}`;
    hide($('voip-ch-sep'), false);
  } else {
    $('voip-hdr-icon').textContent = '#';
    $('voip-ch-title').textContent = chObj.name;
    const topic = [chObj.topic, chObj.ttl ? `⏱ ${timerText(chObj.ttl)}` : ''].filter(Boolean).join(' · ');
    $('voip-ch-topic').textContent = topic;
    hide($('voip-ch-sep'), !topic);
  }
  const dmReady = !chObj.dm || (!chObj.gone && ((v.e2e && v.e2e.paired) || []).includes(chObj.dm));
  $('voip-text').placeholder = chObj.dm
    ? (chObj.gone ? `${chObj.name} left the room` : dmReady ? `Message @${chObj.name}` : `Setting up encryption with ${chObj.name}…`)
    : `Message #${chObj.name}`;
  $('voip-text').disabled = v.st !== 'live' || !dmReady;
  $('voip-attach').disabled = v.st !== 'live' || !dmReady;

  hide($('voip-hdr-stage'), !(v.inVoice || anyLive || watchingList.length));
  $('voip-hdr-stage').classList.toggle('on', voipCenterView === 'stage');
  hide($('voip-hdr-live'), !anyLive);

  const pinCount = v.chat.filter((m) => convOf(m) === chObj.id && m.pinned).length;
  hide($('voip-pin-dot'), !pinCount);
  $('voip-hdr-pins').title = pinCount ? `Pinned Messages (${pinCount})` : 'Pinned Messages';

  // Switch between Chat and Stage without detaching #voip-stage
  hide($('voip-chat-view'), voipCenterView !== 'chat');
  $('voip-stage-view').classList.toggle('dc-view-off', voipCenterView !== 'stage');

  // Slim "Watching stream" bar when watching while reading a text channel
  const showWatchBar = voipCenterView === 'chat' && watchingList.length > 0;
  hide($('voip-watching-bar'), !showWatchBar);
  if (showWatchBar) {
    $('voip-watching-text').textContent = watchingList.length === 1
      ? `Watching ${watchingList[0].name}'s screen`
      : `Watching ${watchingList.length} streams`;
  }

  // Inline banners
  $('voip-room-notice').textContent = v.roomNotice || '';
  hide($('voip-room-notice'), !v.roomNotice);
  const moving = v.mv && v.mv.moving;
  hide($('voip-moving'), !moving);
  hide($('voip-move-now'), !(moving && moving.mine));
  if (moving) {
    $('voip-moving-text').textContent = moving.mine
      ? `${moving.host} has this saved room open too. Everyone here moves there at the next quiet moment in voice (or press Move now). Screen shares will need starting again.`
      : `This saved room is joining ${moving.host}'s copy at the next quiet moment in voice. You'll come along automatically.`;
  }
  $('voip-voice-error').textContent = v.voiceError || '';
  hide($('voip-voice-error'), !v.voiceError);
  const mediaText = v.st !== 'live' ? '' : v.mediaError || {
    lost: 'Voice & screen share UDP tunnel lost its connection. Reconnecting… Text chat & file sharing still work.',
    failed: 'Voice & screen share UDP tunnel failed to connect. Text chat & file sharing over TCP still work.',
  }[v.media] || '';
  $('voip-media-state').textContent = mediaText;
  hide($('voip-media-state'), !mediaText);

  renderMessages(v, chObj);
  setHtml($('voip-uploads'), v.uploads.map((u) => u.error
    ? `<div class="upload bad"><span>${esc(u.name)}: ${esc(u.error)}</span></div>`
    : `<div class="upload"><span>Uploading via TailCat TCP: <b>${esc(u.name)}</b></span><span class="meta">${u.size ? `${pct(u.sent, u.size)}%` : '…'}</span>
         <div class="bar-wrap"><div class="bar" style="width:${pct(u.sent, u.size || 1)}%"></div></div></div>`).join(''));

  renderScreen(v);
  applySavedVolumes(v);

  // Voice stage tiles & join/leave chimes
  const voiceMembers = v.members.filter((m) => m.voice && (m.channel || 1) === myChannel);
  voiceSounds(v, voiceMembers);
  for (const id of [...memberThumbs.keys()]) {
    if (!v.members.some((m) => m.id === id && m.screen)) {
      URL.revokeObjectURL(memberThumbs.get(id));
      memberThumbs.delete(id);
    }
  }
  setHtml($('voip-invoice'), voiceMembers.length
    ? voiceMembers.map((m) => tile(m, v, speaking)).join('')
    : `<div class="empty small">${v.inVoice ? 'Connecting to voice…' : 'Nobody is in this voice channel yet. Click Join Voice below to start talking.'}</div>`);

  // Right sidebar: either search results or member list
  const searching = voipSearchQuery.trim().length > 0;
  hide($('voip-search-panel'), !searching);
  hide($('voip-members-panel'), searching || !voipMembersOpen);
  $('voip-hdr-members').classList.toggle('on', voipMembersOpen && !searching);
  renderMembersSidebar(v, speaking);
  if (searching) renderSearchResults();
  if (!$('voip-pins-pop').classList.contains('hide')) renderPinsPopover();
  if (!$('voip-dev-pop').classList.contains('hide')) renderDevPop();
  renderLog('voip', v.log);
}

/* ---- Room dropdown, Invite modal, Channel modals, Popovers ---- */

function closeAllVoipPopovers() {
  hide($('voip-guild-menu'), true);
  $('voip-guild-btn').classList.remove('open');
  hide($('voip-pins-pop'), true);
  hide($('voip-emoji-pop'), true);
  hide($('voip-dev-pop'), true);
}

function openInviteModal() {
  closeAllVoipPopovers();
  hide($('voip-invite-modal'), false);
}

function openTcModal(mode) {
  closeAllVoipPopovers();
  voipTcMode = mode;
  const edit = mode.action === 'edit';
  $('voip-tc-title').textContent = edit ? 'Edit Text Channel' : 'Create Text Channel';
  $('voip-tc-submit').textContent = edit ? 'Save Changes' : 'Create Channel';
  $('voip-tc-name').value = edit ? (mode.name || '') : '';
  $('voip-tc-topic').value = edit ? (mode.topic || '') : '';
  $('voip-tc-ttl').value = String(edit ? (mode.ttl || 0) : 0);
  hide($('voip-tc-delete'), !(edit && mode.id !== 1));
  hide($('voip-tc-modal'), false);
  setTimeout(() => $('voip-tc-name').focus(), 20);
}

function openVcModal(mode) {
  closeAllVoipPopovers();
  voipVcMode = mode;
  const edit = mode.action === 'edit';
  $('voip-vc-title').textContent = edit ? 'Edit Voice Channel' : 'Create Voice Channel';
  $('voip-vc-submit').textContent = edit ? 'Save Changes' : 'Create Channel';
  $('voip-vc-name').value = edit ? (mode.name || '') : '';
  hide($('voip-vc-delete'), !(edit && mode.id !== 1));
  hide($('voip-vc-modal'), false);
  setTimeout(() => $('voip-vc-name').focus(), 20);
}

function openRenameModal() {
  closeAllVoipPopovers();
  $('voip-rename-input').value = (voipState && voipState.room) || '';
  hide($('voip-rename-modal'), false);
  setTimeout(() => { $('voip-rename-input').focus(); $('voip-rename-input').select(); }, 20);
}

$('voip-guild-btn').addEventListener('click', (e) => {
  e.stopPropagation();
  const open = $('voip-guild-menu').classList.contains('hide');
  closeAllVoipPopovers();
  hide($('voip-guild-menu'), !open);
  $('voip-guild-btn').classList.toggle('open', open);
});

$('voip-guild-menu').addEventListener('click', (e) => {
  const b = e.target.closest('[data-guild-act]');
  if (!b) return;
  const act = b.dataset.guildAct;
  closeAllVoipPopovers();
  if (act === 'invite' || act === 'info') openInviteModal();
  else if (act === 'hub') post({ cmd: 'hub.show', kind: 'voip', on: !(hubState.showInHub || []).includes('voip') });
  else if (act === 'add-tc') openTcModal({ action: 'add' });
  else if (act === 'add-vc') openVcModal({ action: 'add' });
  else if (act === 'rename') openRenameModal();
  else if (act === 'leave') post({ cmd: 'voip.leave' });
});

$('voip-invite-btn').addEventListener('click', openInviteModal);
$('voip-dock-invite').addEventListener('click', openInviteModal);
$('voip-vp-info').addEventListener('click', openInviteModal);
$('voip-me-card').addEventListener('click', () => openName(false));

// Collapsible channel categories
document.querySelectorAll('[data-cat-toggle]').forEach((btn) => {
  btn.addEventListener('click', () => btn.closest('.dc-cat').classList.toggle('collapsed'));
});

$('voip-tc-add').addEventListener('click', () => openTcModal({ action: 'add' }));
$('voip-vc-add').addEventListener('click', () => openVcModal({ action: 'add' }));

// Text channel sidebar clicks
$('voip-tchannels').addEventListener('click', (e) => {
  if (e.target.closest('[data-ch-invite]')) { e.stopPropagation(); return openInviteModal(); }
  const ed = e.target.closest('[data-tc-edit]');
  if (ed && voipState) {
    e.stopPropagation();
    const c = textChannels(voipState).find((x) => x.id === Number(ed.dataset.tcEdit));
    if (c) openTcModal({ action: 'edit', id: c.id, name: c.name, topic: c.topic, ttl: c.ttl });
    return;
  }
  const item = e.target.closest('[data-tc]');
  if (item) selectTextChannel(Number(item.dataset.tc));
});
// A DM's disappearing timer (the select sits in the chat's welcome).
$('voip-chat').addEventListener('change', (e) => {
  const t = e.target.closest('[data-dm-timer]');
  if (t) post({ cmd: 'voip.dmTimer', dm: Number(t.dataset.dmTimer), ttl: Number(t.value) || 0 });
});
$('voip-dms').addEventListener('click', (e) => {
  const item = e.target.closest('[data-tc]');
  if (item) selectTextChannel(Number(item.dataset.tc));
});

/* The safety code you and someone else compare (see the modal). */
function openVerify(id) {
  if (!voipState) return;
  const m = voipState.members.find((x) => x.id === id);
  const code = ((voipState.e2e || {}).safety || {})[id];
  $('voip-verify-who').textContent = m ? `Your safety code with ${m.name}:` : 'Your safety code:';
  $('voip-verify-code').textContent = code || 'Still making your keys with them. Try again in a moment.';
  hide($('voip-verify-modal'), false);
}

// Voice channel sidebar clicks
$('voip-vchannels').addEventListener('click', (e) => {
  if (e.target.closest('[data-ch-invite]')) { e.stopPropagation(); return openInviteModal(); }
  const ed = e.target.closest('[data-vc-edit]');
  if (ed && voipState) {
    e.stopPropagation();
    const c = (voipState.channels || [{ id: 1, name: 'General' }]).find((x) => x.id === Number(ed.dataset.vcEdit));
    if (c) openVcModal({ action: 'edit', id: c.id, name: c.name });
    return;
  }
  const watch = e.target.closest('[data-watch]');
  if (watch) return; // handled by page-voip watch listener
  const item = e.target.closest('[data-vc]');
  if (!item || !voipState) return;
  const cid = Number(item.dataset.vc);
  if (voipState.inVoice && (voipState.channel || 1) === cid) {
    setVoipView(voipCenterView === 'stage' ? 'chat' : 'stage');
  } else {
    post({ cmd: 'voip.voice', on: true, channel: cid });
  }
});

// Channel & Room modals submit/delete
$('voip-tc-form').addEventListener('submit', (e) => {
  e.preventDefault();
  if (!voipTcMode) return;
  const name = $('voip-tc-name').value.trim();
  const topic = $('voip-tc-topic').value.trim();
  if (!name) return;
  const ttl = Number($('voip-tc-ttl').value) || 0;
  if (voipTcMode.action === 'edit') {
    post({ cmd: 'voip.tchannels', action: 'edit', channel: voipTcMode.id, name, topic, ttl });
  } else {
    post({ cmd: 'voip.tchannels', action: 'add', name, topic, ttl });
  }
  hide($('voip-tc-modal'), true);
});
$('voip-tc-delete').addEventListener('click', () => {
  if (voipTcMode && voipTcMode.id && voipTcMode.id !== 1) {
    post({ cmd: 'voip.tchannels', action: 'remove', channel: voipTcMode.id });
    hide($('voip-tc-modal'), true);
  }
});
$('voip-vc-form').addEventListener('submit', (e) => {
  e.preventDefault();
  if (!voipVcMode) return;
  const name = $('voip-vc-name').value.trim();
  if (!name) return;
  if (voipVcMode.action === 'edit') {
    post({ cmd: 'voip.channels', action: 'rename', channel: voipVcMode.id, name });
  } else {
    post({ cmd: 'voip.channels', action: 'add', name });
  }
  hide($('voip-vc-modal'), true);
});
$('voip-vc-delete').addEventListener('click', () => {
  if (voipVcMode && voipVcMode.id && voipVcMode.id !== 1) {
    post({ cmd: 'voip.channels', action: 'remove', channel: voipVcMode.id });
    hide($('voip-vc-modal'), true);
  }
});
$('voip-rename-form').addEventListener('submit', (e) => {
  e.preventDefault();
  const name = $('voip-rename-input').value.trim();
  if (name) post({ cmd: 'voip.renameRoom', name });
  hide($('voip-rename-modal'), true);
});

document.querySelectorAll('[data-close-modal]').forEach((b) => {
  b.addEventListener('click', () => hide($(b.dataset.closeModal), true));
});
['voip-invite-modal', 'voip-tc-modal', 'voip-vc-modal', 'voip-rename-modal', 'voip-lightbox'].forEach((id) => {
  $(id).addEventListener('mousedown', (e) => { if (e.target === $(id)) hide($(id), true); });
});

/* ---- Dock, Voice Stage & Header Controls ---- */

// The app toggles (it knows whether to unmute after undeafening), so a
// button, a keybind and the overlay all agree.
const toggleMute = () => { if (voipState) post({ cmd: 'voip.toggle', what: 'mute' }); };
const toggleDeaf = () => { if (voipState) post({ cmd: 'voip.toggle', what: 'deaf' }); };
const leaveVoice = () => post({ cmd: 'voip.voice', on: false });

$('voip-mute').addEventListener('click', toggleMute);
$('voip-stage-mute').addEventListener('click', toggleMute);
$('voip-deaf').addEventListener('click', toggleDeaf);
$('voip-stage-deaf').addEventListener('click', toggleDeaf);
$('voip-voice-join').addEventListener('click', () => post({ cmd: 'voip.voice', on: true, channel: (voipState && voipState.channel) || 1 }));
$('voip-voice-leave').addEventListener('click', leaveVoice);
$('voip-stage-leave').addEventListener('click', leaveVoice);
$('voip-ns-quick').addEventListener('click', () => {
  vs.noiseSuppression = !vs.noiseSuppression;
  vsSave();
  if (voipState) renderDock(voipState, liveSpeaking(voipState));
});
$('ss-stop-dock').addEventListener('click', () => {
  if (ss.native) post({ cmd: 'voip.unshare' });
  else stopShare();
});
$('voip-stage-share').addEventListener('click', () => {
  if (ss.native) post({ cmd: 'voip.unshare' });
  else if (ss.running) stopShare();
  else openPicker();
});
$('voip-stage-toggle').addEventListener('click', () => setVoipView(voipCenterView === 'stage' ? 'chat' : 'stage'));
$('voip-hdr-stage').addEventListener('click', () => setVoipView(voipCenterView === 'stage' ? 'chat' : 'stage'));
$('voip-return-stage').addEventListener('click', () => setVoipView('stage'));
$('voip-stage-chat').addEventListener('click', () => setVoipView('chat'));
$('voip-hdr-members').addEventListener('click', () => {
  voipMembersOpen = !voipMembersOpen;
  if (voipState) renderVoip(voipState);
});

/* ---- Composer, Typing, Reply, Edit, Delete, React, Pin, Lightbox ---- */

$('voip-chatform').addEventListener('submit', (e) => {
  e.preventDefault();
  const text = $('voip-text').value.trim();
  if (!text) return;
  post({ cmd: 'voip.chat', ...convTarget(), text, replyTo: voipReplyTo ? voipReplyTo.id : null });
  $('voip-text').value = '';
  clearReply();
});

$('voip-text').addEventListener('input', () => {
  const now = Date.now();
  if ($('voip-text').value.trim() && now - voipLastTypingSent > 2000) {
    voipLastTypingSent = now;
    post({ cmd: 'voip.typing', ...convTarget() });
  }
});

$('voip-reply-cancel').addEventListener('click', clearReply);

function onVoipTyping(msg) {
  const ch = msg.dm != null ? -msg.dm : (msg.channel || 1);
  voipTyping.set(`${ch}:${msg.id}`, { channel: ch, name: msg.name || 'Someone', until: Date.now() + 4500 });
  renderTyping();
}

function renderTyping() {
  const now = Date.now();
  const names = [];
  for (const [k, t] of voipTyping.entries()) {
    if (t.until <= now) voipTyping.delete(k);
    else if (t.channel === activeTextChannel) names.push(t.name);
  }
  const el = $('voip-typing');
  if (!names.length) { el.innerHTML = ''; return; }
  const who = names.length === 1 ? `<b>${esc(names[0])}</b> is typing…`
    : names.length === 2 ? `<b>${esc(names[0])}</b> and <b>${esc(names[1])}</b> are typing…`
      : 'Several people are typing…';
  el.innerHTML = `<span class="dc-dots"><i></i><i></i><i></i></span><span>${who}</span>`;
}
setInterval(() => { if (voipTyping.size) renderTyping(); }, 1000);

function jumpToMessage(msgId, chId) {
  if (chId != null && chId !== activeTextChannel) selectTextChannel(chId);
  else if (voipCenterView !== 'chat') setVoipView('chat');
  requestAnimationFrame(() => {
    const el = document.getElementById(`dc-msg-${msgId}`);
    if (!el) return;
    chatPinned = false;
    el.scrollIntoView({ behavior: 'smooth', block: 'center' });
    el.classList.remove('flash');
    void el.offsetWidth;
    el.classList.add('flash');
  });
}

$('voip-chat').addEventListener('click', (e) => {
  const dl = e.target.closest('[data-dl]');
  if (dl) return post({ cmd: 'voip.download', aid: Number(dl.dataset.dl) });
  const ld = e.target.closest('[data-load]');
  if (ld) return post({ cmd: 'voip.load', aid: Number(ld.dataset.load) });
  const sh = e.target.closest('[data-show]');
  if (sh) return post({ cmd: 'voip.reveal', aid: Number(sh.dataset.show) });
  const cpv = e.target.closest('[data-copy-voip]');
  if (cpv) return post({ cmd: 'voip.copySaved', aid: Number(cpv.dataset.copyVoip) });

  const img = e.target.closest('.att-img');
  if (img) {
    $('voip-lightbox-img').src = img.src;
    $('voip-lightbox-cap').textContent = img.alt || '';
    hide($('voip-lightbox'), false);
    return;
  }

  const edCh = e.target.closest('[data-tc-edit]');
  if (edCh && voipState) {
    const c = textChannels(voipState).find((x) => x.id === Number(edCh.dataset.tcEdit));
    if (c) openTcModal({ action: 'edit', id: c.id, name: c.name, topic: c.topic, ttl: c.ttl });
    return;
  }

  const ver = e.target.closest('[data-verify]');
  if (ver) return openVerify(Number(ver.dataset.verify));

  const jmp = e.target.closest('[data-jump-msg]');
  if (jmp) return jumpToMessage(Number(jmp.dataset.jumpMsg));

  const rx = e.target.closest('[data-react-id]');
  if (rx) return post({ cmd: 'voip.react', ...convTarget(), id: Number(rx.dataset.reactId), emoji: rx.dataset.reactEmoji });

  const rxPick = e.target.closest('[data-react-pick]');
  if (rxPick) {
    e.stopPropagation();
    return openEmojiPop(rxPick, { kind: 'react', conv: activeTextChannel, id: Number(rxPick.dataset.reactPick) });
  }

  const rep = e.target.closest('[data-msg-reply]');
  if (rep && voipState) {
    const m = voipState.chat.find((x) => x.id === Number(rep.dataset.msgReply));
    if (m) setReply(m);
    return;
  }

  const pin = e.target.closest('[data-msg-pin]');
  if (pin) return post({ cmd: 'voip.pin', ...convTarget(), id: Number(pin.dataset.msgPin), pin: pin.dataset.pinned !== '1' });

  const edit = e.target.closest('[data-msg-edit]');
  if (edit) {
    voipEditingId = Number(edit.dataset.msgEdit);
    if (voipState) renderMessages(voipState, activeChannelObj(voipState));
    return;
  }

  const del = e.target.closest('[data-msg-del]');
  if (del) return post({ cmd: 'voip.delete', ...convTarget(), id: Number(del.dataset.msgDel) });

  if (e.target.closest('[data-edit-cancel]')) {
    voipEditingId = null;
    if (voipState) renderMessages(voipState, activeChannelObj(voipState));
    return;
  }
  const save = e.target.closest('[data-edit-save]');
  if (save) {
    const form = save.closest('[data-edit-form]');
    const val = form ? form.querySelector('.dc-edit-input').value.trim() : '';
    post({ cmd: 'voip.edit', ...convTarget(), id: Number(save.dataset.editSave), text: val });
    voipEditingId = null;
    if (voipState) renderMessages(voipState, activeChannelObj(voipState));
  }
});

$('voip-chat').addEventListener('submit', (e) => {
  const form = e.target.closest('[data-edit-form]');
  if (!form) return;
  e.preventDefault();
  const id = Number(form.dataset.editForm);
  const val = form.querySelector('.dc-edit-input').value.trim();
  post({ cmd: 'voip.edit', ...convTarget(), id, text: val });
  voipEditingId = null;
  if (voipState) renderMessages(voipState, activeChannelObj(voipState));
});

$('voip-chat').addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && voipEditingId != null) {
    voipEditingId = null;
    if (voipState) renderMessages(voipState, activeChannelObj(voipState));
  }
});

/* ---- Pinned Messages Popover ---- */

function renderPinsPopover() {
  if (!voipState) return;
  const ch = activeChannelObj(voipState);
  const pins = voipState.chat.filter((m) => convOf(m) === ch.id && m.pinned).reverse();
  setHtml($('voip-pins-list'), pins.length ? pins.map((m) => `
    <div class="dc-pin-card">
      <div class="dc-pin-head">
        <span class="dc-msg-name" style="--h:${hue(m.name)}">${esc(m.name)}</span>
        <span class="dc-msg-time">${fullTime(m.ts)}</span>
      </div>
      <div class="dc-pin-body">${formatMarkdown(m.text || (m.file ? `Attachment: ${m.file.name}` : ''), voipState.members)}</div>
      <div class="dc-pin-acts">
        <button type="button" data-pin-jump="${m.id}">Jump</button>
        <button type="button" data-pin-unpin="${m.id}">Unpin</button>
      </div>
    </div>`).join('') : `<div class="empty small">No pinned messages in #${esc(ch.name)} yet.</div>`);
}

$('voip-hdr-pins').addEventListener('click', (e) => {
  e.stopPropagation();
  const pop = $('voip-pins-pop');
  const open = pop.classList.contains('hide');
  closeAllVoipPopovers();
  if (!open) return;
  renderPinsPopover();
  hide(pop, false);
  const r = $('voip-hdr-pins').getBoundingClientRect();
  pop.style.top = `${r.bottom + 8}px`;
  pop.style.left = `${Math.max(12, Math.min(r.right - 340, window.innerWidth - 352))}px`;
});
$('voip-pins-close').addEventListener('click', () => hide($('voip-pins-pop'), true));
$('voip-pins-list').addEventListener('click', (e) => {
  const j = e.target.closest('[data-pin-jump]');
  if (j) { hide($('voip-pins-pop'), true); return jumpToMessage(Number(j.dataset.pinJump)); }
  const u = e.target.closest('[data-pin-unpin]');
  if (u) post({ cmd: 'voip.pin', ...convTarget(), id: Number(u.dataset.pinUnpin), pin: false });
});

/* ---- Emoji Picker Popover ---- */

$('voip-emoji-grid').innerHTML = EMOJI_PALETTE.map((em) => `<button type="button" class="dc-emoji-btn" data-em="${em}">${em}</button>`).join('');

function openEmojiPop(anchor, target) {
  const pop = $('voip-emoji-pop');
  const wasSame = !pop.classList.contains('hide') && voipEmojiTarget && voipEmojiTarget.kind === target.kind && voipEmojiTarget.id === target.id;
  closeAllVoipPopovers();
  if (wasSame) return;
  voipEmojiTarget = target;
  hide(pop, false);
  const r = anchor.getBoundingClientRect();
  const pr = pop.getBoundingClientRect();
  const top = r.top - pr.height - 8 > 8 ? r.top - pr.height - 8 : Math.min(r.bottom + 8, window.innerHeight - pr.height - 8);
  const left = Math.max(10, Math.min(r.right - pr.width, window.innerWidth - pr.width - 10));
  pop.style.top = `${top}px`;
  pop.style.left = `${left}px`;
}

$('voip-emoji-btn').addEventListener('click', (e) => {
  e.stopPropagation();
  openEmojiPop($('voip-emoji-btn'), { kind: 'composer' });
});

$('voip-emoji-grid').addEventListener('click', (e) => {
  const b = e.target.closest('[data-em]');
  if (!b || !voipEmojiTarget) return;
  const em = b.dataset.em;
  if (voipEmojiTarget.kind === 'composer') {
    const inp = $('voip-text');
    const pos = inp.selectionStart ?? inp.value.length;
    inp.value = inp.value.slice(0, pos) + em + inp.value.slice(inp.selectionEnd ?? pos);
    inp.focus();
    inp.setSelectionRange(pos + em.length, pos + em.length);
  } else if (voipEmojiTarget.kind === 'react') {
    post({ cmd: 'voip.react', ...convTarget(voipEmojiTarget.conv), id: voipEmojiTarget.id, emoji: em });
  }
  hide($('voip-emoji-pop'), true);
});

/* ---- Audio Device Quick Popover (User Dock chevrons) ---- */

function renderDevPop() {
  if (!voipState || !voipDevKind) return;
  const isIn = voipDevKind === 'input';
  $('voip-dev-title').textContent = isIn ? 'Input Device' : 'Output Device';
  $('voip-dev-vol-label').textContent = isIn ? 'Input Volume' : 'Output Volume';
  const cur = isIn ? (voipState.inputDevice || '') : (voipState.outputDevice || '');
  const list = isIn ? (voipState.inputDevices || []) : (voipState.outputDevices || []);
  const items = [{ value: '', label: 'System default' }, ...list.map((n) => ({ value: n, label: n }))];
  setHtml($('voip-dev-list'), items.map((d) => `
    <button type="button" class="dc-dev-item${d.value === cur ? ' on' : ''}" data-pick-dev="${esc(d.value)}">
      <span class="dc-dev-item-name">${esc(d.label)}</span>
      ${d.value === cur ? '<span class="dc-check">✓</span>' : ''}
    </button>`).join(''));
  const volSlider = $('voip-dev-vol');
  volSlider.max = isIn ? '400' : '200';
  const val = Math.round((isIn ? vs.inputGain : vs.outputGain) * 100);
  volSlider.value = val;
  $('voip-dev-vol-val').textContent = `${val}%`;
}

function openDevPop(kind, anchor) {
  const pop = $('voip-dev-pop');
  const wasSame = !pop.classList.contains('hide') && voipDevKind === kind;
  closeAllVoipPopovers();
  if (wasSame) return;
  voipDevKind = kind;
  post({ cmd: 'voip.devices' });
  renderDevPop();
  hide(pop, false);
  const r = anchor.getBoundingClientRect();
  const pr = pop.getBoundingClientRect();
  pop.style.top = `${Math.max(10, r.top - pr.height - 10)}px`;
  pop.style.left = `${Math.max(10, Math.min(r.left - 40, window.innerWidth - pr.width - 10))}px`;
}

$('voip-mic-menu-btn').addEventListener('click', (e) => { e.stopPropagation(); openDevPop('input', $('voip-mic-menu-btn')); });
$('voip-spk-menu-btn').addEventListener('click', (e) => { e.stopPropagation(); openDevPop('output', $('voip-spk-menu-btn')); });
$('voip-dev-refresh').addEventListener('click', () => post({ cmd: 'voip.devices' }));
$('voip-dev-list').addEventListener('click', (e) => {
  const b = e.target.closest('[data-pick-dev]');
  if (!b || !voipDevKind) return;
  if (voipDevKind === 'input') post({ cmd: 'voip.setDevices', input: b.dataset.pickDev });
  else post({ cmd: 'voip.setDevices', output: b.dataset.pickDev });
  hide($('voip-dev-pop'), true);
});
$('voip-dev-vol').addEventListener('input', () => {
  const val = Number($('voip-dev-vol').value);
  $('voip-dev-vol-val').textContent = `${val}%`;
  if (voipDevKind === 'input') vs.inputGain = val / 100;
  else vs.outputGain = val / 100;
  vsSave();
});
$('voip-dev-open-vs').addEventListener('click', () => {
  hide($('voip-dev-pop'), true);
  openVoiceSettings();
});

/* ---- Search Across Channels ---- */

function renderSearchResults() {
  if (!voipState) return;
  const q = voipSearchQuery.trim().toLowerCase();
  const chMap = new Map(textChannels(voipState).map((c) => [c.id, c.name]));
  const hits = voipState.chat.filter((m) => !m.system && (
    (m.text && m.text.toLowerCase().includes(q))
    || (m.name && m.name.toLowerCase().includes(q))
    || (m.file && m.file.name && m.file.name.toLowerCase().includes(q))
  )).reverse();
  $('voip-search-count').textContent = `${hits.length} Result${hits.length === 1 ? '' : 's'}`;
  const hiRe = new RegExp(`(${esc(voipSearchQuery.trim()).replace(/[.*+?^${}()|[\]\\]/g, '\\$&')})`, 'gi');
  setHtml($('voip-search-results'), hits.length ? hits.map((m) => {
    const dmWith = m.dm != null ? ((voipState.members.find((x) => x.id === m.dm) || {}).name || 'DM') : null;
    const chName = dmWith ? `@${dmWith}` : `#${chMap.get(m.channel || 1) || 'general'}`;
    const raw = m.text || (m.file ? `Attachment: ${m.file.name}` : '');
    const snippet = esc(raw).replace(hiRe, '<mark>$1</mark>');
    return `
      <button type="button" class="dc-search-item" data-srch-msg="${m.id}" data-srch-ch="${convOf(m)}">
        <span class="dc-search-meta"><b>${esc(m.name)}</b><span>${esc(chName)}</span><span>${time(m.ts)}</span></span>
        <span class="dc-search-text">${snippet}</span>
      </button>`;
  }).join('') : '<div class="empty small">No matching messages found.</div>');
}

$('voip-search').addEventListener('input', () => {
  voipSearchQuery = $('voip-search').value;
  hide($('voip-search-clear'), !voipSearchQuery);
  if (voipState) renderVoip(voipState);
});
$('voip-search-clear').addEventListener('click', () => {
  voipSearchQuery = '';
  $('voip-search').value = '';
  hide($('voip-search-clear'), true);
  if (voipState) renderVoip(voipState);
});
$('voip-search-close').addEventListener('click', () => $('voip-search-clear').click());
$('voip-search-results').addEventListener('click', (e) => {
  const b = e.target.closest('[data-srch-msg]');
  if (b) jumpToMessage(Number(b.dataset.srchMsg), Number(b.dataset.srchCh));
});

// Close floating popovers on outside click / Escape
document.addEventListener('mousedown', (e) => {
  if (!e.target.closest('#voip-guild-menu, #voip-guild-btn')) {
    hide($('voip-guild-menu'), true);
    $('voip-guild-btn').classList.remove('open');
  }
  if (!e.target.closest('#voip-pins-pop, #voip-hdr-pins')) hide($('voip-pins-pop'), true);
  if (!e.target.closest('#voip-emoji-pop, #voip-emoji-btn, [data-react-pick]')) hide($('voip-emoji-pop'), true);
  if (!e.target.closest('#voip-dev-pop, #voip-mic-menu-btn, #voip-spk-menu-btn')) hide($('voip-dev-pop'), true);
});
window.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') {
    closeAllVoipPopovers();
    ['voip-invite-modal', 'voip-tc-modal', 'voip-vc-modal', 'voip-rename-modal', 'voip-lightbox'].forEach((id) => hide($(id), true));
  }
});

/* Sounds, made here (no sound files): a rising chime when someone joins your
   voice channel, falling when they leave, and a ring when someone calls you. */
let sfx = null;
function tones(notes, always) {
  if (vs.sounds === false && !always) return;
  try {
    sfx = sfx || new (window.AudioContext || window.webkitAudioContext)();
    if (sfx.state === 'suspended') sfx.resume();
    let t = sfx.currentTime + 0.02;
    for (const [freq, dur] of notes) {
      const o = sfx.createOscillator();
      const g = sfx.createGain();
      o.type = 'sine';
      o.frequency.value = freq;
      g.gain.setValueAtTime(0, t);
      g.gain.linearRampToValueAtTime(0.16 * (vs.outputGain || 1), t + 0.015);
      g.gain.exponentialRampToValueAtTime(0.001, t + dur);
      o.connect(g).connect(sfx.destination);
      o.start(t);
      o.stop(t + dur + 0.02);
      t += dur * 0.8;
    }
  } catch (_) { /* no audio here */ }
}
const SOUND_JOIN = [[587, 0.12], [880, 0.18]];
const SOUND_LEAVE = [[740, 0.12], [494, 0.2]];
const SOUND_RING = [[659, 0.16], [880, 0.16], [659, 0.16], [880, 0.3]];
// Mute and deafen (their own switch), push to talk's tick, and a ping.
const SOUND_MUTE = [[660, 0.07], [440, 0.12]];
const SOUND_UNMUTE = [[440, 0.07], [660, 0.12]];
const SOUND_DEAFEN = [[523, 0.08], [311, 0.16]];
const SOUND_UNDEAFEN = [[311, 0.08], [523, 0.16]];
const SOUND_PTT_ON = [[880, 0.035]];
const SOUND_PTT_OFF = [[660, 0.035]];
const SOUND_PING = [[988, 0.08], [1319, 0.16]];
// Someone asks to control your computer: played even with sounds off.
const SOUND_REMOTE = [[523, 0.14], [784, 0.14], [1047, 0.26], [784, 0.14], [1047, 0.32]];

let lastVoice = null; // ids in our channel last time, while we're in voice
function voiceSounds(v, voiceMembers) {
  const ids = new Set(voiceMembers.map((m) => m.id));
  if (!v.inVoice) {
    if (lastVoice) tones(SOUND_LEAVE); // we left
    lastVoice = null;
    return;
  }
  if (!lastVoice) {
    tones(SOUND_JOIN); // we joined
  } else {
    const joined = [...ids].some((id) => !lastVoice.has(id) && id !== v.me);
    const left = [...lastVoice].some((id) => !ids.has(id) && id !== v.me);
    if (joined) tones(SOUND_JOIN);
    else if (left) tones(SOUND_LEAVE);
  }
  lastVoice = ids;
}

/* Someone rang us: ring, and offer to join their channel. */
let ringFrom = null;
let ringTimer = 0;
function onRing(msg) {
  ringFrom = msg;
  $('ring-avatar').style.setProperty('--h', hue(msg.name || '?'));
  $('ring-avatar').textContent = initials(msg.name || '?');
  setPicEl($('ring-avatar'), picOf(msg.from));
  $('ring-text').innerHTML = `<b>${esc(msg.name)}</b> is calling you into voice`;
  hide($('ring-toast'), false);
  tones(SOUND_RING);
  clearTimeout(ringTimer);
  ringTimer = setTimeout(() => hide($('ring-toast'), true), 30000);
}
$('ring-join').addEventListener('click', () => {
  hide($('ring-toast'), true);
  if (ringFrom) post({ cmd: 'voip.voice', on: true, channel: ringFrom.channel || 1 });
  page('voip');
});
$('ring-dismiss').addEventListener('click', () => hide($('ring-toast'), true));
document.getElementById('page-voip').addEventListener('click', (e) => {
  const d = e.target.closest('[data-dm-open]');
  if (d) { openDm(Number(d.dataset.dmOpen)); return; }
  const r = e.target.closest('[data-ring]');
  if (!r) return;
  post({ cmd: 'voip.ring', id: Number(r.dataset.ring) });
  r.disabled = true;
  r.textContent = 'Ringing…';
});

/* The quick updates: who's talking (from the audio) and your mic level. */
let lastSpeaking = [];
let meTalking = false;
function liveSpeaking(v) {
  return meTalking && v ? [...lastSpeaking, v.me] : lastSpeaking;
}

function voipLive(msg) {
  if (msg.speaking) lastSpeaking = msg.speaking;
  if (msg.talking != null) meTalking = msg.talking;
  if (msg.level != null) showLevel(msg.level, msg.talking);
  const speaking = new Set(liveSpeaking(voipState && { me: msg.me }));
  document.querySelectorAll('#page-voip [data-member]').forEach((el) => {
    const av = el.classList.contains('avatar') ? el : el.querySelector('.avatar');
    if (av) av.classList.toggle('speaking', speaking.has(Number(el.dataset.member)));
  });
  $('voip-me-avatar').classList.toggle('speaking', speaking.has(msg.me));
}

/* ------------------------------------------------------- voice settings */

/* Yours only, remembered on this PC, and applied at once (in a call or not). */
const VS_DEFAULT = {
  inputGain: 1, autoSensitivity: true, thresholdDb: -50, noiseSuppression: true, echoCancellation: true, outputGain: 1, sounds: true,
  // 0.21.4: push to talk, auto-ducking, mute and deafen sounds.
  pushToTalk: false, pttRelease: 150, pttClick: false, duck: true, duckTo: 0.3, duckSelf: false, muteSounds: true,
};
let vs = { ...VS_DEFAULT };
try { vs = { ...VS_DEFAULT, ...JSON.parse(localStorage.getItem('kc-audio') || '{}') }; } catch (_) { /* defaults */ }

function vsRender() {
  $('vs-in').value = Math.round(vs.inputGain * 100);
  $('vs-in-val').textContent = `${Math.round(vs.inputGain * 100)}%`;
  $('vs-out').value = Math.round(vs.outputGain * 100);
  $('vs-out-val').textContent = `${Math.round(vs.outputGain * 100)}%`;
  $('vs-auto').checked = vs.autoSensitivity;
  $('vs-ns').checked = vs.noiseSuppression;
  $('vs-ec').checked = vs.echoCancellation !== false;
  $('vs-sounds').checked = vs.sounds !== false;
  $('vs-thresh').value = vs.thresholdDb;
  $('vs-thresh').disabled = vs.autoSensitivity;
  $('vs-mark').style.left = `${vs.thresholdDb + 100}%`;
  $('vs-mark').classList.toggle('hide', vs.autoSensitivity);
  $('vs-sens-desc').textContent = vs.autoSensitivity
    ? 'Automatic. Turn it off to set the level yourself.'
    : `Sends when your mic is above ${vs.thresholdDb} dB. Drag left if you cut out, right if noise gets through.`;
  const ptt = !!vs.pushToTalk;
  $('vs-mode-voice').classList.toggle('on', !ptt);
  $('vs-mode-ptt').classList.toggle('on', ptt);
  $('vs-mode-voice').setAttribute('aria-checked', String(!ptt));
  $('vs-mode-ptt').setAttribute('aria-checked', String(ptt));
  hide($('vs-voice-rows'), ptt);
  hide($('vs-ptt-rows'), !ptt);
  if (ptt) $('vs-mark').classList.add('hide');
  $('vs-ptt-rel').value = vs.pttRelease;
  $('vs-ptt-rel-val').textContent = `${vs.pttRelease} ms`;
  $('vs-ptt-click').checked = !!vs.pttClick;
  const pttLabel = kb.labels && kb.labels.ptt;
  $('vs-ptt-key').innerHTML = pttLabel ? keysHtml(pttLabel) : '<span class="rc-keys-hint">Not set yet</span>';
  $('vs-ptt-key-desc').textContent = pttLabel
    ? (kb.global ? 'Hold it to talk, from any app.' : 'Hold it to talk while Portside is in front (see Keybinds).')
    : 'Pick a key or mouse button to hold while you talk.';
  $('vs-duck').checked = vs.duck !== false;
  $('vs-duck-to').value = Math.round((vs.duckTo ?? 0.3) * 100);
  $('vs-duck-to-val').textContent = `${Math.round((vs.duckTo ?? 0.3) * 100)}%`;
  $('vs-duck-self').checked = !!vs.duckSelf;
  document.querySelectorAll('#vs-duck-rows input').forEach((i) => { i.disabled = vs.duck === false; });
  $('vs-mute-sounds').checked = vs.muteSounds !== false;
}

function vsSave() {
  try { localStorage.setItem('kc-audio', JSON.stringify(vs)); } catch (_) { /* no storage */ }
  post({ cmd: 'voip.audio', settings: vs });
  vsRender();
}

$('vs-in').addEventListener('input', () => { vs.inputGain = Number($('vs-in').value) / 100; vsSave(); });
$('vs-out').addEventListener('input', () => { vs.outputGain = Number($('vs-out').value) / 100; vsSave(); });
$('vs-auto').addEventListener('change', () => { vs.autoSensitivity = $('vs-auto').checked; vsSave(); });
$('vs-ns').addEventListener('change', () => { vs.noiseSuppression = $('vs-ns').checked; vsSave(); });
$('vs-ec').addEventListener('change', () => { vs.echoCancellation = $('vs-ec').checked; vsSave(); });
$('vs-sounds').addEventListener('change', () => { vs.sounds = $('vs-sounds').checked; vsSave(); if (vs.sounds) tones(SOUND_JOIN); });
$('vs-thresh').addEventListener('input', () => { vs.thresholdDb = Number($('vs-thresh').value); vsSave(); });
$('vs-in-dev').addEventListener('change', () => post({ cmd: 'voip.setDevices', input: $('vs-in-dev').value }));
$('vs-out-dev').addEventListener('change', () => post({ cmd: 'voip.setDevices', output: $('vs-out-dev').value }));
$('vs-open').addEventListener('click', () => openVoiceSettings());
// The gear in a call opens Settings → Voice (the same settings, in one place).
function openVoiceSettings() {
  post({ cmd: 'voip.devices' });
  vsRender();
  page('settings');
  setTab('voice');
}
$('vs-mode-voice').addEventListener('click', () => { vs.pushToTalk = false; vsSave(); });
$('vs-mode-ptt').addEventListener('click', () => { vs.pushToTalk = true; vsSave(); });
$('vs-ptt-rel').addEventListener('input', () => { vs.pttRelease = Number($('vs-ptt-rel').value); vsSave(); });
$('vs-ptt-click').addEventListener('change', () => { vs.pttClick = $('vs-ptt-click').checked; vsSave(); if (vs.pttClick) tones(SOUND_PTT_ON, true); });
$('vs-ptt-set').addEventListener('click', () => { setTab('keybinds'); startKbRecord('ptt'); });
$('vs-duck').addEventListener('change', () => { vs.duck = $('vs-duck').checked; vsSave(); });
$('vs-duck-to').addEventListener('input', () => { vs.duckTo = Number($('vs-duck-to').value) / 100; vsSave(); });
$('vs-duck-self').addEventListener('change', () => { vs.duckSelf = $('vs-duck-self').checked; vsSave(); });
$('vs-mute-sounds').addEventListener('change', () => { vs.muteSounds = $('vs-mute-sounds').checked; vsSave(); if (vs.muteSounds) tones(SOUND_MUTE, true); });
// The mic test: on until pressed again, or until you leave this tab.
$('vs-test').addEventListener('click', () => post({ cmd: 'voip.micTest', on: !(voipState && voipState.micTest) }));

/* What the voice settings show about the call engine: devices, the mic test. */
function renderVoiceState(v) {
  renderDeviceSelects(v);
  $('voip-devices').textContent = v.devices || '';
  const gone = v.missingDevices || [];
  $('vs-dev-note').textContent = gone.length ? `${gone.join(' and ')} ${gone.length === 1 ? "isn't" : "aren't"} connected, so the system default is used. Portside switches back when ${gone.length === 1 ? "it's" : "they're"} plugged in.` : '';
  show($('vs-dev-note'), gone.length);
  const testing = !!v.micTest;
  $('vs-test').textContent = testing ? 'Stop test' : 'Test';
  $('vs-test').classList.toggle('on', testing);
  $('vs-test').disabled = !!v.inVoice;
  $('vs-test-desc').textContent = v.inVoice
    ? "You're in a call: the people in it can tell you how you sound."
    : testing
      ? (vs.pushToTalk ? 'Hold your push-to-talk key and talk.' : 'Talk, and you should hear yourself.')
      : 'Hear yourself the way others hear you, after noise suppression and the voice gate. Use headphones, or your speakers will feed back.';
  document.documentElement.classList.toggle('ptt-live', !!(v.pushToTalk && v.pttHeld && v.inVoice));
}

/* The mic level (dBFS, -100..0) on both meters. Green while you're being sent. */
function showLevel(db, talking) {
  const pctW = `${Math.max(0, Math.min(100, db + 100))}%`;
  $('voip-meter').style.width = pctW;
  $('vs-level').style.width = pctW;
  $('vs-level').classList.toggle('on', !!talking);
  $('voip-meter').classList.toggle('on', !!talking);
}

// The saved settings go to the app as soon as the page starts.
post({ cmd: 'voip.audio', settings: vs });

/* -------------------------------------------------------- attachments */

/* Image previews are kept as loaded <img> nodes and moved into each new
   render of the chat. Rebuilding them from markup made every one reload
   (the app serves them uncached), so the chat shrank and grew again on each
   new message or download tick, and the list jumped. */
const chatImages = new Map();
let chatImagesGen = null;
function fillChatImages(list, gen) {
  if (gen !== chatImagesGen) { chatImages.clear(); chatImagesGen = gen; chatPinned = true; }
  list.querySelectorAll('.att-video-slot').forEach((slot) => {
    // Kept like the images, so a video keeps playing through each re-render.
    const src = slot.dataset.src;
    let vid = chatImages.get(src);
    if (!vid) {
      vid = document.createElement('video');
      vid.className = 'att-video';
      vid.controls = true;
      vid.preload = 'metadata';
      vid.title = slot.dataset.alt;
      vid.addEventListener('loadedmetadata', () => { if (chatPinned) list.scrollTop = list.scrollHeight; });
      vid.src = src;
      chatImages.set(src, vid);
    }
    slot.replaceWith(vid);
  });
  list.querySelectorAll('.att-img-slot').forEach((slot) => {
    const src = slot.dataset.src;
    let img = chatImages.get(src);
    if (!img) {
      img = new Image();
      img.className = 'att-img';
      img.alt = slot.dataset.alt;
      img.draggable = false;
      // Loading makes the list taller; stay at the bottom if we were there.
      img.addEventListener('load', () => { if (chatPinned) list.scrollTop = list.scrollHeight; });
      img.src = src;
      chatImages.set(src, img);
    }
    slot.replaceWith(img);
  });
}

/* Stay pinned to the bottom unless the user has scrolled up to read. Tracked
   from scrolling rather than measured at render time, because an image that
   finished loading in between would make it look like they had scrolled. */
let chatPinned = true;
$('voip-chat').addEventListener('scroll', () => {
  const list = $('voip-chat');
  chatPinned = list.scrollHeight - list.scrollTop - list.clientHeight < 30;
});

/* `from` is who posted it, or null for your own. Files over 100 MB stay on
   the sender's PC (not with the host) and only come across when downloaded. */
function attachmentHtml(f, v, from) {
  const d = v.downloads[String(f.aid)];
  const ld = (v.loads || {})[String(f.aid)];
  const ready = v.previews.includes(f.aid);
  const src = `/att/${v.gen}/${f.aid}`;
  // Photos and videos the host keeps can be shown or played in chat. They're
  // fetched into memory only (never to disk): small photos straight away,
  // videos and big photos when clicked.
  const inChat = (f.image || f.video) && !f.onSender;
  let media = '';
  if (ready && f.video) media = `<span class="att-video-slot" data-src="${src}" data-alt="${esc(f.name)}"></span>`;
  else if (ready) media = `<span class="att-img-slot" data-src="${src}" data-alt="${esc(f.name)}"></span>`;
  let action = `<button class="btn small" data-dl="${f.aid}">${ICON_DL} Download</button>`;
  if (inChat && !ready && !(ld && ld.st === 'downloading')) {
    action = `<button class="btn small" data-load="${f.aid}">${f.video ? `${ICON_PLAY} Play` : `${ICON_EYE} Show`}</button>${action}`;
  }
  let meta = size(f.size);
  if (ld && ld.st === 'downloading') {
    meta = ld.size ? `Loading ${size(ld.got)} of ${size(ld.size)} · ${pct(ld.got, ld.size)}%` : 'Loading…';
  } else if (ld && ld.st === 'error') {
    meta = ld.error;
  }
  if (f.onSender) {
    meta += from
      ? ` · on ${from}'s PC, sent when you download it`
      : ' · stays on your PC, sent when someone downloads it (stay in the room)';
    if (!from) action = '';
  }
  if (d && d.st === 'downloading') {
    action = '';
    const pr = fmtPeers(d.peers, d.directPeers);
    const fromWho = fmtPeerList(d.fromPeers) || from || '';
    const fromPart = fromWho ? ` · from ${fromWho}` : '';
    meta = d.size
      ? `${size(d.got)} of ${size(d.size)} · ${pct(d.got, d.size)}%${fromPart}${pr ? ` · ${pr}` : ''}`
      : (fromWho ? `Starting from ${fromWho}…` : 'Starting…');
  } else if (d && d.st === 'done') {
    action = `<button class="btn small ghost" data-copy-voip="${f.aid}" title="Save a copy to…">${ICON_COPY_OUT} Copy to…</button><button class="btn small" data-show="${f.aid}">${ICON_FOLDER} Show in folder</button>`;
    meta = `Saved · ${size(f.size)}`;
  } else if (d && d.st === 'error') {
    meta = d.error;
  }
  return `${media}
    <div class="att">
      <span class="file-ico">${esc(ext(f.name).slice(0, 4))}</span>
      <div class="file-main">
        <span class="file-name" title="${esc(f.name)}">${esc(f.name)}</span>
        <span class="file-meta${(d && d.st === 'error') || (ld && ld.st === 'error' && !d) ? ' bad' : ''}">${esc(meta)}</span>
      </div>
      ${action}
    </div>`;
}

$('voip-attach').addEventListener('click', () => {
  post({ cmd: 'voip.attach', ...convTarget(), text: $('voip-text').value.trim(), replyTo: voipReplyTo ? voipReplyTo.id : null });
});

/* -------------------------------------------------------- screen share */

/* Portside captures and encodes the share itself (Windows Graphics Capture and
   Media Foundation; ScreenCaptureKit and VideoToolbox on a Mac): a screen or
   one window, its sound, the GPU's H.264 encoder. The page only picks what to
   share and shows the result. The frames go from the app straight onto the
   room's UDP, inside the TailCat tunnel.

   The older path is kept as "Use the basic picker" (Windows only): capture
   with the web view, encode with WebCodecs, hand chunks to the app. */

const ss = { stream: null, encoder: null, reader: null, running: false, forceKey: false, bytes: 0, frames: 0, info: null, tick: 0, config: null, rate: 0, maxRate: 0, native: null, fpsNow: 0 };

function nativeRes() {
  const r = window.devicePixelRatio || 1;
  return { w: Math.round(screen.width * r), h: Math.round(screen.height * r) };
}

function fillResOptions() {
  const n = srcSize();
  const keep = $('ss-res').value;
  const opts = [`<option value="native">Full size (${n.w}×${n.h})</option>`];
  for (const h of [1440, 1080, 720, 480]) {
    if (h < n.h) opts.push(`<option value="${h}">${h}p</option>`);
  }
  $('ss-res').innerHTML = opts.join('');
  if ([...$('ss-res').options].some((o) => o.value === keep)) $('ss-res').value = keep;
  estimate();
}

function outSize(srcW, srcH, choice) {
  let h = choice === 'native' ? srcH : Math.min(srcH, Number(choice));
  let w = Math.round((srcW * h) / srcH);
  return { w: w - (w % 2), h: h - (h % 2) };
}

/* Compression presets. Bits per pixel per frame sets the bitrate: Balanced is
   roughly what Discord streams at (~2.5 Mbit/s for 720p30, ~4.5 for 1080p30).
   Text and detail spends about three times that and tells the encoder to keep
   edges sharp rather than motion smooth, so small text stays readable. */
const QUALITY = {
  text:     { bpp: 0.22, max: 25e6, hint: 'text',   label: 'sharp text' },
  balanced: { bpp: 0.08, max: 12e6, hint: 'detail', label: 'balanced' },
  motion:   { bpp: 0.08, max: 12e6, hint: 'motion', label: 'smooth motion' },
  saver:    { bpp: 0.035, max: 4e6, hint: 'detail', label: 'data saver' },
};

function preset() {
  return QUALITY[$('ss-quality').value] || QUALITY.balanced;
}

function bitrateFor(w, h, fps) {
  const p = preset();
  return Math.round(Math.min(p.max, Math.max(400e3, w * h * fps * p.bpp)));
}

function estimate() {
  const n = srcSize();
  const { w, h } = outSize(n.w, n.h, $('ss-res').value || 'native');
  const fps = Number($('ss-fps').value);
  const mbps = (bitrateFor(w, h, fps) / 1e6).toFixed(1);
  const tip = preset() === QUALITY.text
    ? ' For reading code or documents, 15 to 30 fps at full resolution works best.'
    : ' On a relay, a lower setting stays smoother.';
  $('ss-est').textContent = `${w}×${h} at ${fps} fps, about ${mbps} Mbit/s.${tip}`;
}
$('ss-res').addEventListener('change', estimate);
$('ss-fps').addEventListener('change', estimate);
$('ss-quality').addEventListener('change', estimate);

async function pickConfig(w, h, fps) {
  const bitrate = bitrateFor(w, h, fps);
  const base = { width: w, height: h, bitrate, framerate: fps, latencyMode: 'realtime', bitrateMode: 'variable' };
  const high = w * h > 2073600 || fps > 30 ? 'avc1.640033' : 'avc1.640028';
  const gpu = { codec: high, avc: { format: 'annexb' }, hardwareAcceleration: 'prefer-hardware' };
  // Frame-rate layers (L1T3: three of them) let the room send a viewer whose
  // connection can't keep up fewer frames, without lowering the picture for
  // everyone else. Best on the graphics card; in software only where it keeps
  // up easily (1080p at 30 fps or less). Otherwise, no layers: a slow viewer
  // then gets key frames only until they catch up.
  const light = w * h <= 2073600 && fps <= 30;
  const candidates = [
    { ...base, ...gpu, scalabilityMode: 'L1T3' },
    { ...base, ...gpu, scalabilityMode: 'L1T2' },
    ...(light ? [
      { ...base, codec: 'avc1.42E033', avc: { format: 'annexb' }, scalabilityMode: 'L1T3' },
      { ...base, codec: 'vp8', scalabilityMode: 'L1T3' },
    ] : []),
    { ...base, ...gpu },
    { ...base, codec: 'avc1.42E033', avc: { format: 'annexb' } },
    { ...base, codec: 'vp8' },
  ];
  for (const c of candidates) {
    try {
      const r = await VideoEncoder.isConfigSupported(c);
      if (r.supported) return c;
    } catch (_) { /* try the next */ }
  }
  return null;
}

function b64(bytes) {
  let s = '';
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
  return btoa(s);
}

function unb64(str) {
  const s = atob(str);
  const out = new Uint8Array(s.length);
  for (let i = 0; i < s.length; i++) out[i] = s.charCodeAt(i);
  return out;
}

function shareError(text) {
  $('ss-error').textContent = text;
  show($('ss-error'), text);
}

async function startShare() {
  shareError('');
  closePicker();
  if (!navigator.mediaDevices || !navigator.mediaDevices.getDisplayMedia || !window.VideoEncoder || !window.MediaStreamTrackProcessor) {
    return shareError('Screen sharing needs a newer Microsoft Edge WebView2 runtime. Update Edge and try again.');
  }
  const fps = Number($('ss-fps').value);
  let stream;
  try {
    stream = await navigator.mediaDevices.getDisplayMedia({ video: { frameRate: { ideal: fps, max: fps } }, audio: false });
  } catch (e) {
    return shareError(e && e.name === 'NotAllowedError' ? 'Screen sharing was cancelled.' : `Couldn't capture the screen: ${e && e.message}`);
  }
  const track = stream.getVideoTracks()[0];
  const set = track.getSettings();
  const n = nativeRes();
  const { w, h } = outSize(set.width || n.w, set.height || n.h, $('ss-res').value);
  const config = await pickConfig(w, h, fps);
  if (!config) {
    stream.getTracks().forEach((t) => t.stop());
    return shareError('No video encoder is available for that size. Try a lower resolution.');
  }
  ss.stream = stream;
  ss.running = true;
  ss.bytes = 0;
  ss.frames = 0;
  ss.forceKey = true;
  ss.config = config;
  // The chosen quality's bitrate is the most it will use; it's lowered while
  // a watcher's connection can't keep up, and raised again when it can.
  ss.maxRate = config.bitrate;
  ss.rate = config.bitrate;
  ss.info = { w, h, fps, codec: config.codec, bitrate: config.bitrate };
  // Tells the capture and encoder what to protect: sharp edges or smooth motion.
  try { track.contentHint = preset().hint; } catch (_) { /* older runtime */ }
  ss.encoder = new VideoEncoder({
    output: (chunk, meta) => {
      const buf = new Uint8Array(chunk.byteLength);
      chunk.copyTo(buf);
      ss.bytes += buf.length;
      // Its frame-rate layer (0 without layers), so the room can leave the
      // higher ones out for a viewer who can't keep up.
      const layer = meta && meta.svc ? meta.svc.temporalLayerId || 0 : 0;
      post({ cmd: 'voip.video', key: chunk.type === 'key', layer, ts: Math.round(chunk.timestamp), data: b64(buf) });
    },
    error: (e) => stopShare(`The video encoder stopped: ${e.message}`),
  });
  ss.encoder.configure(config);
  post({ cmd: 'voip.screen', info: ss.info });
  $('ss-preview').srcObject = stream;
  track.addEventListener('ended', () => stopShare());
  hide($('ss-live'), false);
  hide($('ss-row'), true);

  // Frames come in at the screen's pace; this keeps to the chosen rate and
  // size, and never lets the encoder fall behind.
  const canvas = new OffscreenCanvas(w, h);
  const ctx = canvas.getContext('2d');
  ctx.imageSmoothingQuality = 'high'; // a sharper downscale keeps text legible
  ss.reader = new MediaStreamTrackProcessor({ track }).readable.getReader();
  const interval = 1e6 / fps;
  let last = -Infinity;
  let sent = 0;
  ss.tick = setInterval(() => {
    const mbps = ((ss.bytes * 8) / 2 / 1e6).toFixed(1);
    const fitted = ss.rate < ss.maxRate * 0.97 ? ' · lowered to fit a viewer\'s connection' : '';
    // "layered": a viewer who can't keep up can be sent fewer frames on their own.
    const layered = config.scalabilityMode ? ' · layered' : '';
    $('ss-stats').textContent = `${w}×${h} · ${Math.round(ss.frames / 2)} fps · ${mbps} Mbit/s · ${config.codec.startsWith('avc') ? 'H.264' : 'VP8'}${layered}${fitted}`;
    ss.bytes = 0;
    ss.frames = 0;
  }, 2000);
  while (ss.running) {
    let r;
    try { r = await ss.reader.read(); } catch (_) { break; }
    if (r.done) break;
    const frame = r.value;
    if (frame.timestamp - last < interval * 0.9 || ss.encoder.encodeQueueSize > 2) {
      frame.close();
      continue;
    }
    last = frame.timestamp;
    const keyFrame = ss.forceKey || sent % (fps * 2) === 0;
    ss.forceKey = false;
    sent++;
    ss.frames++;
    let input = frame;
    if (frame.displayWidth !== w || frame.displayHeight !== h) {
      ctx.drawImage(frame, 0, 0, w, h);
      input = new VideoFrame(canvas, { timestamp: frame.timestamp });
      frame.close();
    }
    try { ss.encoder.encode(input, { keyFrame }); } catch (_) { /* closed */ }
    input.close();
  }
}

function stopShare(error) {
  if (!ss.running && !ss.stream) return;
  ss.running = false;
  clearInterval(ss.tick);
  try { ss.reader && ss.reader.cancel(); } catch (_) { /* gone */ }
  try { ss.encoder && ss.encoder.state !== 'closed' && ss.encoder.close(); } catch (_) { /* gone */ }
  if (ss.stream) ss.stream.getTracks().forEach((t) => t.stop());
  ss.stream = null;
  ss.encoder = null;
  $('ss-preview').srcObject = null;
  post({ cmd: 'voip.screen', info: null });
  hide($('ss-live'), true);
  hide($('ss-row'), false);
  if (error) shareError(error);
}

/* ---- the native picker: a popup with a live picture of each screen and app
   window. Only the windows people share (apps, browsers, games) are listed
   unless "Show all windows" is ticked. The pictures are made by the app
   (src/capture) every few seconds while the popup is open, and never leave
   this computer. */

const pick = { kind: 'window', sources: [], audio: [], chosen: null, error: '', all: false, thumbs: new Map(), asked: new Set(), timer: 0 };
const THUMB_EVERY = 2500;

function chosenSource() {
  return pick.sources.find((x) => x.id === pick.chosen) || null;
}

function srcSize() {
  const c = chosenSource();
  return c && c.w && c.h ? { w: c.w, h: c.h } : nativeRes();
}

function shownSources() {
  return pick.sources.filter((x) => x.kind === pick.kind && (pick.all || x.main));
}

function thumbHtml(x) {
  const t = pick.thumbs.get(x.id) || {};
  if (t.img) return `<img class="pic" src="${t.img}" alt="">`;
  const why = x.minimized ? 'Minimized. Shares when it\'s restored.' : '';
  return `${t.icon ? `<img class="big-icon" src="${t.icon}" alt="">` : ''}${why ? `<span class="ss-none">${why}</span>` : ''}`;
}

function sourceHtml(x) {
  const t = pick.thumbs.get(x.id) || {};
  const icon = x.kind === 'window' && t.icon ? `<img class="icon" src="${t.icon}" alt="">` : '';
  const app = x.kind === 'window' && x.app && x.app !== x.title ? `${esc(x.app)} · ` : '';
  return `<button class="ss-source${x.id === pick.chosen ? ' on' : ''}" data-src="${esc(x.id)}" title="${esc(x.title)}">
      <span class="ss-thumb" data-thumb="${esc(x.id)}">${thumbHtml(x)}</span>
      <span class="ss-label">${icon}<span class="ss-name">${esc(x.title)}</span></span>
      <span class="meta">${app}${x.w}×${x.h}${x.minimized ? ' · minimized' : ''}</span>
    </button>`;
}

function renderSources() {
  for (const b of document.querySelectorAll('#ss-kind .seg-btn')) b.classList.toggle('on', b.dataset.kind === pick.kind);
  hide($('ss-all-wrap'), pick.kind !== 'window');
  $('ss-all').checked = pick.all;
  const list = shownSources();
  if (pick.error) {
    setHtml($('ss-sources'), `<div class="empty">${esc(pick.error)}</div>`);
  } else if (!list.length) {
    const hidden = pick.sources.some((x) => x.kind === 'window' && !x.main);
    const none = !pick.sources.length ? 'Looking for screens and windows…'
      : pick.kind === 'window' ? `No app windows are open.${hidden ? ' Tick "Show all windows" to see the rest.' : ''}` : 'No screens found.';
    setHtml($('ss-sources'), `<div class="empty">${none}</div>`);
  } else {
    if (!list.some((x) => x.id === pick.chosen)) pick.chosen = list[0].id;
    setHtml($('ss-sources'), list.map(sourceHtml).join(''));
  }
  // Sound: "this app" only for a window; nothing the computer can't do.
  const can = new Set(pick.audio);
  const audio = $('ss-audio');
  for (const o of audio.options) {
    o.disabled = o.value !== 'off' && (!can.has(o.value) || (o.value === 'app' && pick.kind !== 'window'));
  }
  if (audio.selectedOptions[0] && audio.selectedOptions[0].disabled) audio.value = can.has('system') ? 'system' : 'off';
  audio.parentElement.title = can.size ? '' : 'Sharing sound needs Windows 10 2004+ or macOS 13+.';
  $('ss-go').disabled = !chosenSource();
  fillResOptions();
}

function setKind(kind) {
  pick.kind = kind;
  // Default sound: a window's own app; a screen, everything.
  $('ss-audio').value = kind === 'window' ? 'app' : 'system';
  renderSources();
  askThumbs();
}

/* Pictures for what's on show; icons the first time each window is shown. */
function askThumbs() {
  if ($('ss-box').classList.contains('hide') || pick.error) return;
  const ids = shownSources().map((x) => x.id);
  if (!ids.length) return;
  const icons = ids.some((id) => !pick.asked.has(id) && id.startsWith('window:'));
  ids.forEach((id) => pick.asked.add(id));
  post({ cmd: 'voip.thumbs', ids, icons });
}

function b64Url(data, type) {
  return URL.createObjectURL(new Blob([unb64(data)], { type }));
}

function onThumb(msg) {
  if ($('ss-box').classList.contains('hide')) return;
  const t = pick.thumbs.get(msg.id) || {};
  if (msg.img) {
    if (t.img) URL.revokeObjectURL(t.img);
    t.img = b64Url(msg.img, 'image/jpeg');
  }
  if (msg.icon) {
    if (t.icon) URL.revokeObjectURL(t.icon);
    t.icon = b64Url(msg.icon, 'image/png');
  }
  pick.thumbs.set(msg.id, t);
  const x = pick.sources.find((s) => s.id === msg.id);
  const el = document.querySelector(`#ss-sources [data-src="${CSS.escape(msg.id)}"]`);
  // Swap in just this one, so the rest don't flicker.
  if (x && el) {
    el.outerHTML = sourceHtml(x);
    lastHtml.delete($('ss-sources'));
  }
}

function dropThumbs() {
  for (const t of pick.thumbs.values()) {
    if (t.img) URL.revokeObjectURL(t.img);
    if (t.icon) URL.revokeObjectURL(t.icon);
  }
  pick.thumbs.clear();
  pick.asked.clear();
}

function listSources() {
  pick.error = '';
  pick.sources = [];
  renderSources();
  post({ cmd: 'voip.sources' });
}

function onSources(msg) {
  pick.sources = msg.sources || [];
  pick.audio = msg.audio || [];
  pick.error = msg.error || '';
  // Nothing to show on the apps side: start on the screens.
  if (pick.kind === 'window' && !pick.sources.some((x) => x.kind === 'window' && x.main)) pick.kind = 'screen';
  $('ss-audio').value = pick.kind === 'window' ? 'app' : 'system';
  // The basic picker, where the web view has one, if native capture can't run.
  hide($('ss-web'), !(pick.error && !MAC && navigator.mediaDevices && navigator.mediaDevices.getDisplayMedia));
  renderSources();
  askThumbs();
}

function openPicker() {
  shareError('');
  pick.kind = 'window';
  pick.chosen = null;
  dropThumbs();
  hide($('ss-box'), false);
  hide($('ss-row'), true);
  listSources();
  clearInterval(pick.timer);
  pick.timer = setInterval(askThumbs, THUMB_EVERY);
}

function closePicker() {
  clearInterval(pick.timer);
  pick.timer = 0;
  hide($('ss-box'), true);
  hide($('ss-row'), false);
  dropThumbs();
}

$('ss-kind').addEventListener('click', (e) => {
  const b = e.target.closest('[data-kind]');
  if (b) setKind(b.dataset.kind);
});
$('ss-all').addEventListener('change', (e) => {
  pick.all = e.target.checked;
  renderSources();
  askThumbs();
});
$('ss-sources').addEventListener('click', (e) => {
  const b = e.target.closest('[data-src]');
  if (!b) return;
  pick.chosen = b.dataset.src;
  renderSources();
});
$('ss-sources').addEventListener('dblclick', (e) => {
  const b = e.target.closest('[data-src]');
  if (!b) return;
  pick.chosen = b.dataset.src;
  startNative();
});
$('ss-refresh').addEventListener('click', () => { dropThumbs(); listSources(); });
$('ss-close').addEventListener('click', () => closePicker());
$('ss-box').addEventListener('mousedown', (e) => { if (e.target === $('ss-box')) closePicker(); });
window.addEventListener('keydown', (e) => { if (e.key === 'Escape' && !$('ss-box').classList.contains('hide')) closePicker(); });

function startNative() {
  const c = chosenSource();
  if (!c) return;
  shareError('');
  const n = srcSize();
  const choice = $('ss-res').value || 'native';
  const { w, h } = outSize(n.w, n.h, choice);
  const fps = Number($('ss-fps').value);
  const audio = $('ss-audio').value;
  post({
    cmd: 'voip.share',
    source: c.id,
    height: choice === 'native' ? null : Number(choice),
    fps,
    bitrate: bitrateFor(w, h, fps),
    audio,
    hint: preset().hint,
    preview: $('ss-preview-on').checked,
  });
  closePicker();
  hide($('ss-row'), true);
}

/* ---- our own preview, from the frames we send */

const pv = { decoder: null, codec: null, waitKey: true };

function closePreview() {
  try { pv.decoder && pv.decoder.state !== 'closed' && pv.decoder.close(); } catch (_) { /* gone */ }
  pv.decoder = null;
  pv.codec = null;
  hide($('ss-preview-canvas'), true);
}

function onPreview(msg) {
  if (!window.VideoDecoder || !ss.native || !ss.native.codec) return;
  if (!pv.decoder || pv.codec !== ss.native.codec) {
    closePreview();
    const canvas = $('ss-preview-canvas');
    const ctx = canvas.getContext('2d');
    pv.codec = ss.native.codec;
    pv.waitKey = true;
    pv.decoder = new VideoDecoder({
      output: (frame) => {
        if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
          canvas.width = frame.displayWidth;
          canvas.height = frame.displayHeight;
        }
        ctx.drawImage(frame, 0, 0);
        frame.close();
      },
      error: () => { pv.waitKey = true; },
    });
    pv.decoder.configure({ codec: pv.codec, optimizeForLatency: true });
    hide($('ss-preview-canvas'), false);
  }
  if (pv.waitKey && !msg.key) return;
  if (pv.decoder.decodeQueueSize > 4) { pv.waitKey = true; return; }
  pv.waitKey = false;
  try {
    pv.decoder.decode(new EncodedVideoChunk({ type: msg.key ? 'key' : 'delta', timestamp: msg.ts, data: unb64(msg.data) }));
  } catch (_) {
    pv.waitKey = true;
  }
}

$('ss-preview-on').addEventListener('change', (e) => {
  if (ss.native) {
    post({ cmd: 'voip.preview', on: e.target.checked });
    if (!e.target.checked) closePreview();
  }
});

/* ---- showing our native share */

function renderNative(v) {
  const live = v.sharingNative;
  const info = live ? v.sharing : null;
  ss.native = live ? { codec: info && info.codec, starting: v.shareStarting } : null;
  if (!live) closePreview();
  if (live) {
    if (!$('ss-box').classList.contains('hide')) closePicker();
    hide($('ss-live'), false);
    hide($('ss-preview'), true);
    hide($('ss-preview-canvas'), !$('ss-preview-on').checked || !pv.decoder);
    if (v.shareStarting || !info) {
      $('ss-stats').textContent = 'Starting…';
    } else {
      const rate = ss.rate || info.bitrate;
      const fps = ss.fpsNow || info.fps;
      const fitted = rate < info.bitrate * 0.97 ? ' · lowered to fit a viewer\'s connection' : '';
      const what = info.label ? `${info.label} · ` : '';
      const paused = info.paused ? ' · window minimized' : '';
      const sound = info.audio ? ' · with sound' : '';
      const me = v.members.find((m) => m.id === v.me);
      const n = me && me.watchers ? me.watchers : 0;
      const seen = ` · ${n === 1 ? '1 person watching' : `${n} people watching`}`;
      $('ss-stats').textContent = `${what}${info.w}×${info.h} · ${fps} fps · ${(rate / 1e6).toFixed(1)} Mbit/s · ${info.hardware ? 'hardware' : 'software'} H.264${sound}${paused}${fitted}${seen}`;
    }
  } else if (!ss.running) {
    hide($('ss-live'), true);
    ss.rate = 0;
    ss.fpsNow = 0;
  }
  if (v.shareError) shareError(v.shareError);
  $('ss-notice').textContent = v.shareNotice || '';
  show($('ss-notice'), v.shareNotice);
}

$('ss-open').addEventListener('click', () => openPicker());
$('ss-cancel').addEventListener('click', () => closePicker());
$('ss-go').addEventListener('click', () => startNative());
$('ss-web').addEventListener('click', () => startShare());
$('ss-stop').addEventListener('click', () => {
  if (ss.native) post({ cmd: 'voip.unshare' });
  else stopShare();
});

/* Watching: up to four streams at once, each decoded with the browser's
   (hardware) decoder onto its own canvas. Each has its own sound control in
   the bottom right (yours only), full screen, pop-out and close. */

const views = new Map(); // sharer id -> { decoder, codec, waitKey, frames, bytes, el, canvas, ctx, m }
let viewTick = 0;

const ICON_SPEAKER = '<svg width="16" height="16" viewBox="0 0 16 16" fill="none"><path d="M2.5 6h2.5l3.5-3v10l-3.5-3H2.5z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><path d="M11 5.5a3.5 3.5 0 0 1 0 5M12.8 3.8a6 6 0 0 1 0 8.4" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/></svg>';
const ICON_SPEAKER_OFF = '<svg width="16" height="16" viewBox="0 0 16 16" fill="none"><path d="M2.5 6h2.5l3.5-3v10l-3.5-3H2.5z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><path d="M11 6l4 4M15 6l-4 4" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/></svg>';
const ICON_PIN = '<svg width="16" height="16" viewBox="0 0 16 16" fill="none"><path d="M6 1.8h4l-.6 4 2.6 2.4v1.3H4V8.2l2.6-2.4z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><path d="M8 9.5v4.7" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/></svg>';
const ICON_POPOUT = '<svg width="16" height="16" viewBox="0 0 16 16" fill="none"><rect x="1.5" y="2.5" width="13" height="11" rx="1.5" stroke="currentColor" stroke-width="1.4"/><rect x="8" y="8" width="5" height="4" rx=".8" fill="currentColor"/></svg>';
const ICON_FULL = '<svg width="16" height="16" viewBox="0 0 16 16" fill="none"><path d="M2 6V2h4M10 2h4v4M14 10v4h-4M6 14H2v-4" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/></svg>';
const ICON_CLOSE = '<svg width="14" height="14" viewBox="0 0 10 10"><path d="M2 2l6 6M8 2L2 8" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/></svg>';

const ICON_CHEVRON = '<svg width="14" height="14" viewBox="0 0 16 16" fill="none"><path d="m4 6 4 4 4-4" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>';
const ICON_REMOTE = '<svg width="16" height="16" viewBox="0 0 16 16" fill="none"><rect x="1.5" y="2.5" width="13" height="9" rx="1.5" stroke="currentColor" stroke-width="1.4"/><path d="M5.5 14h5M8 11.5V14" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/><path d="m7 5 3 2.2-1.4.3.8 1.6-.8.4-.8-1.6-.8 1z" fill="currentColor"/></svg>';
const ICON_SWAP = '<svg width="16" height="16" viewBox="0 0 16 16" fill="none"><path d="M1.8 4.3c0-.7.5-1.2 1.2-1.2h3l1.4 1.5H13c.7 0 1.2.5 1.2 1.2v6.1c0 .7-.5 1.2-1.2 1.2H3c-.7 0-1.2-.5-1.2-1.2z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><path d="M6 8h4.5m-1.5-1.5L10.5 8 9 9.5M10 10.5H5.5M7 9l-1.5 1.5L7 12" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" stroke-linejoin="round"/></svg>';
// The actions tray under a stream you watch: open unless you closed it (remembered).
let actsOpen = localStorage.getItem('kc-acts') !== 'closed';

function streamTitle(m) {
  return `${m.name}'s screen${m.screen && m.screen.label ? ` · ${m.screen.label}` : ''}`;
}

function streamPane(m) {
  const el = document.createElement('div');
  el.className = 'stream';
  el.dataset.stream = m.id;
  el.innerHTML = `
    <canvas></canvas>
    <video class="pip-src" muted playsinline></video>
    <div class="stream-wait">Waiting for the picture…</div>
    <div class="stream-paused hide">The shared window is minimized. The picture comes back when it's restored.</div>
    <div class="stream-popped hide">Playing in its own window. <button class="btn small" data-act="popin">Bring it back</button></div>
    <div class="stream-top"><span class="live-tag">LIVE</span><span class="stream-title"></span><span class="grow"></span><span class="stream-stats"></span></div>
    <div class="rc-banner hide"><span class="rc-dot"></span><span class="rc-banner-text"></span><button class="btn small danger" data-act="rc-stop">Stop</button></div>
    <div class="rc-card hide">
      <div class="rc-card-title"></div>
      <div class="rc-code"></div>
      <div class="rc-card-sub"></div>
      <button class="btn small" data-act="rc-cancel">Cancel</button>
    </div>
    <div class="rc-note hide"><span class="rc-note-text"></span><button class="sbtn" data-act="rc-dismiss" title="Dismiss">${ICON_CLOSE}</button></div>
    <div class="stream-acts${actsOpen ? ' open' : ''}">
      <button class="acts-tab" data-act="acts" title="${actsOpen ? 'Hide actions' : 'Show actions'}" aria-expanded="${actsOpen}">${ICON_CHEVRON}</button>
      <div class="acts-body"><div class="acts-inner"><div class="acts-row">
        <button class="sact" data-act="rc" title="Ask to control their computer (for tech support)">${ICON_REMOTE}<span>Remote control</span></button>
        <button class="sact" data-act="swap" title="Make a temporary folder you can both put files in">${ICON_SWAP}<span>Swap Folder</span></button>
      </div></div></div>
    </div>
    <div class="stream-bar">
      <button class="sbtn" data-act="close" title="Stop watching">${ICON_CLOSE}</button>
      <button class="sbtn" data-act="popout" title="Pop out into its own window">${ICON_POPOUT}</button>
      <button class="sbtn hide" data-act="pin" title="Pin over your game (overlay)">${ICON_PIN}</button>
      <button class="sbtn" data-act="full" title="Full screen (double-click)">${ICON_FULL}</button>
      <span class="grow"></span>
      <span class="stream-vol" title="The stream's sound, for you only">
        <button class="sbtn" data-act="mute" title="Mute the stream"></button>
        <input type="range" data-act="vol" min="0" max="200" step="5" value="100">
        <span class="stream-vol-val">100%</span>
      </span>
    </div>`;
  return el;
}

function openViewer(m) {
  const el = streamPane(m);
  $('voip-stage').appendChild(el);
  const canvas = el.querySelector('canvas');
  const ctx = canvas.getContext('2d');
  const vw = { decoder: null, codec: m.screen.codec, waitKey: true, frames: 0, bytes: 0, el, canvas, ctx, m };
  vw.decoder = new VideoDecoder({
    output: (frame) => {
      if (canvas.width !== frame.displayWidth || canvas.height !== frame.displayHeight) {
        canvas.width = frame.displayWidth;
        canvas.height = frame.displayHeight;
      }
      ctx.drawImage(frame, 0, 0);
      frame.close();
      vw.frames++;
      hide(el.querySelector('.stream-wait'), true);
    },
    error: () => resetDecoder(m.id),
  });
  vw.decoder.configure({ codec: vw.codec, optimizeForLatency: true, hardwareAcceleration: 'no-preference' });
  views.set(m.id, vw);
  if (!viewTick) {
    viewTick = setInterval(() => {
      for (const v of views.values()) {
        const s = v.m.screen || {};
        v.el.querySelector('.stream-stats').textContent = `${s.w}×${s.h} · ${Math.round(v.frames / 2)} fps · ${((v.bytes * 8) / 2 / 1e6).toFixed(1)} Mbit/s`;
        v.frames = 0;
        v.bytes = 0;
      }
    }, 2000);
  }
}

function closeViewer(id) {
  const vw = views.get(id);
  if (!vw) return;
  if (vw.el.classList.contains('full')) setTheater(null);
  popIn(vw);
  try { vw.decoder && vw.decoder.state !== 'closed' && vw.decoder.close(); } catch (_) { /* gone */ }
  vw.el.remove();
  views.delete(id);
  if (!views.size) {
    clearInterval(viewTick);
    viewTick = 0;
  }
}

// After a decode error or a backlog: start again from the next key frame.
function resetDecoder(id) {
  const vw = views.get(id);
  if (!vw) return;
  try { vw.decoder && vw.decoder.state !== 'closed' && vw.decoder.reset(); } catch (_) { /* gone */ }
  try { vw.decoder.configure({ codec: vw.codec, optimizeForLatency: true }); } catch (_) { /* gone */ }
  vw.waitKey = true;
  post({ cmd: 'voip.keyframe', id });
}

function onVideo(msg) {
  const vw = views.get(msg.from);
  if (!vw || !vw.decoder || vw.decoder.state === 'closed') return;
  if (vw.waitKey && !msg.key) return;
  if (vw.decoder.decodeQueueSize > 8) return resetDecoder(msg.from);
  vw.waitKey = false;
  const data = unb64(msg.data);
  vw.bytes += data.length;
  try {
    vw.decoder.decode(new EncodedVideoChunk({ type: msg.key ? 'key' : 'delta', timestamp: msg.ts, data }));
  } catch (_) {
    resetDecoder(msg.from);
  }
}

function shareVol(v, id) {
  const vol = v.shareVolume && v.shareVolume[id] != null ? v.shareVolume[id] : 1;
  return { vol, muted: (v.shareMuted || []).includes(id) };
}

function renderStreams(v) {
  const watching = (Array.isArray(v.watching) ? v.watching : v.watching != null ? [v.watching] : [])
    .map((id) => v.members.find((m) => m.id === id && m.screen)).filter(Boolean);
  for (const id of [...views.keys()]) {
    if (!watching.some((m) => m.id === id)) closeViewer(id);
  }
  for (const m of watching) {
    if (!views.has(m.id)) openViewer(m);
    const vw = views.get(m.id);
    vw.m = m;
    const el = vw.el;
    el.querySelector('.stream-title').textContent = streamTitle(m);
    hide(el.querySelector('.stream-paused'), !m.screen.paused);
    // Sound controls: only for a stream with sound.
    const { vol, muted } = shareVol(v, m.id);
    const sv = el.querySelector('.stream-vol');
    sv.classList.toggle('off', !m.screen.audio);
    sv.title = m.screen.audio ? 'The stream\'s sound, for you only' : 'This stream has no sound';
    const mb = el.querySelector('[data-act="mute"]');
    mb.innerHTML = muted || !m.screen.audio ? ICON_SPEAKER_OFF : ICON_SPEAKER;
    mb.title = muted ? 'Unmute the stream' : 'Mute the stream';
    mb.classList.toggle('active', muted);
    mb.disabled = !m.screen.audio;
    const range = el.querySelector('[data-act="vol"]');
    range.disabled = !m.screen.audio;
    if (document.activeElement !== range) range.value = Math.round((muted ? 0 : vol) * 100);
    el.querySelector('.stream-vol-val').textContent = `${muted ? 0 : Math.round(vol * 100)}%`;
  }
  renderPins();
  renderRemoteStreams();
  $('voip-stage').dataset.count = String(watching.length);
  hide($('voip-stage'), !watching.length);
}

function renderScreen(v) {
  renderStreams(v);
  renderNative(v);
  // If the room dropped our share (we left, it ended), stop capturing.
  if (ss.running && !v.sharing && v.st !== 'live') stopShare();
  hide($('ss-row'), ss.running || v.sharingNative || !$('ss-box').classList.contains('hide'));
  $('ss-open').disabled = v.st !== 'live';
}

document.getElementById('page-voip').addEventListener('click', (e) => {
  const w = e.target.closest('[data-watch]');
  if (!w) return;
  const id = Number(w.dataset.watch);
  const on = !(voipState && (voipState.watching || []).includes(id));
  if (on) voipCenterView = 'stage';
  post({ cmd: 'voip.watch', id, on });
});

$('voip-stage').addEventListener('click', (e) => {
  const b = e.target.closest('[data-act]');
  const pane = e.target.closest('[data-stream]');
  if (!b || !pane) return;
  const id = Number(pane.dataset.stream);
  const vw = views.get(id);
  switch (b.dataset.act) {
    case 'close': post({ cmd: 'voip.watch', id, on: false }); break;
    case 'full': setTheater(pane.classList.contains('full') ? null : id); break;
    case 'popout': popOut(vw); break;
    case 'popin': popIn(vw); break;
    case 'pin': post({ cmd: 'overlay.pin', id }); break;
    case 'acts': {
      actsOpen = !pane.querySelector('.stream-acts').classList.contains('open');
      localStorage.setItem('kc-acts', actsOpen ? 'open' : 'closed');
      document.querySelectorAll('#voip-stage .stream-acts').forEach((a) => {
        a.classList.toggle('open', actsOpen);
        const t = a.querySelector('.acts-tab');
        t.title = actsOpen ? 'Hide actions' : 'Show actions';
        t.setAttribute('aria-expanded', String(actsOpen));
      });
      break;
    }
    case 'rc': rcLastPeer = id; post({ cmd: 'remote.ask', id }); break;
    case 'rc-cancel': post({ cmd: 'remote.cancel' }); break;
    case 'rc-stop': post({ cmd: 'remote.stop' }); break;
    case 'rc-dismiss': post({ cmd: 'remote.dismiss' }); break;
    case 'swap': post({ cmd: 'swap.open', id }); break;
    case 'mute': {
      const { muted } = shareVol(voipState, id);
      post({ cmd: 'voip.shareVolume', id, muted: !muted });
      break;
    }
    default:
  }
});
$('voip-stage').addEventListener('input', (e) => {
  if (e.target.dataset.act !== 'vol') return;
  const id = Number(e.target.closest('[data-stream]').dataset.stream);
  const vol = Number(e.target.value) / 100;
  e.target.closest('.stream-vol').querySelector('.stream-vol-val').textContent = `${Math.round(vol * 100)}%`;
  // Dragging the slider up unmutes, like everywhere else.
  post({ cmd: 'voip.shareVolume', id, volume: vol, muted: vol === 0 });
});
$('voip-stage').addEventListener('dblclick', (e) => {
  const pane = e.target.closest('[data-stream]');
  if (pane && pane.classList.contains('controlling')) return; // a double-click for their computer
  if (pane && !e.target.closest('.stream-bar, .stream-acts, .rc-card, .rc-banner, .rc-note')) setTheater(pane.classList.contains('full') ? null : Number(pane.dataset.stream));
});

/* Full screen: one stream fills the window and the window goes borderless
   full screen. Esc or double-click again comes back. */
function setTheater(id) {
  for (const vw of views.values()) vw.el.classList.toggle('full', vw.m.id === id);
  const on = id != null && views.has(id);
  document.documentElement.classList.toggle('theater', on);
  post({ cmd: 'window.fullscreen', on });
}
window.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && document.documentElement.classList.contains('theater')) setTheater(null);
});

/* Pop-out: the stream plays in the system's own floating picture-in-picture
   window, which stays on top of other apps. The canvas feeds it. */
async function popOut(vw) {
  if (!vw) return;
  const video = vw.el.querySelector('.pip-src');
  try {
    if (!video.srcObject) video.srcObject = vw.canvas.captureStream();
    await video.play();
    if (video.requestPictureInPicture) {
      await video.requestPictureInPicture();
    } else if (video.webkitSetPresentationMode) {
      video.webkitSetPresentationMode('picture-in-picture');
    } else {
      throw new Error('no picture-in-picture');
    }
    vw.el.classList.add('popped');
    hide(vw.el.querySelector('.stream-popped'), false);
    const back = () => popIn(vw);
    video.addEventListener('leavepictureinpicture', back, { once: true });
    video.addEventListener('webkitpresentationmodechanged', () => { if (video.webkitPresentationMode !== 'picture-in-picture') back(); });
  } catch (_) {
    shareError('This computer can\'t pop the stream out into its own window. Try full screen instead.');
  }
}

function popIn(vw) {
  if (!vw) return;
  const video = vw.el.querySelector('.pip-src');
  try {
    if (document.pictureInPictureElement === video) document.exitPictureInPicture();
    else if (video.webkitPresentationMode === 'picture-in-picture') video.webkitSetPresentationMode('inline');
  } catch (_) { /* already back */ }
  vw.el.classList.remove('popped');
  hide(vw.el.querySelector('.stream-popped'), true);
}

/* ---------------------------------------------------- right-click menu */

/* Volume and mute are yours alone and remembered by name; the host's mute and
   disconnect apply to everyone. */
function savedVolume(name) {
  try {
    const v = JSON.parse(localStorage.getItem(`kc-vol:${name}`) || 'null');
    return v && typeof v.vol === 'number' ? v : null;
  } catch (_) { return null; }
}

function saveVolume(name, vol, muted) {
  try { localStorage.setItem(`kc-vol:${name}`, JSON.stringify({ vol, muted })); } catch (_) { /* no storage */ }
}

function applySavedVolumes(v) {
  for (const m of v.members) {
    if (m.id === v.me || v.gains[m.id] != null) continue;
    const s = savedVolume(m.name);
    if (s && (s.muted || s.vol !== 1)) post({ cmd: 'voip.volume', id: m.id, gain: s.muted ? 0 : s.vol });
  }
}

const menu = $('ctxmenu');
function closeMenu() { hide(menu, true); menu.classList.remove('dc-dark'); }

function openMenu(m, x, y) {
  const v = voipState;
  const you = m.id === v.me;
  const g = v.gains[m.id];
  const s = savedVolume(m.name) || { vol: g == null || g === 0 ? 1 : g, muted: g === 0 };
  const parts = [`<div class="ctx-title"><span class="avatar" style="--h:${hue(m.name)}${picStyle(m.id)}">${esc(initials(m.name))}</span>${esc(m.name)}</div>`];
  if (!you) {
    parts.push(`
      <button class="ctx-item" data-dm="${m.id}">Message</button>
      <button class="ctx-item" data-verify-ctx="${m.id}">Safety code</button>
      <div class="ctx-sep"></div>
      <div class="ctx-sec">
        <div class="ctx-label"><span>User volume</span><span id="ctx-vol-val">${Math.round(s.vol * 100)}%</span></div>
        <input type="range" class="ctx-range" id="ctx-vol" min="0" max="400" step="5" value="${Math.round(s.vol * 100)}">
      </div>
      <label class="ctx-item"><input type="checkbox" id="ctx-mute" ${s.muted ? 'checked' : ''}> Mute for me</label>`);
  } else {
    parts.push('<div class="ctx-note">That\'s you. Use Mute and Deafen in the bottom-left dock.</div>');
  }
  const chans = v.channels || [];
  if (v.isHost && chans.length > 1) {
    const others = chans.filter((c) => c.id !== (m.channel || 1));
    parts.push(`<div class="ctx-sep"></div><div class="ctx-head">Move to</div>${others.map((c) => `<button class="ctx-item" data-move="${c.id}">${esc(c.name)}</button>`).join('')}`);
  }
  if (v.isHost && !m.host) {
    parts.push(`
      <div class="ctx-sep"></div>
      <div class="ctx-head">Host</div>
      <button class="ctx-item" data-mod="${m.smuted ? 'unmute' : 'mute'}">${m.smuted ? 'Unmute for everyone' : 'Mute for everyone'}</button>
      <button class="ctx-item danger" data-mod="kick">Disconnect from room</button>`);
  }
  menu.innerHTML = parts.join('');
  menu.dataset.member = m.id;
  menu.dataset.name = m.name;
  hide(menu, false);
  const r = menu.getBoundingClientRect();
  menu.style.left = `${Math.min(x, window.innerWidth - r.width - 8)}px`;
  menu.style.top = `${Math.min(y, window.innerHeight - r.height - 8)}px`;

  const apply = () => {
    const vol = Number($('ctx-vol').value) / 100;
    const muted = $('ctx-mute').checked;
    $('ctx-vol-val').textContent = `${Math.round(vol * 100)}%`;
    saveVolume(m.name, vol, muted);
    post({ cmd: 'voip.volume', id: m.id, gain: muted ? 0 : vol });
  };
  if (!you) {
    $('ctx-vol').addEventListener('input', apply);
    $('ctx-mute').addEventListener('change', apply);
  }
}

menu.addEventListener('click', async (e) => {
  const dm = e.target.closest('[data-dm]');
  if (dm) { closeMenu(); openDm(Number(dm.dataset.dm)); return; }
  const vf = e.target.closest('[data-verify-ctx]');
  if (vf) { closeMenu(); openVerify(Number(vf.dataset.verifyCtx)); return; }
  const mv = e.target.closest('[data-move]');
  if (mv) {
    post({ cmd: 'voip.channels', action: 'move', id: Number(menu.dataset.member), channel: Number(mv.dataset.move) });
    closeMenu();
    return;
  }
  const b = e.target.closest('[data-mod]');
  if (!b) return;
  const id = Number(menu.dataset.member);
  const action = b.dataset.mod;
  const name = menu.dataset.name;
  closeMenu();
  if (action === 'kick' && !await askConfirm(`Disconnect ${name} from the room?`, { title: `Disconnect ${name}?`, ok: 'Disconnect', danger: true })) return;
  post({ cmd: 'voip.mod', action, id });
});

document.getElementById('page-voip').addEventListener('contextmenu', (e) => {
  const row = e.target.closest('[data-member]');
  if (!row || !voipState) return;
  e.preventDefault();
  const m = voipState.members.find((x) => x.id === Number(row.dataset.member));
  if (m) openMenu(m, e.clientX, e.clientY);
});
document.addEventListener('mousedown', (e) => { if (!menu.contains(e.target)) closeMenu(); });
window.addEventListener('keydown', (e) => { if (e.key === 'Escape') closeMenu(); });
window.addEventListener('blur', closeMenu);
document.querySelectorAll('.page').forEach((p) => p.addEventListener('scroll', closeMenu));

/* ------------------------------------------------------------ host events */

$('share-peers').addEventListener('click', (e) => {
  const pr = e.target.closest('[data-peer-retry]');
  if (pr) post({ cmd: 'peer.retry', id: pr.dataset.peerRetry });
});
$('recv-link').addEventListener('click', (e) => {
  if (e.target.closest('[data-recv-retry]')) post({ cmd: 'recv.retry' });
});

/* ------------------------------------------------------- network permission */

function openFirewall() {
  $('fw-state').textContent = '';
  $('fw-go').disabled = false;
  hide($('fw-modal'), false);
}
$('fw-link').addEventListener('click', openFirewall);
$('fw-close').addEventListener('click', () => hide($('fw-modal'), true));
$('fw-modal').addEventListener('mousedown', (e) => { if (e.target === $('fw-modal')) hide($('fw-modal'), true); });
window.addEventListener('keydown', (e) => { if (e.key === 'Escape') hide($('fw-modal'), true); });
$('fw-go').addEventListener('click', () => {
  $('fw-go').disabled = true;
  $('fw-state').textContent = 'Waiting for Windows…';
  post({ cmd: 'firewall.reset' });
});

/* ----------------------------------------------------------------- mounts */

/* Sharing a folder: choose it, choose read only or read and write (the
   checkbox), start. Opening one: paste the code, then map it as a drive
   (Windows) or mount it (Mac), or browse it here. */
const ICON_DIR = '<svg width="15" height="15" viewBox="0 0 16 16" fill="none"><path d="M1.8 4.2c0-.7.5-1.2 1.2-1.2h3l1.5 1.6H13c.7 0 1.2.5 1.2 1.2v6.4c0 .7-.5 1.2-1.2 1.2H3c-.7 0-1.2-.5-1.2-1.2z" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/></svg>';
const ICON_UP = '<svg width="13" height="13" viewBox="0 0 16 16" fill="none"><path d="M8 13.5v-8M4.6 8.7 8 5.3l3.4 3.4M3 2.5h10" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>';
let lastMountJoins = 0, mountState = { os: BOOT.os, limit: null };

$('mount-pick').addEventListener('click', () => post({ cmd: 'mount.pick' }));
$('mount-write').addEventListener('change', () => {
  $('mount-write-desc').textContent = $('mount-write').checked
    ? 'On: read and write. They can also add, rename, change and delete files and folders in it.'
    : 'Off: read only. They can open and copy files, nothing else.';
});
$('mount-start').addEventListener('click', () => post({ cmd: 'mount.host', write: $('mount-write').checked }));
$('mount-join').addEventListener('click', () => post({ cmd: 'mount.join', code: $('mount-code').value }));
$('mount-code').addEventListener('keydown', (e) => { if (e.key === 'Enter') $('mount-join').click(); });
if (MAC) $('mount-tip').textContent = 'Then mount it (it shows in Finder\'s sidebar), or browse it here.';

function mountHostCard(h) {
  const m = h.mount;
  const tag = m.write ? '<span class="tag-sm rw">Read &amp; write</span>' : '<span class="tag-sm">Read only</span>';
  return `
    <div class="sess${h.st === 'live' ? ' live' : ''}">
      ${sessHead(`<span class="mount-title">${ICON_DIR}<b>${esc(m.name)}</b></span> ${tag}`, 'mount', h.st, `data-stop-host="${h.key}"`)}
      <p class="meta mount-path" title="${esc(m.folder)}">${esc(m.folder)}</p>
      ${h.st === 'starting' ? '<p class="meta">Getting a code from TailCat…</p>' : ''}
      ${h.st === 'live' && h.code ? `
        <div class="sess-code">
          <code class="code">${esc(h.code)}</code>
          <div class="row">
            <button class="btn small primary" data-copytext="${esc(h.code)}" data-code="1">Copy code</button>
            <span class="meta">Send this code to your friends. They paste it in Mounts → Open a shared folder.</span>
          </div>
        </div>` : ''}
      ${h.st === 'live' ? peersHtml(h.peers, 'Nobody has it open yet. Everyone who does shows up here.') : ''}
      ${h.st === 'error' && h.error ? `<p class="err on">${esc(h.error)}</p>` : ''}
      ${sessLog(`h${h.key}`, h.log)}
    </div>`;
}

/* The path parts of the browser's place, as a clickable trail. */
function crumbs(key, path) {
  const parts = path.split('/').filter(Boolean);
  let at = '';
  const links = [`<a class="crumb" data-mount-cd="${key}" data-path="">Top</a>`];
  for (const p of parts) {
    at = at ? `${at}/${p}` : p;
    links.push(`<a class="crumb" data-mount-cd="${key}" data-path="${esc(at)}">${esc(p)}</a>`);
  }
  return links.join('<span class="crumb-sep">/</span>');
}

function browserHtml(j, m) {
  const b = m.browse;
  const key = j.key;
  const join = (name) => (b.path ? `${b.path}/${name}` : name);
  let rows = '';
  if (b.loading && !b.entries.length) rows = '<div class="empty small">Loading…</div>';
  else if (b.error) rows = `<p class="err on">${esc(b.error)}</p>`;
  else if (!b.entries.length) rows = '<div class="empty small">This folder is empty.</div>';
  else {
    rows = b.entries.map((e) => `
      <div class="file">
        <span class="file-ico ${e.dir ? 'dir' : ''}">${e.dir ? ICON_DIR : esc(ext(e.name).slice(0, 4))}</span>
        <div class="file-main">
          ${e.dir
            ? `<a class="file-name link" data-mount-cd="${key}" data-path="${esc(join(e.name))}">${esc(e.name)}</a>`
            : `<span class="file-name">${esc(e.name)}</span>`}
          <span class="file-meta">${e.dir ? 'Folder' : size(e.size)}</span>
        </div>
        <button class="iconbtn" data-mount-get="${key}" data-path="${esc(join(e.name))}" data-dir="${e.dir ? 1 : 0}"
          title="${e.dir ? 'Download this folder and everything in it' : 'Download'}">${ICON_DL}</button>
      </div>`).join('');
  }
  return `
    <div class="browser">
      <div class="browser-head">
        <span class="crumbs">${crumbs(key, b.path)}</span>
        <span class="grow"></span>
        ${m.write ? `<button class="btn small" data-mount-put="${key}" data-path="${esc(b.path)}">${ICON_UP} Upload here</button>` : ''}
        <button class="btn small ghost" data-mount-close="${key}">Close</button>
      </div>
      <div class="filelist remote on">${rows}</div>
    </div>`;
}

function transfersHtml(j, m) {
  if (!m.transfers.length) return '';
  return `<div class="activity">${m.transfers.map((t) => {
    const what = `${t.up ? 'Uploading' : 'Downloading'} <b>${esc(t.name)}</b>`;
    let meta = t.total ? `${size(t.done)} of ${size(t.total)}${t.speed ? ` · ${speed(t.speed)}` : ''}` : (t.done ? size(t.done) : '');
    let btn = `<button class="btn small ghost" data-mount-cancel="${j.key}" data-id="${t.id}">Cancel</button>`;
    if (t.st === 'done') { meta = t.up ? 'Uploaded' : 'Saved'; btn = t.saved ? `<button class="iconbtn" data-mount-reveal="${j.key}" data-id="${t.id}" title="Show in folder">${ICON_FOLDER}</button>` : ''; }
    if (t.st === 'error') { meta = t.error; btn = ''; }
    return `
      <div class="act">
        <div class="act-row"><span>${t.st === 'done' ? (t.up ? 'Uploaded' : 'Downloaded') + ` <b>${esc(t.name)}</b>` : what}</span>
          <span class="meta ${t.st === 'error' ? 'bad' : ''}">${esc(meta)}</span>${btn}</div>
        ${t.st === 'going' ? `<div class="bar-wrap"><div class="bar" style="width:${pct(t.done, t.total)}%"></div></div>` : ''}
      </div>`;
  }).join('')}</div>`;
}

function mountJoinCard(j) {
  const m = j.mount;
  const name = m.name || 'Shared folder';
  const tag = m.name ? (m.write ? '<span class="tag-sm rw">Read &amp; write</span>' : '<span class="tag-sm">Read only</span>') : '';
  let body = '';
  if (j.st === 'live') {
    if (!m.name) {
      body = `<p class="meta">Getting the folder's details…</p>${m.error ? `<p class="warn on">${esc(m.error)}</p>` : ''}`;
    } else {
      const mapLabel = MAC ? 'Mount' : 'Map as drive';
      const actions = m.mounted
        ? `<span class="okline">Open as <b>${esc(m.mounted)}</b></span>
           <button class="btn small primary" data-mount-open="${j.key}">${MAC ? 'Show in Finder' : 'Open in Explorer'}</button>
           <button class="btn small" data-mount-unmap="${j.key}" ${m.busy ? 'disabled' : ''}>${m.busy === 'unmounting' ? 'Unmounting…' : 'Unmount'}</button>`
        : `<button class="btn small primary" data-mount-map="${j.key}" ${m.busy ? 'disabled' : ''}>${m.busy === 'mounting' ? (MAC ? 'Mounting…' : 'Mapping…') : mapLabel}</button>`;
      // Windows' WebDAV only opens files up to 50 MB unless that's raised.
      const lim = mountState.limit;
      const limitNote = mountState.os === 'windows' && lim != null && lim < 1e9
        ? `<p class="meta limit">Windows opens files up to ${Math.round(lim / 1e6)} MB from a drive like this.
             <a class="link" data-big-files="1">Allow big files (up to 4 GB)</a>, or download bigger ones below.</p>`
        : '';
      body = `
        <div class="mount-actions">
          ${actions}
          <button class="btn small" data-mount-browse="${j.key}">${m.browse ? 'Refresh' : 'Browse here'}</button>
        </div>
        ${m.error ? `<p class="warn on">${esc(m.error)}</p>` : ''}
        ${limitNote}
        ${m.browse ? browserHtml(j, m) : ''}
        ${transfersHtml(j, m)}`;
    }
  }
  return `
    <div class="sess${j.st === 'live' ? ' live' : ''}">
      ${sessHead(`<span class="mount-title">${ICON_DIR}<b>${esc(name)}</b></span> ${tag}`, 'join', j.st, `data-stop-join="${j.key}"`, hostHtml(j.hostName, j.link, { label: 'From', who: 'your friend' }, `data-join-retry="${j.key}"`))}
      ${j.st === 'starting' ? '<p class="meta">Reaching your friend through TailCat…</p>' : ''}
      ${j.st === 'unreachable' ? '<p class="warn on">Can\'t reach your friend. Check the code, and that they\'re still sharing the folder. Portside keeps trying.</p>' : ''}
      ${body}
      ${j.st === 'error' && j.error ? `<p class="err on">${esc(j.error)}</p>` : ''}
      ${sessLog(`j${j.key}`, j.log)}
    </div>`;
}

function renderMounts(state, hosts, joins) {
  mountState = state || mountState;
  $('mount-picked').textContent = state.pick || 'No folder chosen';
  $('mount-picked').title = state.pick || '';
  $('mount-picked').classList.toggle('chosen', !!state.pick);
  $('mount-start').disabled = !state.pick;
  $('mount-host-error').textContent = state.hostError;
  show($('mount-host-error'), state.hostError);
  $('mount-join-error').textContent = state.joinError;
  show($('mount-join-error'), state.joinError);
  if (joins.length > lastMountJoins) $('mount-code').value = '';
  lastMountJoins = joins.length;
  const count = (list, word) => (list.length ? `${list.filter((x) => x.st === 'live').length} ${word}` : '');
  $('mount-host-count').textContent = count(hosts, 'sharing');
  $('mount-join-count').textContent = count(joins, 'connected');
  setHtml($('mount-host-list'), hosts.length ? hosts.map(mountHostCard).join('')
    : '<div class="empty">Not sharing a folder. Choose one above and it shows up here with its code.</div>');
  setHtml($('mount-join-list'), joins.length ? joins.map(mountJoinCard).join('')
    : '<div class="empty">No shared folders open. Paste a mount code above to open one.</div>');
}

['mount-host-list', 'mount-join-list'].forEach((id) => $(id).addEventListener('click', (e) => {
  const t = e.target;
  const on = (attr) => t.closest(`[${attr}]`);
  let el;
  if ((el = on('data-mount-map'))) return post({ cmd: 'mount.map', key: Number(el.dataset.mountMap) });
  if ((el = on('data-mount-unmap'))) return post({ cmd: 'mount.unmap', key: Number(el.dataset.mountUnmap) });
  if ((el = on('data-mount-open'))) return post({ cmd: 'mount.open', key: Number(el.dataset.mountOpen) });
  if ((el = on('data-mount-browse'))) return post({ cmd: 'mount.browse', key: Number(el.dataset.mountBrowse), path: null });
  if ((el = on('data-mount-close'))) return post({ cmd: 'mount.browseClose', key: Number(el.dataset.mountClose) });
  if ((el = on('data-mount-cd'))) return post({ cmd: 'mount.browse', key: Number(el.dataset.mountCd), path: el.dataset.path });
  if ((el = on('data-mount-get'))) return post({ cmd: 'mount.get', key: Number(el.dataset.mountGet), path: el.dataset.path, dir: el.dataset.dir === '1' });
  if ((el = on('data-mount-put'))) return post({ cmd: 'mount.put', key: Number(el.dataset.mountPut), path: el.dataset.path });
  if ((el = on('data-mount-cancel'))) return post({ cmd: 'mount.cancel', key: Number(el.dataset.mountCancel), id: Number(el.dataset.id) });
  if ((el = on('data-mount-reveal'))) return post({ cmd: 'mount.reveal', key: Number(el.dataset.mountReveal), id: Number(el.dataset.id) });
  if (on('data-big-files')) return post({ cmd: 'mount.bigFiles' });
  return sessClick(e);
}));

/* ------------------------------------------------------------------- name */

/* Asked every time the app opens. The input starts empty with a random name
   as its grey placeholder: OK on its own takes the suggestion, and typing
   replaces it. It's used everywhere: rooms, and the hosts of ports and file
   shares you join see it next to how you're connected. */
const NAME_A = ['Sleepy', 'Fuzzy', 'Sneaky', 'Cosy', 'Zippy', 'Mellow', 'Brave', 'Lucky', 'Jolly', 'Sunny',
  'Quiet', 'Swift', 'Bouncy', 'Dapper', 'Cheeky', 'Misty', 'Velvet', 'Tiny', 'Clever', 'Breezy'];
const NAME_B = ['Kitten', 'Tabby', 'Panther', 'Lynx', 'Ocelot', 'Bobcat', 'Tiger', 'Puma', 'Cheetah', 'Jaguar',
  'Otter', 'Fox', 'Badger', 'Panda', 'Falcon', 'Owl', 'Hedgehog', 'Raccoon', 'Koala', 'Wombat'];
let myName = '';
let nameRequired = true;

function randomName() {
  const pick = (a) => a[Math.floor(Math.random() * a.length)];
  return `${pick(NAME_A)} ${pick(NAME_B)}`;
}

function openName(required) {
  nameRequired = required;
  const input = $('name-input');
  input.value = required ? '' : myName;
  input.placeholder = randomName();
  renderNamePic();
  hide($('name-modal'), false);
  setTimeout(() => { input.focus(); input.select(); }, 30);
}

function setMe(name) {
  myName = name;
  $('me-name').textContent = name;
  $('me-avatar').textContent = initials(name);
  $('me-avatar').style.setProperty('--h', hue(name));
  setPicEl($('me-avatar'), myPic);
  hide($('me-chip'), !name);
}

$('name-form').addEventListener('submit', (e) => {
  e.preventDefault();
  const input = $('name-input');
  const name = (input.value.trim() || input.placeholder).slice(0, 32);
  post({ cmd: 'name.set', name });
  setMe(name);
  hide($('name-modal'), true);
});
// Profile picture: cropped square, 96 px, as a JPEG small enough to send
// sealed to each member (the app checks it again).
const PIC_SIZE = 96;
const PIC_MAX = 9000;
function renderNamePic() {
  const name = $('name-input').value.trim() || myName || $('name-input').placeholder || '?';
  const el = $('name-pic');
  el.textContent = initials(name);
  el.style.setProperty('--h', hue(name));
  setPicEl(el, myPic);
  hide($('name-pic-clear'), !myPic);
}
function makePic(file) {
  return new Promise((resolve, reject) => {
    const url = URL.createObjectURL(file);
    const img = new Image();
    img.onload = () => {
      URL.revokeObjectURL(url);
      const side = Math.min(img.naturalWidth, img.naturalHeight);
      if (!side) return reject(new Error('empty'));
      const c = document.createElement('canvas');
      c.width = c.height = PIC_SIZE;
      const g = c.getContext('2d');
      g.fillStyle = '#fff';
      g.fillRect(0, 0, PIC_SIZE, PIC_SIZE);
      g.imageSmoothingQuality = 'high';
      g.drawImage(img, (img.naturalWidth - side) / 2, (img.naturalHeight - side) / 2, side, side, 0, 0, PIC_SIZE, PIC_SIZE);
      for (let q = 0.9; q > 0.2; q -= 0.1) {
        const b64 = c.toDataURL('image/jpeg', q).split(',')[1] || '';
        if (b64.length <= PIC_MAX) return resolve(b64);
      }
      reject(new Error('too big'));
    };
    img.onerror = () => { URL.revokeObjectURL(url); reject(new Error('bad image')); };
    img.src = url;
  });
}
$('name-pic-pick').addEventListener('click', () => $('name-pic-file').click());
$('name-pic-file').addEventListener('change', async (e) => {
  const file = e.target.files && e.target.files[0];
  e.target.value = '';
  if (!file) return;
  try {
    myPic = await makePic(file);
    post({ cmd: 'avatar.set', img: myPic });
    setPicEl($('me-avatar'), myPic);
    renderNamePic();
    if (voipState) renderVoip(voipState);
  } catch (_) {
    $('name-pic-desc').textContent = "That picture couldn't be opened. Try a PNG or JPEG.";
  }
});
$('name-pic-clear').addEventListener('click', () => {
  myPic = '';
  post({ cmd: 'avatar.set', img: '' });
  setPicEl($('me-avatar'), '');
  renderNamePic();
  if (voipState) renderVoip(voipState);
});
$('name-input').addEventListener('input', renderNamePic);
$('name-shuffle').addEventListener('click', () => {
  $('name-input').value = '';
  $('name-input').placeholder = randomName();
  $('name-input').focus();
});
$('me-chip').addEventListener('click', () => openName(false));
window.addEventListener('keydown', (e) => {
  if (e.key === 'Escape' && !nameRequired) hide($('name-modal'), true);
});
// The name from last time is kept; it's only asked for the first time.
if (BOOT.name) {
  setMe(BOOT.name);
} else {
  hide($('me-chip'), true);
  openName(true);
}

window.onHost = (msg) => {
  switch (msg.type) {
    case 'firewall':
      $('fw-go').disabled = false;
      $('fw-state').textContent = msg.ok
        ? 'Done. Reconnect, and press Allow when Windows asks.'
        : 'Not changed. See the message at the bottom.';
      break;
    case 'state': {
      lastInvitables = msg.invitables || [];
      crashNote = msg.crash || null;
      hide($('crash-banner'), !crashNote);
      histState = msg.voip && msg.voip.hist;
      renderHistModal(histState);
      renderSavedRooms(histState);
      renderHub(msg.hub || HUB_OFF, lastInvitables);
      renderConnections(msg.connections || []);
      renderShare(msg.share);
      renderRecv(msg.recv);
      renderTrackedPacks(msg.trackedPacks || [], !!msg.packScanning, msg.packScanNote || '');
      renderSwarm(msg.swarm);
      renderHosts(msg.hosts, msg.hostError);
      renderJoins(msg.joins, msg.joinError);
      renderPfCounts(msg.hosts, msg.joins);
      renderMounts(msg.mounts, msg.hosts.filter((h) => h.mount), msg.joins.filter((j) => j.mount));
      renderVoip(msg.voip);
      renderSwap(msg.swap);
      renderGameApi(msg.gameApi);
      if (msg.name && msg.name !== myName) setMe(msg.name);
      $('statusText').textContent = msg.status.text;
      $('lamp').className = msg.status.kind;
      const filesLive = msg.share.st === 'live' || msg.recv.st === 'live';
      const live = (x) => x.st === 'live';
      const portsLive = msg.hosts.some((h) => !h.mount && live(h)) || msg.joins.some((j) => !j.mount && live(j));
      const mountsLive = msg.hosts.some((h) => h.mount && live(h)) || msg.joins.some((j) => j.mount && live(j));
      const voipLiveNow = msg.voip.st === 'live';
      show($('files-badge'), filesLive);
      show($('ports-badge'), portsLive);
      show($('voip-badge'), voipLiveNow);
      show($('mounts-badge'), mountsLive);
      const hub = msg.hub || HUB_OFF;
      show($('hub-badge'), hub.st === 'live' || hub.invites.length > 0);
      // In a room and a hub: "Show in hub" keeps the room listed for everyone in it.
      const canHubInvite = hub.st === 'live' && msg.voip.st === 'live' && msg.voip.code;
      const voipShown = (hub.showInHub || []).includes('voip');
      hide($('voip-invite-hub'), !canHubInvite);
      hide($('voip-dd-hub'), !canHubInvite);
      $('voip-show-hub').checked = voipShown;
      $('voip-dd-hub').textContent = `Show in Hub: ${voipShown ? 'On' : 'Off'}`;
      document.documentElement.classList.toggle('live', filesLive || portsLive || voipLiveNow || mountsLive || hub.st === 'live');
      break;
    }
    case 'voipLive':
      voipLive(msg);
      break;
    case 'keybinds':
      kb = msg;
      renderKeybinds();
      break;
    case 'ptt':
      pttTick(!!msg.held);
      if (voipState) { voipState.pttHeld = !!msg.held; renderVoiceState(voipState); }
      break;
    case 'notifyOpen':
      openNotified(msg.tag);
      break;
    case 'downloads':
      dl = msg;
      renderDownloads();
      break;
    case 'fileProgress':
      patchFileProgress(msg);
      break;
    case 'voipTyping':
      onVoipTyping(msg);
      break;
    case 'overlayConfig':
      onOverlayConfig(msg);
      break;
    case 'remote':
      onRemote(msg);
      break;
    case 'video':
      onVideo(msg);
      break;
    case 'keyframe':
      ss.forceKey = true;
      break;
    case 'shareSources':
      onSources(msg);
      break;
    case 'shareThumb':
      onThumb(msg);
      break;
    case 'voipThumb':
      onMemberThumb(msg);
      break;
    case 'voipRing':
      onRing(msg);
      break;
    case 'pics':
      myPic = msg.me || '';
      pics = msg.others || {};
      setPicEl($('me-avatar'), myPic);
      renderNamePic();
      if (voipState) renderVoip(voipState);
      break;
    case 'preview':
      onPreview(msg);
      break;
    case 'videoRate':
      // Watchers' connections decide the bitrate (see media.rs RateControl).
      if (msg.native) {
        ss.rate = msg.bitrate;
        ss.fpsNow = msg.fps;
        break;
      }
      if (ss.encoder && ss.encoder.state === 'configured' && ss.config) {
        ss.config = { ...ss.config, bitrate: msg.bitrate };
        ss.rate = msg.bitrate;
        try { ss.encoder.configure(ss.config); } catch (_) { /* keeps the old rate */ }
      }
      break;
    case 'paste': {
      const input = $(msg.target);
      if (input && !input.disabled) {
        input.value = msg.text.trim();
        input.dispatchEvent(new Event('input'));
      }
      break;
    }
    case 'dropped':
      page('files');
      break;
    case 'goto':
      // An invite was joined: show where it's connecting (and any error there).
      page(msg.page);
      if (msg.view) pfView(msg.view);
      if (msg.set) setTab(msg.set);
      break;
    case 'window':
      document.documentElement.classList.toggle('maximized', msg.maximized);
      break;
    case 'systemTheme':
      systemTheme = msg.theme === 'dark' ? 'dark' : 'light';
      applyTheme();
      break;
    case 'voipAttached':
      $('voip-text').value = '';
      clearReply();
      break;
  }
};

$('data-link').addEventListener('click', () => post({ cmd: 'openData' }));
$('version').textContent = `v${BOOT.version} · TailCat ${BOOT.tailcat}`;

// Keyboard: Ctrl+1 to 6 (⌘ on a Mac) switch tabs, left to right.
window.addEventListener('keydown', (e) => {
  if (!(MAC ? e.metaKey : e.ctrlKey)) return;
  const tab = { 1: 'hub', 2: 'files', 3: 'ports', 4: 'voip', 5: 'mounts', 6: 'settings' }[e.key];
  if (tab) page(tab);
});
if (MAC) $('data-link').textContent = 'Portable · KittyConnectData';
document.addEventListener('contextmenu', (e) => { if (!e.target.closest('input, .code, .log-body, .err')) e.preventDefault(); });

/* ------------------------------------------------------ browser preview */

/* Opened as a plain page (no host), show a sample state so the layout can be
   checked in a browser. Never runs inside the app. */
/* --------------------------------------------------------------- settings */

function stopMicTest() {
  if (voipState && voipState.micTest) post({ cmd: 'voip.micTest', on: false });
}
function setTab(name) {
  if (name !== 'voice') stopMicTest();
  if (name === 'voice') post({ cmd: 'voip.devices' });
  if (kbRec && name !== 'keybinds') stopKbRecord(false);
  document.querySelectorAll('.set-tab').forEach((x) => x.classList.toggle('on', x.dataset.set === name));
  document.querySelectorAll('.set-pane').forEach((p) => p.classList.toggle('on', p.id === `set-${name}`));
}
document.querySelectorAll('.set-tab').forEach((t) => t.addEventListener('click', () => setTab(t.dataset.set)));

/* The game API: on or off, who's allowed, sessions running, and the
   "Allow this program?" prompt (shown on any tab). */
let apiPrompt = null;
function renderGameApi(g) {
  if (!g) return;
  $('api-on').checked = !!g.enabled;
  $('api-rows').classList.toggle('off', !g.enabled);
  $('api-addr').textContent = g.enabled ? (g.port ? `127.0.0.1:${g.port}` : 'Not listening') : 'Off';
  $('api-err').textContent = g.error || '';
  setHtml($('api-apps'), g.apps.length ? g.apps.map((a) => `
    <div class="person">
      <span class="avatar small" style="--h:${hue(a.name)}">${esc(initials(a.name))}</span>
      <span class="api-text">
        <span class="person-name">${esc(a.name)} <span class="meta">${esc(a.id)}</span></span>
        <span class="api-exe" title="${esc(a.exe || '')}">${esc(a.exe || 'Program file unknown')}</span>
      </span>
      <span class="grow"></span>
      ${a.connected ? '<span class="pill ok"><span class="dot"></span>Connected</span>' : ''}
      <button class="btn small ghost" data-api-remove="${esc(a.id)}" title="Its key stops working; it has to ask again">Remove</button>
    </div>`).join('') : '<div class="peers-empty">None yet. The first time a game connects, Portside asks you.</div>');
  hide($('api-sess-card'), !g.sessions.length);
  setHtml($('api-sessions'), g.sessions.map((s) => `
    <div class="person">
      <span class="api-text">
        <span class="person-name">${esc(s.app)}${s.title ? ` · ${esc(s.title)}` : ''}</span>
        <span class="api-exe">${s.kind === 'host' ? `Hosting on port ${s.port}` : `Joined ${esc(s.host)}'s session · this PC's port ${s.port}`}</span>
      </span>
      <span class="grow"></span>
      ${s.kind === 'join' && s.live ? linkPill({ path: s.path }, s.host) : ''}
      ${s.live ? '' : '<span class="pill busy"><span class="dot"></span>Starting</span>'}
    </div>`).join(''));
  const p = g.prompt;
  const was = apiPrompt;
  apiPrompt = p ? p.conn : null;
  hide($('api-ask'), !p);
  if (p && was !== p.conn) {
    $('api-ask-avatar').style.setProperty('--h', hue(p.name));
    $('api-ask-avatar').textContent = initials(p.name);
    $('api-ask-name').textContent = `${p.name} wants to use Portside`;
    $('api-ask-exe').textContent = p.exe ? p.exe : `Calls itself "${p.id}". Portside couldn't see which program file it is.`;
    hide($('api-ask-other'), !p.otherExe);
    $('api-ask-more').textContent = p.waiting > 1 ? `${p.waiting - 1} more waiting` : '';
  }
}
$('api-on').addEventListener('change', () => post({ cmd: 'api.enable', on: $('api-on').checked }));
$('api-apps').addEventListener('click', (e) => {
  const b = e.target.closest('[data-api-remove]');
  if (b) post({ cmd: 'api.remove', id: b.dataset.apiRemove });
});
$('api-allow').addEventListener('click', () => { if (apiPrompt != null) post({ cmd: 'api.allow', conn: apiPrompt }); });
$('api-deny').addEventListener('click', () => { if (apiPrompt != null) post({ cmd: 'api.deny', conn: apiPrompt }); });
$('about-version').textContent = BOOT.version ? `v${BOOT.version}` : '';
$('about-tailcat').textContent = BOOT.tailcat || '';
$('about-data').textContent = BOOT.dataDir || '';

/* The overlay's settings live in the app (it owns the overlay window and the
   hotkey); this page shows them and sends changes. */
let ov = {
  config: { enabled: false, hotkey: 'shift+grave', showVoice: true, names: 'always', streamOpacity: 1, hideFromCapture: true },
  supported: true,
  hotkeys: [{ id: 'shift+grave', label: 'Shift + `' }, { id: 'ctrl+grave', label: 'Ctrl + `' }, { id: 'alt+grave', label: 'Alt + `' }, { id: 'ctrl+shift+o', label: 'Ctrl + Shift + O' }],
  hotkeyError: '',
  pinned: null,
};

function ovSet(change) {
  post({ cmd: 'overlay.config', config: change });
}

function onOverlayConfig(msg) {
  ov = { ...ov, ...msg };
  const c = ov.config;
  $('ov-on').checked = !!c.enabled;
  $('ov-on').disabled = !ov.supported;
  hide($('ov-unsupported'), ov.supported);
  $('ov-rows').classList.toggle('off', !c.enabled || !ov.supported);
  const sel = $('ov-hotkey');
  const opts = ov.hotkeys.map((h) => `<option value="${esc(h.id)}">${esc(h.label)}</option>`).join('');
  if (sel.dataset.opts !== opts) {
    sel.innerHTML = opts;
    sel.dataset.opts = opts;
  }
  sel.value = c.hotkey;
  $('ov-hk-err').textContent = ov.hotkeyError || '';
  $('ov-voice').checked = !!c.showVoice;
  $('ov-names').value = c.names;
  if (document.activeElement !== $('ov-opacity')) $('ov-opacity').value = Math.round(c.streamOpacity * 100);
  $('ov-opacity-val').textContent = `${Math.round(c.streamOpacity * 100)}%`;
  $('ov-capture').checked = !!c.hideFromCapture;
  renderPins();
}

function renderPins() {
  document.querySelectorAll('#voip-stage .stream').forEach((el) => {
    const b = el.querySelector('[data-act="pin"]');
    if (!b) return;
    const on = ov.pinned === Number(el.dataset.stream);
    hide(b, !(ov.config.enabled && ov.supported));
    b.classList.toggle('pinned', on);
    b.title = on ? 'Unpin from over your game' : 'Pin over your game (overlay)';
  });
}

$('ov-on').addEventListener('change', () => ovSet({ enabled: $('ov-on').checked }));
$('ov-hotkey').addEventListener('change', () => ovSet({ hotkey: $('ov-hotkey').value }));
$('ov-voice').addEventListener('change', () => ovSet({ showVoice: $('ov-voice').checked }));
$('ov-names').addEventListener('change', () => ovSet({ names: $('ov-names').value }));
$('ov-capture').addEventListener('change', () => ovSet({ hideFromCapture: $('ov-capture').checked }));
$('ov-opacity').addEventListener('input', () => {
  $('ov-opacity-val').textContent = `${$('ov-opacity').value}%`;
  ovSet({ streamOpacity: Number($('ov-opacity').value) / 100 });
});
$('ov-open').addEventListener('click', () => post({ cmd: 'overlay.open' }));
$('ov-reset').addEventListener('click', () => post({ cmd: 'overlay.reset' }));
onOverlayConfig(ov);


/* ------------------------------------------- remote control and Swap Folder

   The actions tray under a stream you watch asks to control that person's
   computer (they type the code shown here into Portside on their side), or
   makes a Swap Folder for the two of you. While you control them, the mouse
   and keyboard over their picture go to their computer. */

let rc = { supported: false, mac: false, direct: true, config: { allow: true, stopKeys: ['Ctrl', 'KeyC'], swapOnDisk: false }, stopLabel: 'Ctrl + C', configError: '', notice: '', ask: null, ctl: null, incoming: null, live: null };
let rcChimed = null;   // the request we already played the sound for
let rcLastPeer = null; // whose stream the last request went to (where its notes show)

function keysHtml(label) {
  return String(label || '').split(' + ').map((k) => `<span class="kbd">${esc(k)}</span>`).join(' + ');
}

function onRemote(msg) {
  rc = { ...rc, ...msg };
  if (rc.incoming && rc.incoming.sid !== rcChimed) {
    rcChimed = rc.incoming.sid;
    tones(SOUND_REMOTE, true);
  }
  if (!rc.incoming) rcChimed = null;
  if (!rc.ctl) rcRelease();
  renderRemoteStreams();
  renderRemoteFloat();
  renderRemoteSettings();
}

function renderRemoteStreams() {
  for (const [id, vw] of views) {
    const el = vw.el;
    const name = vw.m.name;
    const askHere = rc.ask && rc.ask.peer === id;
    const ctlHere = rc.ctl && rc.ctl.peer === id;
    el.classList.toggle('controlling', !!ctlHere);
    if (ctlHere) el.tabIndex = 0; else el.removeAttribute('tabindex');
    hide(el.querySelector('.rc-banner'), !ctlHere);
    if (ctlHere) el.querySelector('.rc-banner-text').textContent = `You're controlling ${name}'s computer. Click their screen, then use your mouse and keyboard.`;
    hide(el.querySelector('.rc-card'), !askHere);
    if (askHere) {
      el.querySelector('.rc-card-title').textContent = `Read this code to ${name}`;
      el.querySelector('.rc-code').innerHTML = rc.ask.code.split('').map((d) => `<span>${esc(d)}</span>`).join('');
      const tries = rc.ask.triesLeft < 3 ? ` · ${rc.ask.triesLeft} ${rc.ask.triesLeft === 1 ? 'try' : 'tries'} left` : '';
      el.querySelector('.rc-card-sub').textContent = `${name} types it into Portside on their computer to let you in. ${rc.ask.left}s left${tries}`;
    }
    const noteHere = rc.notice && (askHere || ctlHere || rcLastPeer === id || (rcLastPeer == null && id === [...views.keys()][0]));
    hide(el.querySelector('.rc-note'), !noteHere);
    if (noteHere) el.querySelector('.rc-note-text').textContent = rc.notice;
    const b = el.querySelector('[data-act="rc"]');
    b.classList.toggle('on', !!ctlHere);
    b.querySelector('span').textContent = ctlHere ? 'Controlling' : askHere ? 'Asking…' : 'Remote control';
    b.disabled = !!(askHere || ctlHere || (rc.ctl && !ctlHere));
    const sb = el.querySelector('[data-act="swap"]');
    const sw = swapState && swapState.now;
    sb.classList.toggle('on', !!(sw && sw.peer === id));
    sb.disabled = !!(sw && sw.peer !== id) || !!(sw && sw.peer === id);
    sb.title = sw && sw.peer === id ? 'A Swap Folder with them is open (bottom right)' : 'Make a temporary folder you can both put files in';
  }
}

// ---- sending our mouse and keyboard while we control someone
let rcMove = null;
const rcQueue = [];
let rcFrame = 0;
const rcKeysDown = new Set();
const rcButtonsDown = new Set();

function rcPane(target) {
  const pane = target && target.closest && target.closest('.stream.controlling');
  return pane && rc.ctl && Number(pane.dataset.stream) === rc.ctl.peer ? pane : null;
}

// Where on their screen (0 to 1 each way): the picture is fitted inside the pane.
function rcPoint(pane, e) {
  const c = pane.querySelector('canvas');
  const r = c.getBoundingClientRect();
  const w = c.width || 1;
  const h = c.height || 1;
  const k = Math.min(r.width / w, r.height / h);
  const ox = r.left + (r.width - w * k) / 2;
  const oy = r.top + (r.height - h * k) / 2;
  const x = (e.clientX - ox) / (w * k);
  const y = (e.clientY - oy) / (h * k);
  return { x: Math.min(1, Math.max(0, x)), y: Math.min(1, Math.max(0, y)), inside: x >= 0 && x <= 1 && y >= 0 && y <= 1 };
}

function rcFlush() {
  rcFrame = 0;
  const ev = rcQueue.splice(0);
  if (rcMove) { ev.push(rcMove); rcMove = null; }
  for (let i = 0; i < ev.length; i += 48) post({ cmd: 'remote.input', ev: ev.slice(i, i + 48) });
}

// Moves are trimmed to one per frame; clicks, keys and the wheel go right
// away, in order, with the last move just before them so they land where the
// pointer is.
function rcSend(e) {
  if (e.t === 'm') {
    rcMove = e;
    if (!rcFrame) rcFrame = requestAnimationFrame(rcFlush);
    return;
  }
  if (rcMove) { rcQueue.push(rcMove); rcMove = null; }
  rcQueue.push(e);
  if (rcFrame) { cancelAnimationFrame(rcFrame); rcFrame = 0; }
  rcFlush();
}

// Lets go of everything we hold on their side (focus left, or it ended).
function rcRelease() {
  if (!rcKeysDown.size && !rcButtonsDown.size) return;
  if (rc.ctl) {
    for (const c of rcKeysDown) rcSend({ t: 'k', c, d: false });
    for (const b of rcButtonsDown) rcSend({ t: 'b', b, d: false, x: rcLastXY.x, y: rcLastXY.y });
  }
  rcKeysDown.clear();
  rcButtonsDown.clear();
}
let rcLastXY = { x: 0.5, y: 0.5 };
const rcButton = (b) => (b === 2 ? 1 : b === 1 ? 2 : 0);
const rcOnUi = (t) => t.closest('button, input, .stream-acts, .stream-bar, .rc-banner, .rc-note, .rc-card');

$('voip-stage').addEventListener('pointermove', (e) => {
  const pane = rcPane(e.target);
  if (!pane) return;
  const p = rcPoint(pane, e);
  rcLastXY = p;
  if (p.inside || rcButtonsDown.size) rcSend({ t: 'm', x: p.x, y: p.y });
});
$('voip-stage').addEventListener('pointerdown', (e) => {
  const pane = rcPane(e.target);
  if (!pane || rcOnUi(e.target)) return;
  const p = rcPoint(pane, e);
  pane.focus({ preventScroll: true });
  if (!p.inside) return;
  e.preventDefault();
  try { pane.setPointerCapture(e.pointerId); } catch (_) { /* fine */ }
  const b = rcButton(e.button);
  rcButtonsDown.add(b);
  rcLastXY = p;
  rcSend({ t: 'b', b, d: true, x: p.x, y: p.y });
});
// A button let go anywhere (even off their screen, or after the page redrew
// it) is let go on their side too, so nothing stays held down there.
window.addEventListener('pointerup', (e) => {
  const b = rcButton(e.button);
  if (!rc.ctl || !rcButtonsDown.has(b)) return;
  const pane = document.querySelector(`.stream.controlling[data-stream="${rc.ctl.peer}"]`);
  if (rcPane(e.target)) e.preventDefault();
  const p = pane ? rcPoint(pane, e) : rcLastXY;
  rcButtonsDown.delete(b);
  rcSend({ t: 'b', b, d: false, x: p.x, y: p.y });
}, true);
window.addEventListener('pointercancel', () => {
  if (!rc.ctl) return;
  for (const b of rcButtonsDown) rcSend({ t: 'b', b, d: false, x: rcLastXY.x, y: rcLastXY.y });
  rcButtonsDown.clear();
}, true);
$('voip-stage').addEventListener('contextmenu', (e) => { if (rcPane(e.target) && !rcOnUi(e.target)) e.preventDefault(); });
$('voip-stage').addEventListener('auxclick', (e) => { if (rcPane(e.target)) e.preventDefault(); });
$('voip-stage').addEventListener('wheel', (e) => {
  const pane = rcPane(e.target);
  if (!pane || rcOnUi(e.target)) return;
  e.preventDefault();
  const unit = e.deltaMode === 1 ? 33 : e.deltaMode === 2 ? 800 : 1;
  rcSend({ t: 'w', dx: e.deltaX * unit, dy: e.deltaY * unit });
}, { passive: false });
$('voip-stage').addEventListener('focusout', (e) => { if (rcPane(e.target) && !rcPane(e.relatedTarget)) rcRelease(); });
window.addEventListener('blur', () => rcRelease());
// Keys, while their screen has focus: every one goes to them (Escape too),
// and none does anything here. Caught first, before any other shortcut.
function rcKey(e, down) {
  if (!rc.ctl || !rcPane(document.activeElement) || !e.code) return;
  e.preventDefault();
  e.stopImmediatePropagation();
  if (down) rcKeysDown.add(e.code); else if (!rcKeysDown.delete(e.code)) return;
  rcSend({ t: 'k', c: e.code, d: down });
}
window.addEventListener('keydown', (e) => rcKey(e, true), true);
window.addEventListener('keyup', (e) => rcKey(e, false), true);

// ---- cards at the bottom right: a request, being controlled, a Swap Folder
function renderRemoteFloat() {
  const box = $('rc-float');
  const inc = rc.incoming;
  const live = rc.live;
  hide(box, !inc && !live);
  hide($('rc-inc'), !inc);
  hide($('rc-live'), !live);
  if (inc) {
    $('rc-inc-name').textContent = inc.name;
    $('rc-inc-err').textContent = inc.error || '';
    show($('rc-inc-err'), !!inc.error);
  }
  if (live) {
    $('rc-live-name').textContent = live.name;
    $('rc-live-keys').innerHTML = keysHtml(rc.stopLabel);
  }
}
$('rc-inc-code').addEventListener('input', () => {
  $('rc-inc-code').value = $('rc-inc-code').value.replace(/\D/g, '').slice(0, 4);
  $('rc-inc-allow').disabled = $('rc-inc-code').value.length !== 4;
});
$('rc-inc-code').addEventListener('keydown', (e) => { if (e.key === 'Enter' && !$('rc-inc-allow').disabled) $('rc-inc-allow').click(); });
$('rc-inc-allow').addEventListener('click', () => {
  post({ cmd: 'remote.code', code: $('rc-inc-code').value });
  $('rc-inc-code').value = '';
  $('rc-inc-allow').disabled = true;
});
$('rc-inc-no').addEventListener('click', () => post({ cmd: 'remote.decline' }));
$('rc-inc-show').addEventListener('click', () => post({ cmd: 'remote.focus' }));
$('rc-live-stop').addEventListener('click', () => post({ cmd: 'remote.stop', here: true }));

let swapState = null;
function fmtBytes(n) {
  if (n >= 1e9) return `${(n / 1e9).toFixed(1)} GB`;
  if (n >= 1e6) return `${Math.round(n / 1e6)} MB`;
  if (n >= 1e3) return `${Math.round(n / 1e3)} KB`;
  return `${n} bytes`;
}
function renderSwap(sw) {
  swapState = sw || null;
  const now = sw && sw.now;
  const note = sw && sw.notice;
  hide($('swap-float'), !now && !note);
  hide($('swap-note'), !note || !!now);
  if (note) $('swap-note-text').textContent = note;
  hide($('swap-card'), !now);
  if (now) {
    const where = now.ram ? 'in memory, nothing saved to disk' : "in Portside's folder on disk";
    let title = '';
    let sub = '';
    if (now.st === 'offered') {
      title = `${now.name} shared a Swap Folder with you`;
      sub = `A temporary folder you can both put files in (${where}). Everything in it is deleted when it closes.`;
    } else if (now.st === 'hosting') {
      title = `Swap Folder with ${now.name}`;
      sub = !now.ready ? `Starting… ${now.name} gets it in a moment.`
        : now.ram && now.used != null ? `${fmtBytes(now.used)} of ${fmtBytes(now.cap)} used · in memory, nothing saved to disk`
        : `On disk in Portside's folder, deleted when it closes`;
      if (now.drive) sub += ` · open as ${now.drive}`;
    } else {
      title = `Swap Folder from ${now.name}`;
      sub = now.busy ? 'Opening it…' : now.drive ? `Open as ${now.drive}. Everything in it is deleted when it closes.` : 'Connected. Everything in it is deleted when it closes.';
    }
    $('swap-title').textContent = title;
    $('swap-sub').textContent = sub;
    $('swap-err').textContent = now.error || '';
    show($('swap-err'), !!now.error);
    hide($('swap-accept'), now.st !== 'offered');
    hide($('swap-decline'), now.st !== 'offered');
    hide($('swap-show'), now.st === 'offered');
    hide($('swap-close'), now.st === 'offered');
  }
  renderRemoteStreams();
}
$('swap-accept').addEventListener('click', () => post({ cmd: 'swap.accept' }));
$('swap-decline').addEventListener('click', () => post({ cmd: 'swap.decline' }));
$('swap-show').addEventListener('click', () => post({ cmd: 'swap.show' }));
$('swap-close').addEventListener('click', () => post({ cmd: 'swap.close' }));
$('swap-note-x').addEventListener('click', () => post({ cmd: 'swap.dismiss' }));

// ---- Settings: remote control
const KEY_LABELS = { Ctrl: 'Ctrl', Shift: 'Shift', Alt: 'Alt', Meta: 'Win', Escape: 'Esc', Space: 'Space', Backquote: '`', Minus: '-', Equal: '=', BracketLeft: '[', BracketRight: ']', Backslash: '\\', Semicolon: ';', Quote: "'", Comma: ',', Period: '.', Slash: '/' };
const MOD_OF = { ControlLeft: 'Ctrl', ControlRight: 'Ctrl', ShiftLeft: 'Shift', ShiftRight: 'Shift', AltLeft: 'Alt', AltRight: 'Alt', MetaLeft: 'Meta', MetaRight: 'Meta' };
const MOD_ORDER = ['Ctrl', 'Shift', 'Alt', 'Meta'];
function keyName(k) {
  if (rc.mac && k === 'Ctrl') return 'Control';
  if (rc.mac && k === 'Alt') return 'Option';
  if (rc.mac && k === 'Meta') return 'Command';
  if (KEY_LABELS[k]) return KEY_LABELS[k];
  return k.replace(/^Key/, '').replace(/^Digit/, '').replace(/^Arrow/, '').replace(/^Numpad/, 'Num ');
}
function comboKeys(set) {
  const keys = [...set];
  const mods = MOD_ORDER.filter((m) => keys.includes(m));
  return mods.concat(keys.filter((k) => !MOD_ORDER.includes(k)));
}
let recording = null; // { held: Set, best: [] } while recording a new stop shortcut

function renderRemoteSettings() {
  const c = rc.config || {};
  $('rc-allow').checked = c.allow !== false;
  $('rc-disk').checked = !!c.swapOnDisk;
  hide($('rc-unsupported'), rc.supported !== false);
  if (!recording) $('rc-keys').innerHTML = keysHtml(rc.stopLabel);
  $('rc-keys-err').textContent = rc.configError || '';
  show($('rc-keys-err'), !!rc.configError);
  $('rc-record').textContent = recording ? 'Press the keys…' : 'Change';
  $('rc-record').classList.toggle('primary', !!recording);
  $('rc-keys').classList.toggle('recording', !!recording);
}
function stopRecording(save) {
  if (!recording) return;
  const keys = recording.best;
  recording = null;
  if (save && keys.length) post({ cmd: 'remote.config', config: { stopKeys: keys } });
  renderRemoteSettings();
}
$('rc-record').addEventListener('click', () => {
  if (recording) return stopRecording(false);
  recording = { held: new Set(), best: [] };
  $('rc-keys').innerHTML = '<span class="rc-keys-hint">Hold the keys together, then let go</span>';
  renderRemoteSettings();
});
window.addEventListener('keydown', (e) => {
  if (!recording) return;
  e.preventDefault();
  e.stopImmediatePropagation();
  if (e.code === 'Escape' && !recording.held.size) return stopRecording(false);
  recording.held.add(MOD_OF[e.code] || e.code);
  const now = comboKeys(recording.held);
  if (now.length > recording.best.length) recording.best = now.slice(0, 4);
  $('rc-keys').innerHTML = keysHtml(recording.best.map(keyName).join(' + '));
}, true);
window.addEventListener('keyup', (e) => {
  if (!recording) return;
  e.preventDefault();
  e.stopImmediatePropagation();
  recording.held.delete(MOD_OF[e.code] || e.code);
  // Done when every key is let go.
  if (!recording.held.size) stopRecording(true);
}, true);
$('rc-reset').addEventListener('click', () => post({ cmd: 'remote.config', config: { stopKeys: ['Ctrl', 'KeyC'] } }));
$('rc-allow').addEventListener('change', () => post({ cmd: 'remote.config', config: { allow: $('rc-allow').checked } }));
$('rc-disk').addEventListener('change', () => post({ cmd: 'remote.config', config: { swapOnDisk: $('rc-disk').checked } }));
renderRemoteSettings();


// ---- Settings: keybinds (push to talk, toggle mute, toggle deafen)
const KB_ROWS = [
  ['ptt', 'Push to talk', 'Hold to talk. Switch on Push to talk in Voice to use it.'],
  ['mute', 'Toggle mute', 'Mute or unmute yourself.'],
  ['deafen', 'Toggle deafen', "Stop hearing the call (and mute), or come back."],
];
const MOUSE_OF = { 1: 'Mouse3', 3: 'Mouse4', 4: 'Mouse5' };
const MOUSE_LABEL = { Mouse3: 'Middle mouse', Mouse4: 'Mouse 4', Mouse5: 'Mouse 5' };
let kbRec = null; // { which, held: Set, best: [] } while recording a keybind

function kbLabel(keys) {
  return (keys || []).map((k) => MOUSE_LABEL[k] || keyName(k)).join(' + ');
}
function renderKeybinds() {
  setHtml($('kb-rows'), KB_ROWS.map(([which, title, desc]) => {
    const rec = kbRec && kbRec.which === which;
    const label = rec ? (kbRec.best.length ? kbLabel(kbRec.best) : '') : (kb.labels || {})[which];
    const set = !!(kb.config && (kb.config[which] || []).length);
    return `
      <div class="set-row kb-row${rec ? ' recording' : ''}">
        <span class="set-text">
          <span class="set-title">${title}</span>
          <span class="set-desc">${desc}</span>
        </span>
        <span class="rc-keys-set">
          <span class="rc-keys">${rec && !label ? '<span class="rc-keys-hint">Press a key or mouse button</span>' : (label ? keysHtml(label) : '')}</span>
          <button class="btn small${rec ? ' primary' : ''}" data-kb-set="${which}">${rec ? 'Cancel' : (set ? 'Change' : 'Set')}</button>
          ${set && !rec ? `<button class="btn small ghost" data-kb-clear="${which}">Clear</button>` : ''}
        </span>
      </div>`;
  }).join(''));
  const anySet = KB_ROWS.some(([w]) => kb.config && (kb.config[w] || []).length);
  let status = '';
  if (!kb.supported) status = 'On this computer, keybinds work while Portside is in front.';
  else if (anySet && !kb.global) status = kb.error || 'Keybinds work while Portside is in front for now.';
  $('kb-status').textContent = status;
  show($('kb-status'), status);
  show($('kb-perm-row'), !!kb.needsPermission);
  const err = kb.global || !anySet ? kb.error : '';
  $('kb-err').textContent = err && err !== status ? err : '';
  show($('kb-err'), err && err !== status);
  vsRender();
}
function startKbRecord(which) {
  kbRec = { which, held: new Set(), best: [] };
  renderKeybinds();
}
function stopKbRecord(save) {
  if (!kbRec) return;
  const { which, best } = kbRec;
  kbRec = null;
  if (save && best.length) post({ cmd: 'keys.set', which, keys: best });
  renderKeybinds();
}
$('kb-rows').addEventListener('click', (e) => {
  const set = e.target.closest('[data-kb-set]');
  if (set) {
    if (kbRec && kbRec.which === set.dataset.kbSet) return stopKbRecord(false);
    return startKbRecord(set.dataset.kbSet);
  }
  const clear = e.target.closest('[data-kb-clear]');
  if (clear) post({ cmd: 'keys.set', which: clear.dataset.kbClear, keys: [] });
});
$('kb-perm').addEventListener('click', () => post({ cmd: 'keys.permission' }));
$('kb-retry').addEventListener('click', () => post({ cmd: 'keys.retry' }));
$('kb-overlay').addEventListener('click', () => setTab('overlay'));
function kbKey(e) {
  if (!kbRec) return false;
  e.preventDefault();
  e.stopImmediatePropagation();
  return true;
}
window.addEventListener('keydown', (e) => {
  if (!kbKey(e)) return;
  if (e.code === 'Escape' && !kbRec.held.size) return stopKbRecord(false);
  kbRec.held.add(MOD_OF[e.code] || e.code);
  const now = comboKeys(kbRec.held);
  if (now.length > kbRec.best.length) kbRec.best = now.slice(0, 4);
  renderKeybinds();
}, true);
window.addEventListener('keyup', (e) => {
  if (!kbKey(e)) return;
  kbRec.held.delete(MOD_OF[e.code] || e.code);
  if (!kbRec.held.size) stopKbRecord(true);
}, true);
window.addEventListener('mousedown', (e) => {
  if (!kbRec || !MOUSE_OF[e.button]) return;
  e.preventDefault();
  const mods = comboKeys(kbRec.held).filter((k) => MOD_ORDER.includes(k));
  kbRec.best = mods.concat(MOUSE_OF[e.button]);
  stopKbRecord(true);
}, true);
// Side buttons would go back a page in some views: not while recording.
window.addEventListener('mouseup', (e) => { if (MOUSE_OF[e.button] && e.button > 2) e.preventDefault(); }, true);

/* While Portside can't watch keys system-wide, keybinds still work with
   its window in front (not while typing in a box, except push to talk with
   a mouse button). */
function kbMatch(keys, held) {
  return keys && keys.length && keys.every((k) => held.has(k));
}
const kbHeld = new Set();
let kbTalking = false;
function kbLocal(code, down, inField) {
  if (kb.global || kbRec) return;
  const name = MOD_OF[code] || code;
  const c = kb.config || {};
  if (down) {
    if (kbHeld.has(name)) return;
    kbHeld.add(name);
    if (!inField) {
      if (kbMatch(c.mute, kbHeld) && c.mute.includes(name)) toggleMute();
      if (kbMatch(c.deafen, kbHeld) && c.deafen.includes(name)) toggleDeaf();
    }
    if (!kbTalking && kbMatch(c.ptt, kbHeld) && (!inField || name.startsWith('Mouse'))) {
      kbTalking = true;
      post({ cmd: 'voip.ptt', held: true });
      pttTick(true);
    }
  } else {
    kbHeld.delete(name);
    if (kbTalking && !kbMatch(c.ptt, kbHeld)) {
      kbTalking = false;
      post({ cmd: 'voip.ptt', held: false });
      pttTick(false);
    }
  }
}
const isField = (t) => !!(t && t.closest && t.closest('input, textarea, select, [contenteditable="true"]'));
window.addEventListener('keydown', (e) => kbLocal(e.code, true, isField(e.target)));
window.addEventListener('keyup', (e) => kbLocal(e.code, false, isField(e.target)));
window.addEventListener('mousedown', (e) => { if (MOUSE_OF[e.button]) kbLocal(MOUSE_OF[e.button], true, false); });
window.addEventListener('mouseup', (e) => { if (MOUSE_OF[e.button]) kbLocal(MOUSE_OF[e.button], false, false); });
window.addEventListener('blur', () => {
  kbHeld.clear();
  if (kbTalking) { kbTalking = false; post({ cmd: 'voip.ptt', held: false }); }
});
function pttTick(on) {
  if (vs.pushToTalk && vs.pttClick && voipState && voipState.inVoice) tones(on ? SOUND_PTT_ON : SOUND_PTT_OFF, true);
}
renderKeybinds();

// ---- Settings: notifications for mentions and DMs
const NT_DEFAULT = { on: true, mention: true, everyone: true, dm: true, text: false, sound: true };
let nt = { ...NT_DEFAULT };
try { nt = { ...NT_DEFAULT, ...JSON.parse(localStorage.getItem('kc-notify') || '{}') }; } catch (_) { /* defaults */ }
function ntRender() {
  $('nt-on').checked = nt.on;
  for (const k of ['mention', 'everyone', 'dm', 'text', 'sound']) {
    $(`nt-${k}`).checked = !!nt[k];
    $(`nt-${k}`).disabled = !nt.on;
  }
}
function ntSave() {
  try { localStorage.setItem('kc-notify', JSON.stringify(nt)); } catch (_) { /* no storage */ }
  ntRender();
}
for (const k of ['on', 'mention', 'everyone', 'dm', 'text', 'sound']) {
  $(`nt-${k}`).addEventListener('change', () => { nt[k] = $(`nt-${k}`).checked; ntSave(); if (k === 'sound' && nt.sound) tones(SOUND_PING, true); });
}
ntRender();

/* New messages that ping you: your name, @everyone or @here, a reply to
   you, or a DM. Only messages that arrive while you're in the room (not
   history loading in), never your own. */
let pingGen = null;
const pingSeen = new Map(); // conversation → highest message id looked at
const pingLast = new Map(); // conversation → when it last pinged
function mentionsMe(text, myName) {
  if (!text || !myName) return false;
  const n = myName.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  return new RegExp(`@${n}(?=$|[^\\p{L}\\p{N}_])`, 'iu').test(text);
}
function mentionPings(v) {
  if (v.st !== 'live' || !v.chat) { pingGen = null; return; }
  const fresh = pingGen !== v.gen;
  if (fresh) { pingGen = v.gen; pingSeen.clear(); }
  const me = (v.members || []).find((m) => m.id === v.me);
  const myName = (me && me.name) || v.name || '';
  const byId = new Map(v.chat.map((m) => [m.id, m]));
  for (const m of v.chat) {
    const conv = convOf(m);
    const seen = pingSeen.get(conv);
    if (!m.id || (seen != null && m.id <= seen)) continue;
    pingSeen.set(conv, Math.max(seen || 0, m.id));
    // (Older than a minute: history coming in, not something new.)
    const old = m.ts && m.ts < Date.now() / 1000 - 60;
    if (fresh || (seen == null && !pingStarted.has(v.gen)) || old || m.system || m.from === v.me || m.hist || !nt.on) continue;
    const reply = m.replyTo && byId.get(m.replyTo);
    let why = null;
    if (m.dm != null) why = nt.dm ? 'dm' : null;
    else if (nt.mention && (mentionsMe(m.text, myName) || (reply && reply.from === v.me))) why = 'mention';
    else if (nt.everyone && /@(everyone|here)(?=$|[^\p{L}\p{N}_])/iu.test(m.text || '')) why = 'everyone';
    if (!why) continue;
    const now = Date.now();
    if (now - (pingLast.get(conv) || 0) < 4000) continue;
    pingLast.set(conv, now);
    notifyFor(v, m, conv, why);
  }
  pingStarted.add(v.gen);
}
const pingStarted = new Set();
function notifyFor(v, m, conv, why) {
  const author = ((v.members || []).find((x) => x.id === m.from) || {}).name || m.name || 'Someone';
  const ch = conv > 0 ? (textChannels(v).find((c) => c.id === conv) || {}).name || 'general' : null;
  const where = ch ? `#${ch}` : 'a direct message';
  const room = v.room || 'your room';
  const viewing = curPage === 'voip' && voipCenterView === 'chat' && activeTextChannel === conv;
  let title, body;
  if (nt.text) {
    title = ch ? `${author} in #${ch}` : author;
    body = (m.text || (m.file ? `Sent ${m.file.name || 'a file'}` : '')).trim() || 'New message';
  } else {
    title = room;
    body = why === 'dm' ? `${author} sent you a direct message` : why === 'everyone' ? `${author} pinged everyone in ${where}` : `${author} mentioned you in ${where}`;
  }
  post({ cmd: 'notify', title, body, tag: `${v.gen}:${conv}`, viewing });
  if (nt.sound && !(viewing && document.hasFocus())) tones(SOUND_PING, true);
}
function openNotified(tag) {
  const [gen, conv] = String(tag || '').split(':').map(Number);
  page('voip');
  if (voipState && voipState.gen === gen && conv) selectTextChannel(conv);
}

// ---- Settings: downloads
let dl = { resume: true, retryMins: 0, conns: 6, swarm: true, seedAfter: true, uploadLimitMBs: 0, storage: null };
function renderDownloadStorage() {
  const st = dl.storage;
  const el = $('dl-storage');
  const btn = $('dl-clear-parts');
  if (!el) return;
  if (!st) {
    el.textContent = 'Saved inside KittyConnect/data/downloads.';
    if (btn) btn.disabled = true;
    return;
  }
  const doneTxt = `${st.downloadsFiles || 0} file${st.downloadsFiles === 1 ? '' : 's'} (${size(st.downloadsBytes || 0)})`;
  const partTxt = st.partialFiles
    ? ` · ${st.partialFiles} unfinished (${size(st.partialBytes || 0)})`
    : ' · no unfinished parts';
  el.textContent = `${doneTxt}${partTxt}`;
  if (btn) btn.disabled = !st.partialFiles;
}
function renderDownloads() {
  $('dl-resume').checked = dl.resume !== false;
  const rm = dl.retryMins != null ? dl.retryMins : 0;
  $('dl-retry').value = String(rm);
  $('dl-retry').disabled = dl.resume === false;
  $('dl-conns').value = String(dl.conns || 6);
  $('dl-swarm').checked = dl.swarm !== false;
  $('dl-seed-after').checked = dl.seedAfter !== false;
  $('dl-seed-after').disabled = dl.swarm === false;
  $('dl-upload-limit').value = String(dl.uploadLimitMBs != null ? dl.uploadLimitMBs : 0);
  if (dl.inbox) $('dl-inbox').textContent = dl.inbox;
  if (dl.inboxCustom != null) {
    hide($('dl-reset-inbox'), !dl.inboxCustom);
    hide($('recv-reset-inbox'), !dl.inboxCustom);
  }
  renderDownloadStorage();
}
$('dl-resume').addEventListener('change', () => post({ cmd: 'downloads.config', config: { resume: $('dl-resume').checked } }));
$('dl-retry').addEventListener('change', () => post({ cmd: 'downloads.config', config: { retryMins: Number($('dl-retry').value) } }));
$('dl-conns').addEventListener('change', () => post({ cmd: 'downloads.config', config: { conns: Number($('dl-conns').value) } }));
$('dl-swarm').addEventListener('change', () => post({ cmd: 'downloads.config', config: { swarm: $('dl-swarm').checked } }));
$('dl-seed-after').addEventListener('change', () => post({ cmd: 'downloads.config', config: { seedAfter: $('dl-seed-after').checked } }));
$('dl-upload-limit').addEventListener('change', () => post({ cmd: 'downloads.config', config: { uploadLimitMBs: Number($('dl-upload-limit').value) } }));
$('dl-pick-inbox').addEventListener('click', () => post({ cmd: 'downloads.pickInbox' }));
$('dl-reset-inbox').addEventListener('click', () => post({ cmd: 'downloads.resetInbox' }));
$('dl-open').addEventListener('click', () => post({ cmd: 'recv.openInbox' }));
$('dl-clear-parts').addEventListener('click', () => post({ cmd: 'downloads.clearParts' }));
renderDownloads();

var demoState = null;
var demoNextMsgId = 20;
var demoNextTcId = 10;
var demoNextVcId = 10;

function demo(msg) {
  if (!msg) return;
  // Settings work in the browser preview too.
  if (msg.cmd === 'overlay.config') {
    ov = { ...ov, config: { ...ov.config, ...msg.config } };
    onOverlayConfig(ov);
    return;
  }
  if (msg.cmd === 'overlay.pin') {
    ov = { ...ov, pinned: ov.pinned === msg.id ? null : msg.id };
    onOverlayConfig(ov);
    return;
  }
  if (msg.cmd === 'theme.set') {
    return;
  }
  if (!demoState || !demoState.voip) return;
  const v = demoState.voip;
  const me = v.members.find((m) => m.id === v.me);
  const ts = Math.floor(Date.now() / 1000);
  switch (msg.cmd) {
    case 'voip.selectTextChannel':
      v.activeTextChannel = msg.channel || 1;
      v.activeDm = msg.dm || null;
      return;
    case 'voip.dmTimer':
      v.dmTimers = { ...(v.dmTimers || {}), [msg.dm]: msg.ttl };
      break;
    case 'voip.chat': {
      const ch = msg.channel || 1;
      const ref = msg.replyTo ? v.chat.find((m) => m.id === msg.replyTo) : null;
      const ttl = msg.dm ? (v.dmTimers || {})[msg.dm] : (v.textChannels.find((c) => c.id === ch) || {}).ttl;
      v.chat.push({
        id: demoNextMsgId++,
        ...(msg.dm ? { dm: msg.dm } : { channel: ch }),
        expires: ttl ? ts + ttl : undefined,
        from: v.me,
        name: v.name,
        text: msg.text,
        ts,
        replyTo: ref ? ref.id : null,
        replyAuthor: ref ? ref.name : null,
        replyText: ref ? (ref.text || (ref.file ? `Attachment: ${ref.file.name}` : '')) : null,
        reactions: {},
        pinned: false,
        edited: false,
      });
      break;
    }
    case 'voip.edit': {
      const m = v.chat.find((x) => x.id === msg.id);
      if (m && m.from === v.me && msg.text) { m.text = msg.text; m.edited = true; }
      break;
    }
    case 'voip.delete':
      v.chat = v.chat.filter((x) => x.id !== msg.id);
      break;
    case 'voip.react': {
      const m = v.chat.find((x) => x.id === msg.id);
      if (m && msg.emoji) {
        m.reactions = m.reactions || {};
        const arr = m.reactions[msg.emoji] || [];
        const i = arr.indexOf(v.me);
        if (i >= 0) arr.splice(i, 1); else arr.push(v.me);
        if (arr.length) m.reactions[msg.emoji] = arr; else delete m.reactions[msg.emoji];
      }
      break;
    }
    case 'voip.pin': {
      const m = v.chat.find((x) => x.id === msg.id);
      if (m) m.pinned = !!msg.pin;
      break;
    }
    case 'voip.tchannels': {
      const clean = (s) => String(s || '').trim().toLowerCase().replace(/[^a-z0-9_-]+/g, '-').replace(/^-|-$/g, '') || 'channel';
      if (msg.action === 'add' && v.textChannels.length < 12) {
        const id = demoNextTcId++;
        v.textChannels.push({ id, name: clean(msg.name), topic: (msg.topic || '').trim() });
        activeTextChannel = id;
      } else if (msg.action === 'edit') {
        const c = v.textChannels.find((x) => x.id === msg.channel);
        if (c) { c.name = clean(msg.name); c.topic = (msg.topic || '').trim(); if (msg.ttl != null) c.ttl = msg.ttl; }
      } else if (msg.action === 'remove' && msg.channel !== 1) {
        v.textChannels = v.textChannels.filter((x) => x.id !== msg.channel);
        v.chat = v.chat.filter((m) => (m.channel || 1) !== msg.channel);
      }
      break;
    }
    case 'voip.channels': {
      if (msg.action === 'add' && v.channels.length < 8) {
        v.channels.push({ id: demoNextVcId++, name: String(msg.name || 'Voice').trim() });
      } else if (msg.action === 'rename') {
        const c = v.channels.find((x) => x.id === msg.channel);
        if (c && msg.name) c.name = String(msg.name).trim();
      } else if (msg.action === 'remove' && msg.channel !== 1) {
        v.channels = v.channels.filter((x) => x.id !== msg.channel);
        v.members.forEach((m) => { if (m.channel === msg.channel) m.channel = 1; });
        if (v.channel === msg.channel) v.channel = 1;
      }
      break;
    }
    case 'voip.renameRoom':
      if (msg.name) v.room = String(msg.name).trim();
      break;
    case 'voip.voice':
      v.inVoice = !!msg.on;
      if (msg.on && msg.channel) v.channel = msg.channel;
      if (me) { me.voice = v.inVoice; if (msg.channel) me.channel = msg.channel; }
      break;
    case 'voip.mute':
      v.muted = !!msg.muted;
      v.deaf = !!msg.deaf;
      if (me) { me.muted = v.muted; me.deaf = v.deaf; }
      break;
    case 'voip.toggle':
      if (msg.what === 'deaf') {
        if (v.deaf) { v.deaf = false; v.muted = !!v.mutedBeforeDeaf; } else { v.mutedBeforeDeaf = !!v.muted; v.deaf = true; v.muted = true; }
      } else if (v.deaf) { v.deaf = false; v.muted = false; } else v.muted = !v.muted;
      if (me) { me.muted = v.muted; me.deaf = v.deaf; }
      break;
    case 'voip.watch':
      v.watching = Array.isArray(v.watching) ? v.watching : [];
      if (msg.on) { if (!v.watching.includes(msg.id)) v.watching.push(msg.id); }
      else v.watching = v.watching.filter((id) => id !== msg.id);
      break;
    case 'voip.setDevices':
      if (msg.input !== undefined) v.inputDevice = msg.input || '';
      if (msg.output !== undefined) v.outputDevice = msg.output || '';
      v.devices = `${v.inputDevice || 'System default mic'} · ${v.outputDevice || 'System default speaker'}`;
      break;
    case 'voip.leave':
      v.st = 'off';
      v.inVoice = false;
      break;
    case 'voip.host':
      v.st = 'live';
      v.mode = 'host';
      v.room = msg.room || 'Hangout';
      v.gen += 1;
      break;
    case 'voip.volume':
      v.gains[msg.id] = msg.gain;
      break;
    case 'voip.mod': {
      const target = v.members.find((m) => m.id === msg.id);
      if (target) {
        if (msg.action === 'mute') target.smuted = true;
        if (msg.action === 'unmute') target.smuted = false;
        if (msg.action === 'kick') v.members = v.members.filter((m) => m.id !== msg.id);
      }
      break;
    }
    default:
      return;
  }
  window.onHost(demoState);
}

if (window.ipc) {
  post({ cmd: 'ready', origin: `${location.origin} secure=${window.isSecureContext} encoder=${!!window.VideoEncoder} capture=${!!(navigator.mediaDevices && navigator.mediaDevices.getDisplayMedia)}` });
} else {
  const addr = 'tcomFwWCCcjS5nKNqAod034nWoJZW0LZqDhhC8U_dKdnDRYQ8uNGFpGQEuXk2pL9qR7vW3yZ8aB4cD6eF1gH5iJ0kLmN';
  const nowSec = Math.floor(Date.now() / 1000);
  demoState = {
    type: 'state',
    status: { text: 'Sharing is live. Send the code to your friend.', kind: 'ok' },
    share: {
      st: 'live', error: '', code: `kitty:file:51234:${addr}`, totalSize: 734003200, sent: 1,
      files: [
        { id: 1, name: 'world-backup.zip', size: 524288000 },
        { id: 2, name: 'Screenshots/2026-11-10 raid.png', size: 3145728 },
        { id: 3, name: 'Screenshots/2026-11-11 base.png', size: 2883584 },
        { id: 4, name: 'modpack.mrpack', size: 203685888 },
      ],
      sending: [{ xfer: 101, fileId: 1, name: 'world-backup.zip', peerName: 'Alex Rivera', done: 199229440, total: 524288000, conns: 6, retrying: false, speed: 6815744, eta: 48 }],
      completed: [{ id: 10, name: 'notes.txt', size: 2048, peerName: 'Alex Rivera' }],
      peers: [
        { id: '1', name: 'Alex Rivera', path: 'direct', rtt: 24, checkedAgo: 8 },
        { id: '2', name: 'Jo', path: 'relay', rtt: 91, checkedAgo: 20 },
      ],
      log: ['# Selected bootstrap relay region 302, San Francisco', `# 🐈 Server listening with new address: ${addr}`],
    },
    recv: {
      st: 'live', error: '', refreshing: false, reconnecting: false, inbox: 'C:\\Users\\you\\Downloads', hostName: 'Sam',
      link: { path: 'direct', endpoint: '198.51.100.4:41641', rtt: 23, checkedAgo: 12 },
      files: [
        { id: 8, name: 'clips/funny.mp4', size: 94371840, st: 'downloading', done: 40000000, total: 94371840, speed: 5452595, conns: 6, eta: 10, error: '' },
        { id: 9, name: 'notes.txt', size: 2048, st: 'idle', done: 0, total: 2048, conns: 0, eta: null, error: '' },
        { id: 7, name: 'song.mp3', size: 8388608, st: 'idle', got: true, done: 0, total: 8388608, conns: 0, eta: null, error: '' },
      ],
      saved: [
        { id: 7, name: 'song.mp3', size: 8388608 },
      ],
      log: [],
    },
    voip: {
      st: 'live', mode: 'host', error: '', notice: '', room: 'Link share', name: 'Sam', me: 1,
      code: `kitty:voip:50211:${addr}`, inVoice: true, muted: false, deaf: false, voiceError: '', media: 'ok', mediaError: '',
      devices: 'Headset Microphone (HyperX) · Headset Earphone (HyperX)', speaking: [2],
      inputDevice: 'Headset Microphone (HyperX)', outputDevice: 'Headset Earphone (HyperX)',
      inputDevices: ['Headset Microphone (HyperX)', 'USB Condenser Mic', 'Webcam Microphone'],
      outputDevices: ['Headset Earphone (HyperX)', 'Desk Speakers (Realtek)', 'HDMI Monitor Audio'],
      link: { path: 'direct', rtt: 19, checkedAgo: 4 },
      mediaLink: { path: 'direct', rtt: 18, checkedAgo: 4 },
      gen: 1, isHost: true, roomNotice: '', sharing: null, watching: [],
      activeTextChannel: 1, activeDm: null, timers: [0, 30, 300, 3600, 86400, 604800], dmTimers: { 2: 3600 },
      e2e: { paired: [2, 3, 4, 5], safety: { 2: '12345 67890 13579 24680 11223 34455 66778 89900 10293 84756 56473 82910', 3: '55555 11111 22222 33333 44444 66666 77777 88888 99999 00000 12121 34343' } },
      uploads: [{ tid: 4, name: 'clip.mp4', sent: 31457280, size: 52428800, error: null }],
      downloads: { 7: { st: 'downloading', got: 5242880, size: 12582912, error: '' } },
      previews: [], gains: { 3: 0.6 },
      members: [
        { id: 1, name: 'Sam', host: true, voice: true, muted: false, deaf: false, smuted: false, path: 'host', rtt: null, screen: null, channel: 1 },
        { id: 2, name: 'Alex Rivera', host: false, voice: true, muted: false, deaf: false, smuted: false, path: 'direct', rtt: 24, screen: { w: 1920, h: 1080, fps: 30, codec: 'avc1.640028', audio: true, label: 'Minecraft' }, watchers: 2, channel: 1 },
        { id: 3, name: 'Jo', host: false, voice: true, muted: false, deaf: false, smuted: true, path: 'relay', rtt: 88, screen: null, channel: 1 },
        { id: 4, name: 'Priya', host: false, voice: true, muted: false, deaf: false, smuted: false, path: 'direct', rtt: 31, screen: null, channel: 5 },
        { id: 5, name: 'Kit', host: false, voice: false, muted: false, deaf: false, smuted: false, path: 'relay', rtt: 64, screen: null, channel: 1 },
        { id: 6, name: 'Morgan', host: false, voice: false, muted: false, deaf: false, smuted: false, path: 'unknown', rtt: null, screen: null, channel: 1 },
      ],
      mv: { finding: null, moving: null, connecting: [{ id: 6, slow: false }], offline: [{ name: 'Dee', ago: 840 }, { name: 'Rowan', ago: 190000 }] },
      textChannels: [
        { id: 1, name: 'general', topic: 'Hangout chat & file drops over TailCat TCP' },
        { id: 2, name: 'minecraft', topic: 'SMP coords, seeds & modpacks' },
        { id: 3, name: 'temp', topic: '', ttl: 300 },
        { id: 4, name: 'a', topic: '' },
      ],
      channels: [{ id: 1, name: 'General' }, { id: 5, name: 'Raid team' }], channel: 1, shareVolume: {}, shareMuted: [],
      chat: [
        { id: 1, channel: 1, system: true, text: 'Alex Rivera joined the room', ts: nowSec - 420 },
        { id: 2, channel: 1, from: 2, name: 'Alex Rivera', text: 'yo @Sam, is the **SMP server** up? Grabbing `modpack-1.2.zip` now!', ts: nowSec - 360, reactions: { '🔥': [1, 2], '👍': [1, 4] }, pinned: false, edited: false },
        { id: 3, channel: 1, from: 1, name: 'Sam', text: 'yep! Dropping the pack right here over TailCat TCP — voice & screen share stay on low-latency UDP.', ts: nowSec - 300, replyTo: 2, replyAuthor: 'Alex Rivera', replyText: 'yo @Sam, is the **SMP server** up? Grabbing `modpack-1.2.zip` now!', file: { aid: 7, name: 'modpack-1.2.zip', size: 12582912, image: false }, reactions: { '❤️': [2, 3, 4], '🎉': [2] }, pinned: true, edited: false },
        { id: 4, channel: 1, from: 1, name: 'Sam', text: 'Ping me once you load in, I pinned the pack above 📌', ts: nowSec - 280, reactions: {}, pinned: false, edited: true },
        { id: 5, channel: 1, system: true, text: 'Alex Rivera started sharing their screen', ts: nowSec - 210 },
        { id: 6, channel: 2, from: 4, name: 'Priya', text: 'Nether portal hub is at `X: -240, Z: 180` — bring *fire resistance*!', ts: nowSec - 190, reactions: { '🫡': [1, 2] }, pinned: true, edited: false },
        { id: 7, dm: 2, from: 2, name: 'Alex Rivera', text: 'psst, want the seed? only telling you 🤫', ts: nowSec - 150, expires: nowSec + 3450, reactions: {}, pinned: false, edited: false },
        { id: 8, channel: 1, from: 3, name: 'Jo', text: '', locked: true, ts: nowSec - 100, reactions: {}, pinned: false, edited: false },
      ],
      log: ['# [TCP] TailCat TCP tunnel listening on 127.0.0.1:50211', '# [UDP] TailCat UDP media tunnel ready on 127.0.0.1:50212'],
    },
    hostError: '', joinError: '',
    hub: {
      st: 'live', mode: 'host', error: '', notice: '', name: 'Minecraft Hub', code: `kitty:hub:24818:${addr}`, me: 1,
      id: 'a1', kind: 'saved', expiresIn: 6 * 86400 + 5 * 3600, savedHere: true, canSave: false, making: null, showInHub: ['voip'],
      offers: [{ from: 2, oid: 'host:3', kind: 'game', code: '', name: 'Priya', title: 'Minecraft: Java Edition · port 25565' }],
      saved: [
        { id: 'a1', name: 'Minecraft Hub', expiresIn: 6 * 86400 + 5 * 3600, people: 3, here: true, scan: null, updatedAgo: 7200 },
        { id: 'c3', name: 'Survival SMP', expiresIn: 30 * 86400, people: 4, here: false,
          scan: { running: true, opening: true, checked: 1, total: 3, hits: [], learned: 0 } },
        { id: 'b2', name: 'Friday crew', expiresIn: 9 * 604800, people: 5, here: false,
          scan: { running: false, checked: 4, total: 4, hits: [{ code: 'x', host: 'Sam', members: 3 }] } },
      ],
      prompt: null,
      members: [
        { id: 1, name: 'Kit', host: true, path: 'host', rtt: null },
        { id: 2, name: 'Priya', host: false, path: 'direct', rtt: 18, activity: { app: 'Space Game', text: 'In a lobby' } },
        { id: 3, name: 'Sam', host: false, path: 'relay', rtt: 74 },
      ],
      invites: [{ id: 4, from: 'Priya', kind: 'mount', code: '', title: 'Minecraft Worlds', ago: 40 }],
      sent: 'Invited 2 people.', reconnecting: false, link: { path: 'unknown' }, log: ['# \u{1F408} Server listening with new address: tc\u2026'],
    },
    gameApi: {
      enabled: true, port: 47800, error: '',
      apps: [
        { id: 'com.kit.space-game', name: 'Space Game', exe: 'C:\\Games\\Space Game\\SpaceGame.exe', connected: 1 },
        { id: 'portside.example', name: 'Portside example', exe: 'C:\\Python312\\python.exe', connected: 0 },
      ],
      sessions: [{ kind: 'join', app: 'Space Game', title: "Priya's lobby", host: 'Priya', port: 51234, live: true, path: 'direct' }],
      prompt: /[?&]ask/.test(location.search)
        ? { conn: 9, id: 'com.sam.racer', name: 'Kart Racer', exe: 'C:\\Users\\Kit\\Downloads\\KartRacer\\KartRacer.exe', exeName: 'KartRacer.exe', otherExe: false, waiting: 1 }
        : null,
    },
    invitables: [
      { what: 'voip', kind: 'voip', title: 'Link share' },
      { what: 'share', kind: 'file', title: '3 files' },
      { what: 'host:3', kind: 'game', title: 'Minecraft: Java Edition \u00b7 port 25565' },
    ],
    connections: [
      { id: 'hub', section: 'Hub', title: 'Kit\'s hub', role: 'Hosting', link: null, via: 'official', dropLabel: 'Close',
        people: [{ name: 'Priya', path: 'direct', rtt: 18, drop: 'hub-member:2' }, { name: 'Sam', path: 'relay', rtt: 74, drop: 'hub-member:3' }] },
      { id: 'voip', section: 'VOIP', title: 'Link share', role: 'Hosting', link: null, via: 'split', dropLabel: 'Leave',
        people: [{ name: 'Alex Rivera', path: 'direct', rtt: 24, drop: 'voip-member:2' }] },
      { id: 'host:3', section: 'Game servers', title: 'Minecraft: Java Edition \u00b7 port 25565', role: 'Hosting', link: null, via: 'official', dropLabel: 'Stop',
        people: [{ name: 'Sam', path: 'relay', rtt: 80, drop: null }] },
      { id: 'join:12', section: 'Port Forward', title: 'Port 50200', role: 'Joined', host: 'Priya', link: { path: 'direct', rtt: 16, checkedAgo: 5 }, via: 'official', dropLabel: 'Disconnect', people: [] },
    ],
    mounts: { pick: 'C:\\Users\\you\\Documents\\Minecraft Worlds', hostError: '', joinError: '', limit: 50000000, os: 'windows' },
    hosts: [
      { key: 11, st: 'live', error: '', warn: '', ports: [50123], game: null, code: `kitty:mount:50123:${addr.slice(0, 60)}`, lanNote: '', log: [],
        mount: { folder: 'C:\\Users\\you\\Pictures\\Trip 2026', name: 'Trip 2026', write: false },
        peers: [{ id: '9', name: 'Alex Rivera', path: 'direct', rtt: 21, checkedAgo: 4 }] },
      { key: 9, st: 'live', error: '', warn: '', ports: [25565], game: 'minecraft', code: `kitty:game.minecraft:25565:${addr.slice(0, 60)}`,
        lanNote: 'Friends who join see \u201cSam - Survival Island\u201d under LAN in Multiplayer.', log: [],
        peers: [{ id: '7', name: 'Alex Rivera', path: 'direct', rtt: 22, checkedAgo: 3 }, { id: '8', name: 'Jo', path: 'relay', rtt: 95, checkedAgo: 9 }] },
      { key: 3, st: 'live', error: '', warn: '', ports: [7777], proto: 'udp', code: addr.slice(0, 70), peers: [], log: [`# 🐈 Server listening with new address: ${addr.slice(0, 70)}`] },
      { key: 2, st: 'live', error: '', warn: 'Nothing is running on port 25565 on this PC yet. Start your server; your friend can connect once it\'s up.', ports: [25565], code: addr, log: [],
        peers: [
          { id: '1', name: 'Alex Rivera', path: 'direct', rtt: 24, checkedAgo: 4 },
          { id: '2', name: 'Jo', path: 'relay', rtt: 88, checkedAgo: 12, retrying: true },
          { id: '3', name: 'Mellow Otter', path: 'direct', rtt: 31, checkedAgo: 2 },
          { id: '4', name: 'Priya', path: 'relay', rtt: 120, checkedAgo: 25 },
          { id: '5', name: 'Kit', path: 'unknown', rtt: null, checkedAgo: 1 },
        ] },
    ],
    joins: [
      { key: 12, st: 'live', error: '', lan: false, hostName: 'Priya', game: null, worlds: [], maps: [{ local: 51999, remote: 50200 }],
        link: { path: 'direct', rtt: 19, checkedAgo: 6 }, log: [],
        mount: { name: 'Shared Projects', write: true, mounted: 'Z:', busy: '', error: '',
          browse: { path: 'Designs/2026', loading: false, error: '', entries: [
            { name: 'Drafts', dir: true, size: 0, modified: 0 },
            { name: 'logo-final.png', dir: false, size: 482133, modified: 0 },
            { name: 'brief.docx', dir: false, size: 38912, modified: 0 },
            { name: 'promo.mp4', dir: false, size: 214748364, modified: 0 },
          ] },
          transfers: [
            { id: 2, name: 'promo.mp4', up: false, done: 90000000, total: 214748364, st: 'going', error: '', speed: 6815744, saved: false },
            { id: 1, name: 'notes.txt', up: true, done: 2048, total: 2048, st: 'done', error: '', speed: 0, saved: false },
          ] } },
      { key: 13, st: 'live', error: '', lan: false, hostName: 'Sam', game: null, worlds: [], maps: [{ local: 52000, remote: 50300 }],
        link: { path: 'relay', rtt: 80, checkedAgo: 6 }, log: [],
        mount: { name: 'Trip Photos', write: false, mounted: null, busy: '', error: '', browse: null, transfers: [] } },
      { key: 6, st: 'live', error: '', lan: false, hostName: 'Priya', game: 'minecraft', worlds: [{ port: 25565, motd: 'Priya - Skyblock' }],
        maps: [{ local: 25565, remote: 25565 }], link: { path: 'direct', rtt: 18, checkedAgo: 5 }, log: [] },
      { key: 5, st: 'live', error: '', lan: false, hostName: 'Kit', game: 'terraria', worlds: [],
        maps: [{ local: 7777, remote: 7777 }], link: { path: 'relay', rtt: 70, checkedAgo: 5 }, log: [] },
      { key: 4, st: 'live', error: '', lan: false, hostName: 'Sam', proto: 'udp', maps: [{ local: 7777, remote: 7777 }], link: { path: 'relay', rtt: 91, checkedAgo: 40 }, log: [] },
      { key: 7, st: 'unreachable', error: '', lan: false, hostName: null, maps: [{ local: 12345, remote: 12345 }], link: { path: 'unknown' }, log: ['# forwarding 127.0.0.1:12345 -> remote localhost:12345'] },
    ],
  };
  window.onHost(demoState);
  voipLive({ speaking: [2], me: 1, level: -24, talking: true });
  const tabParam = new URLSearchParams(location.search).get('tab');
  if (tabParam) page(tabParam);
}
