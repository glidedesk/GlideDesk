// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// The four hub pages (Calls, Messages, Photos, Phone Files) must render the phone's own `hub.state`
// without throwing, whatever the phone answered: all four capabilities, one of them, none, and a
// desktop with no phone at all. They are built against the real UI kit and the real `ui-hub.js`, so
// `hubReady`/`hubTop`/`perm` lookups are the ones the app runs, on a fixture instead of a live phone.
//
// Run with: node ui/shared/test/hub-pages.js
'use strict';

const assert = require('assert');
const path = require('path');

// ---------------------------------------------------------------------------------------------
// A DOM just large enough for the UI kit: elements with children, classes, attributes and the
// handful of geometry reads the pages do. Anything a page asks for that is not here is a real
// dependency worth knowing about, so the omissions are deliberate (no layout engine, no styles).
// ---------------------------------------------------------------------------------------------

function makeClassList(el) {
  const set = new Set();
  return {
    add: (...names) => names.forEach((n) => n && set.add(n)),
    remove: (...names) => names.forEach((n) => set.delete(n)),
    contains: (n) => set.has(n),
    toggle: (n, force) => {
      const want = force === undefined ? !set.has(n) : !!force;
      if (want) set.add(n);
      else set.delete(n);
      return want;
    },
    get length() {
      return set.size;
    },
    toString: () => [...set].join(' '),
  };
}

function makeNode(tagName) {
  const el = {
    tagName: String(tagName || '').toUpperCase(),
    children: [],
    childNodes: [],
    parentElement: null,
    classList: null,
    className: '',
    dataset: {},
    style: {},
    attrs: {},
    textContent: '',
    hidden: false,
    disabled: false,
    checked: false,
    value: '',
    placeholder: '',
    title: '',
    type: '',
    rows: 0,
    spellcheck: true,
    offsetHeight: 0,
    clientHeight: 0,
    scrollHeight: 0,
    scrollTop: 0,
    onclick: null,
    oninput: null,
    onkeydown: null,
    onerror: null,
  };
  el.classList = makeClassList(el);
  // A real element keeps `className` and `classList` in step, and the pages use both: `UI.el`
  // writes `className`, and the row helpers look up `.text`/`.controls` by class.
  Object.defineProperty(el, 'className', {
    get: () => el.classList.toString(),
    set: (v) => {
      el.classList = makeClassList(el);
      String(v || '').split(/\s+/).filter(Boolean).forEach((n) => el.classList.add(n));
    },
    configurable: true,
  });
  const adopt = (child) => {
    const node = typeof child === 'string' ? { nodeValue: child, parentElement: el, childNodes: [] } : child;
    if (node && node !== el) {
      node.parentElement = el;
      el.children.push(node);
      el.childNodes.push(node);
    }
    return node;
  };
  el.append = (...nodes) => nodes.forEach(adopt);
  el.appendChild = adopt;
  el.prepend = (...nodes) => nodes.forEach((n) => adopt(n));
  el.replaceChildren = (...nodes) => {
    el.children = [];
    el.childNodes = [];
    nodes.forEach(adopt);
  };
  el.removeChild = (child) => {
    el.children = el.children.filter((c) => c !== child);
    el.childNodes = el.childNodes.filter((c) => c !== child);
    return child;
  };
  el.remove = () => el.parentElement && el.parentElement.removeChild(el);
  el.insertBefore = (child, ref) => {
    adopt(child);
    return child;
  };
  el.setAttribute = (name, value) => {
    el.attrs[name] = String(value);
    if (name === 'class') el.className = String(value);
  };
  el.getAttribute = (name) => (name in el.attrs ? el.attrs[name] : null);
  el.hasAttribute = (name) => name in el.attrs;
  el.removeAttribute = (name) => {
    delete el.attrs[name];
  };
  el.addEventListener = (type, fn) => {
    // Recorded, not ignored: the drop handlers are only reachable by firing an event, and they
    // are half of the upload path.
    el.listeners = el.listeners || {};
    (el.listeners[type] = el.listeners[type] || []).push(fn);
  };
  el.removeEventListener = () => {};
  el.dispatchEvent = () => true;
  el.focus = () => {};
  el.blur = () => {};
  el.setSelectionRange = () => {};
  el.scrollIntoView = () => {};
  el.closest = () => null;
  el.matches = () => false;
  el.getBoundingClientRect = () => ({ left: 0, top: 0, width: 100, height: 16, right: 100, bottom: 16 });
  el.querySelector = (sel) => el.querySelectorAll(sel)[0] || null;
  el.querySelectorAll = (sel) => {
    // Only the class selector the kit uses (`.controls`, `.el`); enough for `details()` and the
    // pages, and honest about being a stub.
    const cls = String(sel).replace(/^\./, '').split(/[\s,]/)[0];
    const out = [];
    const walk = (node) => {
      for (const c of node.children || []) {
        if (c.classList && c.classList.contains(cls)) out.push(c);
        walk(c);
      }
    };
    walk(el);
    return out;
  };
  Object.defineProperty(el, 'firstChild', { get: () => el.childNodes[0] || null });
  Object.defineProperty(el, 'lastChild', { get: () => el.childNodes[el.childNodes.length - 1] || null });
  Object.defineProperty(el, 'innerHTML', {
    get: () => '',
    set: () => {},
  });
  return el;
}

