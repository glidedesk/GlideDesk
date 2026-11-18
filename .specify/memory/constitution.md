# GlideDesk Constitution

GlideDesk is a software KVM: one keyboard, mouse and clipboard across a desk of Macs, Windows PCs,
Linux machines and an Android phone. These principles are the ones the repository already enforces
in code and tests; they are written down here so a change can be judged against them instead of
against taste.

## Core Principles

### I. One source of truth per fact (NON-NEGOTIABLE)

Every fact has exactly one home and one writer. A second copy of the same fact is a bug even while
the two agree, because the day one path forgets to update it they disagree and nothing says which
one is right.

- State the person can see is **derived** where it can be: `stream.state` from `watching`,
  `kvm_state.paused` from `!kvm.ble && net.transport == "ble"`, `hub.connected`/`hub.name` from
  `phone` — all computed in `AppState::snapshot()`.
- A control that can change a fact calls the one function that owns it: `apply_sharing` is the only
  writer of `pc_screen.mode`, so the master switch, the mode buttons, the tray and a peer's
  `screen.ctl` cannot disagree.
- There are no "mirror" fields. `StreamState.share`, `KvmRuntimeState.linked`/`locked` and
  `set_client` were deleted rather than kept in step by hand.
- The same rule holds on the webview side: a page reads state, never a private copy of it.

*Test*: a fact with two writers is a test that fails when they diverge, or it is not done.

### II. The reference is the specification; divergence is recorded

The TwinDesk application (`TwinDesk/` at `88430cb6`) is the specification. If the Rust here and the
reference disagree, **the Rust is wrong** — unless the difference is written into
`src-tauri/src/mesh/README.md`'s divergence table with a reason a person can check.

The reference is read where it lives, not copied in. Its JavaScript core (`shared/mesh.js`,
`clipsync.js`, `kvm-edges.js`, `layout.js`) used to be vendored under `ui/shared/` as a second
implementation; it was removed, because two copies of one protocol are two things free to drift
while a test suite stays green. A module that has been ported keeps its conformance tests next to the
Rust (`mesh::tests`), and its comments name the reference file they came from.

A divergence is a decision, not drift: it names what diverges, why, and what it costs. Where the
reference's own design notes describe something this app does not do (`docs/mesh.md` on autojoin),
the documentation says so instead of describing the reference as if it were running here.

*Test*: every divergence row cites the module whose behaviour it replaces, and a reader can tell
which side is authoritative.

### III. Tests name the failure before they name the fix

Every behaviour change starts with the test that would have caught the bug, and that test's comment
says what went wrong — not what the code does:

```rust
// "When you switch" held the wrong way round: the copy was sent on crossing *back* here,
// and the comment promised the opposite. One rule now answers both gates.
fn clipboard_switch_holds_until_the_pointer_crosses() { … }
```

Rust unit tests live beside the module (`#[cfg(test)] mod tests`). A test that only restates the
implementation is not evidence; a test that would have failed before the change is.

### IV. The wire is additive, and the phone is a peer

The Android companion is a released peer with its own release cycle. Compatibility is a hard
constraint, not a preference (`docs/protocol.md`):

- Unknown keys are ignored and preserved (`WireMessage.extra`), never rejected.
- An absent key means the old behaviour, never `false` or empty.
- Optional fields are omitted, not sent as `null` (`skip_serializing_if`).
- A name, meaning or type never changes without a protocol version bump; renaming a key such as
  `edgeAt` or `batchId` needs both ends updated together, so it needs a reason and a release plan.
- Shipped constants are one number in three files, and a test compares them
  (`protocol::tests::constants_agree`).

### V. Default deny

Authorization is an allow-list. `auth_exempt()` contains the handshake and nothing else, and the
default-deny arm sits before the packet match, so a message type added later is protected without
anyone remembering to protect it. The same shape applies elsewhere: a file packet is checked against
the device it is addressed to, KVM input is injected only when mouse sharing, linkage and
"be driven" all say yes, and a phone hub action that needs hardware this build does not have returns
an error instead of reporting success.

*Test*: each newly added packet or command has a test that it is refused when the caller is not
entitled to it.

### VI. A constant must be enforced, and code with no reader is deleted

A limit nobody applies is a lie about what the backend does. `FILE_MAX_BYTES` is checked against a
batch's declared size; `MAX_PAYLOAD` is checked on every inbound frame; `CLIP_IMAGE_MAX_BYTES` on
every clipboard picture. A declared-but-unused value is either enforced or removed, never left
looking authoritative.

The same holds for code: an event nobody listens to, a command nobody invokes, a field nobody
reads, a module nothing loads — those are deleted, not wired up "just in case". Deletion requires
proof of unreachability (`research.md` R5: no `<script>`, no `require`, no dynamic reference, no
test that is still meant to run), and the proof goes in the commit that deletes it.

## Technology and platform constraints

- **Tauri v2 + asynchronous Rust** for the desktop; the webview renders and never owns a session,
  a socket or input injection. Sending pointer events through the webview would add latency to the
  thing the product is named for.
- **macOS, Windows and Linux all keep compiling.** A platform fix is `#[cfg]`-scoped and must not
  break the other two; `cargo check --all-targets` is the gate, and a platform-specific behaviour is
  exercised on that platform or recorded as a manual check.
- **The Android app is a real target**, not an illustration: its Kotlin is compiled by CI, and a
  wire change is not done until both ends agree.
- **Nothing leaves the network.** Pairing is local (a 6-digit code compared on two screens), the
  session is TLS with a pinned self-signed certificate, and no feature requires an account,
  a cloud service or telemetry.
- **GPL-3.0.** Every source file carries the copyright and licence header.

## Development workflow and quality gates

Spec-driven: `../specs/<feature>/{spec,plan,tasks}.md` before implementation (the feature directories
live beside the repository, one level above it), and `tasks.md` is the
record of what was done and why. A task's checkbox is ticked only when its test exists and passes.

Before a change is called finished, all of these pass:

| Gate | Command |
|---|---|
| Every target compiles | `cargo check --manifest-path src-tauri/Cargo.toml --all-targets` |
| Rust tests | `cargo test --manifest-path src-tauri/Cargo.toml` |
| The bridge agrees with the backend | `node scripts/verify-bridge-parity.js` |
| The webview's own suites | `npm run test:js` |
| The app builds | `npm run build` |

`verify-bridge-parity.js` is a contract gate, not a lint: it checks that every registered command is
invoked with the arguments the Rust expects, that every emitted event has a listener, and that every
state path the pages read resolves against a real struct. Its allow-lists are the only place a
violation may be tolerated, and each entry carries its reason in the file.

What cannot be automated is written down: a device-dependent check (a real phone, a real second
machine, a screen capture) is recorded in `../specs/<feature>/quickstart.md` as a manual step, with the
result, rather than assumed.

## Governance

This constitution supersedes local habit. A change that contradicts it needs the constitution
amended first, with the reason recorded here and the version bumped — otherwise the gates above are
the tie-breaker, and a failing gate is not "a known issue" but an unfinished change.

Reviews check compliance explicitly: which principle a change touches, which test proves it, and
which gate ran. Complexity must be justified by removing a duplicate or a bypass; "it might be
useful later" is not a justification, and unused code is deleted under Principle VI.

**Version**: 1.0.0 | **Ratified**: 2026-11-17 | **Last Amended**: 2026-11-17
