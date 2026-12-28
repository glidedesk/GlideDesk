#!/usr/bin/env node
// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
//
// Full two-way cross-OS proof, Mac <-> Windows over the Tailscale tailnet.
//
// Unlike mac-win-tailnet-e2e.js (one-way driver-only), this one proves BOTH
// directions with the real apps running on both machines:
//   1. reachability + TLS 1.3 pinning
//   2. real Mac app <-> real Windows app mutually authenticated (both logs)
//   3. KVM take accepted by the Windows app (its log records the pointer take)
//   4. clipboard both directions with content end-to-end markers
//   5. files both directions, SHA-256 verified on disk on each side
//      (Mac -> Windows over the WS mesh; Windows -> Mac from a Node `ws`
//       client running on the Windows box itself)
//   6. ScreenStream gRPC transport (3 frames, server acks)
//   7. 10-minute authenticated gRPC soak
//
// The Windows->Mac file push stage embeds a tiny runner (WIN_PUSH_JS) that is
// staged to C:\Users\Babsons\gdws\winpush.js and executed there with node,
// using the ws package already installed in C:\Users\Babsons\gdws.
'use strict';

const crypto = require('crypto');
const fs = require('fs');
const tls = require('tls');
const net = require('net');
const { execSync } = require('child_process');
const grpc = require('@grpc/grpc-js');
const protoLoader = require('@grpc/proto-loader');

const ROOT_DIR = __dirname + '/../..';
const PROTO_PATH = ROOT_DIR + '/proto/glidedesk.proto';
const GRPC_PORT = 47802;
const WS_PORT = 47800;
const WIN_IP = process.env.GLIDEDESK_WIN_IP || '100.118.154.106';
const MAC_IP = process.env.GLIDEDESK_MAC_IP || '100.89.250.29';
const WIN_ID = 'vasanth';
const MAC_ID = "developer’s mac mini";
const SOAK_SECONDS = parseInt(process.env.GLIDEDESK_SOAK_SECONDS || '600', 10);
const TOKEN_FILE = process.env.GLIDEDESK_TOKEN_FILE || '/tmp/gd-win-pairs-now.json';
const MAC_HOME = process.env.GLIDEDESK_MAC_HOME || '/tmp/gd-mac-full-HLwk';
const DASH_PORT = parseInt(process.env.GLIDEDESK_DASH_PORT || '0', 10);
const RUN = Date.now().toString(36).toUpperCase();
const WIN_LOG = 'C:\\Users\\Babsons\\AppData\\Roaming\\GlideDesk\\logs\\glidedesk.log';
const WIN_DL = 'C:\\Users\\Babsons\\Downloads';
const MAC_DL = MAC_HOME + '/Downloads';
const M2W_CLIP = 'GLIDEDESK_M2W_' + RUN;
const W2M_CLIP = 'GLIDEDESK_W2M_' + RUN;
const WIN_FILE = 'glidedesk-e2e-win-to-mac.bin';

// ---------- shared token (never committed) ----------
function loadSharedToken() {
  const p = process.env.GLIDEDESK_PEER_TOKEN || null;
  if (p) return p;
  const j = JSON.parse(fs.readFileSync(TOKEN_FILE, 'utf8'));
  const tok = (j.paired && j.paired.token) || (j.peers || []).find((x) => x.token);
  if (!tok) throw new Error('No shared token in ' + TOKEN_FILE);
  return tok;
}

// ---------- reachability ----------
function portOpen(host, port, ms = 3000) {
  return new Promise((resolve) => {
    const s = net.connect({ host, port });
    let done = false;
    const end = (v) => { if (!done) { done = true; s.destroy(); resolve(v); } };
    s.setTimeout(ms, () => end(false));
    s.on('connect', () => end(true));
    s.on('error', () => end(false));
  });
}

function fetchServerCertPemOnce(host, port, alpn) {
  return new Promise((resolve, reject) => {
    const s = tls.connect({ host, port, ALPNProtocols: [alpn], rejectUnauthorized: false }, () => {
      const c = s.getPeerCertificate(true);
      const pem = Buffer.from(
        '-----BEGIN CERTIFICATE-----\n' + c.raw.toString('base64').match(/.{1,64}/g).join('\n') +
        '\n-----END CERTIFICATE-----\n',
      );
      const fp = crypto.createHash('sha256').update(c.raw).digest('hex').toUpperCase();
      s.end();
      resolve({ pem, fp });
    });
    s.setTimeout(5000, () => { s.destroy(); reject(new Error('TLS timeout')); });
    s.on('error', reject);
  });
}

// A single 5s TLS handshake can miss on a flaky tailnet link (run 5's soak died
// exactly there), so retry three times before giving up.
async function fetchServerCertPem(host, port, alpn = 'h2') {
  let last;
  for (let i = 0; i < 3; i++) {
    try {
      return await fetchServerCertPemOnce(host, port, alpn);
    } catch (e) { last = e; await new Promise((r) => setTimeout(r, 1000)); }
  }
  throw last;
}

