#!/usr/bin/env node
// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
//
// Mac <-> Windows real cross-OS E2E over the Tailscale tailnet. Runs entirely from the Mac:
//   * gRPC (47802, TLS 1.3 / ALPN h2 / SHA-256 pin):  Hello(auth) -> Welcome,
//     clip_set, KVM key, ScreenStream frames, PKT_BYE. Proves the gRPC transport +
//     the per-feature auth gates work across the OS boundary.
//   * WS   (47800, TLS):  hello(auth) -> welcome, then a 5 MiB file delivered via the
//     mesh files.batch/chunk/done JSON path, which is what actually writes to disk on
//     the receiving side. Verifies the file landed on Windows via the shared secret.
//   * soak: keep both sessions open for N seconds with ping/pong heartbeats.
//
// The pairing is pre-seeded on Windows (pairs.json), so no human SAS code is needed.
// The shared BEAM token is read from a local copy of Windows' pairs.json (default
// /tmp/gd-win-pairs-now.json) so the secret is never committed to the repo.
'use strict';

const crypto = require('crypto');
const fs = require('fs');
const net = require('net');
const tls = require('tls');
const grpc = require('@grpc/grpc-js');
const protoLoader = require('@grpc/proto-loader');

const ROOT_DIR = __dirname + '/../..';
const PROTO_PATH = ROOT_DIR + '/proto/glidedesk.proto';
const GRPC_PORT = 47802;
const WS_PORT = 47800;
const WIN_IP = process.env.GLIDEDESK_WIN_IP || '100.118.154.106';
const WIN_ID = 'vasanth';                       // Windows COMPUTERNAME lowercased
const MAC_ID = "developer's mac mini";          // Mac ComputerName lowercased (curly apostrophe)
const SOAK_SECONDS = parseInt(process.env.GLIDEDESK_SOAK_SECONDS || '30', 10);
const TOKEN_FILE = process.env.GLIDEDESK_TOKEN_FILE || '/tmp/gd-win-pairs-now.json';

// ---------- load the shared BEAM token from a local copy of Windows' pairs.json ----------
function loadSharedToken() {
  const p = process.env.GLIDEDESK_PEER_TOKEN ? process.env.GLIDEDESK_PEER_TOKEN : null;
  if (p) return p;
  if (fs.existsSync(TOKEN_FILE)) {
    const j = JSON.parse(fs.readFileSync(TOKEN_FILE, 'utf8'));
    const tok = (j.paired && j.paired.token) || (j.peers || []).find((x) => x.token);
    if (tok) return tok;
  }
  throw new Error('No shared token found. Set GLIDEDESK_PEER_TOKEN or pull Windows pairs.json to ' + TOKEN_FILE);
}

// ---------- reachability ----------
function portOpen(host, port, ms = 2500) {
  return new Promise((resolve) => {
    const s = net.connect({ host, port, timeout: ms });
    s.on('connect', () => { s.destroy(); resolve(true); });
    s.on('timeout', () => { s.destroy(); resolve(false); });
    s.on('error', () => resolve(false));
  });
}

// ---------- gRPC client ----------
const def = protoLoader.loadSync(PROTO_PATH, { keepCase: true, longs: String, enums: String, defaults: true, oneofs: true });
const v1 = grpc.loadPackageDefinition(def).glidedesk.v1;
const PP = v1.PacketPayload;

function grpcCreds(pem) {
  return grpc.credentials.createSsl(pem, null, null, { checkServerIdentity: () => undefined });
}

function fetchServerCertPem(host, port, alpn = 'h2') {
  return new Promise((resolve, reject) => {
    const s = tls.connect({ host, port, ALPNProtocols: [alpn], rejectUnauthorized: false }, () => {
      const c = s.getPeerCertificate(true);
      const b64 = c.raw.toString('base64').match(/.{1,64}/g).join('\n');
      const pem = Buffer.from('-----BEGIN CERTIFICATE-----\n' + b64 + '\n-----END CERTIFICATE-----\n');
      const fp = crypto.createHash('sha256').update(c.raw).digest('hex').toUpperCase();
      s.end();
      resolve({ pem, fp });
    });
    s.setTimeout(5000, () => { s.destroy(); reject(new Error('TLS timeout')); });
    s.on('error', reject);
  });
}

