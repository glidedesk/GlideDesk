'use strict';
// Live probe: can a Node gRPC client on the Mac authenticate to the running Windows GlideDesk
// using the shared pairing secret stored in Windows' pairs.json (BEAM_AUTH_V1)?
const crypto = require('crypto');
const tls = require('tls');
const path = require('path');
const grpc = require('@grpc/grpc-js');
const protoLoader = require('@grpc/proto-loader');

const ROOT = path.resolve(__dirname, '../..');
const def = protoLoader.loadSync(path.join(ROOT, 'proto/glidedesk.proto'), {
  keepCase: true, longs: String, enums: String, defaults: true, oneofs: true,
});
const v1 = grpc.loadPackageDefinition(def).glidedesk.v1;
const PP = v1.PacketPayload;

const HOST = '100.118.154.106';
const PORT = 47802;
// Load the real shared BEAM token from the local copy of Windows' pairs.json.
// The token is the value both sides store as the shared secret — no human SAS needed.
const fs = require('fs');
const TOKEN_FILE = process.env.GLIDEDESK_TOKEN_FILE || '/tmp/gd-win-pairs-now.json';
function realToken() {
  const j = JSON.parse(fs.readFileSync(TOKEN_FILE, 'utf8'));
  const t = (j.paired && j.paired.token) || ((j.peers || []).find((x) => x.token));
  if (!t) throw new Error('no shared token in ' + TOKEN_FILE);
  return t;
}
const TOKEN = realToken();
const MAC_ID = process.env.GLIDEDESK_MAC_ID || 'developer’s mac mini'; // claimed id; token-only fallback auths regardless

function getPem() {
  return new Promise((res, rej) => {
    const s = tls.connect({ host: HOST, port: PORT, ALPNProtocols: ['h2'], rejectUnauthorized: false }, () => {
      const c = s.getPeerCertificate(true);
      const b64 = c.raw.toString('base64').match(/.{1,64}/g).join('\n');
      const pem = Buffer.from(`-----BEGIN CERTIFICATE-----\n${b64}\n-----END CERTIFICATE-----\n`);
      const fp = crypto.createHash('sha256').update(c.raw).digest('hex').toUpperCase();
      s.end();
      res({ pem, fp });
    });
    s.setTimeout(5000, () => { s.destroy(); rej(new Error('tls timeout')); });
    s.on('error', rej);
  });
}

(async () => {
  const { pem, fp } = await getPem();
  console.log('windows grpc fp =', fp);
  const creds = grpc.credentials.createSsl(pem, null, null, { checkServerIdentity: () => undefined });
  const client = new v1.GlideDeskControl(`${HOST}:${PORT}`, creds, {
    'grpc.ssl_target_name_override': 'localhost',
    'grpc.default_authority': 'localhost',
  });
  const call = client.session({ deadline: Date.now() + 10000 });
  let welcome = false;
  call.on('data', (env) => {
    let oneof = null;
    try { oneof = PP.deserialize(Buffer.from(env.payload || [])).body; } catch (_) {}
    console.log('<<', env.type, oneof ? JSON.stringify(oneof).slice(0, 240) : '');
    if (env.type === 'PKT_WELCOME' || oneof === 'welcome') welcome = true;
  });
  call.on('error', (e) => console.log('stream err', e.code, e.message));
  call.write({
    type: 'PKT_HELLO', version: 1, id: MAC_ID, target: '',
    payload: PP.serialize({ hello: { version: 1, id: MAC_ID, name: MAC_ID, os: 'mac', auth_token: TOKEN } }),
  });
  setTimeout(() => {
    console.log(welcome ? 'RESULT: AUTHENTICATED (PKT_WELCOME received)' : 'RESULT: NO WELCOME');
    client.close();
    process.exit(welcome ? 0 : 2);
  }, 6000);
})().catch((e) => { console.error('probe failed:', e.message); process.exit(1); });