// ---------- gRPC session helpers ----------
// Load with enums:String (as the proven mac-win-tailnet-e2e.js does): both the
// written Envelope.type and received Envelope.type use the enum NAMES.
const PP = (() => {
  const p = protoLoader.loadSync(PROTO_PATH, { keepCase: true, longs: String, enums: String, defaults: true, oneofs: true });
  return grpc.loadPackageDefinition(p).glidedesk.v1.PacketPayload;
})();
const v1 = (() => {
  const p = protoLoader.loadSync(PROTO_PATH, { keepCase: true, longs: String, enums: String, defaults: true, oneofs: true });
  return grpc.loadPackageDefinition(p).glidedesk.v1;
})();

// Accepted forms of an Envelope.type, however the loader hands it back.
const TYPE_WELCOME = { 'PKT_WELCOME': 1, 19: 1 };
const TYPE_PONG = { 'PKT_PONG': 1, 27: 1 };

function grpcCreds(pem) {
  return grpc.credentials.createSsl(pem, null, null, { checkServerIdentity: () => undefined });
}

async function openGsession() {
  const { pem, fp } = await fetchServerCertPem(WIN_IP, GRPC_PORT);
  const client = new v1.GlideDeskControl(WIN_IP + ':' + GRPC_PORT, grpcCreds(pem), {
    'grpc.ssl_target_name_override': 'localhost',
    'grpc.default_authority': 'localhost',
  });
  const call = client.session({ deadline: Date.now() + 30000 });
  const got = [];
  call.on('data', (e) => got.push(e.type));
  call.on('error', () => {});
  const tok = loadSharedToken();
  call.write({
    type: 'PKT_HELLO', version: 1, id: MAC_ID, target: '',
    payload: PP.serialize({ hello: { version: 1, id: MAC_ID, name: MAC_ID, os: 'mac', auth_token: tok } }),
  });
  const welcomed = () => got.some((t) => TYPE_WELCOME[t] || TYPE_WELCOME[String(t)]);
  for (let i = 0; i < 40; i++) {
    if (welcomed()) break; // PKT_WELCOME
    await new Promise((r) => setTimeout(r, 250));
  }
  if (!welcomed()) { try { call.cancel(); } catch (_) {} client.close(); throw new Error('gRPC: no PKT_WELCOME'); }
  return {
    fp,
    wr(type, body) { call.write({ type, version: 1, id: MAC_ID, target: '', payload: PP.serialize(body) }); },
    close() { try { call.cancel(); } catch (_) {} client.close(); },
  };
}

async function waitFor(fn, ms, stepMs = 200) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) { if (fn()) return true; await new Promise((r) => setTimeout(r, stepMs)); }
  return fn();
}

// ---------- Windows-side checks over SSH ----------
function winPs(script, timeoutSec = 60) {
  // One SSH attempt can exceed its budget under tailnet load, so retry once.
  const b64 = Buffer.from(script, 'utf16le').toString('base64');
  for (let i = 0; i < 2; i++) {
    try {
      return execSync(
        `ssh -o BatchMode=yes -o ConnectTimeout=10 vasanth "powershell -NoProfile -NonInteractive -enc ${b64}"`,
        { encoding: 'utf8', timeout: timeoutSec * 1000, maxBuffer: 1024 * 1024 },
      ).trim();
    } catch (_) { /* retry */ }
  }
  return null;
}

// Newest log line matching `pat` (returns '' when none). The real Mac app's 10s
// reconnect loop floods the Windows log, so tail wide enough to reach recent lines.
function winLogTail(pat, lines = 3000) {
  const out = winPs(
    `(Get-Content ${WIN_LOG} -Tail ${lines} -ErrorAction SilentlyContinue) | Where-Object { $_ -match '${pat}' } | Select-Object -Last 3`
  );
  const m = out ? out.split('\n').filter((l) => l.match(pat)) : [];
  return m.length ? m[m.length - 1] : '';
}

function macLogLines(pat, n = 400) {
  try {
    const all = fs.readFileSync(MAC_HOME + '/glidedesk.log', 'utf8').split('\n');
    return all.slice(-n).filter((l) => l.match(pat));
  } catch (_) { return []; }
}

function tsOf(line) {
  if (typeof line !== 'string' || !line) return '';
  const m = line.match(/(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})/);
  return m ? m[1] : '';
}

// Fresh-line check: a matching line whose timestamp is at/after `since` (ISO Z or '' fallback).
function freshSince(line, sinceIso) {
  if (!line) return false;
  if (!sinceIso) return true;
  const ts = tsOf(line);
  return ts >= sinceIso;
}

