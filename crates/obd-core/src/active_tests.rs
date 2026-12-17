//! Active Tier-1 diagnostic session registry with server-side watchdog timers.
//!
//! Enforces:
//! - Maximum 1 active session per ECU at any time.
//! - Automatic watchdog cleanup (`ReturnControlToECU` / `StopRoutine` + Default Session `0x10 0x01`)
//!   even if the LLM client disconnects or forgets to call `stop_diagnostic_action`.
//! - Idempotent `stop_session` and `emergency_stop_all` cleanup.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use obd_protocol::{EcuAddress, UdsClient};
use obd_types::{DiagnosticActionService, ObdError, Result};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::audit::AuditLogger;

#[derive(Debug, Clone, Serialize)]
pub struct ActiveSessionSummary {
    pub session_id: String,
    pub ecu_id: String,
    pub action_id: String,
    pub action_name: String,
    pub service: String,
    pub identifier_hex: String,
    pub started_at_utc: String,
    pub max_duration_sec: u64,
    pub remaining_sec: u64,
    pub requires_extended_session: bool,
}

struct SessionEntry {
    session_id: String,
    ecu_id: String,
    addr: EcuAddress,
    action_id: String,
    action_name: String,
    service: DiagnosticActionService,
    identifier: u16,
    requires_extended_session: bool,
    started_at_utc: String,
    started_instant: Instant,
    max_duration_sec: u64,
    cancel: Arc<(Mutex<bool>, Condvar)>,
}

/// Thread-safe registry of live Tier-1 actuator / routine sessions with watchdog threads.
#[derive(Clone)]
pub struct ActiveTestRegistry {
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    uds: UdsClient,
    audit: Arc<AuditLogger>,
}