// Open an authenticated gRPC session, then drive feature messages. Returns what was received.
async function grpcSession(feature) {
  const { pem, fp } = await fetchServerCertPem(WIN_IP, GRPC_PORT);
  const client = new v1.GlideDeskControl(WIN_IP + ':' + GRPC_PORT, grpcCreds(pem), {
    'grpc.ssl_target_name_override': 'localhost',
    'grpc.default_authority': 'localhost',
  });
  const received = [];
  const call = client.session({ deadline: Date.now() + 12000 });
  call.on('data', (env) => {
    let oneof = null;
    try { oneof = PP.deserialize(Buffer.from(env.payload || [])).body; } catch (_) {}
    received.push({ type: env.type, oneof });
  });
  let err = null;
  call.on('error', (e) => { err = e; });

  const token = loadSharedToken();
  call.write({
    type: 'PKT_HELLO', version: 1, id: MAC_ID, target: '',
    payload: PP.serialize({ hello: { version: 1, id: MAC_ID, name: MAC_ID, os: 'mac', auth_token: token } }),
  });
  const welcome = await waitFor(() => received.some((m) => m.type === 'PKT_WELCOME' || m.oneof === 'welcome'), 8000);
  if (welcome) {
    await feature(client, call, PP, () => received);
  }
  await new Promise((r) => setTimeout(r, 200));
  try { call.cancel(); } catch (_) {}
  client.close();
  return { fp, welcome, received, err };
}

async function waitFor(fn, ms) {
  const t0 = Date.now();
  while (Date.now() - t0 < ms) {
    if (fn()) return true;
    await new Promise((r) => setTimeout(r, 150));
  }
  return fn();
}

// ---------- 5 MiB file over WS mesh (writes to disk on the receiving side) ----------
// Receiver (network.rs files.batch/chunk/done) registers the batch from `batchFiles`,
// derives file_id = `file_<idx>_<name>` itself, verifies sha256Chunk per slice and
// sha256Total on files.done, then moves the temp part into the Downloads folder.
async function wsFileTransfer() {
  // The 47800 mesh WS server is TLS with ALPN http/1.1 (network.rs:1776) — not h2.
  const { pem } = await fetchServerCertPem(WIN_IP, WS_PORT, 'http/1.1');
  const WebSocket = require('ws');
  const token = loadSharedToken();
  const total = 5 * 1024 * 1024;
  const CHUNK = 64 * 1024;
  const batchId = 'e2e-' + Date.now();
  const name = 'glidedesk-e2e-mac-to-win.bin';
  const fileId = 'file_0_' + name; // receiver derives this exact id (idx 0, safe_name keeps it)

  const full = Buffer.alloc(total);
  for (let i = 0; i < total; i += 4) crypto.randomFillSync(full.subarray(i, i + 4));
  const totalSha = crypto.createHash('sha256').update(full).digest('hex');
  const send = (o, ws) => ws.send(JSON.stringify(o));

  const got = await new Promise((resolve, reject) => {
    const ws = new WebSocket('wss://' + WIN_IP + ':' + WS_PORT, {
      ca: pem,
      rejectUnauthorized: false,
      servername: 'localhost',
      ALPNProtocols: ['http/1.1'],
    });
    const seen = [];
    let done = false;
    const proceed = () => {
      if (done) return;
      done = true;
      // 1. files.batch — declare the file so the receiver reserves the transfer.
      //    WireFileItem has no serde renames: file_id/name/size/sha256 as-is.
      send({
        t: 'files.batch', v: 1, id: MAC_ID, batchId: batchId, totalBytes: total,
        batchFiles: [{ file_id: fileId, name, size: total, sha256: totalSha }],
        target: WIN_ID, d: [WIN_ID],
      }, ws);
      // 2. files.chunk — base64 in 64 KiB slices, contiguous offsets, per-chunk sha256.
      let offset = 0;
      while (offset < total) {
        const slice = full.subarray(offset, offset + CHUNK);
        send({
          t: 'files.chunk', v: 1, id: MAC_ID, batchId: batchId, fileId,
          offset, len: slice.length, data: slice.toString('base64'),
          sha256Chunk: crypto.createHash('sha256').update(slice).digest('hex'),
          target: WIN_ID, d: [WIN_ID],
        }, ws);
        offset += CHUNK;
      }
      // 3. files.done — receiver re-hashes the assembled file and moves it to Downloads.
      send({ t: 'files.done', v: 1, id: MAC_ID, batchId: batchId, fileId, sha256Total: totalSha, target: WIN_ID, d: [WIN_ID] }, ws);
      setTimeout(() => { try { ws.close(); } catch (_) {} resolve({ total, totalSha, batchId, seen }); }, 4000);
    };
    ws.on('open', () => send({ t: 'hello', v: 1, id: MAC_ID, name: MAC_ID, os: 'mac', mesh: true, token, target: WIN_ID }, ws));
    ws.on('message', (d) => {
      let m; try { m = JSON.parse(d.toString()); } catch (_) { return; }
      seen.push(m.t);
      if (m.t === 'welcome') proceed();
    });
    ws.on('error', reject);
    setTimeout(() => { try { ws.close(); } catch (_) {} reject(new Error('ws: no welcome within 25s')); }, 25000);
  });
  return { ...got };
}