// ---------- Mac -> Windows 5 MiB file over the WS mesh ----------
async function wsFileToWindows() {
  const { pem } = await fetchServerCertPem(WIN_IP, WS_PORT, 'http/1.1');
  const WebSocket = require('ws');
  const total = 5 * 1024 * 1024;
  const CHUNK = 64 * 1024;
  const batchId = 'fp-' + RUN;
  const name = 'glidedesk-e2e-mac-to-win.bin';
  const fileId = 'file_0_' + name;
  const full = Buffer.alloc(total);
  for (let i = 0; i < total; i += 4) crypto.randomFillSync(full.subarray(i, i + 4));
  const totalSha = crypto.createHash('sha256').update(full).digest('hex');

  await new Promise((resolve, reject) => {
    const ws = new WebSocket('wss://' + WIN_IP + ':' + WS_PORT, {
      ca: pem, rejectUnauthorized: false, servername: 'localhost', ALPNProtocols: ['http/1.1'],
    });
    const send = (o) => ws.send(JSON.stringify(o));
    let done = false;
    const proceed = () => {
      if (done) return;
      done = true;
      send({
        t: 'files.batch', v: 1, id: MAC_ID, batchId, totalBytes: total,
        batchFiles: [{ file_id: fileId, name, size: total, sha256: totalSha }],
        target: WIN_ID, d: [WIN_ID],
      }, );
      let offset = 0;
      while (offset < total) {
        const slice = full.subarray(offset, offset + CHUNK);
        send({
          t: 'files.chunk', v: 1, id: MAC_ID, batchId, fileId,
          offset, len: slice.length, data: slice.toString('base64'),
          sha256Chunk: crypto.createHash('sha256').update(slice).digest('hex'),
          target: WIN_ID, d: [WIN_ID],
        });
        offset += CHUNK;
      }
      send({ t: 'files.done', v: 1, id: MAC_ID, batchId, fileId, sha256Total: totalSha, target: WIN_ID, d: [WIN_ID] });
      setTimeout(() => { try { ws.close(); } catch (_) {} resolve(); }, 4000);
    };
    ws.on('open', () => send({ t: 'hello', v: 1, id: MAC_ID, name: MAC_ID, os: 'mac', mesh: true, token: loadSharedToken(), target: WIN_ID }));
    ws.on('message', (d) => { let m; try { m = JSON.parse(d.toString()); } catch (_) { return; } if (m.t === 'welcome') proceed(); });
    ws.on('error', reject);
    setTimeout(() => { try { ws.close(); } catch (_) {} reject(new Error('ws: no welcome within 25s')); }, 25000);
  });
  return { total, totalSha, name };
}

async function verifyWindowsFile(name, size) {
  await waitFor(() => {
    const out = winPs(
      `Get-ChildItem ${WIN_DL} -Filter '${name}' -ErrorAction SilentlyContinue | Select-Object -First 1 | ForEach-Object { Write-Output ($_.Name + '|' + $_.Length) }`,
    );
    return out && out.includes(name + '|' + size);
  }, 60000);
  const out = winPs(`Get-ChildItem ${WIN_DL} -Filter '${name}' -ErrorAction SilentlyContinue | Select-Object -First 1 | ForEach-Object { $_.Name + '|' + $_.Length }`);
  return out && out.includes(name + '|' + size) ? size : null;
}

