// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Where every page lives in the sidebar. One source of truth, no DOM, so the model can be tested in
// node (ui/shared/test/nav-model.js) and read by the shell (ui/app.js) without duplicating a list.
//
// The eight rows are LinkMyMac's Navigation list (../specs/004-linkmymac-ui-redesign/spec.md FR-004),
// plus Settings below a divider. A page that has no LinkMyMac counterpart is filed under the noun it
// belongs to — Apps with Mirror ("Screen mirroring & apps"), Mount and Phone files with Files, Audio,
// Camera and Terminal with Settings, Multi-device with Dashboard.
(function (root, factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api;
  else root.NavModel = api;
})(typeof globalThis !== 'undefined' ? globalThis : this, () => {
  'use strict';

  // `segments` maps a page id to the label its pill shows. The mapping runs one way only: a label is
  // what a person reads and what a hand-written deep link may use; a page id is what the shell keys on.
  const SECTIONS = [
    {
      id: 'dashboard', title: 'Dashboard', icon: 'overview', order: 0,
      pages: ['overview', 'multi'],
      segments: { overview: 'Dashboard', multi: 'Multi-device' },
    },
    {
      id: 'files', title: 'Files', icon: 'files', order: 10,
      pages: ['files', 'pfiles', 'mount'],
      segments: { files: 'Transfer', pfiles: 'Phone files', mount: 'Mount' },
    },
    { id: 'photos', title: 'Photos', icon: 'photo', order: 20, pages: ['media'] },
    { id: 'messages', title: 'Messages', icon: 'message', order: 30, pages: ['messages'] },
    { id: 'clipboard', title: 'Clipboard', icon: 'clipboard', order: 40, pages: ['clipboard'] },
    { id: 'calls', title: 'Calls & Contacts', icon: 'call', order: 50, pages: ['calls'] },
    {
      id: 'mirror', title: 'Mirror', icon: 'display', order: 60,
      pages: ['mac-pc', 'pc-mac', 'cursor', 'keyboard', 'remote', 'apps'],
      segments: {
        'mac-pc': 'Receive', 'pc-mac': 'Share',
        cursor: 'Pointer', keyboard: 'Keyboard', remote: 'Remote', apps: 'Apps',
      },
    },
    { id: 'notifications', title: 'Notifications', icon: 'bell', order: 70, pages: ['notifications'] },
  ];

  // Settings is a section like the others; it only differs by sitting under the divider.
  const SETTINGS = {
    id: 'settings', title: 'Settings', icon: 'general', order: 100, bottom: true,
    pages: ['general', 'audio', 'camera', 'terminal', 'about'],
    segments: {
      general: 'General', audio: 'Audio', camera: 'Camera',
      terminal: 'Advanced', about: 'About',
    },
  };

  // Reached another way, not by a row. `phone` opens from the phone tile in the identity block.
  const DETACHED = { phone: 'phone' };

  const ALL = SECTIONS.concat(SETTINGS);

  function sections() {
    return ALL.slice();
  }

  function entries() {
    return ALL.slice();
  }

  function entryOf(tabId) {
    for (const e of ALL) if (e.pages.includes(tabId)) return e;
    return null;
  }

  // The pages of a section that this build actually registered, in the section's order. A page that
  // is not part of the target leaves no empty segment behind.
  function pagesOf(entry, registered) {
    if (!entry) return [];
    const have = new Set(registered || []);
    return entry.pages.filter((id) => have.has(id));
  }

  // Where a section opens: its first registered page that is not hidden in this state.
  function defaultPage(entry, registered, isVisible) {
    const pages = pagesOf(entry, registered);
    if (!isVisible) return pages[0] || null;
    for (const id of pages) {
      let visible = true;
      try { visible = isVisible(id) !== false; } catch (err) { visible = true; }
      if (visible) return id;
    }
    return pages[0] || null;
  }

  function labelOf(sectionId, pageId) {
    const e = ALL.find((s) => s.id === sectionId);
    if (!e) return null;
    if (!e.segments) return e.title;
    return e.segments[pageId] || null;
  }

  // '#mirror/pointer' -> { sectionId: 'mirror', pageId: 'cursor' }
  // The second half may be a page id or the label the pill shows; both resolve to the page id.
  // Anything unknown yields null rather than throwing: a bad deep link is ignored, not an error page.
  function parseRoute(hash) {
    const none = { sectionId: null, pageId: null };
    const raw = String(hash || '').replace(/^#/, '').trim();
    if (!raw) return none;
    const [sectionPart, pagePart] = raw.split('/');
    const entry = ALL.find((e) => e.id === sectionPart.toLowerCase());
    if (!entry) return none;
    if (!pagePart) return { sectionId: entry.id, pageId: null };
    const want = pagePart.toLowerCase();
    const byLabel = Object.keys(entry.segments || {}).find((id) => String(entry.segments[id]).toLowerCase() === want);
    if (byLabel) return { sectionId: entry.id, pageId: byLabel };
    const byId = entry.pages.find((id) => id.toLowerCase() === want);
    if (byId) return { sectionId: entry.id, pageId: byId };
    return { sectionId: entry.id, pageId: null };
  }

  // The guard: ids the model places nowhere. The shell shows them as an error, the test asserts none.
  function missing(registeredIds, navHiddenIds) {
    const hidden = new Set(navHiddenIds || []);
    const placed = new Set();
    for (const e of ALL) for (const id of e.pages) placed.add(id);
    for (const id of Object.keys(DETACHED)) placed.add(id);
    return (registeredIds || []).filter((id) => !hidden.has(id) && !placed.has(id));
  }

  return { sections, entries, entryOf, pagesOf, defaultPage, labelOf, parseRoute, missing, DETACHED };
});