// Fire an event the way the app would: every listener registered for it, in order. The pages
// register their drop and drag handlers on elements, and those are half of what a file does.
function fire(el, type, ev = {}) {
  const handlers = (el.listeners && el.listeners[type]) || [];
  assert.ok(handlers.length > 0, `nothing listens for ${type}`);
  for (const fn of handlers) fn({ preventDefault() {}, stopPropagation() {}, ...ev });
}

global.NodeFilter = { SHOW_TEXT: 4, SHOW_ELEMENT: 1 };
global.document = {
  activeElement: null,
  body: makeNode('body'),
  createElement: (tag) => makeNode(tag),
  createElementNS: (_ns, tag) => makeNode(tag),
  createTextNode: (text) => ({ nodeValue: text, childNodes: [], parentElement: null }),
  createTreeWalker: () => ({ nextNode: () => null }),
  getElementById: () => makeNode('div'),
  querySelectorAll: () => [],
  addEventListener: () => {},
  removeEventListener: () => {},
};
// Node has a read-only `navigator`; the pages want the platform name, and only `pfiles` reads it.
Object.defineProperty(global, 'navigator', {
  value: { platform: 'MacIntel', userAgent: 'node' },
  configurable: true,
  writable: true,
});
global.MutationObserver = class {
  observe() {}
  disconnect() {}
};
global.IntersectionObserver = class {
  constructor(cb) {
    this.cb = cb;
  }
  observe() {}
  unobserve() {}
  disconnect() {}
};
global.CustomEvent = class {
  constructor(type, init) {
    this.type = type;
    this.detail = init && init.detail;
  }
};
// The pages arm search/aspect timers on first render. They must not keep this process alive, and
// nothing they would do is observable here.
global.setTimeout = () => 0;
global.clearTimeout = () => {};
global.setInterval = () => 0;
global.clearInterval = () => {};