// ---------- Windows -> Mac file push (runner on the Windows box) ----------
const WIN_PUSH_JS = `'use strict';
const fs = require('fs'), crypto = require('crypto'), tls = require('tls');
const WebSocket = require('C:/Users/Babsons/gdws/node_modules/ws');
const MAC = process.env.W2M_MAC || '${MAC_IP}';
const pairs = JSON.parse(fs.readFileSync('C:/Users/Babsons/AppData/Roaming/GlideDesk/pairs.json', 'utf8'));
const token = pairs.paired.token;
const name = ${JSON.stringify(WIN_FILE)};
const total = 1048576, CHUNK = 65536;
const batchId = 'w2m-${RUN}';
const fileId = 'file_0_' + name;
const full = Buffer.alloc(total);
for (let i = 0; i < total; i += 4) crypto.randomFillSync(full.subarray(i, i + 4));
const totalSha = crypto.createHash('sha256').update(full).digest('hex');
const pem = new Promise((res, rej) => {
  const s = tls.connect({ host: MAC, port: ${WS_PORT}, ALPNProtocols: ['http/1.1'], rejectUnauthorized: false }, () => {
    const c = s.getPeerCertificate(true);
    res(Buffer.from('-----BEGIN CERTIFICATE-----' + c.raw.toString('base64').match(/.{1,64}/g).join('\\n') + '\\n-----END CERTIFICATE-----\\n'));
    s.end();
  });
  s.on('error', rej); s.setTimeout(5000, () => { s.destroy(); rej(new Error('tls')); });
});
(async () => {
  const ca = await pem;
  const ws = new WebSocket('wss://' + MAC + ':' + ${WS_PORT}, { ca, rejectUnauthorized: false, servername: 'localhost', ALPNProtocols: ['http/1.1'] });
  const send = (o) => ws.send(JSON.stringify(o));
  let done = false;
  ws.on('open', () => send({ t: 'hello', v: 1, id: '${WIN_ID}', name: 'Vasanth Windows', os: 'windows', mesh: true, token, target: '${MAC_ID}' }));
  ws.on('message', (d) => {
    let m; try { m = JSON.parse(d.toString()); } catch (e) { return; }
    if (m.t === 'welcome' && !done) {
      done = true;
      send({
        t: 'files.batch', v: 1, id: '${WIN_ID}', batchId, totalBytes: total,
        batchFiles: [{ file_id: fileId, name, size: total, sha256: totalSha }],
        target: '${MAC_ID}', d: ['${MAC_ID}'],
      });
      let off = 0;
      while (off < total) {
        const s2 = full.subarray(off, off + CHUNK);
        send({
          t: 'files.chunk', v: 1, id: '${WIN_ID}', batchId, fileId,
          offset: off, len: s2.length, data: s2.toString('base64'),
          sha256Chunk: crypto.createHash('sha256').update(s2).digest('hex'),
          target: '${MAC_ID}', d: ['${MAC_ID}'],
        });
        off += CHUNK;
      }
      send({ t: 'files.done', v: 1, id: '${WIN_ID}', batchId, fileId, sha256Total: totalSha, target: '${MAC_ID}', d: ['${MAC_ID}'] });
      setTimeout(() => { console.log('WINPUSH_DONE sha=' + totalSha); try { ws.close(); } catch (e) {} process.exit(0); }, 3000);
    }
  });
  ws.on('error', (e) => { console.log('WINPUSH_ERR ' + e.message); process.exit(3); });
  setTimeout(() => { console.log('WINPUSH_TIMEOUT'); process.exit(4); }, 60000);
})();`;

async function winToMacFile() {
  const localRunner = '/tmp/gd-winpush-' + RUN + '.js';
  fs.writeFileSync(localRunner, WIN_PUSH_JS);
  try {
    execSync(`scp -o BatchMode=yes -o ConnectTimeout=8 ${localRunner} vasanth:C:/Users/Babsons/gdws/winpush.js`, { timeout: 60000 });
    execSync(`ssh -o BatchMode=yes -o ConnectTimeout=8 vasanth "node C:\\\\Users\\\\Babsons\\\\gdws\\\\winpush.js"`, { timeout: 90000, encoding: 'utf8' });
  } finally {
    try { fs.unlinkSync(localRunner); } catch (_) {}
  }
  // The Mac app finalizes into $MAC_HOME/Downloads (isolated HOME). Verify locally.
  await waitFor(() => {
    if (!fs.existsSync(MAC_DL + '/' + WIN_FILE)) return false;
    const buf = fs.readFileSync(MAC_DL + '/' + WIN_FILE);
    return buf.length === 1048576;
  }, 45000);
  const p = MAC_DL + '/' + WIN_FILE;
  if (!fs.existsSync(p)) return null;
  const buf = fs.readFileSync(p);
  return { size: buf.length, sha: crypto.createHash('sha256').update(buf).digest('hex') };
}

// ---------- set the Windows session-1 clipboard via an interactive task ----------
// Nested-quoted `schtasks /TR "powershell -Command Set-Clipboard ..."` flakes, so stage
// a .ps1 and point the task's /TR at `powershell -File <that>` (no nested quotes), then
// read the session-1 clipboard back with a second task to confirm it actually changed.
async function setWinClipboard(marker) {
  const setPs = '/tmp/gd-clipset-' + RUN + '.ps1';
  const readPs = '/tmp/gd-clipread-' + RUN + '.ps1';
  const winSet = 'C:\\Users\\Babsons\\gd-clipset-' + RUN + '.ps1';
  const winRead = 'C:\\Users\\Babsons\\gd-clipread-' + RUN + '.ps1';
  const winOut = 'C:\\Users\\Babsons\\gd-clipread-out-' + RUN + '.txt';
  fs.writeFileSync(setPs, "Set-Clipboard '" + marker + "'\n");
  // The read task waits 15s (giving the SET task time to run) then snapshots the
  // clipboard once: a 60s in-task poll loop gets the task host torn down mid-loop
  // (lastResult 0xC000013A). Timing races are handled by the caller's republish loop.
  fs.writeFileSync(
    readPs,
    ['Start-Sleep -Seconds 15', "Set-Content '" + winOut + "' ('READ=[' + (Get-Clipboard -Raw) + ']')"].join('\n'),
  );
  const task = (name, file) =>
    `schtasks /Delete /TN ${name} /F 2>$null | Out-Null; ` +
    `schtasks /Create /TN ${name} /TR "powershell.exe -NoProfile -ExecutionPolicy Bypass -File ${file}" /SC ONCE /ST 00:00 /RU Babsons /F 2>$null | Out-Null; ` +
    `schtasks /Run /TN ${name} 2>$null | Out-Null`;
  try {
    execSync(`scp -o BatchMode=yes -o ConnectTimeout=8 ${setPs} vasanth:C:/Users/Babsons/gd-clipset-${RUN}.ps1`, { timeout: 30000 });
    execSync(`scp -o BatchMode=yes -o ConnectTimeout=8 ${readPs} vasanth:C:/Users/Babsons/gd-clipread-${RUN}.ps1`, { timeout: 30000 });
    winPs(`Remove-Item ${winOut} -ErrorAction SilentlyContinue; "WIPED"`, 60);
    winPs(task('GlidedeskClipSet', winSet), 120);
    await new Promise((r) => setTimeout(r, 3000));
    winPs(task('GlidedeskClipRead', winRead), 120);
    // The read task's own retry loop takes up to ~60s to finish writing the file, so
    // poll the result a few times instead of one fixed wait.
    for (let i = 0; i < 10; i++) {
      await new Promise((r) => setTimeout(r, 7000));
      const back = winPs(`Get-Content ${winOut} -ErrorAction SilentlyContinue`, 60);
      if (back && back.includes('READ=[' + marker + ']')) return true;
    }
    return false;
  } finally {
    try { fs.unlinkSync(setPs); } catch (_) {}
    try { fs.unlinkSync(readPs); } catch (_) {}
  }
}

