// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// The webview's only door to the backend.
//
// `window.glidedesk` is the one object a page may call: every method is one Tauri command, and its
// name is the command's camelCase form. It used to be called `window.macshare` — the old product's
// name, still visible in `macshare-sas-v1` and the camera extension's bundle id, both of which stay
// on purpose because other devices and an installed system extension depend on them.
//
// Nothing happens outside Tauri: a page opened in a plain browser gets no `window.glidedesk` rather
// than a half-working one.
(function () {
  'use strict';

  const isTauri = typeof window !== 'undefined' && (!!window.__TAURI__ || !!window.__TAURI_INTERNALS__);
  if (!isTauri) return;

  const tauri = window.__TAURI__ || {};
  const core = tauri.core || (window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke ? window.__TAURI_INTERNALS__ : null);
  const event = tauri.event || null;

  if (!core || typeof core.invoke !== 'function') return;

  const invoke = (cmd, args = {}) => core.invoke(cmd, args);

  // WebCodecs H.264 NAL Consumer for Phone Video Frames
  let phoneVideoDecoder = null;
  let phoneCanvas = null;
  let phoneCtx = null;

  function initPhoneVideoDecoder() {
    if (typeof VideoDecoder === 'undefined') return null;
    try {
      const decoder = new VideoDecoder({
        output: (frame) => {
          if (!phoneCanvas && typeof document !== 'undefined') {
            phoneCanvas = document.getElementById('phone-screen') || document.querySelector('canvas.phone-display');
            if (phoneCanvas) {
              phoneCtx = phoneCanvas.getContext('2d');
            }
          }
          if (phoneCtx && phoneCanvas) {
            phoneCanvas.width = frame.displayWidth;
            phoneCanvas.height = frame.displayHeight;
            phoneCtx.drawImage(frame, 0, 0);
          }
          if (typeof window !== 'undefined' && typeof window.__onPhoneFrame === 'function') {
            window.__onPhoneFrame(frame);
          }
          frame.close();
        },
        error: (e) => {
          console.warn('[GlideDesk] WebCodecs VideoDecoder error:', e);
        }
      });

      decoder.configure({
        codec: 'avc1.42e01f', // H.264 baseline profile
        optimizeForLatency: true,
      });
      return decoder;
    } catch (err) {
      console.warn('[GlideDesk] Failed to configure WebCodecs VideoDecoder:', err);
      return null;
    }
  }

  const api = {
    getState: () => invoke('get_state'),
    onState: (fn) => {
      if (event && event.listen) {
        event.listen('state-change', (e) => fn(e.payload));
      }
    },
    onGo: (fn) => {
      if (event && event.listen) {
        event.listen('go', (e) => fn(e.payload));
      }
    },
    onWindowHandoffOffer: (fn) => {
      if (event && event.listen) {
        event.listen('window-handoff-received', (e) => fn(e.payload));
      }
    },
    onWindowHandoffReturn: (fn) => {
      if (event && event.listen) {
        event.listen('window-handoff-returned', (e) => fn(e.payload));
      }
    },
    onProjectionSetup: (fn) => {
      if (event && event.listen) {
        event.listen('projection-setup', (e) => fn(e.payload));
      }
    },
    onAudioReceived: (fn) => {
      if (event && event.listen) {
        event.listen('media-audio-received', (e) => fn(e.payload));
      }
    },
    onScreenReceived: (fn) => {
      if (event && event.listen) {
        event.listen('media-screen-received', (e) => {
          const payload = e.payload;
          if (payload && payload.source === 'phone' && payload.data && typeof atob === 'function') {
            try {
              if (!phoneVideoDecoder || phoneVideoDecoder.state === 'closed') {
                phoneVideoDecoder = initPhoneVideoDecoder();
              }
              if (phoneVideoDecoder && phoneVideoDecoder.state === 'configured' && typeof EncodedVideoChunk !== 'undefined') {
                const rawBin = atob(payload.data);
                const bytes = new Uint8Array(rawBin.length);
                for (let i = 0; i < rawBin.length; i++) {
                  bytes[i] = rawBin.charCodeAt(i);
                }
                const isKey = (bytes[4] & 0x1f) === 7 || (bytes[4] & 0x1f) === 5;
                const chunk = new EncodedVideoChunk({
                  type: isKey ? 'key' : 'delta',
                  timestamp: payload.pts || (performance.now() * 1000),
                  data: bytes,
                });
                phoneVideoDecoder.decode(chunk);
              }
            } catch (decErr) {
              // Frame decoding error caught
            }
          }
          fn(payload);
        });
      }
    },
    getPhoneFrameConsumer: () => ({
      getDecoder: () => phoneVideoDecoder,
      setRenderer: (fn) => { window.__onPhoneFrame = fn; },
    }),
    onPortConflict: (fn) => {
      if (event && event.listen) {
        event.listen('port-conflict', (e) => fn(e.payload));
      }
    },
    onHub: (fn) => {
      if (event && event.listen) {
        event.listen('hub-message', (e) => fn(e.payload));
      }
    },
    onCamPreview: (fn) => {
      if (event && event.listen) {
        event.listen('cam-preview', (e) => {
          const data = e.payload instanceof Uint8Array ? e.payload : new Uint8Array(e.payload);
          fn(data);
        });
      }
    },
    on: (evt, fn) => {
      if (event && event.listen) {
        event.listen(evt, (e) => fn(e.payload));
      }
    },
    send: (msg) => invoke('cam_send', { msg: msg || {} }),

    setKvm: (partial) => invoke('set_kvm', { partial }),
    setLayout: (side) => invoke('set_layout', { side }),
    setKeys: (partial) => invoke('set_keys', { partial }),
    setNet: (partial) => invoke('set_net', { partial }),
    setApp: (partial) => invoke('set_app', { partial }),
    setUpdates: (partial) => invoke('set_updates', { partial }),
    skipUpdate: (version) => invoke('skip_update', { version }),
    unskipUpdate: () => invoke('unskip_update'),
    checkUpdates: () => invoke('check_updates'),
    openUpdate: () => invoke('open_update'),
    installUpdate: () => invoke('install_update'),
    openLink: (key) => invoke('open_link', { key }),
    setMonitor: (partial) => invoke('set_monitor', { partial }),
    setClipboard: (partial) => invoke('set_clipboard', { partial }),
    copyHistory: (index) => invoke('copy_history', { index }),
    clearHistory: () => invoke('clear_history'),
    setTab: (tab) => invoke('set_tab', { tab }),
    setAudio: (partial) => invoke('set_app', { partial: { audio: partial || {} } }).catch(() => {}),
    setFiles: (partial) => invoke('set_app', { partial: { files: partial || {} } }).catch(() => {}),
    setNotifs: (partial) => invoke('set_app', { partial: { notifs: partial || {} } }).catch(() => {}),
    setTerminal: (partial) => invoke('set_app', { partial: { terminal: partial || {} } }).catch(() => {}),
    setPcApps: (allow) => invoke('set_app', { partial: { allow: !!(allow && typeof allow === 'object' ? allow.allow : allow) } }).catch(() => {}),
    setSharing: (on, by) => invoke('set_sharing', { on: !!on, by: by ? String(by) : null }),
    setSharingOpts: (opts) => invoke('set_sharing_opts', { opts: opts || {} }),
    setStreamInput: (on) => invoke('set_stream_input', { on: !!on }),
    selectDisplay: (displayId) => invoke('select_display', { displayId: displayId != null ? String(displayId) : null }),
    setDisplayMode: (mode) => invoke('set_display_mode', { mode: String(mode || '') }),
    setVirtual: (partial) => invoke('set_virtual', { partial: partial || {} }),
    setStreamMaxHeight: (h) => invoke('set_stream_max_height', { h: Number(h || 0) }),
    setBitrate: (mbps) => invoke('set_bitrate', { mbps: Number(mbps || 20) }),
    setScreenSound: (on) => invoke('set_screen_sound', { on: !!on }),
    openSharingSettings: () => invoke('open_sharing_settings'),
    setPcScreenMode: (mode) => invoke('set_display_mode', { mode: String(mode || '') }),
    setShareOn: (on) => invoke('set_app', { partial: { files: { shareOn: !!on } } }).catch(() => {}),
    setOverview: (overview) => invoke('set_overview', { overview: overview || {} }),
    deviceDo: (c) => invoke('device_do', { c: c || {} }),
    showHud: (kind, text, sub) => invoke('show_hud', { kind: String(kind || ''), text: String(text || ''), sub: sub ? String(sub) : null }),
    hideHud: () => invoke('hide_hud'),
    allowPermission: (kind) => invoke('allow_permission', { kind: String(kind || '') }),
    allowFullDisk: () => invoke('allow_full_disk'),
    openSettings: (kind) => invoke('open_settings', { kind: kind ? String(kind) : null }),
    relaunch: () => invoke('relaunch'),
    cancelTransferTask: (batchId) => invoke('cancel_transfer_task', { batchId: String(batchId || '') }),
    getTransferStatus: (batchId) => invoke('get_transfer_status', { batchId: String(batchId || '') }),
    getTransferRoute: (target) => invoke('get_transfer_route', { target: target ? String(target) : null }),
    setChats: (on) => invoke('set_chats', { on: !!on }),
    notifReply: (r) => {
      if (r && typeof r === 'object') {
        return invoke('notif_reply', {
          chat: r.chat ? String(r.chat) : null,
          id: r.id ? String(r.id) : null,
          text: String(r.text || ''),
        });
      }
      return invoke('notif_reply', { chat: null, id: null, text: '' });
    },
    setRezume: (m) => invoke('set_rezume', { partial: m || {} }),
    rezumeDo: (m) => {
      const action = typeof m === 'object' && m ? (m.a || m.action || '') : String(m || '');
      const id = typeof m === 'object' && m ? (m.id || null) : null;
      return invoke('rezume_do', { action, id });
    },
    getNowPlaying: () => invoke('get_now_playing'),
    controlMedia: (action, position = null) => {
      const act = typeof action === 'object' && action ? (action.a || action.action || '') : String(action || '');
      const pos = typeof action === 'object' && action ? (action.pos != null ? Number(action.pos) : null) : (position != null ? Number(position) : null);
      return invoke('control_media', { action: act, position: pos });
    },
    fixFirewall: () => invoke('fix_firewall'),
    netCancel: () => invoke('net_cancel'),
    netJoinHotspot: (ssid, key) => {
      const o = ssid && typeof ssid === 'object' ? ssid : { ssid, key };
      return invoke('net_join_hotspot', {
        ssid: String(o.ssid || ''),
        key: String(o.key != null ? o.key : (o.pass || '')),
      });
    },
    wifiCaps: () => invoke('wifi_caps'),
    wifiHostStart: () => invoke('wifi_host_start'),
    wifiHostStop: () => invoke('wifi_host_stop'),
    wifiJoin: (ssid, key) => invoke('wifi_join', { ssid: String(ssid || ''), key: String(key || '') }),
    wifiLeave: () => invoke('wifi_leave'),
    // Bluetooth between computers (transport/bt.rs): carries the direct
    // network's name, password and address so nobody types them.
    btCaps: () => invoke('bt_caps'),
    btOffer: (o) => {
      const v = o && typeof o === 'object' ? o : {};
      return invoke('bt_offer', {
        ssid: String(v.ssid || ''),
        key: String(v.key || ''),
        addr: String(v.addr || ''),
        port: Number(v.port) || 47800,
        name: String(v.name || 'GlideDesk'),
      });
    },
    btStop: () => invoke('bt_stop'),
    btRead: (seconds) => invoke('bt_read', { seconds: Number(seconds) || 12 }),
    btScan: (seconds) => invoke('bt_scan', { seconds: Number(seconds) || 6 }),
    netLocation: () => invoke('net_location'),
    netWifi: (arg) => invoke('net_wifi', { arg: arg || {} }),

    pair: (host) => invoke('pair', { host }),
    pairRespond: (allowed) => invoke('pair_respond', { allowed }),
    respondPair: (allowed) => invoke('pair_respond', { allowed }),
    connectGuest: (id) => invoke('pair', { host: id }),
    forgetGuest: (id) => invoke('forget', { id }),
    forgetDevice: (deviceId) => invoke('forget_device', { deviceId: deviceId }),
    disconnect: () => invoke('disconnect'),
    // Close one device's session and leave the others: the Multi-device page's per-row action.
    disconnectDevice: (deviceId) => invoke('disconnect_device', { deviceId: String(deviceId) }),
    // Put a device on a side of this screen, or clear the side with null. Resolves to the new edges;
    // rejects with the sentence to show when the side already leads to another device.
    assignEdge: (side, deviceId) => invoke('assign_edge', {
      side: String(side),
      deviceId: deviceId == null ? null : String(deviceId),
    }),
    connectAgain: () => invoke('connect_again'),
    connectAddress: (addr) => invoke('connect_address', { addr }),
    refreshFound: () => invoke('refresh_found'),
    copyText: (text) => invoke('copy_text', { text }),
    skipSetup: () => invoke('skip_setup'),
    confirmCode: () => invoke('confirm_code'),
    cancelPair: () => invoke('cancel_pair'),
    forget: (id) => invoke('forget', { id }),
    wakePeer: (id) => invoke('wake_peer', { id }),
    sendFiles: (files, target = null) => invoke('send_files', { files, target }),
    chooseSendFiles: () => invoke('choose_send_files'),
    sendWireMessage: (pkt) => invoke('send_wire_message', { pkt }),
    handoffWindow: (id, title, x, y, width, height) => invoke('handoff_window', { id, title, x, y, width, height }),
    handoffWindowAtPoint: (x, y) => invoke('handoff_window_at_point', { x, y }),
    returnWindow: (id) => invoke('return_window', { id }),
    getParkedWindows: () => invoke('get_parked_windows'),
    showProjectionWindow: (id, title, width, height) => invoke('show_projection_window', { id, title, width, height }),
    hideProjectionWindow: () => invoke('hide_projection_window'),
    projectionFrameSize: (width, height, source) => invoke('projection_frame_size', { width: width, height: height, source: source || null }),
    setProjectionFullscreen: (on) => invoke('set_projection_fullscreen', { on: !!on }),
    startAudioCapture: () => invoke('start_audio_capture'),
    stopAudioCapture: () => invoke('stop_audio_capture'),
    startScreenStreaming: (fps) => invoke('start_screen_streaming', { fps }),
    stopScreenStreaming: () => invoke('stop_screen_streaming'),
    emulateGamepadEvent: (button, pressed) => invoke('emulate_gamepad_event', { button, pressed }),
    createVirtualDisplay: (width, height) => invoke('create_virtual_display', { width, height }),

    phoneAssets: () => invoke('phone_assets'),
    connectPhone: (id) => invoke('connect_phone', { id: id || '' }),
    disconnectPhone: () => invoke('disconnect_phone'),
    phoneScreen: (show) => invoke('phone_screen', { show: !!show }),
    phoneRetry: () => invoke('phone_retry'),
    phonePair: (opts) => invoke('phone_pair', { opts: opts || {} }),
    qrPair: () => invoke('qr_pair'),
    adbQr: (on) => invoke('adb_qr', { on: !!on }),
    phoneCamera: (on, opts) => invoke('phone_camera', { on: !!on, opts: opts || {} }),
    hub: (msg) => invoke('hub_message', { msg: msg || {} }),

    camera: (arg) => invoke('camera', { arg: typeof arg === 'object' && arg !== null ? arg : { on: !!arg } }),
    cancelDrop: () => invoke('cancel_drop'),
    // Stop a phone transfer shown on Phone files (Save or Upload): its batch id.
    cancelPhoneTransfer: (batch) => invoke('cancel_phone_transfer', { batch: String(batch || '') }),
    checkFirewall: () => invoke('check_firewall'),
    chooseReceivedFolder: () => invoke('choose_received_folder'),
    chooseShareFolder: () => invoke('choose_share_folder'),
    clearNotifHistory: () => invoke('clear_notif_history'),
    installVdd: () => invoke('install_vdd'),
    launchApp: (name) => invoke('launch_app', { name: String(name || '') }),
    listApps: () => invoke('list_apps'),
    muteNotifApp: (arg) => {
      const app = typeof arg === 'object' && arg ? (arg.app || arg.appName || '') : String(arg || '');
      const muted = typeof arg === 'object' && arg && typeof arg.muted === 'boolean' ? arg.muted : null;
      return invoke('mute_notif_app', { app: app, appName: app, muted: muted });
    },
    openBluetoothSettings: () => invoke('open_bluetooth_settings'),
    openMacDrive: () => invoke('open_mac_drive'),
    // The other computer's shared folder: one level at a time, then save a file.
    listPeerFolder: (path) => invoke('list_peer_folder', { path: path ? String(path) : null }),
    downloadPeerFile: (path) => invoke('download_peer_file', { path: String(path || '') }),
    openMonitor: () => invoke('open_monitor'),
    openNotifiedApp: (arg) => {
      const id = typeof arg === 'object' && arg ? (arg.app || arg.appName || arg.id || '') : String(arg || '');
      return invoke('open_notified_app', { id: String(id) });
    },
    openReceivedFolder: () => invoke('open_received_folder'),
    openTerminal: () => invoke('open_terminal'),
    phoneAppMenu: (app) => invoke('phone_app_menu', { id: app && app.id != null ? String(app.id) : null, name: app && app.name != null ? String(app.name) : null }),
    phoneBtPick: () => invoke('phone_bt_pick'),
    phoneCloseView: (id) => invoke('phone_close_view', { id: id == null ? null : String(id) }),
    phoneInstallFull: () => invoke('phone_install_full'),
    phoneListCameras: () => invoke('phone_list_cameras'),
    phoneMedia: (action) => {
      // Pass the whole request through: the phone's own media actions are an object
      // ({a: 'seek', pos}) as well as a plain action name.
      const o = typeof action === 'object' && action ? action : { a: String(action || '') };
      return invoke('phone_media', { action: o });
    },
    phoneMount: () => invoke('phone_mount'),
    phoneReveal: () => invoke('phone_reveal_mount'),
    phoneOpenApp: (arg) => {
      const pkg = typeof arg === 'object' && arg ? (arg.id || arg.name || '') : String(arg || '');
      return invoke('phone_open_app', { pkg });
    },
    phoneInjectText: (text) => invoke('phone_inject_text', { text: String(text || '').slice(0, 1000) }),
    phoneUnmount: () => invoke('phone_unmount'),
    pinApp: (name) => invoke('pin_app', { name: String(name || '') }),
    remoteScreen: (o) => invoke('remote_screen', {
      share: !!(o && o.share),
      mode: String((o && o.mode) || ''),
    }),
    removeVdd: () => invoke('remove_vdd'),
    resetReceivedFolder: () => invoke('reset_received_folder'),
    setMacApps: (partial) => invoke('set_mac_apps', { partial: partial || {} }),
    setMount: (partial) => invoke('set_mount', { partial: partial || {} }),
    setPcScreen: (partial) => invoke('set_pc_screen', { mode: partial && typeof partial === 'object' ? partial : String(partial || '') }),
    setPhone: (partial) => invoke('set_phone', { partial: partial || {} }),
    setPhoneRemote: (on) => invoke('set_phone_remote', { on: !!on }),
    setPortals: (opts) => invoke('set_portals', {
      peer: String((opts && opts.peer) || ''),
      rules: Array.isArray(opts && opts.rules) ? opts.rules : [],
    }),
    setRemote: (partial) => invoke('set_remote', { partial: partial || {} }),
    setStartup: (on) => invoke('set_startup', { on: !!on }),
    setWake: (on, iface) => invoke('set_wake', { on: !!on, iface: iface || null }),
    setWakeOnLan: (on, iface) => invoke('set_wake', { on: !!on, iface: iface || null }),
    setupSshd: () => invoke('setup_sshd'),

    pathsOf: (files) => [...files].map((f) => f.path || f.name).filter(Boolean),

    // BS-52 — AirPlay mirroring
    airplayDiscover: () => invoke('airplay_discover'),
    airplayStartPairing: (host, port) => invoke('airplay_start_pairing', { host: String(host || ''), port: Number(port) || 7000 }),
    airplayStop: () => invoke('airplay_stop'),

    // BS-52 — WDA iPhone control
    wdaConnect: (url, udid) => invoke('wda_connect', { url: String(url || ''), udid: String(udid || '') }),
    wdaDisconnect: (sid) => invoke('wda_disconnect', { sid: String(sid || '') }),
    wdaTap: (sid, x, y) => invoke('wda_tap', { sid: String(sid || ''), x: Number(x), y: Number(y) }),
    wdaSwipe: (sid, fromX, fromY, toX, toY, dur) => invoke('wda_swipe', { sid: String(sid || ''), fromX: Number(fromX), fromY: Number(fromY), toX: Number(toX), toY: Number(toY), duration: Number(dur) || 0.4 }),
    wdaType: (sid, text) => invoke('wda_type', { sid: String(sid || ''), text: String(text || '').slice(0, 500) }),
    wdaButton: (sid, btn) => invoke('wda_button', { sid: String(sid || ''), button: String(btn || 'home') }),
  };

  window.glidedesk = api;

  window.cam = {
    on: (fn) => {
      if (event && event.listen) {
        event.listen('cam-in', (e) => fn(e.payload));
      }
    },
    send: (m) => invoke('cam_send', { msg: m }),
  };

  window.camout = {
    hello: () => invoke('vcam_hello'),
    frame: (buf) => invoke('vcam_frame', { frame: Array.from(buf instanceof Uint8Array ? buf : new Uint8Array(buf)) }),
    preview: (buf) => invoke('vcam_preview', { preview: Array.from(buf instanceof Uint8Array ? buf : new Uint8Array(buf)) }),
    on: (fn) => {
      if (event && event.listen) {
        event.listen('vcam-set', (e) => fn(e.payload));
      }
    },
  };

  console.log('[GlideDesk] Running on Tauri v2 native bridge (low-memory runtime)');
})();