// What the pages call, counted: a device change or a "load this page" must reach the phone.
const sent = [];
const cancelled = []; // batches a page asked to stop
// When set, an `upload` asks the backend and the backend refuses: the sentence the page must show.
let uploadReject = null;
const api = new Proxy(
  {
    // Phone files' Cancel: the batch id the page read from `files.current`/`files.batch`.
    cancelPhoneTransfer: (batch) => {
      cancelled.push(batch);
      return Promise.resolve({ ok: true });
    },
    // What the preload answers for dropped `File`s: their paths.
    pathsOf: (files) => (files || []).map((f) => f.path || f.name).filter(Boolean),
    hub: (msg) => {
      sent.push(msg);
      if (msg && msg.do === 'upload' && uploadReject) {
        return Promise.reject(new Error(uploadReject));
      }
      return Promise.resolve({ ok: true });
    },
    onHub: (fn) => {
      // Never fires: `hub.msg` answers are the phone's, and this test drives state directly.
      void fn;
    },
    phoneInstallFull: () => Promise.resolve({ ok: true }),
    netWifi: () => Promise.resolve({ ok: true }),
    setAudio: () => Promise.resolve({ ok: true }),
    phoneMedia: () => Promise.resolve({ ok: true }),
    setMonitor: () => Promise.resolve({ ok: true }),
  },
  {
    // Any other bridge call the pages make at render time resolves: this test is about what they
    // read from `hub`, not about the bridge.
    get: (target, prop) => (prop in target ? target[prop] : () => Promise.resolve({ ok: true })),
  },
);

const P = require('../protocol.js');
global.window = {
  glidedesk: api,
  MacShareProtocol: P,
  addEventListener: () => {},
  removeEventListener: () => {},
  dispatchEvent: () => true,
};
global.self = global.window;

require(path.join(__dirname, '..', '..', 'ui-kit.js'));
const UI = global.window.UI;
assert.ok(UI && typeof UI.hubTop === 'undefined', 'the kit loads before the hub helpers');
global.UI = UI;

require(path.join(__dirname, '..', 'ui-hub.js'));
UI.tabs = [];
require(path.join(__dirname, '..', 'ui-calls.js'));
require(path.join(__dirname, '..', 'ui-messages.js'));
require(path.join(__dirname, '..', 'ui-media.js'));
require(path.join(__dirname, '..', 'ui-pfiles.js'));

const page = (id) => UI.tabs.find((d) => d.id === id);

// ---------------------------------------------------------------------------------------------
// Fixtures: what the desktop serializes for a connected phone whose four capabilities are on.
// ---------------------------------------------------------------------------------------------

const PHONE = { id: 'phone-1', name: 'Pixel 8', os: 'Android' };
const LOCAL = { name: 'This Mac' };

function hub(over = {}) {
  return {
    calls: true,
    messages: true,
    media: true,
    files: true,
    connected: true,
    name: 'Pixel 8',
    supported: true,
    opens: true,
    perm: {
      calls: { perm: 'ok', missing: [] },
      messages: { perm: 'ok', missing: [] },
      media: { perm: 'ok', missing: [] },
      files: { perm: 'ok', missing: [] },
      bt: { bonding: false, le: false, forget: false, radio: true },
    },
    bt: {},
    call: { state: 'active', name: 'Ada', number: '+1 555 0100', dir: 'out', since: Date.now() - 5000 },
    ended: false,
    unread: 3,
    muted: false,
    audio: { state: 'off', here: false, canMove: true, message: '', devices: [] },
    callAudio: true,
    canAudio: true,
    btSettings: true,
    pairWatch: false,
    btDevice: '',
    share: {
      phone: { name: 'Pictures', mounted: false, busy: '', offered: true, auto: false, wifi: false, message: '' },
      mine: { on: false, folder: '/Users/me/Shared', error: '' },
    },
    shareSheet: false,
    ...over,
  };
}

function state(over = {}) {
  return {
    device: LOCAL,
    phone: { connected: PHONE, bridge: { state: 'ready', sound: {} }, windows: [], adb: null, settings: {} },
    client: { os: 'Android', name: 'Pixel 8' },
    peer: null,
    link: { state: 'connected' },
    net: { transport: 'wifi', state: 'connected', onGroup: false },
    hub: hub(),
    ...over,
  };
}