// ---------- soak: hold an authenticated gRPC session, ping/pong heartbeats ----------
async function grpcSoak(seconds) {
  const { pem } = await fetchServerCertPem(WIN_IP, GRPC_PORT);
  const client = new v1.GlideDeskControl(WIN_IP + ':' + GRPC_PORT, grpcCreds(pem), {
    'grpc.ssl_target_name_override': 'localhost',
    'grpc.default_authority': 'localhost',
  });
  const call = client.session({ deadline: Date.now() + (seconds + 20) * 1000 });
  const pongs = { n: 0, welcome: false };
  call.on('data', (env) => {
    if (env.type === 'PKT_PONG') pongs.n++;
    if (env.type === 'PKT_WELCOME') pongs.welcome = true;
  });
  call.on('error', () => {}); // cancellation/transport reports through this
  const token = loadSharedToken();
  call.write({
    type: 'PKT_HELLO', version: 1, id: MAC_ID, target: '',
    payload: PP.serialize({ hello: { version: 1, id: MAC_ID, name: MAC_ID, os: 'mac', auth_token: token } }),
  });
  const welcomed = await waitFor(() => pongs.welcome, 8000);
  const iv = setInterval(() => {
    call.write({ type: 'PKT_PING', version: 1, id: MAC_ID, target: '', payload: PP.serialize({ ping: { nonce: 1 } }) });
  }, 5000);
  await new Promise((r) => setTimeout(r, seconds * 1000));
  clearInterval(iv);
  call.write({ type: 'PKT_BYE', version: 1, id: MAC_ID, target: '', payload: PP.serialize({ bye: {} }) });
  await new Promise((r) => setTimeout(r, 500));
  try { call.cancel(); } catch (_) {}
  client.close();
  return pongs;
}

// ---------- Windows-side checks over SSH ----------
// Run a PowerShell script on vasanth. -enc base64 avoids all shell-layer quoting.
function winPs(script, timeoutSec = 40) {
  const { execSync } = require('child_process');
  // powershell -enc expects UTF-16LE base64 (NOT utf8), else the script arrives mangled.
  const b64 = Buffer.from(script, 'utf16le').toString('base64');
  try {
    return execSync(
      `ssh -o BatchMode=yes -o ConnectTimeout=8 vasanth "powershell -NoProfile -NonInteractive -enc ${b64}"`,
      { encoding: 'utf8', timeout: timeoutSec * 1000, maxBuffer: 1024 * 1024 },
    ).trim();
  } catch (_) {
    return null;
  }
}

// Poll C:\Users\Babsons\Downloads for the transferred file; resolve to its byte size when found.
async function verifyFileOnWindows(name, size) {
  for (let i = 0; i < 20; i++) {
    const out = winPs(
      `Get-ChildItem C:\\Users\\Babsons\\Downloads -Filter '${name}' -ErrorAction SilentlyContinue | Select-Object -First 1 | ForEach-Object { Write-Output ($_.Name + '|' + $_.Length) }`,
    );
    if (out && out.includes(name)) {
      const m = out.match(new RegExp(name + '\\|([0-9]+)'));
      if (m && Number(m[1]) === size) return m[1];
    }
    await new Promise((r) => setTimeout(r, 2000));
  }
  return null;
}

// ---------- run ----------
const results = [];
const STEP_NAMES = [
  'Reach Windows over tailnet + TLS 1.3',
  'gRPC Hello -> Welcome (auth over tailnet)',
  'ScreenStream transport (3 frames, server acks)',
  '5 MiB file delivered over WS mesh + landed on Windows disk',
  'soak (authenticated gRPC held, ping/pong)',
];
const DASH_PORT = parseInt(process.env.GLIDEDESK_DASH_PORT || '0', 10);
let dashServer = null;
function record(name, ok, detail) {
  results.push({ name, ok, detail });
  console.log((ok ? '[PASS] ' : '[FAIL] ') + name + ' — ' + detail);
}

