// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// BEAM_AUTH_V1 authentication for gRPC sessions — default-deny, mirrors hello/welcome.

use std::sync::Arc;
use parking_lot::RwLock;

use crate::network::PendingPairSession;
use crate::state::{tokens_match, AppState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthOutcome {
    Authenticated(String),
    Unauthenticated,
    Rejected(String),
}

pub fn verify_beam_token(
    token: &str,
    expected_fingerprint: &str,
    state: &AppState,
    pending_pair: &Arc<RwLock<Option<PendingPairSession>>>,
) -> AuthOutcome {
    {
        let guard = pending_pair.read();
        if let Some(ref pair) = *guard {
            if pair.role == "host" && !pair.peer_id.is_empty() {
                return AuthOutcome::Unauthenticated;
            }
        }
    }

    let (stored_token, stored_fp, paired_id) = {
        let s = state.inner.read();
        match s.paired.as_ref() {
            Some(p) => (p.token.clone(), p.tls_fingerprint.clone(), p.mac_id.clone()),
            None => (None, None, String::new()),
        }
    };

    if let Some(expected_token) = stored_token {
        if !expected_token.is_empty() {
            if !tokens_match(&expected_token, token) {
                return AuthOutcome::Rejected("token mismatch".to_string());
            }
            let fp_match = stored_fp
                .as_deref()
                .map(|fp| {
                    let clean = fp.replace(':', "").to_uppercase();
                    let expected = expected_fingerprint.replace(':', "").to_uppercase();
                    expected.is_empty() || clean == expected
                })
                .unwrap_or(true);
            if fp_match {
                return AuthOutcome::Authenticated(paired_id);
            }
            return AuthOutcome::Rejected(format!(
                "fingerprint mismatch: expected {}",
                expected_fingerprint
            ));
        }
    }

    AuthOutcome::Unauthenticated
}

pub fn strip_beam_prefix(token: &str) -> &str {
    token
        .strip_prefix("BEAM_AUTH_V1:")
        .and_then(|s| s.split(':').next())
        .unwrap_or(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::PairedPeer;

    #[test]
    fn verify_beam_token_unauthenticated_when_no_paired_peer() {
        let state = AppState::new();
        let pending = Arc::new(RwLock::new(None));
        assert_eq!(
            verify_beam_token("BEAM_AUTH_V1:abc:123", "123", &state, &pending),
            AuthOutcome::Unauthenticated
        );
    }

    #[test]
    fn verify_beam_token_accepts_matching_secret_and_fp() {
        let state = AppState::new();
        {
            let mut s = state.inner.write();
            s.paired = Some(PairedPeer {
                mac_id: "peer-1".to_string(),
                mac_name: "Peer 1".to_string(),
                os: "macos".to_string(),
                address: None,
                token: Some("BEAM_AUTH_V1:secret123:aabbcc".to_string()),
                tls_fingerprint: Some("AA:BB:CC".to_string()),
            });
        }
        let pending = Arc::new(RwLock::new(None));
        assert_eq!(
            verify_beam_token("BEAM_AUTH_V1:secret123:aabbcc", "AA:BB:CC", &state, &pending),
            AuthOutcome::Authenticated("peer-1".to_string())
        );
    }

    #[test]
    fn verify_beam_token_rejects_wrong_secret() {
        let state = AppState::new();
        {
            let mut s = state.inner.write();
            s.paired = Some(PairedPeer {
                mac_id: "peer-1".to_string(),
                mac_name: "Peer 1".to_string(),
                os: "macos".to_string(),
                address: None,
                token: Some("BEAM_AUTH_V1:secret123:aabbcc".to_string()),
                tls_fingerprint: Some("AA:BB:CC".to_string()),
            });
        }
        let pending = Arc::new(RwLock::new(None));
        assert_eq!(
            verify_beam_token("BEAM_AUTH_V1:wrong:aabbcc", "AA:BB:CC", &state, &pending),
            AuthOutcome::Rejected("token mismatch".to_string())
        );
    }
}
