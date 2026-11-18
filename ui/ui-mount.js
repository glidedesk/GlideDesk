// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Mount tab: the phone's storage as a drive in Finder/Explorer, served over the paired connection.
// Off, GlideDesk doesn't look for the phone or touch its files at all; on, only Mount does, and only
// while it's mounted.
//
// The drive is a WebDAV endpoint on loopback in front of the paired session (the feature's
// `plan.md` § Mount lifecycle), so the only two things that can stop it are a phone that is not
// connected and All-files access being off on the phone — and both are said here, in the phone's
// own words.
'use strict';

const FM = navigator.platform.startsWith('Mac') ? 'Finder' : navigator.platform.startsWith('Win') ? 'Explorer' : 'the file manager';
const FM_HOME = FM === 'Finder' ? 'Finder' : FM === 'Explorer' ? 'This PC' : 'the file manager';

UI.tab({
  id: 'mount',
  hidden: (s) => !UI.isPhone(s), // only while a phone is connected
  wifiOnly: true, // over Bluetooth it can't work and doesn't move the session onto Wi-Fi: says so, with Connect with Wi-Fi Direct
  order: 55,
  title: 'Mount',
  icon: 'drive',
  color: 'linear-gradient(#ffd60a, #ff9f0a)',
  desc: `The phone’s storage as a drive in ${FM}, over the paired connection: nothing to plug in, nothing to switch on in the phone’s settings, nothing to install.`,
  master: { get: (s) => !!(s.mount && s.mount.on), set: (v) => UI.api.setMount({ on: v }) },
  badge: (s) => (s.mount && s.mount.mounted ? 'on' : ''),
  build(body) {
    const { api } = UI;
    const mountBtn = UI.button('Mount', () => api.phoneMount(), 'small primary');
    const openBtn = UI.button('Open', () => api.phoneReveal(), 'small');
    const copyBtn = UI.button('Copy address', () => copyAddress(), 'small');
    const unmountBtn = UI.button('Unmount', () => api.phoneUnmount(), 'small');
    const driveRow = UI.row(`Show the phone in ${FM}`, '', [mountBtn, openBtn, unmountBtn]);
    const whereRow = UI.row('Mounted at', '');
    const addressRow = UI.row('Address', 'The drive’s own address, for another file manager or another computer on this desk.', [copyBtn]);
    const offRow = UI.row('Off', 'Switch it on to mount the phone');
    body.append(UI.card(FM, [offRow, driveRow, whereRow, addressRow]));
    // Both refusals are sentences from the phone or the system, shown as they arrive: a button that
    // does nothing silently is the failure this tab exists to not have.
    const permissionNote = UI.note('warn', '');
    permissionNote.hidden = true;
    body.append(permissionNote);

    let latest = {};
    function copyAddress() {
      const url = (latest.mount && latest.mount.address) || '';
      if (!url) return;
      const done = () => { copyBtn.textContent = 'Copied'; setTimeout(() => { copyBtn.textContent = 'Copy address'; }, 1500); };
      if (navigator.clipboard && navigator.clipboard.writeText) navigator.clipboard.writeText(url).then(done, () => {});
    }

    return (s) => {
      latest = s;
      const d = s.mount || {};
      const mounted = !!d.mounted;
      offRow.hidden = !!d.on;
      driveRow.hidden = !d.on;
      mountBtn.hidden = mounted;
      mountBtn.textContent = d.busy === 'mounting' ? 'Mounting…' : 'Mount';
      mountBtn.disabled = !!d.busy;
      openBtn.hidden = unmountBtn.hidden = !mounted;
      openBtn.disabled = unmountBtn.disabled = !!d.busy;
      whereRow.hidden = !mounted;
      whereRow.setHint(mounted ? `${d.drive || d.mounted} — in ${FM_HOME}` : '');
      addressRow.hidden = !d.address;
      addressRow.setHint(d.address || '');
      permissionNote.set(d.permission || '');
      driveRow.setHint(d.message || (mounted
        ? `Open it from ${FM_HOME}, or drag files onto it: they land on the phone. All files access must be on for GlideDesk on the phone.`
        : 'Mount it, then it shows up in your file manager like any other drive. Nothing is copied: the files stay on the phone.'));
    };
  },
});
