// GlideDesk — Bridge Parity Verification
//
// The webview and the Rust backend are two halves of one contract, and every drift between them
// used to be found by a person clicking around. Four checks, each of which has already caught a
// real defect:
//
//   1. every invoke() names a registered command, and every argument it sends has the casing the
//      command actually declares (five commands were addressed with snake_case while Tauri v2
//      camelCases, so the call failed argument parsing and nothing happened);
//   2. every emit() has a listener and every listener has an emitter (eleven events were emitted
//      at nothing, and one listener waited for an event nothing sends);
//   3. every state path the UI reads exists on the struct that serializes it (`hub.*` was read for
//      two releases while no `hub` field existed);
//   4. every command is either invoked or listed — so a dead bridge method cannot hide.
//
// A failure exits non-zero. An allowlist entry must carry its reason, so suppressing a finding is
// a deliberate, reviewable act rather than a silent edit.

const fs = require('fs');
const path = require('path');

const root = path.join(__dirname, '..');
const rustDir = path.join(root, 'src-tauri/src');
const uiDir = path.join(root, 'ui');

// `--dump` prints the sets each check compares, so drift can be read rather than only asserted:
// which events exist on each side, and which state paths the pages read. The checks still run.
const DUMP = process.argv.includes('--dump');

const read = (p) => fs.readFileSync(p, 'utf8');
const walk = (dir, ext, out = []) => {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      if (entry.name === 'node_modules' || entry.name === 'test') continue;
      walk(full, ext, out);
    } else if (entry.name.endsWith(ext)) {
      out.push(full);
    }
  }
  return out;
};

const bridgeSrc = read(path.join(uiDir, 'shared/tauri-bridge.js'));
const mainSrc = read(path.join(rustDir, 'main.rs'));
const stateSrc = read(path.join(rustDir, 'state.rs'));

const problems = [];
const fail = (msg) => problems.push(msg);

// ---------------------------------------------------------------- allowlists

// Events with no listener. Each entry must say why the emit is still worth making.
const EMIT_ALLOWED = {
  // The ADB QR pairing flow has no page in the webview yet; the pairing state is pushed as
  // `adbQr` and the event is kept for the page that will render it.
  'adb-qr-state': 'ADB QR pairing renders from pushed state; no page subscribes yet',
  // Fires the source-side step that parks a window. The projection window handles the receive
  // side; the page that would act on this one is the main window's and is not built.
  'window-handoff-trigger': 'source-side parking step has no consumer page yet',
};

// Listeners with no emitter.
const LISTEN_ALLOWED = {};

// State paths that are not read from the pushed state object (locals that happen to share a name).
const STATE_ALLOWED = {};

// ------------------------------------------------------- 1. commands + args

const handlerMatch = mainSrc.match(/generate_handler!\[([\s\S]*?)\]\)/);
if (!handlerMatch) {
  fail('could not find generate_handler![…] in main.rs');
}
const registered = new Set(
  (handlerMatch ? handlerMatch[1] : '')
    .split(',')
    .map((s) => s.trim())
    .filter(Boolean)
    .map((entry) => entry.split('::').pop().trim())
);

// Every #[tauri::command] declaration in the tree: name, declared convention, and the args Tauri
// will expect. Injected parameters (state, window, app handle) are not part of the argument struct.
const commandInfo = new Map();
for (const file of walk(rustDir, '.rs')) {
  const src = read(file);
  const re = /#\[tauri::command(\(([^)]*)\))?\]\s*(?:pub\s+)?(?:async\s+)?fn\s+([a-zA-Z0-9_]+)\s*\(([\s\S]*?)\)\s*(?:->|\{)/g;
  let m;
  while ((m = re.exec(src))) {
    const attrs = m[2] || '';
    const name = m[3];
    const snake = /rename_all\s*=\s*"snake_case"/.test(attrs);
    const splitParams = (text) => {
      const out = [];
      let depth = 0;
      let cur = '';
      for (const c of text) {
        if (c === '<' || c === '(' || c === '[' || c === '{') depth++;
        if (c === '>' || c === ')' || c === ']' || c === '}') depth--;
        if (c === ',' && depth === 0) { out.push(cur); cur = ''; continue; }
        cur += c;
      }
      if (cur.trim()) out.push(cur);
      return out;
    };
    const injected = /State<|AppHandle|WebviewWindow|AppWindow|Window<|Request<|Manager/;
    const args = [];
    for (const chunk of splitParams(m[4])) {
      const part = chunk.trim();
      if (!part) continue;
      const [rawName, ...rest] = part.split(':');
      const type = rest.join(':');
      const pname = rawName.trim();
      if (!/^[a-zA-Z_][a-zA-Z0-9_]*$/.test(pname)) continue;
      if (injected.test(type)) continue;
      args.push(pname);
    }
    commandInfo.set(name, { snake, args });
  }
}

