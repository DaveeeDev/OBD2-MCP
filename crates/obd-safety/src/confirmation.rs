//! Single-use TTL confirmation token gate for warned/active two-step actions.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use obd_types::{ObdError, Result};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone)]
struct PendingToken {
    action_type: String,
    scope: String,
    expires_at: Instant,
    metadata: Value,
}

/// Token issued during `prepare_*` and consumed once in the execute call.
#[derive(Debug, Clone, Serialize)]
pub struct IssuedToken {
    pub token: String,
    pub action_type: String,
    pub scope: String,
    pub expires_in_sec: u64,
}

/// Thread-safe single-use confirmation token manager.
pub struct ConfirmationGate {
    ttl: Duration,
    tokens: Mutex<HashMap<String, PendingToken>>,
}

const MAX_PENDING_TOKENS: usize = 256;

impl ConfirmationGate {
    pub fn new(ttl_sec: u64) -> Self {
        Self {
            ttl: Duration::from_secs(ttl_sec.clamp(10, 3600)),
            tokens: Mutex::new(HashMap::new()),
        }
    }

    pub fn issue(&self, action_type: &str, scope: &str, metadata: Value) -> IssuedToken {
        let token_str = format!("cfm_{}", Uuid::new_v4().simple());
        let mut guard = self
            .tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        guard.retain(|_, v| v.expires_at > now);
        while guard.len() >= MAX_PENDING_TOKENS {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, v)| v.expires_at)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&oldest_key);
            } else {
                break;
            }
        }
        let expires_at = now.checked_add(self.ttl).unwrap_or(now);
        guard.insert(
            token_str.clone(),
            PendingToken {
                action_type: action_type.to_string(),
                scope: scope.to_string(),
                expires_at,
                metadata,
            },
        );
        IssuedToken {
            token: token_str,
            action_type: action_type.to_string(),
            scope: scope.to_string(),
            expires_in_sec: self.ttl.as_secs(),
        }
    }

    pub fn verify_and_consume(
        &self,
        token: &str,
        expected_action_type: &str,
        expected_scope: &str,
    ) -> Result<Value> {
        let mut guard = self
            .tokens
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        let entry = guard.remove(token).ok_or_else(|| {
            ObdError::Confirmation(
                "Invalid or already consumed confirmation token. Run the prepare step first."
                    .into(),
            )
        })?;
        if entry.expires_at <= now {
            return Err(ObdError::Confirmation(
                "Confirmation token expired. Re-run the prepare step and confirm with the user."
                    .into(),
            ));
        }
        if entry.action_type != expected_action_type || entry.scope != expected_scope {
            return Err(ObdError::Confirmation(format!(
                "Confirmation token scope mismatch (expected {expected_action_type}/{expected_scope}, got {}/{}).",
                entry.action_type, entry.scope
            )));
        }
        Ok(entry.metadata)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn token_is_single_use_and_scope_checked() {
        let gate = ConfirmationGate::new(60);
        let issued = gate.issue("clear_dtcs", "ecm", json!({"dtc_count": 2}));
        // Wrong scope fails and consumes token
        assert!(
            gate.verify_and_consume(&issued.token, "clear_dtcs", "cem")
                .is_err()
        );

        let issued2 = gate.issue("clear_dtcs", "ecm", json!({"dtc_count": 1}));
        let meta = gate
            .verify_and_consume(&issued2.token, "clear_dtcs", "ecm")
            .unwrap();
        assert_eq!(meta["dtc_count"], 1);
        // Second use rejected
        assert!(
            gate.verify_and_consume(&issued2.token, "clear_dtcs", "ecm")
                .is_err()
        );
    }
}