// Every shape the phone can answer in, from the fullest to "nothing here".
const FIXTURES = {
  allCapabilities: state(),
  callsOnly: state({ hub: hub({ messages: false, media: false, files: false, perm: { calls: { perm: 'ok', missing: [] } } }) }),
  notGrantedYet: state({ hub: hub({ supported: false, perm: {} }) }),
  partialPermission: state({
    hub: hub({ perm: { calls: { perm: 'partial', missing: ['contacts', 'numbers'] }, media: { perm: 'part' } } }),
  }),
  ringing: state({ hub: hub({ call: { state: 'ringing', name: '', number: '+1 555 0199', dir: 'in', since: Date.now() } }) }),
  overBluetooth: state({ net: { transport: 'ble', state: 'connected', onGroup: false } }),
  noPhone: { device: LOCAL, hub: { connected: false, perm: {}, calls: false, messages: false, media: false, files: false } },
  empty: {},
};

// ---------------------------------------------------------------------------------------------
// Render every page against every fixture.
// ---------------------------------------------------------------------------------------------

const PAGES = ['calls', 'messages', 'media', 'pfiles'];

for (const id of PAGES) {
  const def = page(id);
  assert.ok(def, `the ${id} page registers itself`);

  for (const [name, fixture] of Object.entries(FIXTURES)) {
    UI.state = fixture;
    let body = null;
    let render = null;
    assert.doesNotThrow(() => {
      body = makeNode('div');
      render = def.build(body, { hidden: false });
    }, `the ${id} page builds against ${name}`);
    assert.strictEqual(typeof render, 'function', `the ${id} page returns a render function`);
    assert.ok(body.children.length > 0, `the ${id} page adds something to its body`);
    assert.doesNotThrow(() => render(fixture), `the ${id} page renders ${name}`);
    // A second render is what a state push does: the page has to survive being updated in place.
    assert.doesNotThrow(() => render(fixture), `the ${id} page renders ${name} twice`);
  }
}

// The pages are only shown for a phone, and each says what it is doing in the sidebar badge.
for (const id of PAGES) {
  const def = page(id);
  assert.strictEqual(def.hidden(state()), false, `the ${id} page shows for a connected phone`);
  assert.strictEqual(def.hidden({}), true, `the ${id} page hides with no phone`);
}
assert.strictEqual(page('calls').badge(state({ hub: hub({ call: null }) })), 'on', 'calls on: the badge says so');
assert.strictEqual(page('calls').badge(state()), 'warn', 'a call going on is the badge');
assert.strictEqual(page('calls').badge({ hub: { calls: false } }), '', 'calls off: no badge');
assert.strictEqual(page('messages').badge(state()), '3', 'unread messages are the badge');
assert.strictEqual(page('messages').badge(state({ hub: hub({ unread: 0 }) })), 'on', 'nothing unread: on');

// A different phone connected: the pages drop what they loaded for the previous one. `noteDevice`
// is what the render loop calls (`app.js`), and it must reach the phone again for the new one.
UI.state = state();
const messages = page('messages');
messages.build(makeNode('div'), { hidden: false });
UI.noteDevice('phone-1'); // first sight: not a change
const before = sent.length;
UI.noteDevice('phone-2');
assert.ok(sent.length > before, 'a new phone makes the pages ask the new phone for its data');