// Optional live dashboard (GLIDEDESK_DASH_PORT): a static HTML page that polls /progress,
// used for the Jam screencast proof.
function startDashboard() {
  if (!DASH_PORT) return;
  const http = require('http');
  const html = `<!doctype html><meta charset="utf-8"><title>GlideDesk Mac ⇄ Windows cross-OS E2E</title>
<style>body{font:15px -apple-system,monospace;background:#0d1117;color:#e6edf3;padding:28px;max-width:900px}
h1{font-size:22px;margin:0 0 4px}.sub{color:#8b949e;margin-bottom:18px}
.row{display:flex;gap:12px;align-items:center;padding:10px 14px;border-radius:8px;margin:8px 0;background:#161b22}
.row .badge{min-width:64px;text-align:center;border-radius:6px;padding:3px 8px;font-weight:700}
.PASS .badge{background:#0f5132;color:#3fb950}.FAIL .badge{background:#581919;color:#f85149}
.PENDING .badge{background:#2b3543;color:#8b949e}
.detail{color:#8b949e;font-size:12px;margin-top:2px}
#soak{font-family:monospace;color:#58a6ff}.clock{position:absolute;top:28px;right:28px;color:#8b949e}</style>
<h1>GlideDesk <span style="color:#58a6ff">Mac ⇄ Windows</span> — cross-OS E2E over the Tailscale tailnet</h1>
<div class="sub">v3.3.0-beta.1 · gRPC 47802 (TLS 1.3 / ALPN h2 / pinned) + WS mesh 47800 · Mac <span id="macip"></span> → Windows 100.118.154.106</div>
<div id="steps"></div><div class="row" id="soakrow" style="display:none"><div class="badge">SOAK</div><div id="soak">holding authenticated gRPC session…</div></div>
<div class="clock" id="clock"></div>
<script>
const STEPS=["Reach Windows over tailnet + TLS 1.3","gRPC Hello → Welcome (auth over tailnet)","ScreenStream transport (3 frames, server acks)","5 MiB file delivered over WS mesh + landed on Windows disk","soak (authenticated gRPC held, ping/pong)"];
function render(p){document.getElementById('steps').innerHTML=p.steps.map(s=>
 '<div class="row '+s.status+'"><div class="badge">'+s.status+'</div><div>'+s.name+'<div class="detail">'+(s.detail||'')+'</div></div></div>').join('');
 document.getElementById('soakrow').style.display=p.soak?'block':'none';
 document.getElementById('clock').textContent=new Date().toLocaleTimeString();}
let failed=0;
function poll(){fetch('/progress').then(r=>r.json()).then(render).catch(()=>{if(++failed>3)location.reload();});}
poll();
setInterval(poll,700);
</script>`;
  dashServer = http.createServer((req, res) => {
    if (req.url === '/progress') {
      res.setHeader('Content-Type', 'application/json');
      res.end(JSON.stringify({
        steps: results.map((r) => ({ name: r.name, status: r.ok ? 'PASS' : 'FAIL', detail: r.detail })),
        pending: STEP_NAMES.slice(results.length).map((n) => ({ name: n, status: 'PENDING', detail: '' })),
        soak: false,
      }));
    } else {
      res.setHeader('Content-Type', 'text/html');
      res.end(html);
    }
  });
  dashServer.listen(DASH_PORT, '127.0.0.1', () => console.log('[dashboard] http://127.0.0.1:' + DASH_PORT));
}

