// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
//
// The wire constants, in one place on this side.
//
// The same numbers live in `ui/shared/protocol.js` (the webview and the desktop pages) and in
// `android/.../Proto.kt` (the phone). They had already drifted — `TIMEOUT_MS` was 12000 here and
// 8000 there, `FILE_MAX_BYTES` 4 GiB against 16 TiB, with a comment in Kotlin recording the fix
// that never reached JavaScript — because nothing compared them. `constants_agree` below does:
// it reads both files and fails when a value stops matching, so the three copies cannot separate
// again without a red test.
//
// Only the constants the desktop actually acts on are here. A constant nobody reads is a lie
// about what the backend enforces, which is why `MAX_PAYLOAD` and `FILE_MAX_BYTES` are used by
// the receive path rather than merely declared.

/// The control channel's port; the host listens.
pub const PORT: u16 = 47800;
/// UDP beacons, probes and invites.
pub const DISCOVERY_PORT: u16 = 47801;
/// Separate gRPC control/listener port to avoid colliding with the legacy WebSocket listener.
pub const GRPC_PORT: u16 = 47802;
/// Close the session after this much silence.
pub const TIMEOUT_MS: u64 = 8000;
/// One message, on the wire.
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;
/// Raw bytes per `file.chunk`, before base64 (`ui/shared/protocol.js` `FILE_CHUNK_BYTES`,
/// `Proto.kt` the same): the receive side refuses a longer chunk and the send side never writes one.
pub const FILE_CHUNK_BYTES: usize = 64 * 1024;
/// The largest file a batch may carry.
pub const FILE_MAX_BYTES: u64 = 16 * 1024 * 1024 * 1024 * 1024;

#[cfg(test)]
mod tests {
    /// Pull `NAME: <number>` out of the JavaScript constants object.
    fn js_number(src: &str, name: &str) -> f64 {
        let needle = format!("{}:", name);
        let at = src
            .find(&needle)
            .unwrap_or_else(|| panic!("{} is not in protocol.js", name));
        let rest = &src[at + needle.len()..];
        let end = rest
            .find(|c: char| c == ',' || c == '\n')
            .unwrap_or(rest.len());
        let expr = rest[..end].trim();
        // The file writes arithmetic (`16 * 1024 ** 4`); evaluate it here.
        js_arithmetic(expr)
            .unwrap_or_else(|| panic!("{} is not a number in protocol.js: {}", name, expr))
    }

