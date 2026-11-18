// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// The Mount page, rendered against a stub UI kit for every state the Rust side can produce: off,
// mounting, mounted with an address, a stated failure and a permission refusal. What it must never
// do is offer ADB, Developer options or a helper as the way to get a drive — that is the whole
// feature (`../specs/003-mount-without-adb/spec.md` FR-014) — so the words are searched for in the
// file and in everything the page can show.
//
// Run with: node ui/shared/test/mount-page.js
'use strict';

const assert = require('assert');
const fs = require('fs');
const path = require('path');

// ---------------------------------------------------------------------------------------------
// A stub UI kit: rows, buttons, cards and notes, remembering what the page did to each of them.
// ---------------------------------------------------------------------------------------------

const made = { rows: [], buttons: [], notes: [], cards: [] };
const tabs = [];
/// What the page asked the Rust side to do. The page destructures `UI.api` when it is built, so the
/// recorders have to be in place before that.
const calls = [];

// Node's own `navigator` has no `platform` that a page's `navigator.platform` can read, and it is
// a getter: define it rather than assign it.
Object.defineProperty(globalThis, 'navigator', {
  value: { platform: 'MacIntel' },
  configurable: true,
  writable: true,
});
global.UI = {
  tabs,
  tab: (def) => tabs.push(def),
  isPhone: () => true,
  fill: (t) => String(t == null ? '' : t),
  go: () => {},
  api: {
    phoneMount: () => calls.push('mount'),
    phoneUnmount: () => calls.push('unmount'),
    phoneReveal: () => calls.push('reveal'),
    setMount: (o) => calls.push(`set:${JSON.stringify(o)}`),
  },
  button(label, onClick, cls) {
    const b = { label, cls, textContent: label, hidden: false, disabled: false, onclick: onClick };
    made.buttons.push(b);
    return b;
  },
  row(label, hint, controls = []) {
    const r = {
      label,
      hint: String(hint || ''),
      hidden: false,
      controls: [].concat(controls),
      setHint(t) {
        r.hint = String(t || '');
      },
    };
    made.rows.push(r);
    return r;
  },
  card(title, rows) {
    const c = { title, rows: [].concat(rows) };
    made.cards.push(c);
    return c;
  },
  note(kind, text) {
    const n = {
      kind,
      text: String(text || ''),
      hidden: false,
      set(t) {
        n.text = String(t || '');
        n.hidden = !n.text;
      },
    };
    made.notes.push(n);
    return n;
  },
  el(tag, attrs = {}, children = []) {
    return { tag, attrs, children: [].concat(children) };
  },
};

const pagePath = path.join(__dirname, '..', '..', 'ui-mount.js');
require(pagePath);

// 1. Nothing on this page asks for a cable, a debugging switch or something to install (FR-014).
const source = fs.readFileSync(pagePath, 'utf8');
for (const word of ['adb', 'debugging', 'helper']) {
  assert.ok(
    !new RegExp(word, 'i').test(source),
    `the Mount page must not mention "${word}" as a way to get a drive:\n${source}`
  );
}

assert.strictEqual(tabs.length, 1, 'one tab is registered');
const def = tabs[0];
assert.strictEqual(def.id, 'mount');
assert.ok(/paired connection/.test(def.desc), `the description says how the drive is served: ${def.desc}`);
assert.ok(/Finder|Explorer|file manager/.test(def.desc), `and names the file manager: ${def.desc}`);

const body = { children: [], append(...kids) { this.children.push(...kids); } };
const render = def.build(body);
assert.strictEqual(typeof render, 'function', 'the page renders from state');

const rowOf = (label) => {
  const r = made.rows.find((x) => x.label === label);
  assert.ok(r, `the page has a row called "${label}"`);
  return r;
};
const buttonOf = (label) => {
  const b = made.buttons.find((x) => x.label === label);
  assert.ok(b, `the page has a button called "${label}"`);
  return b;
};

// 2. Off: one row says the switch is off, and nothing offers to mount.
render({ mount: { on: false } });
assert.strictEqual(rowOf('Off').hidden, false, 'off state is stated');
assert.strictEqual(rowOf('Show the phone in Finder').hidden, true, 'and no drive row is offered');
assert.strictEqual(buttonOf('Open').hidden, true, 'nothing to open');
assert.strictEqual(buttonOf('Unmount').hidden, true, 'nothing to unmount');

// 3. Mounting: the button says so and cannot be pressed twice.
render({ mount: { on: true, busy: 'mounting' } });
assert.strictEqual(buttonOf('Mount').textContent, 'Mounting…');
assert.strictEqual(buttonOf('Mount').disabled, true);

// 4. Mounted: the place it is, the address, and the two things that can be done with it.
// The URL the desktop reports on macOS: a host name, not the bound address (phone/dav.rs `HOST`).
const url = 'http://localhost:50914/8f2c/Phone';
render({
  mount: { on: true, mounted: '/Volumes/Phone', drive: '/Volumes/Phone', address: url, via: 'session' },
});
assert.strictEqual(buttonOf('Mount').hidden, true, 'a mounted drive is not mounted again');
assert.strictEqual(buttonOf('Open').hidden, false);
assert.strictEqual(buttonOf('Unmount').hidden, false);
assert.ok(
  rowOf('Mounted at').hint.includes('/Volumes/Phone'),
  `the mount point is named: ${rowOf('Mounted at').hint}`
);
assert.ok(
  rowOf('Address').hint.includes('http://localhost:50914/'),
  `the endpoint can be copied somewhere else: ${rowOf('Address').hint}`
);
assert.ok(
  !/wireless|usb|cable/i.test(rowOf('Show the phone in Finder').hint),
  `the hint does not describe a link the drive does not use: ${rowOf('Show the phone in Finder').hint}`
);

// 5. A stated failure is shown as it arrived — no second wording, no silent row.
render({ mount: { on: true, message: 'The phone did not answer within 10 s' } });
assert.strictEqual(
  rowOf('Show the phone in Finder').hint,
  'The phone did not answer within 10 s',
  'the message is the phone’s own sentence'
);

// 6. All-files access being off is its own sentence, where the person can act on it (FR-015).
const permission = 'All files access is off for GlideDesk on this phone.';
render({ mount: { on: true, permission } });
const note = made.notes.find((n) => n.text === permission);
assert.ok(note, 'the permission refusal is shown');
assert.strictEqual(note.hidden, false);
render({ mount: { on: true } });
assert.strictEqual(note.hidden, true, 'and it goes away when the phone allows it');

// 7. The buttons are wired to the commands the Rust side registers.
buttonOf('Mount').onclick();
buttonOf('Unmount').onclick();
buttonOf('Open').onclick();
assert.deepStrictEqual(calls, ['mount', 'unmount', 'reveal']);

console.log('mount-page: all assertions passed');