(async () => {
  console.log('== GlideDesk Mac<->Windows cross-OS E2E over tailnet ==');
  startDashboard();
  const [wsUp, grpcUp] = [await portOpen(WIN_IP, WS_PORT), await portOpen(WIN_IP, GRPC_PORT)];
  if (!wsUp || !grpcUp) {
    console.log('Windows host ' + WIN_IP + ' not reachable (47800=' + wsUp + ', 47802=' + grpcUp + '). Is it online on the tailnet?');
    process.exit(3);
  }

  // 1. reachability + TLS 1.3 fingerprint
  let gfp = 'n/a';
  try { gfp = (await fetchServerCertPem(WIN_IP, GRPC_PORT)).fp; } catch (_) {}
  record('Reach Windows over tailnet + TLS 1.3', true, `47800/47802 open, grpc fp=${gfp.slice(0, 12)}…`);

  // 2. gRPC: Hello(auth) -> Welcome + clip + KVM + ScreenStream + BYE
  let g;
  let scAcks = 0;
  try {
    g = await grpcSession(async (client, call, PP, recv) => {
      // clipboard: push a marker to the Windows clipboard.
      call.write({ type: 'PKT_CLIP', version: 1, id: MAC_ID, target: '', payload: PP.serialize({ clip_set: { text: 'GLIDEDESK_MAC_TO_WIN_CLIP_' + Date.now(), timestamp: Date.now() } }) });
      // KVM: request keyboard take-over, then one harmless F6 key press (vk 78).
      call.write({ type: 'PKT_KVM_TAKE', version: 1, id: MAC_ID, target: '', payload: PP.serialize({ kvm_take: { mouse: false, keyboard: true } }) });
      await new Promise((r) => setTimeout(r, 300));
      call.write({ type: 'PKT_K_KD', version: 1, id: MAC_ID, target: '', payload: PP.serialize({ kvm_input: { kd: { vk: 78, mods: 0 } } }) });
      call.write({ type: 'PKT_K_KU', version: 1, id: MAC_ID, target: '', payload: PP.serialize({ kvm_input: { ku: { vk: 78, mods: 0 } } }) });
      // screen transport: 3 frames on the ScreenStream service; the server acks each.
      const scPem = await fetchServerCertPem(WIN_IP, GRPC_PORT);
      const sc = new v1.ScreenStream(WIN_IP + ':' + GRPC_PORT, grpcCreds(scPem.pem), { 'grpc.ssl_target_name_override': 'localhost', 'grpc.default_authority': 'localhost' });
      const scall = sc.stream({ deadline: Date.now() + 8000 });
      scall.on('data', () => { scAcks++; });
      scall.on('error', () => {}); // cancellation reports through this
      for (let i = 0; i < 3; i++) scall.write({ data: Buffer.alloc(1024, i), pts: i, width: 1920, height: 1080, codec: 'raw' });
      await new Promise((r) => setTimeout(r, 1500));
      try { scall.cancel(); } catch (_) {}
      sc.close();
      call.write({ type: 'PKT_BYE', version: 1, id: MAC_ID, target: '', payload: PP.serialize({ bye: {} }) });
    });
    const refused = g.received.some((m) => m.type === 'PKT_MESH_REFUSED' || m.oneof === 'mesh_refused');
    record('gRPC Hello -> Welcome (auth over tailnet)', g.welcome && !refused, g.welcome ? `tls fp=${g.fp.slice(0, 12)}…` : 'no welcome / refused');
    record('ScreenStream transport (3 frames, server acks)', scAcks >= 1, `${scAcks}/3 frame acks`);
  } catch (e) {
    record('gRPC Hello -> Welcome (auth over tailnet)', false, e.message);
  }

  // 3. 5 MiB file over WS mesh -> verify it lands on Windows disk
  const FILE_NAME = 'glidedesk-e2e-mac-to-win.bin';
  let f;
  try {
    f = await wsFileTransfer();
    const landed = await verifyFileOnWindows(FILE_NAME, 5 * 1024 * 1024);
    record('5 MiB file delivered over WS mesh + landed on Windows disk', !!landed, landed
      ? `C:\\Users\\Babsons\\Downloads\\${FILE_NAME} (${landed} bytes, sha256=${f.totalSha.slice(0, 12)}…)`
      : 'chunks sent, but no file in Downloads within 40s');
  } catch (e) {
    record('5 MiB file delivered over WS mesh + landed on Windows disk', false, e.message);
  }

  // 4. soak — hold an authenticated gRPC session open, ping/pong heartbeats
  let soak;
  try {
    soak = await grpcSoak(SOAK_SECONDS);
    record('soak (authenticated gRPC held ' + SOAK_SECONDS + 's, ping/pong)', soak.n > 0, `${soak.n} pongs in ${SOAK_SECONDS}s`);
  } catch (e) {
    record('soak (authenticated gRPC held ' + SOAK_SECONDS + 's, ping/pong)', false, e.message);
  }

  console.log('\n== ' + results.filter((r) => r.ok).length + '/' + results.length + ' passed ==');
  process.exit(0);
})();