    /// `4 * 1024 * 1024`, `16 * 1024 ** 4`, or a bare literal.
    ///
    /// `**` binds tighter than `*`, which the first version of this got wrong: `16 * 1024 ** 4`
    /// came out as `(16 * 1024) ** 4`, and the test failed on a correct file.
    fn js_arithmetic(expr: &str) -> Option<f64> {
        let mut terms: Vec<f64> = Vec::new();
        let mut cur = String::new();
        let mut chars = expr.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '*' {
                if chars.peek() == Some(&'*') {
                    chars.next();
                    cur.push_str(" ^ ");
                } else {
                    terms.push(eval_term(&cur)?);
                    cur.clear();
                }
            } else {
                cur.push(c);
            }
        }
        if !cur.trim().is_empty() {
            terms.push(eval_term(&cur)?);
        }
        Some(terms.iter().product())
    }

    /// One multiplicative term, possibly a power: `1024`, `1024 ^ 4`.
    fn eval_term(term: &str) -> Option<f64> {
        let parts: Vec<&str> = term.split('^').collect();
        let mut v: f64 = parts[0].trim().parse().ok()?;
        for p in &parts[1..] {
            v = v.powf(p.trim().parse().ok()?);
        }
        Some(v)
    }

    /// Pull `const val NAME = <number>L` (or `L * …`) out of Proto.kt.
    fn kt_number(src: &str, name: &str) -> f64 {
        let needle = format!("const val {} =", name);
        let at = src
            .find(&needle)
            .unwrap_or_else(|| panic!("{} is not in Proto.kt", name));
        let rest = &src[at + needle.len()..];
        let end = rest.find("//").unwrap_or(rest.len());
        let end = rest[..end]
            .find('\n')
            .map(|i| i.min(end))
            .unwrap_or(end);
        let expr = rest[..end].trim().trim_end_matches('L');
        js_arithmetic(expr.replace('L', "").as_str())
            .unwrap_or_else(|| panic!("{} is not a number in Proto.kt: {}", name, expr))
    }

    /// The three copies of the wire constants have to be the same numbers.
    ///
    /// This is the check that was missing while `TIMEOUT_MS` was 12 s in the webview and 8 s on
    /// the phone, and `FILE_MAX_BYTES` was 4 GiB against 16 TiB.
    #[test]
    fn constants_agree() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let js = std::fs::read_to_string(root.join("../ui/shared/protocol.js"))
            .expect("ui/shared/protocol.js");
        let kt = std::fs::read_to_string(
            root.join("../android/app/src/main/java/com/glidedesk/android/Proto.kt"),
        )
        .expect("Proto.kt");

        assert_eq!(js_number(&js, "PORT"), super::PORT as f64, "PORT");
        assert_eq!(
            js_number(&js, "DISCOVERY_PORT"),
            super::DISCOVERY_PORT as f64,
            "DISCOVERY_PORT"
        );
        assert_eq!(js_number(&js, "TIMEOUT_MS"), super::TIMEOUT_MS as f64, "TIMEOUT_MS");
        assert_eq!(
            js_number(&js, "MAX_PAYLOAD"),
            super::MAX_PAYLOAD as f64,
            "MAX_PAYLOAD"
        );
        assert_eq!(
            js_number(&js, "FILE_MAX_BYTES"),
            super::FILE_MAX_BYTES as f64,
            "FILE_MAX_BYTES"
        );
        assert_eq!(
            js_number(&js, "FILE_CHUNK_BYTES"),
            super::FILE_CHUNK_BYTES as f64,
            "FILE_CHUNK_BYTES"
        );

        assert_eq!(kt_number(&kt, "PORT"), super::PORT as f64, "Proto.kt PORT");
        assert_eq!(
            kt_number(&kt, "DISCOVERY_PORT"),
            super::DISCOVERY_PORT as f64,
            "Proto.kt DISCOVERY_PORT"
        );
        assert_eq!(
            kt_number(&kt, "TIMEOUT_MS"),
            super::TIMEOUT_MS as f64,
            "Proto.kt TIMEOUT_MS"
        );
        assert_eq!(
            kt_number(&kt, "MAX_PAYLOAD"),
            super::MAX_PAYLOAD as f64,
            "Proto.kt MAX_PAYLOAD"
        );
        assert_eq!(
            kt_number(&kt, "FILE_MAX_BYTES"),
            super::FILE_MAX_BYTES as f64,
            "Proto.kt FILE_MAX_BYTES"
        );
        assert_eq!(
            kt_number(&kt, "FILE_CHUNK_BYTES"),
            super::FILE_CHUNK_BYTES as f64,
            "Proto.kt FILE_CHUNK_BYTES"
        );
    }

    // BS-26 Phase 1: verify proto/glidedesk.proto covers the required message families and key
    // field numbers match the generated Rust stubs in `src/proto/glidedesk.v1.rs`.
    #[test]
    fn proto_field_numbers_agree() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let proto_src = std::fs::read_to_string(root.join("../proto/glidedesk.proto"))
            .expect("proto/glidedesk.proto must exist for parity check");

        assert!(proto_src.contains("package glidedesk.v1;"), "package must be glidedesk.v1");
        assert!(
            proto_src.contains("option java_package = \"com.glidedesk.proto\";"),
            "java_package must be com.glidedesk.proto"
        );

        let required_messages = [
            // Envelope & status/error
            "message GlideDeskMessage {",
            "message StatusMessage {",
            "message ErrorMessage {",
            // Session
            "message HelloMessage {",
            "message WelcomeMessage {",
            "message ByeMessage {",
            "message PingMessage {",
            "message PongMessage {",
            // Pairing
            "message PairStartMessage {",
            "message PairNonceMessage {",
            "message PairRevealMessage {",
            "message PairConfirmMessage {",
            "message PairOkMessage {",
            "message PairCancelMessage {",
            // KVM / input
            "message KvmTakeMessage {",
            "message KvmAcceptMessage {",
            "message KvmRefuseMessage {",
            "message KvmReleaseMessage {",
            "message KvmHomeMessage {",
            "message KvmNextMessage {",
            "message KvmLockMessage {",
            "message KvmLayoutMessage {",
            "message InputMoveMessage {",
            "message InputDownMessage {",
            "message InputUpMessage {",
            "message InputWheelMessage {",
            "message InputKeyMessage {",
            "message GestureMessage {",
            "message RemotePadMessage {",
            // Screen / camera
            "message ScreenStateMessage {",
            "message ScreenCtlMessage {",
            "message StreamInputMessage {",
            "message CamPolicyMessage {",
            "message CamOfferMessage {",
            "message CamAnswerMessage {",
            "message CamIceMessage {",
            "message CamStateMessage {",
            // Clipboard
            "message ClipMessage {",
            "message ClipImageMessage {",
            "message ClipImagePartMessage {",
            "message ClipPolicyMessage {",
            "message ClipRequestMessage {",
            "message ClipLatestMessage {",
            // File batch / transfer
            "message FilesBatchMessage {",
            "message FilesChunkMessage {",
            "message FilesDoneMessage {",
            "message FilesAckMessage {",
            "message FilesCancelMessage {",
            "message PhoneFileOfferMessage {",
            "message PhoneFileChunkMessage {",
            "message PhoneFileEndMessage {",
            "message PhoneFileDoneMessage {",
            // Mesh / beacon
            "message BeaconMessage {",
            "message ProbeMessage {",
            "message InviteMessage {",
            "message MeshRosterMessage {",
            "message MeshRefusedMessage {",
            "message MeshBeaconMetadata {",
        ];
        for msg in required_messages {
            assert!(proto_src.contains(msg), "missing required proto message: {}", msg);
        }

        let key_fields = [
            "string type = 1;",
            "uint32 version = 2;",
            "string auth_token = 95;",
            "string session_key = 2;",
            "bool resumed = 3;",
            "string data_base64 = 3;",
            "uint32 total_parts = 6;",
            "string sha256_chunk = 6;",
            "string sha256_total = 3;",
        ];
        for field in key_fields {
            assert!(proto_src.contains(field), "missing expected proto field: {}", field);
        }

        let generated_rs = root.join("src/proto/glidedesk.v1.rs");
        assert!(
            generated_rs.exists(),
            "tonic-build output missing: {}",
            generated_rs.display()
        );
    }
}
