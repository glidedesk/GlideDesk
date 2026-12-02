// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Main window shell: the sidebar is built from ui/nav-model.js (one row per section), each section
// holds its pages with a segment bar above them, and the pairing banner floats over the content.
// The look is measured from LinkMyMac — ../specs/004-linkmymac-ui-redesign/evidence/tokens.md.
'use strict';

(() => {
  const { el, api } = UI;
  const $ = (id) => document.getElementById(id);
  const nav = $('nav');
  const pagesEl = $('pages');
  const content = $('content');
  const views = new Map();        // page id -> view
  const sectionRecords = new Map(); // section id -> record (NavModel entry, or the detached box)
  const remembered = new Map();   // section id -> the page last shown in it (FR-005)
  let current = null;
  let primaryKey = '';

  const registered = UI.tabs.map((t) => t.id);
  const navHidden = UI.tabs.filter((t) => t.navHidden).map((t) => t.id);

  // ---- the sections, in sidebar order -------------------------------------------------
  for (const entry of NavModel.entries()) {
    const head = el('header', { class: 'section-head' });
    const seg = el('div', { class: 'segments', attrs: { role: 'tablist', 'aria-label': entry.title } });
    seg.hidden = true;
    const body = el('div', { class: 'section-body' });
    const node = el('section', { class: 'section', hidden: true, attrs: { 'data-section': entry.id } }, [head, seg, body]);

    const navBtn = el('button', { class: 'nav-item', attrs: { type: 'button', 'data-section': entry.id } }, [
      el('span', { class: 'glyph' }, [UI.icon(entry.icon || 'general')]),
      el('span', { class: 'label', text: entry.title }),
      el('span', { class: 'state' }),
    ]);
    navBtn.onclick = () => {
      const rec = sectionRecords.get(entry.id);
      const want = remembered.get(entry.id);
      const id = want && rec.ids.includes(want) ? want : firstVisible(entry);
      if (id) show(id, true);
    };

    if (entry.bottom) nav.append(el('div', { class: 'nav-divider', attrs: { role: 'presentation' } }));
    nav.append(navBtn);
    pagesEl.append(node);

    sectionRecords.set(entry.id, {
      id: entry.id, entry, node, head, seg, body, navBtn,
      stateEl: navBtn.querySelector('.state'),
      divider: nav.lastElementChild === navBtn ? navBtn.previousElementSibling : null,
      ids: NavModel.pagesOf(entry, registered),
      segKey: '', segBtns: new Map(),
    });
  }
  // The one heading the reference shows above its eight rows.
  nav.prepend(el('div', { class: 'nav-section', text: 'Navigation' }));

  // Pages reached another way (the phone tile): no row, no segments, just a box to live in.
  const detached = {
    id: '__detached', entry: null, head: null, seg: null, segBtns: new Map(), ids: [],
    node: el('section', { class: 'section section-detached', hidden: true }),
  };
  pagesEl.append(detached.node);
  sectionRecords.set(detached.id, detached);

  // ---- the pages ---------------------------------------------------------------------
  for (const def of UI.tabs.slice().sort((a, b) => (a.order ?? 50) - (b.order ?? 50))) {
    const entry = def.navHidden ? null : NavModel.entryOf(def.id);
    const rec = entry ? sectionRecords.get(entry.id) : detached;
    const v = { def, sectionRec: rec, navBtn: entry ? rec.navBtn : null, hiddenNow: false, ...buildPage(def, !entry) };
    if (rec.entry) rec.body.append(v.page);
    else rec.node.append(v.page);
    views.set(def.id, v);
  }

  // A registered page the model does not place would be unreachable: say so, loudly (principle V).
  showModelError();

  function buildPage(def, detachedPage) {
    const page = el('section', { class: 'page', id: 'page-' + def.id, hidden: true });
    // The heading is the section's name, the way the reference names its one page per row; which of
    // the section's pages is on screen is the segment bar's business, and its desc line says what it
    // does. A detached page (Phone) has no row, so it keeps its own heading.
    const sec = NavModel.entryOf(def.id);
    const headText = el('span', { text: sec ? sec.title : def.heading || def.title });
    const titles = el('div', { class: 'titles' }, [
      el('h1', {}, [headText, def.phase ? el('span', { class: 'pill muted', text: 'Phase ' + def.phase }) : null,
        def.tag ? el('span', { class: 'pill beta', text: def.tag }) : null]),
      el('p', { text: def.desc || '' }),
    ]);
    let master = null;
    const actions = el('div', { class: 'head-actions' });
    let chip = null;
    let chipLabel = null;
    if (def.master) {
      master = UI.switch((v) => def.master.set(v), { label: def.title, disabled: !!def.master.disabled });
      chipLabel = el('span', { text: 'Off' });
      chip = el('label', { class: 'chip chip-switch' }, [chipLabel, master.el]);
      actions.append(chip);
    }
    // A page that is reached another way keeps its own header: its build() looks for it.
    if (detachedPage) page.append(el('header', { class: 'page-head' }, [titles, actions]));
    // Over Bluetooth, a page that needs Wi-Fi (and doesn't move the session onto it) says so, with
    // the button that moves it there.
    const wifiNote = def.wifiOnly ? UI.wifiGate() : null;
    if (wifiNote) page.append(wifiNote.el);
    page.classList.toggle('free', FeatureArt.FREE.includes(def.id)); // works with nothing connected: its switches stay blue
    // Until it's turned on, an introduction in place of the settings (shared/feature-art.js).
    const art = FeatureArt.has(def.id) ? FeatureArt.create(def.id, {
      color: def.color,
      icon: def.icon, // the compact bar's swatch carries the page's own glyph
      keep: !def.master, // without a switch at the top, an introduction once
      onDismiss: () => UI.state && current && current.def.id === def.id && renderPage(views.get(def.id), UI.state),
    }) : null;
    if (art) page.append(art.el);
    const limitNote = def.macOnly ? UI.note('info', '') : null;
    const body = el('div', { class: 'page-body' }, limitNote ? [limitNote] : []);
    page.append(body);
    const render = def.build(body, page) || (() => {});
    return { page, body, master, chip, chipLabel, actions, titles, render, headText, limitNote, wifiNote, art };
  }

  function showModelError() {
    const lost = NavModel.missing(registered, navHidden);
    if (!lost.length) return;
    console.error('pages with no place in the sidebar:', lost.join(', '));
    content.prepend(el('div', { class: 'model-error' }, [
      el('strong', { text: 'These pages have no place in the sidebar: ' }),
      el('span', { text: lost.join(', ') + ' — add them to ui/nav-model.js.' }),
    ]));
  }

  // ---- helpers -----------------------------------------------------------------------
  const isHidden = (id) => {
    const v = views.get(id);
    return !!(v && v.hiddenNow);
  };

  function firstVisible(entry) {
    if (!entry) return null;
    for (const id of NavModel.pagesOf(entry, registered)) if (!isHidden(id) && id !== 'phone') return id;
    return null;
  }

  function syncVisibility(s) {
    for (const v of views.values()) {
      try {
        v.hiddenNow = !!(v.def.hidden && v.def.hidden(s));
      } catch (e) {
        v.hiddenNow = false;
        console.error('hidden(' + v.def.id + ') error:', e);
      }
    }
  }

  // Which sections and rows are on screen right now.
  function layout() {
    for (const rec of sectionRecords.values()) {
      const empty = rec.entry ? rec.ids.length === 0 : false;
      rec.node.hidden = !current || current.sectionRec !== rec || empty;
      if (rec.entry) {
        rec.navBtn.hidden = empty;
        if (rec.divider && rec.divider.classList.contains('nav-divider')) rec.divider.hidden = empty;
      }
    }
  }

  // ---- showing a page ----------------------------------------------------------------
  function show(id, user) {
    const v = views.get(id) || views.get('overview');
    if (!v) return;
    if (current === v) {
      if (user) v.navBtn && v.navBtn.focus();
      return;
    }
    current = v;
    for (const other of views.values()) other.page.hidden = other !== v;

    if (v.navBtn) {
      for (const b of nav.querySelectorAll('.nav-item.active')) {
        b.classList.remove('active');
        b.removeAttribute('aria-current');
        b.removeAttribute('aria-selected');
      }
      v.navBtn.classList.add('active');
      v.navBtn.setAttribute('aria-current', 'page');
      v.navBtn.setAttribute('aria-selected', 'true');
    }

    const rec = v.sectionRec;
    if (rec.head) rec.head.replaceChildren(v.titles, v.actions); // the page owns its own title
    if (rec.entry) remembered.set(rec.entry.id, v.def.id);
    for (const [pid, b] of rec.segBtns) {
      const on = pid === v.def.id;
      b.classList.toggle('on', on);
      b.setAttribute('aria-selected', String(on));
    }

    layout();
    content.scrollTop = 0;
    for (const t of $('phones').children) t.classList.toggle('active', v.def.id === 'phone' && t.dataset.connected === '1');
    if (user) api.setTab(v.def.id);
    writeRoute(v);
    if (UI.state) renderPage(v, UI.state);
  }

  // The address bar is the link: #<section>/<page>. A page is written by its id, and a section
  // that holds one page leaves the second half off.
  function writeRoute(v) {
    const rec = v.sectionRec;
    if (!rec || !rec.entry) return;
    const many = NavModel.pagesOf(rec.entry, registered).length > 1;
    const hash = '#' + rec.entry.id + (many ? '/' + v.def.id : '');
    if (location.hash !== hash) location.hash = hash;
  }

  function routeTarget() {
    const r = NavModel.parseRoute(location.hash);
    if (!r.sectionId) return null;
    const rec = sectionRecords.get(r.sectionId);
    if (!rec || !rec.entry) return null;
    if (r.pageId && rec.ids.includes(r.pageId)) return r.pageId;
    const want = remembered.get(r.sectionId);
    if (want && rec.ids.includes(want)) return want;
    return firstVisible(rec.entry);
  }

  function renderPage(v, s) {
    if (v.wifiNote) {
      const off = onBle(s);
      v.wifiNote.render(s, off);
      v.body.inert = off; // shown as it is; it works again on Wi-Fi
    }
    // macOnly: true = only with a Mac; 'linux' = everything but a Linux peer (Apps).
    const limited = !v.limitNote || !s.peer ? '' : v.def.macOnly === 'linux' ? (s.peer.os === 'linux' ? 'Not on Linux yet' : '') : UI.peer(s).limited;
    if (v.limitNote) v.limitNote.set(limited);
    if (v.master) {
      const d = v.def.master.disabled; // a boolean, or (s) => boolean
      v.master.disable(!!(typeof d === 'function' ? d(s) : d) || !!limited);
      // A switch that only acts on the other device (Receive opens its screen) is not offered while
      // nothing is paired; a preference switch stays, since it is kept for when one is.
      if (v.chip) v.chip.hidden = !!v.def.master.needsPair && !UI.hasPair(s);
      const on = !limited && !!v.def.master.get(s);
      v.master.set(on);
      v.page.classList.toggle('off', !on);
      if (v.chipLabel) v.chipLabel.textContent = on ? 'On' : 'Off';
      if (v.chip) v.chip.classList.toggle('on', on);
    }
    if (v.art) { // above the settings, which stay usable whether it's a bar or the picture
      let off = !v.def.master;
      try {
        if (v.def.master) off = !v.def.master.get(s);
      } catch (e) { /* its state isn't there yet */ }
      v.art.set(!limited && off);
    }
    try {
      v.render(s);
    } catch (e) {
      console.error('render ' + v.def.id + ':', e);
    }
    UI.fillTree(v.page); // device names in whatever the render wrote
  }

  // The session is through Bluetooth (pages that need Wi-Fi say so).
  const onBle = (s) => !!(s && s.net && s.net.transport === 'ble');

  // Something to work with: the other computer, or a phone.
  const linked = (s) => !!(s && ((s.link && s.link.state === 'connected') || (s.phone && s.phone.connected)));

  // ---- sidebar state -----------------------------------------------------------------
  function renderSidebar(s) {
    const l = (s && s.link) || {};
    const dot = l.state === 'connected' ? 'good' : l.state === 'identity_changed' ? 'bad'
      : (s.pairing || l.state === 'connecting' || l.state === 'reconnecting') ? 'warn' : '';
    $('peer-dot').className = 'dot ' + dot;
    let text = 'Not paired';
    if (l.state === 'connected') {
      let peerName = (s.peer && s.peer.name) || (s.paired && s.paired.macName) || l.macName || 'Connected';
      if (!peerName || peerName === 'undefined') peerName = 'Connected';
      const via = UI.via ? UI.via(s) : 'Wi-Fi';
      text = peerName + (via && via !== 'Wi-Fi' ? ' · ' + via : '') + (l.rtt != null ? ' · ' + l.rtt + ' ms' : '');
    }
    else if (s.pairing) text = 'Pairing…';
    else if (l.state === 'connecting' || l.state === 'reconnecting') text = 'Reconnecting…';
    else if (l.state === 'identity_changed') text = 'Identity changed';
    else if (s.paired) text = (s.paired.macName || 'Paired') + ' · Offline';
    $('peer-text').textContent = text;
    try {
      renderPrimary(s);
    } catch (e) {
      console.error('renderPrimary error:', e);
    }
    try {
      renderPhones(s);
    } catch (e) {
      console.warn('renderPhones error:', e);
    }

    // One tab's answer must not stop the others.
    syncVisibility(s);
    for (const rec of sectionRecords.values()) if (rec.entry) refreshSection(rec, s);

    // The page on screen is no longer for this device: go to its section's next page.
    if (current && current.hiddenNow) {
      const rec = current.sectionRec;
      const next = (rec && rec.entry && firstVisible(rec.entry))
        || (s.phone && s.phone.connected ? 'phone' : null)
        || firstVisible(NavModel.entryOf('overview'))
        || 'overview';
      show(next, false);
    }
    layout();
    renderBadges(s);
  }

  // Segments: one pill per page of the section this build actually has, hidden when there is one.
  function refreshSection(rec, s) {
    const ids = NavModel.pagesOf(rec.entry, registered).filter((id) => !isHidden(id) && id !== 'phone');
    rec.ids = ids;
    const key = ids.join(',');
    if (key !== rec.segKey) {
      rec.segKey = key;
      rec.segBtns = new Map();
      rec.seg.replaceChildren(...ids.map((id) => {
        const v = views.get(id);
        const label = NavModel.labelOf(rec.entry.id, id) || (v && v.def.title) || id;
        const b = el('button', { text: label, attrs: { type: 'button', role: 'tab', 'aria-selected': 'false' } });
        b.onclick = () => show(id, true);
        rec.segBtns.set(id, b);
        return b;
      }));
    }
    rec.seg.hidden = ids.length < 2;
    const on = current && current.sectionRec === rec ? current.def.id : null;
    for (const [pid, b] of rec.segBtns) {
      const sel = pid === on;
      b.classList.toggle('on', sel);
      b.setAttribute('aria-selected', String(sel));
    }
  }

  // One badge per row: the first of its visible pages, with a warning beating a plain dot.
  function renderBadges(s) {
    for (const rec of sectionRecords.values()) {
      if (!rec.entry || !rec.stateEl) continue;
      let badge = '';
      for (const id of rec.ids) {
        const v = views.get(id);
        if (!v) continue;
        let b = '';
        try {
          b = v.def.badge ? v.def.badge(s) : v.def.phase ? 'P' + v.def.phase : '';
        } catch (e) {
          console.error('badge(' + id + ') error:', e);
        }
        if (!b) continue;
        if (b === 'warn') { badge = 'warn'; break; }
        if (b === 'on') { badge = badge || 'on'; continue; }
        badge = badge || b;
      }
      rec.stateEl.className = 'state' + (badge === 'on' ? ' on' : badge === 'warn' ? ' warn' : '');
      rec.stateEl.textContent = badge === 'on' || badge === 'warn' ? '' : badge || '';
    }
  }

  // The one action under the status: pair, review a request, connect again, or the device itself.
  function renderPrimary(s) {
    const l = (s && s.link) || {};
    const phone = (s && s.phone && s.phone.connected) || null;
    let peerName = (s && s.peer && s.peer.name) || (s && s.paired && s.paired.macName) || l.macName || 'Connected';
    if (!peerName || peerName === 'undefined') peerName = 'Connected';

    let kind, text, icon = 'phone', attn = false, disabled = false, act = null;
    if (s && s.pairing && s.pairing.role === 'host') {
      kind = 'allow'; text = 'Review request'; icon = 'bell'; attn = true;
      act = () => { content.scrollTop = 0; const b = $('pair-match'); if (b) b.focus(); };
    } else if (l.state === 'connected' && phone) {
      kind = 'phone'; text = phone.name || 'Phone'; icon = 'phone';
      act = () => show('phone', true);
    } else if (l.state === 'connected') {
      kind = 'peer'; text = peerName; icon = 'display';
      act = () => show('overview', true);
    } else if (s && (s.pairing || l.state === 'connecting' || l.state === 'reconnecting')) {
      kind = 'wait'; text = 'Connecting…'; icon = 'phone'; disabled = true;
    } else if (l.state === 'identity_changed') {
      kind = 'identity'; text = 'Check identity'; icon = 'bell'; attn = true;
      act = () => show('overview', true);
    } else if (s && s.paired) {
      kind = 'again'; text = 'Connect again'; icon = 'phone';
      act = () => api.connectAgain();
    } else {
      kind = 'pair'; text = 'Connect a device'; icon = 'phone';
      act = () => show('overview', true);
    }

    const key = kind + '|' + text;
    if (key === primaryKey) return;
    primaryKey = key;
    const btn = $('primary-action');
    $('pa-ico').replaceChildren(UI.icon(icon));
    $('pa-text').textContent = text;
    btn.classList.toggle('attn', attn);
    btn.disabled = disabled;
    btn.title = text;
    btn.onclick = act;
  }

  // Paired phones nearby, above the navigation: the phone's wallpaper, its name and the link.
  // Clicking one connects it (the computer steps aside); the connected one opens its page.
  let phonesKey = '';
  let assetsSeen = -1;
  function renderPhones(s) {
    const ph = (s && s.phone) || {};
    const nearby = Array.isArray(ph.nearby) ? ph.nearby : [];
    if (ph.assets !== assetsSeen && typeof api.phoneAssets === 'function') {
      assetsSeen = ph.assets;
      api.phoneAssets().then((a) => {
        UI.phoneAssets = a;
        UI.phoneWall = a && a.wallpaper ? 'url("' + a.wallpaper + '")' : '';
        phonesKey = '';
        if (UI.state) render(UI.state);
      }, () => {});
    }
    const info = ph.info || {};
    const colors = info.colors && info.colors.length ? info.colors : null;
    // The connected phone's line (ping, battery) changes often: written in place, the tiles (and
    // their wallpaper) built again only when something else changed, else they flicker.
    const subOf = (d) => (d.connected
      ? (ph.connected && ph.connected.rttMs != null ? ph.connected.rttMs + ' ms' : 'Connected') + (info.battery != null ? ' · ' + info.battery + '%' + (info.charging ? ' ⚡' : '') : '')
      : ph.connecting && ph.connecting.id === d.id ? 'Connecting…' : 'Nearby · Click to connect');
    const key = JSON.stringify([nearby, ph.connecting, ph.held, colors, UI.phoneWall ? UI.phoneWall.length : 0, current && current.def.id]);
    if (key === phonesKey) {
      nearby.forEach((d, i) => {
        const sub = $('phones').children[i] && $('phones').children[i].querySelector('.phone-sub');
        if (sub && sub.textContent !== subOf(d)) sub.textContent = subOf(d);
      });
      return;
    }
    phonesKey = key;
    $('phones').replaceChildren(...nearby.map((d) => {
      const wall = el('span', { class: 'phone-wall' }, [UI.icon('phone')]);
      if (d.connected && UI.phoneWall) wall.style.backgroundImage = UI.phoneWall;
      else if (d.connected && colors) wall.style.backgroundImage = 'linear-gradient(160deg, ' + colors.join(', ') + (colors.length === 1 ? ', ' + colors[0] : '') + ')';
      const sub = subOf(d);
      const b = el('button', { class: 'phone-tile' + (d.connected ? ' connected' : ''), title: d.connected ? d.name : 'Connect to ' + d.name }, [
        wall,
        el('span', { class: 'phone-text' }, [el('span', { class: 'phone-name', text: d.name }), el('span', { class: 'phone-sub', text: sub })]),
        d.connected ? el('span', { class: 'dot good' }) : null,
      ]);
      b.dataset.connected = d.connected ? '1' : '';
      b.classList.toggle('active', d.connected && current && current.def.id === 'phone');
      b.onclick = () => (d.connected ? show('phone', true) : api.connectPhone(d.id));
      return b;
    }));
  }

  function renderBanner(s) {
    const inv = !s.pairing && s.inviting;
    $('banner').hidden = !s.pairing && !inv;
    if (inv) { // this PC asked a phone to pair: it goes on there
      $('banner').classList.remove('failed');
      $('pair-title').textContent = 'Press Pair on ' + inv.name;
      $('pair-code-wrap').hidden = true;
      $('pair-match').hidden = true;
      $('pair-cancel').textContent = 'Cancel';
      $('pair-hint').textContent = 'GlideDesk on ' + inv.name + ' asks to pair with this PC. Press Pair there, then compare the codes.';
      return;
    }
    const p = s.pairing;
    if (!p) return;
    $('banner').classList.toggle('failed', p.phase === 'failed');
    const host = p.role === 'host'; // another computer asks to pair with this PC
    $('pair-title').textContent = host ? p.macName + ' wants to pair' : 'Pairing with ' + p.macName;
    $('pair-code-wrap').hidden = !p.code || !!p.wired; // on the USB cable: nothing to compare
    $('pair-code').textContent = p.code ? p.code.slice(0, 3) + ' ' + p.code.slice(3) : '';
    $('pair-match').hidden = host ? !p.code || p.allowed : p.phase !== 'code';
    $('pair-match').textContent = host ? 'Allow' : 'Codes match';
    $('pair-cancel').textContent = host ? 'Deny' : p.phase === 'failed' ? 'Close' : 'Cancel';
    const hints = {
      connecting: 'Connecting to ' + p.address + '…',
      starting: 'Waiting for ' + p.macName + '…',
      code: 'Check that ' + p.macName + ' shows the same code, then click Codes match.',
      waiting: 'Waiting for Allow on ' + p.macName + '…',
      failed: p.error,
      request: p.wired ? (p.allowed ? 'Pairing…' : p.macName + ' is on the USB cable. Click Allow to pair.') : !p.code ? 'Waiting for the code…' : p.allowed ? 'Waiting for ' + p.macName + '…' : 'Check that ' + p.macName + ' shows the same code, then click Allow.',
    };
    $('pair-hint').textContent = hints[p.phase] || '';
    if (window.PairPop && typeof window.PairPop.sync === 'function') window.PairPop.sync();
  }

  $('setup-slot').append(UI.setup.page); // Setup screen in place of the sections while something isn't ready

  // Direction card titles and the sentences that name the peer follow it.
  let peerKey = '';
  function renderPeer(s) {
    const p = UI.peer(s);
    const key = p.toMe + '|' + p.fromMe + '|' + p.os;
    if (key === peerKey) return;
    peerKey = key;
    // The Display pages used to rename themselves after the peer here ("Workstation on Desk"). The
    // section head now carries the section's name, so who is connected is the sidebar's job.
    for (const e of document.querySelectorAll('[data-dir="m2p"]')) e.textContent = p.toMe;
    for (const e of document.querySelectorAll('[data-dir="p2m"]')) e.textContent = p.fromMe;
    // Sentences and route heads with the real name ({name}, {the}, {them}).
    for (const e of document.querySelectorAll('[data-peer]')) e.textContent = e.dataset.peer.replace(/\{(\w+)\}/g, (m, k) => (k in p ? p[k] : m));
    for (const e of document.querySelectorAll('[data-os="peer"]')) e.className = 'os-ico ' + UI.osClass(p.os);
    for (const e of document.querySelectorAll('.route')) e.setAttribute('aria-label', [...e.querySelectorAll('.nm')].map((n) => n.textContent).join(' to '));
  }

  function render(s) {
    UI.state = s;
    // A different phone connected: the hub pages drop what they loaded for the previous one.
    if (UI.noteDevice) UI.noteDevice(s.phone && s.phone.connected ? s.phone.connected.id : '');
    document.body.classList.toggle('no-peer', !linked(s)); // switches of what needs a device can't be changed (shared/feature-art.js)
    // The pairing banner is drawn first, on its own: whatever one tab gets wrong, a request that
    // needs an answer here (Allow / Codes match) must stay reachable, or pairing waits forever.
    try {
      renderBanner(s);
    } catch (e) {
      console.error('renderBanner error:', e);
    }
    try {
      renderPeer(s);
    } catch (e) {
      console.error('renderPeer error:', e);
    }
    try {
      UI.setup.render(s);
      UI.fillTree(UI.setup.page);
      pagesEl.hidden = !UI.setup.page.hidden;
    } catch (e) {
      console.warn('UI.setup.render error:', e);
      pagesEl.hidden = false;
    }
    try {
      renderSidebar(s);
    } catch (e) {
      console.error('renderSidebar error:', e);
    }
    if (current) {
      try {
        renderPage(current, s);
      } catch (e) {
        console.error('renderPage error:', e);
      }
    }
  }

  // ---- wiring ------------------------------------------------------------------------
  $('pair-match').onclick = () => (UI.state && UI.state.pairing && UI.state.pairing.role === 'host' ? api.respondPair(true) : api.confirmCode());
  $('pair-cancel').onclick = () => api.cancelPair();
  PairPop.attach($('banner'), $('pair-match')); // the popup over the window, Allow there presses this one
  window.addEventListener('glidedesk-go', (e) => show(e.detail, true));
  api.onGo((tab) => typeof tab === 'string' && views.has(tab) && show(tab, true));

  // The identity block folds the phone tiles away, the way the reference's chevron does.
  const identity = $('identity-main');
  identity.onclick = () => {
    const open = identity.getAttribute('aria-expanded') !== 'false';
    identity.setAttribute('aria-expanded', String(!open));
    $('phones').hidden = open;
  };

  // #section/page. A route names a section, a page id or the label its pill shows.
  window.addEventListener('hashchange', () => {
    const target = routeTarget();
    if (target && (!current || target !== current.def.id)) show(target, true);
  });

  // ↑/↓ move between sections while the sidebar has focus.
  nav.addEventListener('keydown', (e) => {
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    e.preventDefault();
    const items = [...nav.querySelectorAll('.nav-item')].filter((b) => !b.hidden);
    if (!items.length) return;
    const at = items.indexOf(document.activeElement);
    const step = e.key === 'ArrowDown' ? 1 : -1;
    const next = at < 0 ? items[step > 0 ? 0 : items.length - 1] : items[(at + step + items.length) % items.length];
    const id = firstVisible(NavModel.entryOf(next.dataset.section));
    if (id) show(id, true);
    next.focus();
  });

  // Relative times ("2 min ago") age without a state push.
  setInterval(() => UI.state && current && renderPage(current, UI.state), 15000);

  api.onState(render);
  // Which page the window starts on is decided once, from the state it loads. A rejection here
  // used to leave `current` null for the rest of the run: every section stayed hidden and the
  // window was blank with nothing to click. Retry, then say what happened.
  let loadTries = 0;
  const loadFirstState = () => {
    api.getState().then((s) => {
      if (!UI.state) UI.state = s;
      const state = UI.state;
      syncVisibility(state);
      const saved = (state.ui && state.ui.tab) || null;
      const phoneUp = !!(state.phone && state.phone.connected);
      const first = routeTarget()
        || (saved && saved !== 'phone' && views.has(saved) && !isHidden(saved) ? saved : null)
        || (saved === 'phone' && phoneUp ? 'phone' : null)
        || firstVisible(NavModel.entryOf('overview'))
        || 'overview';
      show(first, false);
      render(state);
    }).catch((err) => {
      loadTries += 1;
      if (loadTries < 4) {
        setTimeout(loadFirstState, 300 * loadTries);
        return;
      }
      const host = document.getElementById('pages') || document.body;
      if (!document.getElementById('state-error-bar')) {
        host.prepend(el('div', { id: 'state-error-bar', class: 'port-conflict-bar' }, [
          el('div', { class: 'port-conflict-icon' }),
          el('div', { class: 'port-conflict-body' }, [
            el('strong', { text: 'GlideDesk could not read its settings' }),
            el('span', { text: String((err && err.message) || err) }),
          ]),
        ]));
      }
    });
  };
  loadFirstState();

  // Port conflict: Rust emits 'port-conflict' when TCP 47800 is already taken by another instance.
  // Show a persistent dismissible error bar at the top of the content area so the user knows why
  // the mesh server isn't running — without silently dying.
  api.onPortConflict && api.onPortConflict((payload) => {
    if ($('port-conflict-bar')) return; // already shown
    const port = (payload && payload.port) || 47800;
    const bar = el('div', { id: 'port-conflict-bar', class: 'port-conflict-bar' }, [
      el('div', { class: 'port-conflict-icon' }),
      el('div', { class: 'port-conflict-body' }, [
        el('strong', { text: 'GlideDesk is already running' }),
        el('span', { text: `TCP port ${port} is in use by another instance. Close it first, then restart GlideDesk.` }),
      ]),
      el('button', { class: 'port-conflict-dismiss', attrs: { 'aria-label': 'Dismiss' }, text: '✕' }),
    ]);
    bar.querySelector('.port-conflict-dismiss').onclick = () => bar.remove();
    content.prepend(bar);
  });
})();
