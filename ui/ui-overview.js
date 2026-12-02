// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Dashboard: what is connected, what to do next, what just happened, and the two directions'
// switches. Laid out like LinkMyMac's Dashboard — a setup banner, a tinted hero, a dashed drop
// card, a Recent activity grid, then the deeper lists
// (../specs/004-linkmymac-ui-redesign/evidence/tokens.md).
'use strict';

UI.tab({
  id: 'overview',
  order: 0,
  title: 'Dashboard',
  heading: 'Dashboard',
  desc: 'Connect a device to bring everything together.',
  color: 'linear-gradient(#8e8e93, #636366)',
  badge: (s) => (s.link.state === 'identity_changed' || (s.discovery && !s.discovery.on) || s.found.some((d) => d.invited) ? 'warn' : ''),
  build(body) {
    const { el, api } = UI;
    const WHERE = { driving: 'You’re using {there}', driven: '{There} is using {me}' };

    // ---- the setup banner: one sentence, one button, gone once it is done ----
    const calloutText = el('p');
    const calloutBtn = UI.button('Fix', () => {}, 'small primary');
    const callout = el('div', { class: 'callout', hidden: true }, [
      UI.tile('general', 'var(--warn)', 'sm'),
      el('div', { class: 'grow' }, [el('h2', { text: 'Finish setup when you’re ready' }), calloutText]),
      calloutBtn,
    ]);

    // ---- the hero: this computer's state, and the one button that changes it ----
    // The session: Disconnect it; Connect again after one (or Take over while another device has it).
    const discBtn = UI.button('Disconnect', () => api.disconnect(), 'small');
    const againBtn = UI.button('Connect', () => api.connectAgain(), 'small primary');
    const sessionBtns = el('div', { class: 'hero-side' }, [againBtn, discBtn]);
    const netCancel = UI.button('Cancel', () => api.netCancel(), 'small');
    netCancel.hidden = true;
    const netLocation = UI.button('Location settings', () => api.netLocation(), 'small'); // joining needed Windows' Location
    netLocation.hidden = true;
    // A session on Bluetooth: onto a direct Wi-Fi link on request, until Back to Bluetooth.
    let wifiOn = false;
    const wifiBtn = UI.button('Connect with Wi-Fi Direct', () => api.netWifi(!wifiOn), 'small');
    wifiBtn.hidden = true;
    // A phone: its hotspot instead. It switches it on; its name and password here once (saved for it).
    const hotspotBtn = UI.button('Connect with hotspot', () => api.netWifi('hotspot'), 'small');
    hotspotBtn.hidden = true;
    const hsSsid = el('input', { type: 'text', placeholder: 'Hotspot name', autocomplete: 'off', spellcheck: false, attrs: { 'aria-label': 'Hotspot name' } });
    const hsPass = el('input', { type: 'password', placeholder: 'Password', autocomplete: 'off', attrs: { 'aria-label': 'Hotspot password' } });
    const hsJoin = UI.button('Join', () => api.netJoinHotspot({ ssid: hsSsid.value, pass: hsPass.value }), 'small primary');
    hsSsid.onkeydown = hsPass.onkeydown = (e) => { if (e.key === 'Enter') hsJoin.click(); };
    const hsForm = el('div', { class: 'hero-actions' }, [hsSsid, hsPass, hsJoin]);
    hsForm.hidden = true;
    let hsShown = false;

    const hero = UI.hero({ icon: 'phone', tint: 'var(--accent)', title: 'Pair a device' });
    // The one action sits at the card's trailing edge, as the reference puts "Pair Device"; the
    // rarer ones (Wi-Fi, hotspot) stay under the sentence, in the body.
    hero.append(sessionBtns);
    hero.body.append(el('div', { class: 'hero-actions' }, [netCancel, netLocation, wifiBtn, hotspotBtn]), hsForm);

    // ---- the dashed card: send files, which works with or without a session ----
    const sendBtn = UI.button('Choose files…', () => api.chooseSendFiles(), 'small primary');
    const dropCard = UI.emptyCard({
      icon: 'doc',
      title: 'Send files',
      text: 'Drop files here, or choose them. They go to the connected device.',
      action: sendBtn,
    });
    dropCard.ondragover = (e) => { e.preventDefault(); if (!sendBtn.disabled) dropCard.classList.add('over'); };
    dropCard.ondragleave = () => dropCard.classList.remove('over');
    dropCard.ondrop = (e) => {
      e.preventDefault();
      dropCard.classList.remove('over');
      if (sendBtn.disabled) return;
      const picked = api.pathsOf([...e.dataTransfer.files]);
      if (picked.length) api.sendFiles(picked);
    };
    window.addEventListener('dragover', (e) => e.preventDefault());

    // ---- Recent activity: four cards, each a preview and a way in ----
    const activityGrid = el('div', { class: 'activity-grid' });
    const card = (title, icon, tint, tab) => {
      const sub = el('p');
      const content = el('div', { class: 'activity-body' });
      const collapse = el('button', { class: 'collapse', attrs: { type: 'button', 'aria-label': 'Collapse ' + title, title: 'Collapse' } }, [UI.icon('chev')]);
      const open = el('div', { class: 'row clickable', attrs: { role: 'button', tabindex: '0' } }, [
        el('div', { class: 'text' }, [el('span', { class: 'label', text: 'Open ' + title })]),
        el('span', { class: 'chev', text: '›' }),
      ]);
      const node = el('div', { class: 'card activity-card' }, [
        el('div', { class: 'activity-head' }, [
          UI.tile(icon, tint),
          el('div', { class: 'grow' }, [el('h3', { text: title }), sub]),
          collapse,
        ]),
        content,
        el('div', { class: 'activity-more' }, [open]),
      ]);
      collapse.onclick = () => {
        const shut = node.classList.toggle('collapsed');
        collapse.setAttribute('aria-label', (shut ? 'Expand ' : 'Collapse ') + title);
        collapse.title = shut ? 'Expand' : 'Collapse';
      };
      const go = () => UI.go(tab);
      open.onclick = go;
      open.onkeydown = (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); go(); } };
      activityGrid.append(node);
      return { node, sub, content };
    };

    const actNotifs = card('Notifications', 'bell', '#ff3b30', 'notifications');
    const actClip = card('Clipboard', 'clipboard', '#bf5af2', 'clipboard');
    const actMsgs = card('Messages', 'message', '#34d399', 'messages');
    const actScreen = card('Screen', 'display', '#0a84ff', 'mac-pc');

    // Nothing to say yet is a line, not an empty box.
    const quiet = (text) => el('div', { class: 'activity-quiet' }, [text]);
    const line = (who, what) => el('div', { class: 'activity-line' }, [
      el('span', { class: 'who', text: who }),
      el('span', { class: 'what', text: what }),
    ]);

    const hideSw = UI.switch((v) => setHidePreviews(v), { label: 'Hide previews' });
    const hideChip = el('label', { class: 'chip chip-switch' }, [el('span', { text: 'Hide previews' }), hideSw.el]);
    const PREVIEW_KEY = 'glidedesk.hidePreviews';
    let hidePreviews = false;
    try { hidePreviews = localStorage.getItem(PREVIEW_KEY) === '1'; } catch (e) { /* no storage: previews stay on */ }
    hideSw.set(hidePreviews);
    activityGrid.classList.toggle('activity-preview-hidden', hidePreviews);
    function setHidePreviews(v) {
      hidePreviews = !!v;
      hideSw.set(hidePreviews);
      activityGrid.classList.toggle('activity-preview-hidden', hidePreviews);
      try { localStorage.setItem(PREVIEW_KEY, hidePreviews ? '1' : '0'); } catch (e) { /* nothing to do */ }
    }

    // ---- the deeper lists: who can be reached, what is paired, how it is set up ----
    const addrVal = el('span', { class: 'value addr' });
    const copyBtn = UI.button('Copy', () => UI.state && api.copyText((UI.state.addresses && UI.state.addresses[0]) || ''), 'small');
    const addrRow = UI.row('{me}', '', [addrVal, copyBtn]);
    const ipInput = el('input', { type: 'text', placeholder: '192.168.1.20', autocomplete: 'off', spellcheck: false, attrs: { 'aria-label': 'Address' } });
    let asking = '';
    const ipBtn = UI.button('Connect', async () => {
      const v = ipInput.value.trim();
      if (!v || asking) return;
      asking = v;
      render();
      try { await api.connectAddress(v); } finally { asking = ''; render(); }
    }, 'small primary');
    ipInput.onkeydown = (e) => { if (e.key === 'Enter') ipBtn.click(); };
    const ipRow = UI.row('Connect by address', '', [ipInput, ipBtn]);
    const thisPcCard = UI.card('This computer', [addrRow, ipRow]);

    const discRow = UI.row('Can’t look for computers on this network.', '', [UI.button('Fix firewall', () => api.fixFirewall(), 'small')]);
    const foundList = el('div');
    // General's two Bluetooth switches, here too: who can turn up through Bluetooth.
    const bleSw = UI.switch((v) => api.setNet({ ble: v }), { label: 'Bluetooth with phones' });
    const blePcSw = UI.switch((v) => api.setNet({ blePc: v }), { label: 'Bluetooth with computers' });
    const bleRows = [UI.row('Bluetooth with phones', '', [bleSw]), UI.row('Bluetooth with computers', '', [blePcSw])];
    const refresh = UI.button('Refresh', () => { // the list empties and fills again with whoever answers
      api.refreshFound();
      refresh.disabled = true;
      refresh.textContent = 'Looking…';
      setTimeout(() => { refresh.disabled = false; refresh.textContent = 'Refresh'; }, 1500);
    }, 'small');
    const foundCard = UI.card('Found nearby', [discRow, foundList, ...bleRows], { actions: [refresh] });

    // One switch per feature and direction, labels only; the row opens the tab.
    // macOnly: 'linux' = off only with a Linux peer (nothing uses it now: Linux has every row).
    // phone: false = hidden while a phone is the peer.
    const row = (label, tab, get, set, macOnly, { phone = true } = {}) => {
      const sw = UI.switch(set || (() => {}), { label, disabled: !set });
      const r = UI.row(label, '', [sw, el('span', { class: 'chev', text: '›' })], { onClick: () => UI.go(tab) });
      r.update = (s) => {
        const limited = !macOnly || !s.peer ? '' : macOnly === 'linux' ? (s.peer.os === 'linux' ? 'Not on Linux yet' : '') : UI.peer(s).limited;
        sw.set(!limited && get(s));
        sw.disable(!set || !!limited);
        r.setHint(limited);
        r.hidden = !phone && UI.isPhone(s);
      };
      return r;
    };
    const notPhone = { phone: false };
    const m2p = [
      row('Screen', 'mac-pc', (s) => s.stream?.state === 'on', null, undefined, notPhone),
      row('Sound', 'audio', (s) => !!s.audio?.receive, (v) => api.setAudio({ receive: v })),
      row('Mouse and keyboard', 'cursor', (s) => !!s.kvm?.beDriven, (v) => api.setKvm({ beDriven: v })),
      row('Clipboard', 'clipboard', (s) => !!s.clipboard?.receive, (v) => api.setClipboard({ receive: v })),
      row('Notifications', 'notifications', (s) => !!s.notifs?.receive, (v) => api.setNotifs({ receive: v })),
      row('Shared folder', 'files', (s) => !!s.files?.mountMac, (v) => api.setFiles({ mountMac: v })),
      row('Terminal', 'terminal', (s) => !!s.terminal?.allowMac, (v) => api.setTerminal({ allowMac: v }), undefined, notPhone),
      row('Apps', 'apps', (s) => (s.apps?.open || 0) > 0, null, undefined, notPhone),
    ];
    const p2m = [
      row('Screen', 'pc-mac', (s) => s.pcScreen?.mode && s.pcScreen.mode !== 'off', (v) => api.setPcScreenMode(v ? 'mirror' : 'off')),
      row('Sound', 'audio', (s) => !!s.audio?.send, (v) => api.setAudio({ send: v })),
      row('Mouse and keyboard', 'cursor', (s) => !!s.kvm?.driveOther, (v) => api.setKvm({ driveOther: v })),
      row('Clipboard', 'clipboard', (s) => !!s.clipboard?.send, (v) => api.setClipboard({ send: v })),
      row('Notifications', 'notifications', (s) => !!s.notifs?.send, (v) => api.setNotifs({ send: v })),
      row('Shared folder', 'files', (s) => !!s.files?.shareOn, (v) => api.setShareOn(v)),
      row('Terminal', 'terminal', (s) => !!s.terminal?.enabled, (v) => api.setTerminal({ enabled: v }), undefined, notPhone),
      row('Apps', 'apps', (s) => !!s.pcApps?.allow, (v) => api.setPcApps({ allow: v }), undefined, notPhone),
    ];
    const pair = UI.dirCards({ rows: m2p }, { rows: p2m });

    // ---- a connected phone's wireless debugging, until it works (the Phone page has it too) ----
    const ADB = { needsPair: ['bad', 'Pair once'], waitingWifi: ['bad', 'Off'], connecting: ['muted', 'Looking…'], missing: ['bad', 'Missing'], error: ['bad', 'Problem'] };
    const adbPill = el('span', { class: 'pill bad' });
    const adbRow = UI.row('Wireless debugging', '', [adbPill, UI.button('Try Again', () => api.phoneRetry(), 'small')]);
    const adbCode = el('input', { type: 'text', placeholder: '123456', maxLength: 6, inputMode: 'numeric', autocomplete: 'off', spellcheck: false, attrs: { 'aria-label': 'Pairing code' } });
    const adbWhere = el('input', { type: 'text', placeholder: 'Address:port (optional)', autocomplete: 'off', spellcheck: false, attrs: { 'aria-label': 'Pairing address' } });
    const adbPair = UI.button('Pair', () => api.phonePair({ code: adbCode.value, where: adbWhere.value }), 'small primary');
    adbCode.onkeydown = adbWhere.onkeydown = (e) => { if (e.key === 'Enter') adbPair.click(); };
    const adbPairRow = UI.row('Pairing code', 'Or type it on the phone, in GlideDesk’s notification', [adbCode, adbWhere, adbPair]);
    const adbCard = UI.card('Phone screen, mouse and keyboard', [adbRow, adbPairRow]);

    const pairedList = el('div');
    const pairedCard = UI.card('Paired', [pairedList]);

    // Wi-Fi Direct between the two computers (transport/wifi.rs): for when they are
    // not on a network they share. Windows hosts a small network, the other joins
    // it, and the session moves to the address it gets there. Shown only where the
    // system can do it, so no switch is ever there for show.
    const directInfo = el('div', { class: 'hint' });
    const directSsid = el('input', { type: 'text', placeholder: 'Network name', autocomplete: 'off', spellcheck: false, attrs: { 'aria-label': 'Direct network name' } });
    const directKey = el('input', { type: 'password', placeholder: 'Password', autocomplete: 'off', spellcheck: false, attrs: { 'aria-label': 'Direct network password' } });
    const directJoin = UI.button('Join', () => joinDirect(), 'small primary');
    const directCopy = UI.button('Copy', () => api.copyText(directCopyText), 'small');
    const hostSwitch = UI.switch((v) => hostDirect(v), { label: 'Host a direct network' });
    const hostRow = UI.row('Host a direct network', 'Windows keeps its own Wi-Fi while it hosts', [directCopy, hostSwitch]);
    const joinRow = UI.row('Join a direct network', 'For when the two are not on a network they share', [directSsid, directKey, directJoin]);
    // Bluetooth carries the name and password to the other computer, so nobody
    // has to type them. It needs no network, which is the point when there is
    // no network; see transport/bt.rs.
    const btOfferSw = UI.switch((v) => offerOverBluetooth(v), { label: 'Send the details over Bluetooth' });
    const btOfferRow = UI.row('Send the details over Bluetooth', 'No password to type on the other computer', [btOfferSw]);
    const btFind = UI.button('Find over Bluetooth', () => findOverBluetooth(), 'small primary');
    const btFindRow = UI.row('Have the details sent over Bluetooth', 'For a computer that is hosting a direct network nearby', [btFind]);
    const directCard = UI.card('Wi-Fi Direct', [hostRow, btOfferRow, joinRow, btFindRow, directInfo]);
    directCard.hidden = true;
    btOfferRow.hidden = true;
    btFindRow.hidden = true;
    let directCaps = null;
    let btCaps = null;
    let directHosting = false;
    let directOffered = null;
    let directCopyText = '';
    const directSay = (text, bad) => {
      directInfo.textContent = text || '';
      directInfo.classList.toggle('bad', !!bad);
    };
    // Keep the preferences in step: Bluetooth with computers is what makes this
    // possible, so turning it on here turns it on there too.
    async function allowBluetoothWithComputers() {
      if (UI.state && UI.state.net && UI.state.net.blePc === true) return;
      try { await api.setNet({ blePc: true }); } catch (e) { /* the offer itself says why */ }
    }
    async function offerOverBluetooth(on) {
      if (!on) {
        btOfferSw.set(false);
        directOffered = null;
        try { await api.btStop(); } catch (e) { /* nothing was offering */ }
        return;
      }
      if (!directOffered) {
        btOfferSw.set(false);
        directSay('Start the direct network first; then its details can be sent.', true);
        return;
      }
      await allowBluetoothWithComputers();
      directSay('Offering ' + directOffered.ssid + ' over Bluetooth…');
      try {
        await api.btOffer({
          ssid: directOffered.ssid,
          key: directOffered.key,
          addr: directOffered.address || '',
          port: directOffered.port || 47800,
          name: (UI.state && UI.state.device && UI.state.device.name) || 'GlideDesk',
        });
        btOfferSw.set(true);
        directSay('Offering ' + directOffered.ssid + ' over Bluetooth. On the other computer, use “Find over Bluetooth”.');
      } catch (e) {
        btOfferSw.set(false);
        directSay(String((e && e.message) || e), true);
      }
    }
    async function findOverBluetooth() {
      btFind.disabled = true;
      directSay('Looking for a computer offering its network over Bluetooth…');
      try {
        const found = await api.btRead(12);
        const offer = (found && found.offer) || {};
        if (!offer.ssid) throw new Error('That computer did not say which network to join.');
        directSsid.value = offer.ssid;
        directKey.value = offer.key || '';
        directSay('Found ' + (offer.name || 'the other computer') + ' offering ' + offer.ssid + '. Joining…');
        await joinDirect(offer);
      } catch (e) {
        directSay(String((e && e.message) || e), true);
      }
      btFind.disabled = false;
    }
    async function hostDirect(on) {
      if (on === directHosting) return;
      directHosting = on;
      hostSwitch.set(on);
      directSay(on ? 'Starting the network…' : 'Stopping the network…');
      try {
        if (!on) await api.btStop().catch(() => {});
        btOfferSw.set(false);
        directOffered = null;
        btOfferRow.hidden = true;
        const r = on ? await api.wifiHostStart() : await api.wifiHostStop();
        if (on && r && r.on) {
          directOffered = {
            ssid: r.ssid || '',
            key: r.key || '',
            address: r.address || '',
            port: r.port || 47800,
          };
          directCopyText = (r.ssid || '') + ' / ' + (r.key || '');
          directSay('Network: ' + (r.ssid || '?') + ' · Password: ' + (r.key || '?') + (r.address ? ' · Address: ' + r.address : '')
            + '. On the other computer, join it here — or turn on Bluetooth below and it types nothing.');
          // Bluetooth is the way in when the other computer cannot see the
          // network yet; offer it straight away, and say so if it cannot.
          btOfferRow.hidden = !(btCaps && btCaps.advertise);
          if (btOfferRow.hidden === false) {
            await offerOverBluetooth(true);
          }
        } else {
          directHosting = false;
          hostSwitch.set(false);
          directSay(on ? ((r && r.status) || 'The network did not start.') : '', on);
        }
      } catch (e) {
        directHosting = false;
        hostSwitch.set(false);
        directSay(String((e && e.message) || e), true);
      }
    }
    // After joining, the other computer turns up at a new address; connect there,
    // so the session really runs over the direct network.
    function dialOnNewNetwork() {
      const was = (UI.state && UI.state.peer && UI.state.peer.address) || '';
      const started = Date.now();
      const look = () => {
        const st = UI.state || {};
        const peer = (st.found || []).find((p) => p.address && p.address !== was
          && st.paired && (p.name === st.paired.macName || p.id === st.paired.macId));
        if (peer) {
          api.connectAddress(peer.address + ':' + (peer.port || 47800)).catch(() => {});
          return;
        }
        if (Date.now() - started < 15000) setTimeout(look, 800);
      };
      setTimeout(look, 600);
    }
    async function joinDirect(offer) {
      const ssid = (offer && offer.ssid) || directSsid.value.trim();
      const key = (offer && offer.key) || directKey.value;
      if (!ssid) { directSay('Type the network name the other computer is hosting.', true); return; }
      directJoin.disabled = true;
      directSay('Joining ' + ssid + '…');
      try {
        const where = await api.wifiJoin(ssid, key);
        // When Bluetooth said where the host is, go straight there: that address
        // belongs to the network just joined, so discovery would have to wait.
        if (offer && offer.addr) {
          const target = offer.addr + ':' + (offer.port || 47800);
          directSay('Joined ' + (where && where.ssid ? where.ssid : ssid) + '. Moving the session to ' + target + '…');
          // A session can only be in one place; leave the old one first, or the
          // new address is ignored because the app is still connected.
          try { await api.disconnect(); } catch (e) { /* already idle */ }
          await new Promise((r) => setTimeout(r, 600));
          await api.connectAddress(target);
          directSay('Joined ' + (where && where.ssid ? where.ssid : ssid) + '. Connected to the other computer at ' + target + '.');
        } else {
          directSay('Joined ' + (where && where.ssid ? where.ssid : ssid) + '. Looking for the other computer…');
          dialOnNewNetwork();
        }
      } catch (e) {
        directSay(String((e && e.message) || e), true);
      }
      directJoin.disabled = false;
    }
    api.wifiCaps().then((c) => {
      directCaps = c || {};
      hostRow.hidden = !directCaps.host;
      joinRow.hidden = !directCaps.join;
      directCard.hidden = !(directCaps.host || directCaps.join);
      const on = directCaps.state && directCaps.state.ssid;
      if (on) directSay('This computer is on ' + on + '.');
    }).catch(() => {});
    const refreshBtCaps = () => api.btCaps().then((c) => {
      btCaps = c || {};
      btFindRow.hidden = !btCaps.read;
      // The offer switch belongs with a network that is already up; it is
      // shown by hostDirect once there is something to offer.
      if (btCaps.offering && directHosting) btOfferSw.set(true);
    }).catch(() => {});
    refreshBtCaps();
    // Permission asked for on the first look can be granted a moment later;
    // coming back to the window is when that has happened.
    window.addEventListener('focus', refreshBtCaps);

    body.append(
      callout,
      hero,
      dropCard,
      UI.sectionTitle('Recent activity', hideChip),
      activityGrid,
      UI.sectionTitle('Connection'),
      foundCard,
      thisPcCard,
      pairedCard,
      adbCard,
      directCard,
      UI.sectionTitle('What this computer shares'),
      pair.el,
    );

    // One sentence for whatever is still missing, with the button that fixes it.
    function setupPending(s) {
      const fw = s.firewall && s.firewall.ok === false && !s.firewall.checking;
      const disc = s.discovery && s.discovery.on === false;
      if (fw) return { text: 'The firewall is blocking GlideDesk, so other devices cannot find this one.', label: 'Fix firewall', act: () => api.fixFirewall() };
      if (disc) return { text: s.discovery.error ? s.discovery.error + '.' : 'GlideDesk cannot look for devices on this network.', label: 'Open Settings', act: () => UI.go('general') };
      return null;
    }

    let last = null;
    let foundKey = '';
    let pairedKey = '';
    let actKey = '';
    const render = () => last && update(last);
    const update = (s) => {
      last = s;
      bleSw.set(!!s.net && s.net.ble === true);
      blePcSw.set(!!s.net && s.net.blePc === true);
      const l = s.link || { state: 'disconnected' };
      const connected = l.state === 'connected';
      const p = UI.peer(s);
      const ble = s.net && s.net.transport === 'ble';

      // ---- the banner, the hero, the drop card ----
      const pend = setupPending(s);
      callout.hidden = !pend;
      if (pend) {
        calloutText.textContent = pend.text;
        calloutBtn.textContent = pend.label;
        calloutBtn.onclick = pend.act;
      }
      const bad = l.state === 'identity_changed';
      const peerName = (s.peer && s.peer.name) || (s.paired && s.paired.macName) || 'The other device';
      hero.titleText.textContent = bad ? 'This device looks different'
        : connected ? peerName
          : s.pairing ? 'Pairing…'
            : s.paired ? peerName
              : 'Pair a device';
      // One sentence under the title: the state, and what to do about it.
      const at = (WHERE[s.input] || 'Connected').replace('{there}', p.the).replace('{There}', p.the.charAt(0).toUpperCase() + p.the.slice(1));
      let say = bad ? 'This ' + p.kind + ' looks different now. Forget it and pair again.'
        : connected ? (s.kvmState.message || at)
          : s.pairing ? 'Check that both devices show the same code.'
            : s.peer ? 'Open GlideDesk on ' + s.peer.name + '.'
              : 'Pick a computer below, or connect by address.';
      const stopped = l.state === 'stopped';
      const busyBy = !connected && !stopped && l.busy;
      if (s.paired && !connected && (stopped || busyBy)) {
        say = stopped ? (l.message || 'Disconnected').replace(/\{Name\}/g, s.paired.macName) : busyBy;
      }
      discBtn.hidden = !connected;
      // One Connect for the paired computer, and it is here: the same action also
      // sat beside its name in both lists below, so a single reconnect looked like
      // two steps the person had to take.
      againBtn.hidden = connected || !s.paired;
      againBtn.textContent = busyBy ? 'Take over' : stopped ? 'Reconnect' : 'Connect';
      sessionBtns.hidden = discBtn.hidden && againBtn.hidden;
      // Moving the session to Wi-Fi (files, screens through Bluetooth: netlink.js)
      const n = s.net || {};
      const moving = { hotspot: 'Switch on {name}’s hotspot, then type its name and password here.', asking: 'Asking {name} for Wi-Fi…', hosting: 'Starting Wi-Fi Direct for {name}…', joining: 'Joining ' + (n.ssid || 'Wi-Fi') + '…', joined: 'On Wi-Fi with {name}' }[n.state];
      const nFailed = n.state === 'failed';
      if (connected && !bad && (moving || nFailed)) say = nFailed ? n.error || 'Wi-Fi didn’t come up' : moving;
      else if (connected && !bad) say = (l.rtt != null ? l.rtt + ' ms · ' : '') + UI.via(s) + ' · ' + say;
      hero.text.textContent = say;
      hero.text.hidden = false;
      hero.text.classList.toggle('bad', bad || nFailed);
      netCancel.hidden = !(connected && ['asking', 'hosting', 'joining', 'hotspot'].includes(n.state));
      hsForm.hidden = !(connected && n.state === 'hotspot');
      if (!hsForm.hidden && !hsShown) { // filled in once, not while typing
        hsSsid.value = n.hotspotSsid || '';
        hsPass.value = '';
        hsPass.placeholder = n.hotspotSaved ? 'Password (saved)' : 'Password';
        setTimeout(() => (n.hotspotSsid ? hsPass : hsSsid).focus(), 0);
      }
      hsShown = !hsForm.hidden;
      netLocation.hidden = !(connected && n.state === 'failed' && n.location);
      wifiOn = (n.why || []).includes('user') || !!n.linked; // made for the screen or files too
      wifiBtn.textContent = wifiOn ? 'Back to Bluetooth' : 'Connect with Wi-Fi Direct';
      wifiBtn.hidden = !connected || !netCancel.hidden || !(wifiOn || ble);
      hotspotBtn.hidden = !connected || !netCancel.hidden || wifiOn || !ble || !UI.isPhone(s);

      // The dashed card is the way to send something, so it stays useful without a session.
      const canSend = !!(connected || (s.phone && s.phone.connected));
      sendBtn.disabled = !canSend;
      sendBtn.title = canSend ? '' : 'Connect a device first';
      // With nothing paired the card has nowhere to send to; the hero above says how to pair.
      dropCard.hidden = !UI.hasPair(s);

      // ---- Recent activity ----
      const ak = JSON.stringify([
        s.notifs && [s.notifs.send, s.notifs.receive],
        s.clipboard && [s.clipboard.enabled, (s.clipboard.history || []).slice(0, 2).map((h) => [h.at, h.dir, (h.text || '').slice(0, 40)])],
        s.hub && [s.hub.messages, s.hub.unread],
        s.stream && s.stream.state, s.pcScreen && s.pcScreen.mode,
        s.peer && s.peer.name, hidePreviews,
      ]);
      if (ak !== actKey) {
        actKey = ak;
        const nf = s.notifs || {};
        const nfOn = !!(nf.send || nf.receive);
        actNotifs.sub.textContent = !nfOn ? 'Off' : nf.send && nf.receive ? 'Both ways' : nf.send ? 'To {name}' : 'From {name}';
        actNotifs.content.replaceChildren(...(nfOn
          ? [quiet('New notifications appear on the other screen as they arrive.')]
          : [quiet('Turn it on to see the other screen’s notifications here.')]));

        const cp = s.clipboard || {};
        const hist = cp.history || [];
        const newest = cp.enabled ? hist[0] : null;
        actClip.sub.textContent = !cp.enabled ? 'Off' : hist.length ? hist.length + (hist.length === 1 ? ' item' : ' items') : 'Nothing yet';
        actClip.content.replaceChildren(...(newest
          ? [line(newest.dir === 'out' ? 'To ' + ((s.peer && s.peer.name) || 'them') : 'From ' + ((s.peer && s.peer.name) || 'them'),
            newest.image ? (newest.image.shot ? 'Screenshot' : 'Picture') : (String(newest.text || '').replace(/\s+/g, ' ').trim().slice(0, 80) || '(whitespace)'))]
          : [quiet(cp.enabled ? 'Copy on either device; it appears here.' : 'Turn it on to carry copies across.')]));

        const hub = s.hub || {};
        const unread = Number(hub.unread) || 0;
        actMsgs.sub.textContent = !hub.messages ? 'Off' : unread ? unread + (unread === 1 ? ' unread' : ' unread') : 'Up to date';
        actMsgs.content.replaceChildren(...[quiet(hub.messages
          ? (unread ? 'Open Messages to read them.' : 'No unread messages.')
          : 'Turn it on to read and send your phone’s texts here.')]);

        const receiving = s.stream && s.stream.state === 'on';
        const sharing = s.pcScreen && s.pcScreen.mode && s.pcScreen.mode !== 'off';
        actScreen.sub.textContent = receiving ? 'Receiving' : sharing ? 'Sharing' : 'Off';
        actScreen.content.replaceChildren(...[quiet(receiving
          ? 'The other computer’s screen is in a window here.'
          : sharing ? 'This screen is in a window on the other computer.'
            : 'Neither screen is being shared.')]);
      }

      for (const r of m2p.concat(p2m)) r.update(s);

      // the phone's wireless debugging: only while it needs something
      const ph = s.phone || {};
      const br = (ph.connected && ph.bridge) || { state: 'off' };
      const pairable = br.state === 'needsPair' || !!br.canPair;
      adbCard.hidden = !ph.connected || !(pairable || ['waitingWifi', 'missing', 'error'].includes(br.state));
      if (!adbCard.hidden) {
        const [cls, label] = ADB[br.state] || ADB.error;
        adbPill.className = `pill ${cls}`;
        adbPill.textContent = label;
        adbRow.setHint(br.message || '');
        adbPairRow.hidden = !pairable;
        if (UI.adbBle(s, adbCard, adbRow, adbPill)) adbPairRow.hidden = true;
      }

      // this PC
      const myAddrs = s.addresses || [];
      addrVal.textContent = myAddrs.length ? myAddrs[0] : 'No network'; // The one the other computer can reach
      copyBtn.hidden = !myAddrs.length;
      const busy = !!s.pairing && s.pairing.phase !== 'failed';
      ipBtn.disabled = busy || !!asking;
      const failed = s.pairing && s.pairing.phase === 'failed';
      ipRow.setHint(asking ? 'Looking for GlideDesk at ' + asking + '…' : failed ? s.pairing.error : '');
      ipRow.hint.classList.toggle('bad', !asking && !!failed);

      // found nearby
      const d = s.discovery || { on: true, error: '' };
      const fwBad = s.firewall && s.firewall.ok === false && !s.firewall.checking;
      const blocked = !d.on || fwBad;
      discRow.hidden = !blocked;
      discRow.setHint(!d.on ? d.error + '. Connect by address still works.' : 'The firewall blocks it. Connect by address may still work.');
      // Paired both ways: the computer we connect to (s.paired) and the ones that connect to us (s.guests).
      const known = new Set([...(s.paired ? [s.paired.macId] : []), ...s.guests.map((g) => g.id)]);
      const live = s.peer && connected ? s.peer.id : '';

      // Deduplicate found devices by IP address, and by lower-case ID / name+os
      const seenAddrs = new Set();
      const seenKeys = new Set();
      const uniqueFound = [];
      for (const dev of (s.found || [])) {
        const addr = (dev.address || '').trim();
        const key = (dev.id || dev.name || '').toLowerCase().trim();
        if (addr && seenAddrs.has(addr)) continue;
        if (key && seenKeys.has(key)) continue;
        if (addr) seenAddrs.add(addr);
        if (key) seenKeys.add(key);
        uniqueFound.push(dev);
      }

      const fk = JSON.stringify([uniqueFound, [...known], live, busy, blocked]);
      if (fk !== foundKey) {
        foundKey = fk;
        let focus = null;
        const rows = uniqueFound.map((dev) => {
          const isKnown = known.has(dev.id) || (s.paired && (s.paired.macId === dev.id || (dev.address && s.paired.address === dev.address) || (dev.name && s.paired.macName === dev.name)));
          const online = connected && (
            dev.id === live ||
            (s.peer && (
              (dev.address && s.peer.address === dev.address) ||
              (dev.name && s.peer.name === dev.name) ||
              (dev.id && s.peer.id === dev.id)
            ))
          );
          // Either Mac or Windows can host or be guest. Unpaired devices show "Pair".
          const btn = online || isKnown ? null : UI.button('Pair', () => api.pair(dev.id), 'small' + (dev.invited ? ' primary' : ''));
          if (btn) btn.disabled = busy || connected;
          if (btn && dev.invited && !busy) focus = btn;
          const r = UI.row(dev.name, dev.address + (dev.invited ? ' · wants to connect' : ''), [
            online ? el('span', { class: 'pill good', text: 'Connected' }) : isKnown ? el('span', { class: 'pill muted', text: 'Paired' }) : null, btn]);
          r.querySelector('.text').prepend(UI.osIcon(dev.os));
          r.classList.add('with-ico');
          return r;
        });
        if (!rows.length && !blocked) rows.push(UI.row('Looking for computers…', 'Open GlideDesk on the other computer.'));
        foundList.replaceChildren(...rows);
        if (focus) focus.focus();
      }

      // paired
      const wk = s.wake || { peers: {} };
      const near = new Set(s.found.map((dev) => dev.id));
      const pk = JSON.stringify([s.paired, s.guests, live, [...near], l.state, Object.keys(wk.peers), wk.waking]);
      if (pk === pairedKey) return;
      pairedKey = pk;
      const all = [
        ...(s.paired ? [{ id: s.paired.macId, name: s.paired.macName, os: s.paired.os, hint: s.paired.address, forget: () => api.forget(), connect: () => api.connectAgain() }] : []),
        ...s.guests.map((g) => ({ id: g.id, name: g.name, os: g.os, hint: g.lastSeen ? 'Last seen ' + UI.ago(g.lastSeen) : '', forget: () => api.forgetGuest(g.id),
          connect: near.has(g.id) ? () => api.connectGuest(g.id) : null })),
      ];
      pairedList.replaceChildren(...(all.length ? all.map((x) => {
        const online = x.id === live;
        const waking = !online && wk.waking === x.id;
        // An offline computer that told us how to wake it gets Wake.
        const wakeBtn = !online && wk.peers[x.id] ? UI.button(waking ? 'Waking…' : 'Wake', () => api.wakePeer(x.id), 'small') : null;
        if (wakeBtn) wakeBtn.disabled = waking;
        const r = UI.row(x.name, online ? 'Connected' : waking ? 'Waking ' + x.name + '…' : x.hint, [
          online ? el('span', { class: 'pill good', text: 'Online' }) : null,
          wakeBtn,
          // Switch to it: whatever the session is now, it ends (paired, and nearby to be reached).
          !online && x.connect && !(s.paired && x.id === s.paired.macId) ? UI.button(live ? 'Switch' : 'Connect', x.connect, 'small') : null,
          UI.button('Forget', x.forget, 'small'),
        ]);
        r.querySelector('.text').prepend(UI.osIcon(x.os));
        r.classList.add('with-ico');
        return r;
      }) : [UI.row('Nothing paired yet', 'Pair with a computer in Found nearby.')]));
    };
    return update;
  },
});