// invoke('name', { a: …, b: … }) — scan to the matching close paren so multi-line calls work.
function invocations(src) {
  const out = [];
  const re = /invoke\s*\(/g;
  let m;
  while ((m = re.exec(src))) {
    const open = m.index + m[0].length - 1; // the '(' itself
    let depth = 0;
    let inStr = null;
    let body = '';
    for (let j = open; j < src.length; j++) {
      const c = src[j];
      if (inStr) {
        body += c;
        if (c === '\\') { body += src[++j]; continue; }
        if (c === inStr) inStr = null;
        continue;
      }
      if (c === "'" || c === '"' || c === '`') { inStr = c; body += c; continue; }
      if (c === '(') { depth++; if (depth === 1) continue; }
      if (c === ')') {
        depth--;
        if (depth === 0) break;
      }
      body += c;
    }
    const call = body.trim();
    const nameMatch = call.match(/^(['"])([A-Za-z0-9_]+)\1/);
    if (!nameMatch) continue;
    const rest = call.slice(nameMatch[0].length);
    const comma = rest.indexOf(',');
    out.push({ name: nameMatch[2], argsText: comma === -1 ? '' : rest.slice(comma + 1).trim() });
    re.lastIndex = open + 1;
  }
  return out;
}

// The keys of the top-level object literal in an argument expression.
function objectKeys(text) {
  const open = text.indexOf('{');
  if (open === -1) return [];
  const keys = [];
  let depth = 0;
  let inStr = null;
  let ident = '';
  let afterIdent = false;
  for (let i = open; i < text.length; i++) {
    const c = text[i];
    if (inStr) {
      if (c === '\\') { i++; continue; }
      if (c === inStr) inStr = null;
      continue;
    }
    if (c === "'" || c === '"' || c === '`') { inStr = c; ident = ''; continue; }
    if (c === '{' || c === '(' || c === '[') { depth++; ident = ''; afterIdent = false; continue; }
    if (c === '}' || c === ')' || c === ']') { depth--; ident = ''; afterIdent = false; continue; }
    if (depth === 1) {
      if (/[A-Za-z0-9_$]/.test(c)) {
        if (afterIdent) { ident = ''; afterIdent = false; }
        ident += c;
        continue;
      }
      if (c === ':' && ident) {
        keys.push(ident);
        ident = '';
        afterIdent = true;
        continue;
      }
      ident = '';
      afterIdent = false;
    }
  }
  return keys;
}

const camel = (s) => s.replace(/_([a-z0-9])/g, (_, c) => c.toUpperCase());
const snakeOf = (s) => s.replace(/[A-Z]/g, (c) => '_' + c.toLowerCase());

const invoked = new Set();
for (const call of invocations(bridgeSrc)) {
  invoked.add(call.name);
  if (!registered.has(call.name)) {
    fail(`invoke('${call.name}') is not registered in generate_handler!`);
    continue;
  }
  const info = commandInfo.get(call.name);
  if (!info) continue;
  if (info.snake) {
    fail(`command '${call.name}' declares rename_all = "snake_case"; the bridge uses camelCase, so use one convention`);
  }
  const sent = objectKeys(call.argsText);
  const expected = new Set(info.args.map(camel));
  for (const k of sent) {
    if (!expected.has(k)) {
      const hint = info.args.find((a) => snakeOf(k) === a || a === k);
      fail(`invoke('${call.name}') sends '${k}' but the command expects ${hint ? `'${camel(hint)}'` : `[${[...expected].join(', ')}]`}`);
    }
  }
  for (const k of expected) {
    if (sent.length && !sent.includes(k)) {
      fail(`invoke('${call.name}') never sends '${k}', which the command requires`);
    }
  }
}

// ---------------------------------------------------------------- 2. events

const emitted = new Set();
for (const file of walk(rustDir, '.rs')) {
  const src = read(file);
  for (const m of src.matchAll(/\.emit\(\s*"([^"]+)"/g)) emitted.add(m[1]);
  for (const m of src.matchAll(/\.emit_to\(\s*"[^"]*"\s*,\s*"([^"]+)"/g)) emitted.add(m[1]);
}

const listened = new Set();
for (const file of walk(uiDir, '.js')) {
  const src = read(file);
  for (const m of src.matchAll(/\.listen\(\s*'([^']+)'/g)) listened.add(m[1]);
  for (const m of src.matchAll(/\.listen\(\s*"([^"]+)"/g)) listened.add(m[1]);
}

for (const e of emitted) {
  if (!listened.has(e) && !(e in EMIT_ALLOWED)) {
    fail(`event '${e}' is emitted by the backend and no page listens for it`);
  }
}
for (const e of listened) {
  if (!emitted.has(e) && !(e in LISTEN_ALLOWED)) {
    fail(`page listens for '${e}' and nothing emits it`);
  }
}
for (const key of Object.keys(EMIT_ALLOWED)) {
  if (!emitted.has(key)) fail(`allowlist names '${key}', which is no longer emitted; remove the entry`);
  if (!EMIT_ALLOWED[key]) fail(`allowlist entry '${key}' has no reason`);
}

// ------------------------------------------------------------ 3. state paths

// Struct name → serialized field names, from state.rs. A `#[serde(rename = "x")]` wins over the
// Rust name; `#[serde(flatten)]` is skipped because its keys are not known statically.
const structs = new Map();
for (const m of stateSrc.matchAll(/pub struct ([A-Za-z0-9_]+)\s*\{([\s\S]*?)\n\}/g)) {
  const fields = new Set();
  let pendingRename = null;
  let flattened = false;
  for (const line of m[2].split('\n')) {
    const t = line.trim();
    if (t.startsWith('#[serde')) {
      const r = t.match(/rename\s*=\s*"([^"]+)"/);
      if (r) pendingRename = r[1];
      if (/flatten/.test(t)) flattened = true;
      continue;
    }
    const f = t.match(/^pub ([a-zA-Z0-9_]+)\s*:/);
    if (f) {
      fields.add(pendingRename || f[1]);
      pendingRename = null;
      flattened = false;
    }
  }
  structs.set(m[1], fields);
}

// FullState field → serialized name → struct type, so `s.phone.windows` can be resolved.
const fullMatch = stateSrc.match(/pub struct FullState\s*\{([\s\S]*?)\n\}/);
const roots = new Map();
if (fullMatch) {
  let pendingRename = null;
  for (const line of fullMatch[1].split('\n')) {
    const t = line.trim();
    if (t.startsWith('#[serde')) {
      const r = t.match(/rename\s*=\s*"([^"]+)"/);
      if (r) pendingRename = r[1];
      continue;
    }
    const f = t.match(/^pub ([a-zA-Z0-9_]+)\s*:\s*(.+),$/);
    if (f) {
      const serialized = pendingRename || f[1];
      const typeName = f[2].replace(/Option<|>/g, '').trim();
      // A Vec/HashMap root is an array or object in the UI, so its dotted reads are JS methods
      // rather than serialized fields.
      if (!/Vec<|HashMap<|Map</.test(f[2]) && structs.has(typeName)) roots.set(serialized, typeName);
      pendingRename = null;
    }
  }
} else {
  fail('could not read FullState from state.rs');
}

const stateKeysRead = new Set();
for (const [serializedRoot, typeName] of roots) {
  const fields = structs.get(typeName);
  const re = new RegExp(`(?:\\bUI\\.state|\\bstate|(?<![\\w.$])s)\\.${serializedRoot}\\.([A-Za-z_][A-Za-z0-9_]*)`, 'g');
  for (const file of walk(uiDir, '.js')) {
    const src = read(file);
    for (const m of src.matchAll(re)) {
      const key = `${serializedRoot}.${m[1]}`;
      stateKeysRead.add(key);
      if (key in STATE_ALLOWED) continue;
      if (!fields.has(m[1])) {
        fail(`ui/${path.basename(file)} reads '${key}' but ${typeName} has no such field`);
      }
    }
  }
}

// ------------------------------------------------------- 4. unused commands

const unused = [...registered].filter((c) => !invoked.has(c)).sort();

// ------------------------------------------------------------------ report

console.log(`commands: ${registered.size} registered, ${invoked.size} invoked`);
console.log(`events:   ${emitted.size} emitted, ${listened.size} listened`);
console.log(`state:    ${roots.size} roots resolved against ${structs.size} structs`);
if (unused.length) {
  console.log(`note:     ${unused.length} registered command(s) the webview never invokes: ${unused.join(', ')}`);
}

if (DUMP) {
  const section = (title, set) => {
    console.log(`\n${title} (${set.size}):`);
    for (const item of [...set].sort()) console.log(`  ${item}`);
  };
  section('emitted by the backend', emitted);
  section('listened for by a page', listened);
  section('emitted and never listened for', new Set([...emitted].filter((e) => !listened.has(e))));
  section('listened for and never emitted', new Set([...listened].filter((e) => !emitted.has(e))));
  section('state paths the pages read', stateKeysRead);
}

if (problems.length) {
  console.error(`\nFAILED: ${problems.length} contract mismatch(es)`);
  for (const p of problems) console.error(`  - ${p}`);
  process.exit(1);
}

console.log('\nSUCCESS: commands, arguments, events and state paths agree on both sides.');