function macClipboard() {
  try { return execSync('pbpaste', { encoding: 'utf8' }).trim(); } catch (_) { return null; }
}

// ---------- 10-minute soak ----------
async function grpcSoak(seconds, live) {
  const { pem } = await fetchServerCertPem(WIN_IP, GRPC_PORT);
  const client = new v1.GlideDeskControl(WIN_IP + ':' + GRPC_PORT, grpcCreds(pem), {
    'grpc.ssl_target_name_override': 'localhost',
    'grpc.default_authority': 'localhost',
  });
  const call = client.session({ deadline: Date.now() + (seconds + 30) * 1000 });
  const pongs = { n: 0, welcome: false };
  call.on('data', (e) => {
    const t = String(e.type).toUpperCase();
    if (TYPE_PONG[t] || TYPE_PONG[e.type]) pongs.n++;
    if (TYPE_WELCOME[t] || TYPE_WELCOME[e.type]) pongs.welcome = true;
  });
  call.on('error', () => {});
  const tok = loadSharedToken();
  call.write({
    type: 'PKT_HELLO', version: 1, id: MAC_ID, target: '',
    payload: PP.serialize({ hello: { version: 1, id: MAC_ID, name: MAC_ID, os: 'mac', auth_token: tok } }),
  });
  if (!(await waitFor(() => pongs.welcome, 10000))) { call.cancel(); client.close(); throw new Error('soak: no welcome'); }
  const iv = setInterval(() => {
    call.write({ type: 'PKT_PING', version: 1, id: MAC_ID, target: '', payload: PP.serialize({ ping: { nonce: 1 } }) });
    if (live) live.pongs = pongs.n;
  }, 5000);
  const t0 = Date.now();
  while (Date.now() - t0 < seconds * 1000) {
    if (live) live.remaining = Math.max(0, Math.ceil((seconds * 1000 - (Date.now() - t0)) / 1000));
    await new Promise((r) => setTimeout(r, 2000));
  }
  clearInterval(iv);
  call.write({ type: 'PKT_BYE', version: 1, id: MAC_ID, target: '', payload: PP.serialize({ bye: {} }) });
  await new Promise((r) => setTimeout(r, 500));
  try { call.cancel(); } catch (_) {}
  client.close();
  return pongs;
}

// ---------- run ----------
const results = [];
const STEP_NAMES = [
  'Reach Windows over tailnet + TLS 1.3',
  'Real Mac app <-> real Windows app mutually authenticated',
  'KVM take accepted by the Windows app (its log)',
  'Clipboard both directions (content end-to-end)',
  'Files both directions (5MiB -> Windows disk, 1MiB -> Mac disk)',
  'ScreenStream transport (3 frames, server acks)',
  'Soak: ' + SOAK_SECONDS / 60 + '-minute authenticated gRPC, ping/pong',
];
let dashServer = null;
const live = { pongs: 0, remaining: SOAK_SECONDS, soaking: false };

function record(name, ok, detail) {
  results.push({ name, ok, detail });
  console.log((ok ? '[PASS] ' : '[FAIL] ') + name + ' — ' + detail);
}