// ---------------------------------------------------------------------------------------------
// Phone files: a Save shows the pipeline's own progress and its stated result, and Cancel names
// the batch it stops (`../specs/003-mount-without-adb/tasks.md` T010).
// ---------------------------------------------------------------------------------------------
{
  const def = page('pfiles');
  const withFiles = (over = {}) => ({
    ...state(),
    files: {
      received: '/Users/me/Downloads',
      receivedFolder: '',
      acceptFromMac: true,
      current: null,
      batch: null,
      last: null,
      queued: 0,
      incoming: {},
      ...over,
    },
  });

  UI.state = withFiles({
    current: { name: 'holiday', batch: 'b1', peer: 'phone', index: 1, count: 3, sent: 1048576, size: 3145728 },
    batch: { kind: 'send', batch: 'b1', peer: 'phone', name: 'holiday', files: 3, index: 1, sent: 1048576, bytes: 3145728 },
  });
  const body = makeNode('div');
  const render = def.build(body, { hidden: false });
  render(UI.state);
  const prog = body.querySelectorAll('hub-fs-progress')[0];
  assert.ok(prog && !prog.hidden, 'a running save has its progress row');
  const xfer = prog.children[0];
  assert.ok(/holiday/.test(xfer.label.textContent), `the row names the batch: ${xfer.label.textContent}`);
  assert.ok(/2 of 3/.test(xfer.label.textContent), `and where it is: ${xfer.label.textContent}`);
  assert.ok(/1\.0 MB of 3\.0 MB/.test(xfer.hint.textContent), `and the bytes the pipeline states: ${xfer.hint.textContent}`);
  const cancel = xfer.querySelectorAll('btn').find((b) => b.textContent === 'Cancel');
  assert.ok(cancel && !cancel.hidden, 'and one button to stop it');
  assert.ok(/2 of 3/.test(xfer.label.textContent), `save_shows_progress_then_the_result: ${xfer.label.textContent}`);
  cancel.onclick();
  assert.deepStrictEqual(cancelled, ['b1'], 'Cancel names the batch it stops');

  // Finished: the stated result, and nothing left to cancel.
  UI.state = withFiles({ last: { ok: true, peer: 'phone', name: 'holiday', text: '/Users/me/Downloads', at: Date.now() } });
  render(UI.state);
  assert.ok(!prog.hidden, 'the result stays on the page');
  assert.ok(/holiday/.test(xfer.label.textContent), `the result names it: ${xfer.label.textContent}`);
  assert.ok(/Downloads/.test(xfer.hint.textContent), `and where it landed: ${xfer.hint.textContent}`);
  assert.ok(cancel.hidden, 'nothing is left to cancel');

  // Cancelled: it may never read as saved.
  UI.state = withFiles({ last: { ok: false, peer: 'phone', name: 'holiday', text: 'cancelled', at: Date.now() } });
  render(UI.state);
  assert.ok(/Not saved/.test(xfer.label.textContent), `cancel_says_cancelled_not_saved: ${xfer.label.textContent}`);
  assert.ok(/cancelled/.test(xfer.hint.textContent), `and says why: ${xfer.hint.textContent}`);

  // Upload and a drop on the page are one action, and a refusal is said rather than swallowed:
  // the folder was deleted on the phone before the offers arrived, so the backend answers with
  // the reason and the page shows it (`../specs/003-mount-without-adb/tasks.md` T014).
  const statusEl = body.querySelectorAll('hub-fs-status')[0];
  const wrapEl = body.querySelectorAll('hub-fs')[0];
  (async () => {
    uploadReject = 'That is not a folder the phone can be given.';
    const btn = body.querySelectorAll('btn').find((b) => /^Upload/.test(b.textContent));
    assert.ok(btn, 'the page offers Upload');
    btn.onclick();
    await Promise.resolve();
    await Promise.resolve();
    assert.ok(
      /not a folder/.test(statusEl.textContent),
      `upload_into_a_missing_folder_shows_the_reason: ${statusEl.textContent}`
    );
    assert.ok(statusEl.classList.contains('bad'), 'and it is marked as the bad news it is');
    uploadReject = null;

    // A drop is the same ask, with the paths it dropped and the folder that is open.
    const before = sent.length;
    fire(wrapEl, 'drop', { dataTransfer: { files: [{ path: '/tmp/a.txt' }, { path: '/tmp/b.txt' }] } });
    assert.strictEqual(sent.length, before + 1, 'a drop is one ask');
    assert.deepStrictEqual(sent[sent.length - 1], {
      do: 'upload',
      path: '',
      paths: ['/tmp/a.txt', '/tmp/b.txt'],
    });
    assert.ok(/Sending 2 items/.test(statusEl.textContent), `and says what is going: ${statusEl.textContent}`);
  })().catch((e) => {
    console.error(e);
    process.exit(1);
  });
}

console.log('hub pages: render against every hub.state fixture');