impl ActiveTestRegistry {
    pub fn new(uds: UdsClient, audit: Arc<AuditLogger>) -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            uds,
            audit,
        }
    }

    pub fn has_active_session_for_ecu(&self, ecu_id: &str) -> bool {
        let map = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.values().any(|s| s.ecu_id == ecu_id)
    }

    pub fn list_active(&self) -> Vec<ActiveSessionSummary> {
        let map = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.values().map(Self::summarize).collect()
    }

    fn summarize(entry: &SessionEntry) -> ActiveSessionSummary {
        let elapsed = entry.started_instant.elapsed().as_secs();
        let remaining = entry.max_duration_sec.saturating_sub(elapsed);
        ActiveSessionSummary {
            session_id: entry.session_id.clone(),
            ecu_id: entry.ecu_id.clone(),
            action_id: entry.action_id.clone(),
            action_name: entry.action_name.clone(),
            service: entry.service.as_str().to_string(),
            identifier_hex: format!("0x{:04X}", entry.identifier),
            started_at_utc: entry.started_at_utc.clone(),
            max_duration_sec: entry.max_duration_sec,
            remaining_sec: remaining,
            requires_extended_session: entry.requires_extended_session,
        }
    }

    /// Register a newly started session and spawn its server-side watchdog timer.
    #[allow(clippy::too_many_arguments)]
    pub fn register_session(
        &self,
        addr: EcuAddress,
        action_id: String,
        action_name: String,
        service: DiagnosticActionService,
        identifier: u16,
        requires_extended_session: bool,
        max_duration_sec: u64,
    ) -> Result<ActiveSessionSummary> {
        let mut map = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.values().any(|s| s.ecu_id == addr.ecu_id) {
            return Err(ObdError::Conflict(format!(
                "ECU '{}' already has an active diagnostic session. Stop it before starting another.",
                addr.ecu_id
            )));
        }

        let session_id = format!("act_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let cancel = Arc::new((Mutex::new(false), Condvar::new()));
        let entry = SessionEntry {
            session_id: session_id.clone(),
            ecu_id: addr.ecu_id.clone(),
            addr,
            action_id,
            action_name,
            service,
            identifier,
            requires_extended_session,
            started_at_utc: Utc::now().to_rfc3339(),
            started_instant: Instant::now(),
            max_duration_sec,
            cancel: Arc::clone(&cancel),
        };
        let summary = Self::summarize(&entry);
        map.insert(session_id.clone(), entry);
        drop(map);

        // Spawn server-side watchdog thread that auto-stops after `max_duration_sec`.
        let registry = self.clone();
        let watchdog_sid = session_id;
        thread::spawn(move || {
            let (lock, cvar) = &*cancel;
            let mut cancelled = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let timeout = Duration::from_secs(max_duration_sec);
            while !*cancelled {
                let (guard, wait_res) = cvar
                    .wait_timeout(cancelled, timeout)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cancelled = guard;
                if wait_res.timed_out() {
                    break;
                }
            }
            if !*cancelled {
                let _ = registry.stop_session_internal(&watchdog_sid, "watchdog_timeout");
            }
        });

        Ok(summary)
    }

    /// Stop a single active session (idempotent if already stopped or timed out).
    pub fn stop_session(&self, session_id: &str) -> Value {
        self.stop_session_internal(session_id, "user_or_assistant_stop")
    }

    /// Immediately stop all active sessions across all ECUs.
    pub fn emergency_stop_all(&self) -> Value {
        let session_ids: Vec<String> = {
            let map = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.keys().cloned().collect()
        };

        let mut results = Vec::new();
        for sid in session_ids {
            results.push(self.stop_session_internal(&sid, "emergency_stop_all"));
        }
        self.audit.log(
            "diagnostic_action_emergency_stop_all",
            json!({ "stopped_count": results.len() }),
        );
        json!({
            "stopped_count": results.len(),
            "results": results,
        })
    }

    fn stop_session_internal(&self, session_id: &str, reason: &str) -> Value {
        let removed = {
            let mut map = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.remove(session_id)
        };

        let Some(entry) = removed else {
            return json!({
                "session_id": session_id,
                "status": "already_stopped",
                "reason": reason,
            });
        };

        // Wake and cancel the watchdog thread cleanly.
        {
            let (lock, cvar) = &*entry.cancel;
            let mut cancelled = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *cancelled = true;
            cvar.notify_all();
        }

        let mut cleanup_steps = Vec::new();
        let stop_res = match entry.service {
            DiagnosticActionService::IoControl0x2f => {
                // 0x2F control_param 0x00 = ReturnControlToECU (always allowed by firewall)
                self.uds
                    .io_control(&entry.addr, entry.identifier, 0x00, &[], false)
            }
            DiagnosticActionService::Routine0x31 => {
                // 0x31 subfunction 0x02 = StopRoutine (always allowed by firewall)
                self.uds
                    .routine_control(&entry.addr, 0x02, entry.identifier, &[], false)
            }
        };
        match stop_res {
            Ok(raw) => cleanup_steps.push(json!({
                "step": "return_control_or_stop_routine",
                "ok": true,
                "raw_hex": raw,
            })),
            Err(err) => cleanup_steps.push(json!({
                "step": "return_control_or_stop_routine",
                "ok": false,
                "error": err.to_string(),
            })),
        }

        if entry.requires_extended_session {
            match self.uds.diagnostic_session_control(&entry.addr, 0x01) {
                Ok(raw) => cleanup_steps.push(json!({
                    "step": "return_default_session_0x10_0x01",
                    "ok": true,
                    "raw_hex": raw,
                })),
                Err(err) => cleanup_steps.push(json!({
                    "step": "return_default_session_0x10_0x01",
                    "ok": false,
                    "error": err.to_string(),
                })),
            }
        }

        self.audit.log(
            "diagnostic_action_stopped",
            json!({
                "session_id": entry.session_id,
                "ecu_id": entry.ecu_id,
                "action_id": entry.action_id,
                "reason": reason,
                "cleanup_steps": cleanup_steps,
            }),
        );

        json!({
            "session_id": entry.session_id,
            "ecu_id": entry.ecu_id,
            "action_id": entry.action_id,
            "status": "stopped",
            "reason": reason,
            "cleanup_steps": cleanup_steps,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock_transport::MockVehicleTransport;
    use obd_safety::SafetyFirewall;
    use obd_types::MockScenarioName;

    #[test]
    fn watchdog_auto_stops_session_after_timeout() {
        let transport: Arc<dyn obd_types::TransportAdapter> = Arc::new(MockVehicleTransport::new(
            MockScenarioName::NormalIdle,
            12.6,
        ));
        let uds = UdsClient::new(transport, SafetyFirewall::new(false));
        let dir = std::env::temp_dir().join(format!("obd_wd_test_{}", Uuid::new_v4().simple()));
        let audit = Arc::new(AuditLogger::new(&dir));
        let reg = ActiveTestRegistry::new(uds, audit);

        let addr = EcuAddress {
            ecu_id: "ecm".into(),
            bus: "hs_can".into(),
            tx_id: 0x7E0,
            rx_id: 0x7E8,
            extended_addressing: false,
            target_address: None,
            source_address: None,
        };

        let summary = reg
            .register_session(
                addr.clone(),
                "fan_test".into(),
                "Cooling Fan Test".into(),
                DiagnosticActionService::IoControl0x2f,
                0xF010,
                true,
                1,
            )
            .unwrap();
        assert_eq!(reg.list_active().len(), 1);
        // Second concurrent session on same ECU must fail
        assert!(
            reg.register_session(
                addr,
                "egr_test".into(),
                "EGR Test".into(),
                DiagnosticActionService::IoControl0x2f,
                0xF011,
                true,
                5,
            )
            .is_err()
        );

        thread::sleep(Duration::from_millis(1300));
        assert!(reg.list_active().is_empty());

        // Stopping an already timed-out session is idempotent
        let res = reg.stop_session(&summary.session_id);
        assert_eq!(res["status"], "already_stopped");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