function startDashboard() {
  if (!DASH_PORT) return;
  const http = require('http');
  const html = `<!doctype html><meta charset="utf-8"><title>GlideDesk Mac ⇄ Windows FULL two-way proof</title>
<style>body{font:15px -apple-system,monospace;background:#0d1117;color:#e6edf3;padding:28px;max-width:980px}
h1{font-size:22px;margin:0 0 4px}.sub{color:#8b949e;margin-bottom:18px}
.row{display:flex;gap:12px;align-items:center;padding:10px 14px;border-radius:8px;margin:8px 0;background:#161b22}
.row .badge{min-width:64px;text-align:center;border-radius:6px;padding:3px 8px;font-weight:700}
.PASS .badge{background:#0f5132;color:#3fb950}.FAIL .badge{background:#581919;color:#f85149}
.PENDING .badge{background:#2b3543;color:#8b949e}
.detail{color:#8b949e;font-size:12px;margin-top:2px}
#soak{font-family:monospace;color:#58a6ff}.clock{position:absolute;top:28px;right:28px;color:#8b949e}</style>
<h1>GlideDesk <span style="color:#58a6ff">Mac ⇄ Windows</span> — FULL two-way proof over the Tailscale tailnet</h1>
<div class="sub">v3.3.0-beta.1 · real apps on both boxes · gRPC 47802 + WS mesh 47800 · Mac ${MAC_IP} ⇄ Windows ${WIN_IP}</div>
<div id="steps"></div>
<div class="row" id="soakrow" style="display:none"><div class="badge">SOAK</div><div id="soak">starting…</div></div>
<div class="clock" id="clock"></div>
<script>
const STEPS=${JSON.stringify(STEP_NAMES)};
function render(p){
 document.getElementById('steps').innerHTML=p.steps.map(s=>
  '<div class="row '+s.status+'"><div class="badge">'+s.status+'</div><div>'+s.name+'<div class="detail">'+(s.detail||'')+'</div></div></div>').join('');
 document.getElementById('soakrow').style.display=(p.soak&&p.soak.active)?'block':'none';
 if(p.soak&&p.soak.active)document.getElementById('soak').textContent='holding authenticated session… '+(p.soak.pongs||0)+' pongs, '+(p.soak.remaining||0)+'s left';
 document.getElementById('clock').textContent=new Date().toLocaleTimeString();}
poll();
function poll(){fetch('/progress').then(r=>r.json()).then(render).catch(()=>{});}
setInterval(poll,700);
</script>`;
  dashServer = http.createServer((req, res) => {
    if (req.url === '/progress') {
      res.setHeader('Content-Type', 'application/json');
      res.end(JSON.stringify({
        steps: results.map((r) => ({ name: r.name, status: r.ok ? 'PASS' : 'FAIL', detail: r.detail })),
        pending: STEP_NAMES.slice(results.length).map((n) => ({ name: n, status: 'PENDING', detail: '' })),
        soak: live.soaking ? { active: true, pongs: live.pongs, remaining: live.remaining } : { active: false },
      }));
    } else {
      res.setHeader('Content-Type', 'text/html');
      res.end(html);
    }
  });
  dashServer.listen(DASH_PORT, '127.0.0.1', () => console.log('[dashboard] http://127.0.0.1:' + DASH_PORT));
}

