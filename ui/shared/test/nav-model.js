// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Tests for ui/nav-model.js — where each registered page lives in the LinkMyMac-style sidebar.
// Run with: node ui/shared/test/nav-model.js
//
// This file was written before ui/nav-model.js existed, and its first case names the failure the
// model exists to prevent: a feature tab that registers itself and then appears nowhere in the
// sidebar. That is not a cosmetic bug — the page is unreachable and, because the old shell also
// dropped `hidden` rows silently, nobody notices until a user asks where the terminal went.
'use strict';

const assert = require('assert');
const fs = require('fs');
const path = require('path');
const N = require('../../nav-model.js');

let checks = 0;
function ok(name, fn) {
  fn();
  checks++;
  console.log('  ✔ ' + name);
}

// Every id ui/index.html can register on this target: 18 ui-*.js modules plus the 5 shared hub
// pages, minus `phone`, which the phone tile opens. Kept as a literal list on purpose — a test that
// imported the registry would agree with whatever the code does, including a mistake.
const REGISTERED = [
  'phone', 'overview', 'multi',
  'files', 'pfiles', 'mount',
  'media', 'messages', 'clipboard', 'calls', 'notifications',
  'mac-pc', 'pc-mac', 'cursor', 'keyboard', 'remote', 'apps',
  'general', 'audio', 'camera', 'terminal', 'about',
];
const NAV_HIDDEN = ['phone'];

// A page that is registered but hidden in this state (a phone has no terminal, a Mac has no mount).
const visible = (id) => id !== 'mount' && id !== 'terminal';

ok('every registered tab has exactly one home — a new tab with no section fails here', () => {
  assert.deepStrictEqual(N.missing(REGISTERED, NAV_HIDDEN), []);
});

ok('a tab the model does not place is named, not silently dropped', () => {
  assert.deepStrictEqual(N.missing(REGISTERED.concat('brand-new-page'), NAV_HIDDEN), ['brand-new-page']);
});

ok('no page is claimed by two sections', () => {
  const seen = new Map();
  for (const entry of N.entries()) {
    for (const id of entry.pages) {
      assert.ok(!seen.has(id), `${id} is in both ${seen.get(id)} and ${entry.id}`);
      seen.set(id, entry.id);
    }
  }
  assert.strictEqual(seen.size, REGISTERED.length - NAV_HIDDEN.length);
});

ok('the sidebar is the reference order, with Settings last', () => {
  assert.deepStrictEqual(N.entries().map((e) => e.id), [
    'dashboard', 'files', 'photos', 'messages', 'clipboard', 'calls', 'mirror', 'notifications', 'settings',
  ]);
  assert.deepStrictEqual(N.entries().map((e) => e.title), [
    'Dashboard', 'Files', 'Photos', 'Messages', 'Clipboard', 'Calls & Contacts', 'Mirror',
    'Notifications', 'Settings',
  ]);
  assert.strictEqual(N.entries().at(-1).bottom, true, 'Settings sits below the divider');
});

ok('a page is found by its tab id, and a detached tab has no section', () => {
  assert.strictEqual(N.entryOf('cursor').id, 'mirror');
  assert.strictEqual(N.entryOf('terminal').id, 'settings');
  assert.strictEqual(N.entryOf('phone'), null, 'the phone tile opens the phone page, not a row');
  assert.strictEqual(N.entryOf('nope'), null);
});

ok('only registered pages become segments, in the model order', () => {
  const mirror = N.entryOf('cursor');
  assert.deepStrictEqual(N.pagesOf(mirror, REGISTERED), ['mac-pc', 'pc-mac', 'cursor', 'keyboard', 'remote', 'apps']);
  const androidMissing = REGISTERED.filter((id) => id !== 'apps');
  assert.deepStrictEqual(N.pagesOf(mirror, androidMissing).includes('apps'), false,
    'a page this target does not build leaves no segment behind');
});

ok('the default page is the first one registered and visible in this state', () => {
  const files = N.entryOf('files');
  assert.strictEqual(N.defaultPage(files, REGISTERED, visible), 'files');
  assert.strictEqual(N.defaultPage(files, REGISTERED, (id) => id === 'mount'), 'mount',
    'a hidden page is skipped rather than shown empty');
});

ok('a route names a section, a segment label or a page id', () => {
  // Labels are what the user sees; page ids are what the shell keys on. Both must work, because a
  // deep link may be written by hand from the label.
  assert.deepStrictEqual(N.parseRoute('#mirror/pointer'), { sectionId: 'mirror', pageId: 'cursor' });
  assert.deepStrictEqual(N.parseRoute('#mirror/cursor'), { sectionId: 'mirror', pageId: 'cursor' });
  assert.deepStrictEqual(N.parseRoute('#notifications'), { sectionId: 'notifications', pageId: null });
  assert.deepStrictEqual(N.parseRoute('#settings/advanced'), { sectionId: 'settings', pageId: 'terminal' });
  assert.deepStrictEqual(N.parseRoute(''), { sectionId: null, pageId: null });
  assert.deepStrictEqual(N.parseRoute('#'), { sectionId: null, pageId: null });
  assert.deepStrictEqual(N.parseRoute('#nope/nope'), { sectionId: null, pageId: null }, 'an unknown route is ignored, never an error page');
  assert.deepStrictEqual(N.parseRoute('#mirror/nope'), { sectionId: 'mirror', pageId: null }, 'a known section with a bad page keeps the section');
});

ok('the stylesheet guard: the removed look cannot come back', () => {
  const css = ['app.css', 'app-pages.css']
    .map((f) => fs.readFileSync(path.join(__dirname, '..', '..', f), 'utf8')).join('\n');
  // `.tile` was a coloured gradient square per sidebar row. The reference has monochrome glyphs.
  assert.ok(!/\.nav-item\s+\.tile[^{]*\{[^}]*linear-gradient/.test(css), '.nav-item .tile must not paint a gradient');
  // `.nav-item.active` was a solid accent pill. Selection is now a neutral row plus a green marker.
  assert.ok(!/\.nav-item\.active[^{]*\{[^}]*background:\s*var\(--accent\)/.test(css), '.nav-item.active must not fill with the accent');
});

console.log(`\n  ${checks} checks passed — ui/nav-model.js\n`);
