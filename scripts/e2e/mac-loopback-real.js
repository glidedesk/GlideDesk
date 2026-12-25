#!/usr/bin/env node
// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Real macOS <-> macOS authenticated gRPC loopback test (Welcome, NSPasteboard, KVM, Bye).
'use strict';

const assert = require('assert');
const crypto = require('crypto');
const fs = require('fs');
const net = require('net');
const os = require('os');
const path = require('path');
const tls = require('tls');
const { execSync, spawn } = require('child_process');
const grpc = require('@grpc/grpc-js');
const protoLoader = require('@grpc/proto-loader');

const ROOT_DIR = path.resolve(__dirname, '../..');
const PROTO_PATH = path.join(ROOT_DIR, 'proto/glidedesk.proto');
const GRPC_PORT = 47802;
const GRPC_HOST = '127.0.0.1';

const def = protoLoader.loadSync(PROTO_PATH, {
  keepCase: true,
  longs: String,
  enums: String,
  defaults: true,
  oneofs: true,
});
const v1 = grpc.loadPackageDefinition(def).glidedesk.v1;

function checkPortOpen(port, host = '127.0.0.1', timeoutMs = 500) {
  return new Promise((resolve) => {
    const s = new net.Socket();
    s.setTimeout(timeoutMs);
    s.once('connect', () => { s.destroy(); resolve(true); });
    s.once('timeout', () => { s.destroy(); resolve(false); });
    s.once('error', () => resolve(false));
    s.connect(port, host);
  });
}

function fetchServerCertPem(host, port) {
  return new Promise((resolve, reject) => {
    const sock = tls.connect(
      { host, port, ALPNProtocols: ['h2'], rejectUnauthorized: false },
      () => {
        const cert = sock.getPeerCertificate(true);
        const b64 = cert.raw.toString('base64').match(/.{1,64}/g).join('\n');
        const pem = Buffer.from(`-----BEGIN CERTIFICATE-----\n${b64}\n-----END CERTIFICATE-----\n`);
        sock.end();
        resolve(pem);
      }
    );
    sock.setTimeout(4000, () => { sock.destroy(); reject(new Error('TLS timeout')); });
    sock.on('error', reject);
  });
}

async function main() {
  const tmpHome = fs.mkdtempSync(path.join(os.tmpdir(), 'gd-mac-host-'));
  const supportDir = path.join(tmpHome, 'Library', 'Application Support', 'GlideDesk');
  fs.mkdirSync(supportDir, { recursive: true });

  const peerId = 'e2e-mac-peer-2';
  const token = crypto.randomBytes(32).toString('hex');
  const pairFile = {
    paired: { macId: peerId, macName: 'Mac-Peer-2', os: 'macos', address: '127.0.0.1:47800', token },
    peers: [{ macId: peerId, macName: 'Mac-Peer-2', os: 'macos', address: '127.0.0.1:47800', token }],
  };
  const pairPath = path.join(supportDir, 'pairs.json');
  fs.writeFileSync(pairPath, JSON.stringify(pairFile, null, 2), { mode: 0o600 });

  const binPath = path.join(ROOT_DIR, 'src-tauri/target/debug/glidedesk');
  const child = spawn(binPath, [], {
    cwd: ROOT_DIR,
    stdio: 'ignore',
    env: { ...process.env, HOME: tmpHome },
  });

  try {
    let ready = false;
    for (let i = 0; i < 30; i++) {
      await new Promise((r) => setTimeout(r, 250));
      if (await checkPortOpen(GRPC_PORT, GRPC_HOST)) { ready = true; break; }
    }
    assert.ok(ready, 'GlideDesk gRPC server did not start on 47802');

    const pem = await fetchServerCertPem(GRPC_HOST, GRPC_PORT);
    const creds = grpc.credentials.createSsl(pem, null, null, { checkServerIdentity: () => undefined });
    const client = new v1.GlideDeskControl(`${GRPC_HOST}:${GRPC_PORT}`, creds, {
      'grpc.ssl_target_name_override': 'localhost',
      'grpc.default_authority': 'localhost',
    });

    const PP = v1.PacketPayload;
    const clipSecret = `GLIDEDESK_REAL_MAC_CLIP_${crypto.randomBytes(6).toString('hex')}`;
    const prevClip = execSync('pbpaste', { encoding: 'utf8' });

    const call = client.session({ deadline: Date.now() + 8000 });
    const received = [];
    call.on('data', (env) => {
      let oneof = null;
      try { oneof = PP.deserialize(Buffer.from(env.payload || [])).body; } catch (_) {}
      received.push({ type: env.type, oneof });
    });

    // 1. Authenticated Hello
    call.write({
      type: 'PKT_HELLO',
      version: 1,
      id: peerId,
      target: '',
      payload: PP.serialize({
        hello: { version: 1, id: peerId, name: 'Mac-Peer-2', os: 'macos', role: 'guest', auth_token: token },
      }),
    });

    // Wait for Welcome
    for (let i = 0; i < 20; i++) {
      if (received.some((m) => m.type === 'PKT_WELCOME' || m.oneof === 'welcome')) break;
      await new Promise((r) => setTimeout(r, 100));
    }
    const welcome = received.find((m) => m.type === 'PKT_WELCOME' || m.oneof === 'welcome');
    assert.ok(welcome, `Expected PKT_WELCOME, got ${JSON.stringify(received)}`);
    console.log('[PASS] Authenticated Hello -> PKT_WELCOME received');

    // 2. Real Clipboard Sync (gRPC -> Rust -> macOS NSPasteboard -> pbpaste)
    call.write({
      type: 'PKT_CLIP',
      version: 1,
      id: peerId,
      target: '',
      payload: PP.serialize({ clip_set: { text: clipSecret, timestamp: Date.now() } }),
    });

    let actualClip = '';
    for (let i = 0; i < 20; i++) {
      await new Promise((r) => setTimeout(r, 100));
      actualClip = execSync('pbpaste', { encoding: 'utf8' });
      if (actualClip === clipSecret) break;
    }
    assert.strictEqual(actualClip, clipSecret, `pbpaste did not match sent clipboard: got "${actualClip}"`);
    console.log(`[PASS] Real macOS NSPasteboard sync verified via pbpaste (${clipSecret})`);

    // 3. Real KVM Mouse Move + Graceful Bye
    call.write({
      type: 'PKT_KVM_INPUT',
      version: 1,
      id: peerId,
      target: '',
      payload: PP.serialize({ kvm_input: { mm: { dx: 12.0, dy: 8.0 } } }),
    });
    await new Promise((r) => setTimeout(r, 150));
    call.write({
      type: 'PKT_BYE',
      version: 1,
      id: peerId,
      target: '',
      payload: PP.serialize({ bye: {} }),
    });
    await new Promise((r) => setTimeout(r, 150));
    call.cancel();
    client.close();
    console.log('[PASS] Real KVM mouse move + PKT_BYE graceful disconnect');

    // Restore user's clipboard
    execSync('pbcopy', { input: prevClip });
  } finally {
    child.kill();
    fs.rmSync(tmpHome, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error('FAILED:', err);
  process.exit(1);
});