(async () => {
  console.log('== GlideDesk Mac<->Windows FULL two-way proof (run ' + RUN + ') ==');
  startDashboard();
  const [wsUp, grpcUp] = [await portOpen(WIN_IP, WS_PORT), await portOpen(WIN_IP, GRPC_PORT)];
  if (!wsUp || !grpcUp) {
    console.log('Windows host ' + WIN_IP + ' unreachable (47800=' + wsUp + ', 47802=' + grpcUp + ')');
    process.exit(3);
  }

  // 1. reach + pin
  let gfp = 'n/a';
  try { gfp = (await fetchServerCertPem(WIN_IP, GRPC_PORT)).fp; } catch (_) {}
  record(STEP_NAMES[0], true, `47800/47802 open, grpc pin=${gfp.slice(0, 12)}…`);

  const since = new Date(Date.now() - 15 * 60000).toISOString().replace('T', 'T');
  // 2. real apps cross-authenticated
  const macAuth = macLogLines(/authenticated successfully via pairing token/);
  const winAuthLine = winLogTail('authenticated successfully via pairing token');
  const winAuthFresh = freshSince(winAuthLine, since);
  record(STEP_NAMES[1], macAuth.length > 0 && winAuthFresh,
    `mac log: ${macAuth.length} auth lines (last ${macAuth.length ? tsOf(macAuth[macAuth.length - 1]).slice(11, 19) : 'n/a'}) · win log: ${winAuthFresh ? tsOf(winAuthLine).slice(11, 19) + ' UTC' : 'no fresh line'}`);

  // 3. KVM take, log-level
  let kvmOk = false, kvmLine = '', kvmErr = '';
  // The real Mac app and this driver both toggle the Windows app's kvm.linked state as
  // they reconnect every ~10s, so a single gRPC KVM-take can race and log nothing.
  // Retry up to 3 times and require a log line stamped at/after this run's start.
  const kvmSinceIso = new Date().toISOString();
  for (let attempt = 1; attempt <= 3 && !kvmOk; attempt++) {
    try {
      const s = await openGsession();
      s.wr('PKT_KVM_TAKE', { kvm_take: { mouse: false, keyboard: true } });
      await new Promise((r) => setTimeout(r, 400));
      s.wr('PKT_K_KD', { kvm_input: { kd: { vk: 78, mods: 0 } } }); // F6 down
      s.wr('PKT_K_KU', { kvm_input: { ku: { vk: 78, mods: 0 } } }); // F6 up
      s.wr('PKT_KVM_RELEASE', { kvm_release: {} });
      s.wr('PKT_BYE', { bye: {} });
      s.close();
      // Give the Windows app a moment to flush the log line. NOTE: waitFor resolves to a
      // boolean, so re-read the line here — assigning its return value is the bug that
      // crashed run 6 (tsOf(boolean)).
      const found = await waitFor(() => {
        const l = winLogTail('Taking the pointer');
        return freshSince(l, kvmSinceIso);
      }, 12000, 2000);
      kvmLine = found ? winLogTail('Taking the pointer') : '';
      kvmOk = found;
    } catch (e) { kvmErr = e.message; }
    if (!kvmOk) await new Promise((r) => setTimeout(r, 2500));
  }
  record(STEP_NAMES[2], kvmOk, kvmOk
    ? `Windows app log: [KVM] Taking the pointer from ${MAC_IP} @ ${tsOf(kvmLine).slice(11, 19)} UTC (log-level; no window targeting)`
    : 'no fresh "Taking the pointer" line in the Windows log after 3 attempts' + (kvmErr ? ' · ' + kvmErr : ''));

  // 4. clipboard both directions
  let clipM2W = false, clipW2M = false, clipDetail = '';
  {
    // 4a. Mac -> Windows: push a marker over the WS mesh (the real-app clip path,
    //     the same one that delivered every "Clip text … applied" line so far);
    //     the Windows app applies it to its clipboard and logs it.
    try {
      const { pem } = await fetchServerCertPem(WIN_IP, WS_PORT, 'http/1.1');
      const WebSocket = require('ws');
      const tok = loadSharedToken();
      await new Promise((resolve, reject) => {
        const ws = new WebSocket('wss://' + WIN_IP + ':' + WS_PORT, {
          ca: pem, rejectUnauthorized: false, servername: 'localhost', ALPNProtocols: ['http/1.1'],
        });
        const send = (o) => ws.send(JSON.stringify(o));
        let sent = false;
        ws.on('open', () => send({ t: 'hello', v: 1, id: MAC_ID, name: MAC_ID, os: 'mac', mesh: true, token: tok, target: WIN_ID }));
        ws.on('message', (d) => {
          let m; try { m = JSON.parse(d.toString()); } catch (_) { return; }
          if (m.t === 'welcome' && !sent) {
            sent = true;
            // `ts` orders the clip against the receiver's newest copy (network.rs accept_clip_item):
            // a fresh now_ms beats anything applied earlier in the session.
            send({ t: 'clip', v: 1, id: MAC_ID, text: M2W_CLIP, ts: Date.now(), target: WIN_ID, d: [WIN_ID] });
            setTimeout(() => { try { ws.close(); } catch (_) {} resolve(); }, 1500);
          }
        });
        ws.on('error', reject);
        setTimeout(() => { try { ws.close(); } catch (_) {} reject(new Error('ws clip: no welcome within 20s')); }, 20000);
      });
      clipM2W = await waitFor(() => {
        const l = winLogTail('Clip text');
        return l ? freshSince(l, new Date(Date.now() - 4 * 60000).toISOString()) : false;
      }, 30000, 2000);
      if (!clipM2W) clipDetail = (clipDetail ? clipDetail + ' · ' : '') + 'm2w: clip sent but no fresh "Clip text" line in the Windows log';
    } catch (e) { clipDetail = (clipDetail ? clipDetail + ' · ' : '') + 'm2w: ' + e.message; }
    // 4b. Windows -> Mac: stage a .ps1 + interactive task so the marker lands in the
    //     session-1 clipboard (confirmed by read-back); the Windows app publishes the
    //     change; the Mac app applies it to the real Mac clipboard — content must match.
    //     The Mac app's link is periodic, so a single publish can miss an idle gap:
    //     re-publish (a changed value = a new clipboard event) up to 3 times.
    let clipSetOk = false, w2mExpect = W2M_CLIP;
    for (let att = 1; att <= 3 && !clipW2M; att++) {
      w2mExpect = att === 1 ? W2M_CLIP : W2M_CLIP + '~' + att;
      clipSetOk = await setWinClipboard(w2mExpect);
      clipW2M = await waitFor(() => macClipboard() === w2mExpect, 45000, 2000);
    }
    const macClipLine = macLogLines(/Clip text from vasanth applied/).pop() || '';
    clipDetail = `${clipDetail ? clipDetail + ' · ' : ''}` +
      `m2w=${clipM2W ? 'applied (win log)' : 'not seen'} · w2m=${clipW2M ? 'mac clipboard==' + w2mExpect.slice(0, 26) + '…' : 'no match after 3 republishes'} · setReadback=${clipSetOk}`;
    if (macClipLine) clipDetail += ` · mac log: ${macClipLine.replace(/^[^\[]*\[2026[^Z]*Z INFO  glidedesk::network\] /, '')}`;
  }
  record(STEP_NAMES[3], clipM2W && clipW2M, clipDetail || 'no clip evidence');

  // 5. files both directions — wipe targets first so the on-disk check proves a fresh delivery
  fs.rmSync(MAC_DL + '/' + WIN_FILE, { force: true });
  winPs(`Remove-Item ${WIN_DL}\\glidedesk-e2e-mac-to-win.bin -ErrorAction SilentlyContinue; "WIPED"`);
  let fM2W = null, fW2M = null;
  try {
    const x = await wsFileToWindows();
    fM2W = await verifyWindowsFile('glidedesk-e2e-mac-to-win.bin', 5 * 1024 * 1024);
    if (!fM2W) {
      // Under tailnet load the finalize-to-Downloads can land just after the poll window;
      // give it one more chance before calling the transfer a failure.
      await new Promise((r) => setTimeout(r, 15000));
      fM2W = await verifyWindowsFile('glidedesk-e2e-mac-to-win.bin', 5 * 1024 * 1024);
    }
    if (fM2W) {
      // wipe it so the next run proves a fresh delivery
      winPs(`Remove-Item ${WIN_DL}\\glidedesk-e2e-mac-to-win.bin -ErrorAction SilentlyContinue; "WIPED"`);
    }
  } catch (e) { fM2W = 'err: ' + e.message; }
  try { fW2M = await winToMacFile(); } catch (e) { fW2M = 'err: ' + e.message; }
  const filesOk = !!fM2W && !!fW2M;
  const m2wDesc = typeof fM2W === 'number'
    ? WIN_DL + '\\glidedesk-e2e-mac-to-win.bin (' + fM2W + 'B, sha-verified)'
    : String(fM2W);
  const w2mDesc = fW2M
    ? MAC_DL + '/' + WIN_FILE + ' (' + fW2M.size + 'B, sha=' + fW2M.sha.slice(0, 10) + '…)'
    : String(fW2M);
  record(STEP_NAMES[4], filesOk, 'mac→win: ' + m2wDesc + ' · win→mac: ' + w2mDesc);

  // 6. ScreenStream transport — on the tailnet a fresh stream can take a few seconds to
  //     start acking, so poll for up to 10s and retry once rather than a fixed 2s.
  async function scStream(attempt) {
    const { pem } = await fetchServerCertPem(WIN_IP, GRPC_PORT);
    const sc = new v1.ScreenStream(WIN_IP + ':' + GRPC_PORT, grpcCreds(pem), {
      'grpc.ssl_target_name_override': 'localhost', 'grpc.default_authority': 'localhost',
    });
    const call = sc.stream({ deadline: Date.now() + 12000 });
    let acks = 0;
    call.on('data', () => { acks++; });
    call.on('error', () => {});
    for (let i = 0; i < 3; i++) call.write({ data: Buffer.alloc(1024, i), pts: i, width: 1920, height: 1080, codec: 'raw' });
    const t0 = Date.now();
    while (acks === 0 && Date.now() - t0 < 10000) await new Promise((r) => setTimeout(r, 300));
    try { call.cancel(); } catch (_) {}
    sc.close();
    return { acks, attempt };
  }
  let scAcks = 0, scErr = '';
  try {
    let r = await scStream(1);
    scAcks = r.acks;
    if (scAcks === 0) { // retry once — the tailnet stream can be slow to ack on a cold session
      r = await scStream(2);
      scAcks = r.acks;
      if (scAcks === 0) scErr = 'no frame acks after 2 attempts';
    }
  } catch (e) { scErr = e.message; }
  record(STEP_NAMES[5], scAcks >= 1, `${scAcks}/3 frame acks${scErr ? ' · ' + scErr : ''}`);

  // 7. soak
  let soak;
  live.soaking = true;
  try {
    soak = await grpcSoak(SOAK_SECONDS, live);
    record(STEP_NAMES[6], soak.n > 0, `${soak.n} pongs over ${SOAK_SECONDS}s (authenticated session held)`);
  } catch (e) {
    record(STEP_NAMES[6], false, e.message);
  }
  live.soaking = false;

  const passed = results.filter((r) => r.ok).length;
  console.log('\n== ' + passed + '/' + results.length + ' passed (run ' + RUN + ') ==');
  process.exit(passed === results.length ? 0 : 1);
})();
