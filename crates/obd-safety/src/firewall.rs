//! Hardcoded, non-overridable default-deny protocol firewall (Layer 4).
//!
//! Every outbound OBD II and UDS payload MUST pass through `SafetyFirewall`
//! before touching any `TransportAdapter`.

use std::sync::Arc;

use obd_types::{ObdError, Result};
use serde::Serialize;

const OBD2_READ_MODES: &[u8] = &[0x01, 0x02, 0x03, 0x06, 0x07, 0x09, 0x0A];
const OBD2_CLEAR_DTC_MODE: u8 = 0x04;

const UDS_SESSION_CONTROL: u8 = 0x10;
const UDS_ALLOWED_SESSIONS: &[u8] = &[0x01, 0x03];
const UDS_CLEAR_DTC_SERVICE: u8 = 0x14;
const UDS_READ_DTC_SERVICE: u8 = 0x19;
const UDS_ALLOWED_READ_DTC_SUBS: &[u8] = &[0x01, 0x02, 0x04, 0x06, 0x0A];
const UDS_READ_DID_SERVICE: u8 = 0x22;
const UDS_IO_CONTROL_SERVICE: u8 = 0x2F;
const UDS_ROUTINE_CONTROL_SERVICE: u8 = 0x31;
const UDS_TESTER_PRESENT_SERVICE: u8 = 0x3E;

const UDS_PERMANENTLY_BLOCKED: &[(u8, &str)] = &[
    (0x11, "ECUReset"),
    (0x23, "ReadMemoryByAddress"),
    (0x27, "SecurityAccess"),
    (0x28, "CommunicationControl"),
    (0x2E, "WriteDataByIdentifier"),
    (0x34, "RequestDownload"),
    (0x35, "RequestUpload"),
    (0x36, "TransferData"),
    (0x37, "RequestTransferExit"),
    (0x3D, "WriteMemoryByAddress"),
    (0x85, "ControlDTCSetting"),
];

/// Audit decision emitted by `SafetyFirewall` for every inspected frame.
#[derive(Debug, Clone, Serialize)]
pub struct FirewallDecision {
    pub allowed: bool,
    pub protocol: String,
    pub service_id: u8,
    pub tier: String,
    pub reason: String,
}

type AuditCallback = Arc<dyn Fn(&FirewallDecision, &str) + Send + Sync>;

/// Hardcoded default-deny protocol firewall.
#[derive(Clone)]
pub struct SafetyFirewall {
    allow_clear_dtcs: bool,
    on_decision: Option<AuditCallback>,
}

impl SafetyFirewall {
    pub fn new(allow_clear_dtcs: bool) -> Self {
        Self {
            allow_clear_dtcs,
            on_decision: None,
        }
    }

    #[must_use]
    pub fn with_audit_hook<F>(mut self, hook: F) -> Self
    where
        F: Fn(&FirewallDecision, &str) + Send + Sync + 'static,
    {
        self.on_decision = Some(Arc::new(hook));
        self
    }

    pub fn allow_clear_dtcs(&self) -> bool {
        self.allow_clear_dtcs
    }

    fn emit(&self, decision: &FirewallDecision, target: &str) {
        if let Some(cb) = &self.on_decision {
            cb(decision, target);
        }
    }

    fn reject(
        &self,
        protocol: &str,
        service_id: u8,
        target: &str,
        reason: &str,
        message: impl Into<String>,
    ) -> ObdError {
        let decision = FirewallDecision {
            allowed: false,
            protocol: protocol.to_string(),
            service_id,
            tier: "blocked".to_string(),
            reason: reason.to_string(),
        };
        self.emit(&decision, target);
        ObdError::SafetyBlocked {
            message: message.into(),
            reason: reason.to_string(),
        }
    }

    /// Inspect an outbound SAE J1979 OBD II frame.
    pub fn inspect_obd2(
        &self,
        payload: &[u8],
        target: &str,
        clear_authorized: bool,
    ) -> Result<FirewallDecision> {
        let Some(&mode) = payload.first() else {
            return Err(self.reject(
                "obd2",
                0x00,
                target,
                "empty_payload",
                "Empty OBD II payload was blocked.",
            ));
        };

        if OBD2_READ_MODES.contains(&mode) {
            let decision = FirewallDecision {
                allowed: true,
                protocol: "obd2".into(),
                service_id: mode,
                tier: "tier0_read".into(),
                reason: format!("allowed_obd2_read_mode_0x{mode:02X}"),
            };
            self.emit(&decision, target);
            return Ok(decision);
        }

        if mode == OBD2_CLEAR_DTC_MODE {
            if !self.allow_clear_dtcs {
                return Err(self.reject(
                    "obd2",
                    mode,
                    target,
                    "clear_dtcs_disabled_by_config",
                    "OBD Mode 0x04 (Clear DTCs) is disabled. Set `safety.allow_clear_dtcs: true` in `config/server.yaml` to enable it.",
                ));
            }
            if !clear_authorized {
                return Err(self.reject(
                    "obd2",
                    mode,
                    target,
                    "clear_dtcs_missing_confirmation",
                    "OBD Mode 0x04 (Clear DTCs) was blocked without a valid two-step confirmation and prior backup.",
                ));
            }
            let decision = FirewallDecision {
                allowed: true,
                protocol: "obd2".into(),
                service_id: mode,
                tier: "tier1_optin_clear".into(),
                reason: "allowed_obd2_clear_with_confirmation".into(),
            };
            self.emit(&decision, target);
            return Ok(decision);
        }

        Err(self.reject(
            "obd2",
            mode,
            target,
            "obd2_mode_not_in_allowlist",
            format!("OBD II Mode 0x{mode:02X} is not in the read-only allowlist and was blocked."),
        ))
    }

    /// Inspect an outbound ISO 14229-1 UDS frame.
    pub fn inspect_uds(
        &self,
        payload: &[u8],
        target: &str,
        clear_authorized: bool,
        tier1_authorized: bool,
    ) -> Result<FirewallDecision> {
        let Some(&sid) = payload.first() else {
            return Err(self.reject(
                "uds",
                0x00,
                target,
                "empty_payload",
                "Empty UDS payload was blocked.",
            ));
        };

        // Explicit permanent blocklist check (defense in depth on top of default-deny).
        if let Some((_, name)) = UDS_PERMANENTLY_BLOCKED.iter().find(|(s, _)| *s == sid) {
            return Err(self.reject(
                "uds",
                sid,
                target,
                "permanently_blocked_coding_or_flashing",
                format!(
                    "UDS service 0x{sid:02X} ({name}) is permanently blocked (coding, writing, flashing, and security unlocks are prohibited)."
                ),
            ));
        }

        // Session Control (0x10): Default (0x01) & Extended (0x03) only; Programming (0x02) permanently blocked.
        if sid == UDS_SESSION_CONTROL {
            if payload.len() != 2 {
                return Err(self.reject(
                    "uds",
                    sid,
                    target,
                    "invalid_session_payload",
                    "UDS 0x10 requires exactly 2 bytes (SID + sub-function).",
                ));
            }
            let Some(&raw_sub) = payload.get(1) else {
                return Err(self.reject(
                    "uds",
                    sid,
                    target,
                    "missing_session_subfunction",
                    "UDS 0x10 without a sub-function was blocked.",
                ));
            };
            let sub = raw_sub & 0x7F;
            if sub == 0x02 {
                return Err(self.reject(
                    "uds",
                    sid,
                    target,
                    "programming_session_permanently_blocked",
                    "UDS 0x10 0x02 (ProgrammingSession) is permanently blocked.",
                ));
            }
            if !UDS_ALLOWED_SESSIONS.contains(&sub) {
                return Err(self.reject(
                    "uds",
                    sid,
                    target,
                    "session_subfunction_not_in_allowlist",
                    format!(
                        "UDS 0x10 sub-function 0x{sub:02X} is not allowed (only 0x01 Default and 0x03 Extended are permitted)."
                    ),
                ));
            }
            let decision = FirewallDecision {
                allowed: true,
                protocol: "uds".into(),
                service_id: sid,
                tier: "tier0_read".into(),
                reason: format!("allowed_uds_session_0x{sub:02X}"),
            };
            self.emit(&decision, target);
            return Ok(decision);
        }

        // Read-only UDS services: 0x19, 0x22, 0x3E
        if matches!(
            sid,
            UDS_READ_DTC_SERVICE | UDS_READ_DID_SERVICE | UDS_TESTER_PRESENT_SERVICE
        ) {
            if sid == UDS_READ_DTC_SERVICE {
                let Some(&raw_sub) = payload.get(1) else {
                    return Err(self.reject(
                        "uds",
                        sid,
                        target,
                        "missing_read_dtc_subfunction",
                        "UDS 0x19 without a sub-function was blocked.",
                    ));
                };
                let sub = raw_sub & 0x7F;
                if !UDS_ALLOWED_READ_DTC_SUBS.contains(&sub) {
                    return Err(self.reject(
                        "uds",
                        sid,
                        target,
                        "read_dtc_subfunction_not_in_allowlist",
                        format!("UDS 0x19 sub-function 0x{sub:02X} is not in the read allowlist."),
                    ));
                }
            }
            if sid == UDS_READ_DID_SERVICE
                && (payload.len() < 3 || !(payload.len() - 1).is_multiple_of(2))
            {
                return Err(self.reject(
                    "uds",
                    sid,
                    target,
                    "invalid_read_did_payload",
                    "UDS 0x22 requires one or more 2-byte DIDs.",
                ));
            }
            if sid == UDS_TESTER_PRESENT_SERVICE {
                let valid_tp = payload.len() == 2
                    && payload
                        .get(1)
                        .is_some_and(|&sub| matches!(sub, 0x00 | 0x80));
                if !valid_tp {
                    return Err(self.reject(
                        "uds",
                        sid,
                        target,
                        "invalid_tester_present_payload",
                        "UDS 0x3E requires exactly 2 bytes with sub-function 0x00 (or 0x80).",
                    ));
                }
            }
            let decision = FirewallDecision {
                allowed: true,
                protocol: "uds".into(),
                service_id: sid,
                tier: "tier0_read".into(),
                reason: format!("allowed_uds_read_0x{sid:02X}"),
            };
            self.emit(&decision, target);
            return Ok(decision);
        }

        // Opt-in ClearDiagnosticInformation (0x14)
        if sid == UDS_CLEAR_DTC_SERVICE {
            if payload.len() != 4 {
                return Err(self.reject(
                    "uds",
                    sid,
                    target,
                    "invalid_clear_dtc_payload",
                    "UDS 0x14 (ClearDiagnosticInformation) requires exactly 4 bytes (SID + 3-byte DTC group).",
                ));
            }
            if !self.allow_clear_dtcs {
                return Err(self.reject(
                    "uds",
                    sid,
                    target,
                    "clear_dtcs_disabled_by_config",
                    "UDS 0x14 (ClearDiagnosticInformation) is disabled. Set `safety.allow_clear_dtcs: true` in `config/server.yaml` to enable it.",
                ));
            }
            if !clear_authorized {
                return Err(self.reject(
                    "uds",
                    sid,
                    target,
                    "clear_dtcs_missing_confirmation",
                    "UDS 0x14 (Clear DTCs) was blocked without a valid two-step confirmation and prior backup.",
                ));
            }
            let decision = FirewallDecision {
                allowed: true,
                protocol: "uds".into(),
                service_id: sid,
                tier: "tier1_optin_clear".into(),
                reason: "allowed_uds_clear_with_confirmation".into(),
            };
            self.emit(&decision, target);
            return Ok(decision);
        }

        // Tier-1 InputOutputControlByIdentifier (0x2F)
        if sid == UDS_IO_CONTROL_SERVICE {
            let Some(&ctrl_param) = payload.get(3) else {
                return Err(self.reject(
                    "uds",
                    sid,
                    target,
                    "invalid_io_control_payload",
                    "UDS 0x2F requires a 2-byte DID and 1-byte control parameter.",
                ));
            };
            // 0x00 = ReturnControlToECU is ALWAYS allowed so cleanup/watchdog never gets blocked.
            if ctrl_param == 0x00 {
                let decision = FirewallDecision {
                    allowed: true,
                    protocol: "uds".into(),
                    service_id: sid,
                    tier: "tier1_cleanup".into(),
                    reason: "allowed_uds_0x2f_return_control_to_ecu".into(),
                };
                self.emit(&decision, target);
                return Ok(decision);
            }
            if ctrl_param == 0x03 {
                if !tier1_authorized {
                    return Err(self.reject(
                        "uds",
                        sid,
                        target,
                        "tier1_missing_authorization",
                        "UDS 0x2F ShortTermAdjustment (0x03) requires verified profile entry, live preconditions, and two-step confirmation.",
                    ));
                }
                let decision = FirewallDecision {
                    allowed: true,
                    protocol: "uds".into(),
                    service_id: sid,
                    tier: "tier1_active_test".into(),
                    reason: "allowed_uds_0x2f_short_term_adjustment".into(),
                };
                self.emit(&decision, target);
                return Ok(decision);
            }
            return Err(self.reject(
                "uds",
                sid,
                target,
                "io_control_param_blocked",
                format!(
                    "UDS 0x2F control parameter 0x{ctrl_param:02X} is blocked (only 0x00 ReturnControlToECU and authorized 0x03 ShortTermAdjustment are allowed)."
                ),
            ));
        }

        // Tier-1 RoutineControl (0x31)
        if sid == UDS_ROUTINE_CONTROL_SERVICE {
            let Some(&raw_sub) = (payload.len() >= 4).then(|| payload.get(1)).flatten() else {
                return Err(self.reject(
                    "uds",
                    sid,
                    target,
                    "invalid_routine_control_payload",
                    "UDS 0x31 requires a 1-byte sub-function and 2-byte Routine ID.",
                ));
            };
            let sub = raw_sub & 0x7F;
            // 0x02 = StopRoutine is ALWAYS allowed for cleanup/watchdog.
            if sub == 0x02 {
                let decision = FirewallDecision {
                    allowed: true,
                    protocol: "uds".into(),
                    service_id: sid,
                    tier: "tier1_cleanup".into(),
                    reason: "allowed_uds_0x31_stop_routine".into(),
                };
                self.emit(&decision, target);
                return Ok(decision);
            }
            if sub == 0x01 {
                if !tier1_authorized {
                    return Err(self.reject(
                        "uds",
                        sid,
                        target,
                        "tier1_missing_authorization",
                        "UDS 0x31 StartRoutine (0x01) requires verified profile entry, live preconditions, and two-step confirmation.",
                    ));
                }
                let decision = FirewallDecision {
                    allowed: true,
                    protocol: "uds".into(),
                    service_id: sid,
                    tier: "tier1_active_test".into(),
                    reason: "allowed_uds_0x31_start_routine".into(),
                };
                self.emit(&decision, target);
                return Ok(decision);
            }
            return Err(self.reject(
                "uds",
                sid,
                target,
                "routine_subfunction_blocked",
                format!(
                    "UDS 0x31 sub-function 0x{sub:02X} is blocked (only 0x02 StopRoutine and authorized 0x01 StartRoutine are allowed)."
                ),
            ));
        }

        // Default-deny for every unknown or unapproved service ID.
        Err(self.reject(
            "uds",
            sid,
            target,
            "uds_service_not_in_allowlist",
            format!("UDS service 0x{sid:02X} is not in the allowlist and was blocked."),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanently_blocks_all_coding_writing_flashing_and_unknown_sids() {
        let fw = SafetyFirewall::new(true);
        let forbidden: &[&[u8]] = &[
            &[0x11, 0x01],             // ECUReset
            &[0x23, 0x00, 0x00, 0x04], // ReadMemoryByAddress
            &[0x27, 0x01],             // SecurityAccess
            &[0x28, 0x03, 0x01],       // CommunicationControl
            &[0x2E, 0xF1, 0x90, 0x00], // WriteDataByIdentifier
            &[0x34, 0x00, 0x44],       // RequestDownload
            &[0x35, 0x00, 0x44],       // RequestUpload
            &[0x36, 0x01, 0xAA],       // TransferData
            &[0x37],                   // RequestTransferExit
            &[0x3D, 0x00, 0x01],       // WriteMemoryByAddress
            &[0x85, 0x02],             // ControlDTCSetting
            &[0x10, 0x02],             // ProgrammingSession
            &[0x10, 0x82],             // ProgrammingSession with suppressPosRspMsg
            &[0x99, 0x00],             // Unknown SID
        ];
        for frame in forbidden {
            assert!(
                matches!(
                    fw.inspect_uds(frame, "ecm", true, true),
                    Err(ObdError::SafetyBlocked { .. })
                ),
                "Frame {frame:02X?} MUST be blocked even when all flags are true"
            );
        }
    }

    #[test]
    fn enforces_optin_and_confirmation_for_dtc_clear() {
        let fw_disabled = SafetyFirewall::new(false);
        assert!(fw_disabled.inspect_obd2(&[0x04], "ecm", true).is_err());
        assert!(
            fw_disabled
                .inspect_uds(&[0x14, 0xFF, 0xFF, 0xFF], "ecm", true, false)
                .is_err()
        );

        let fw_enabled = SafetyFirewall::new(true);
        assert!(fw_enabled.inspect_obd2(&[0x04], "ecm", false).is_err());
        assert!(
            fw_enabled
                .inspect_uds(&[0x14, 0xFF, 0xFF, 0xFF], "ecm", false, false)
                .is_err()
        );
        assert!(fw_enabled.inspect_obd2(&[0x04], "ecm", true).is_ok());
        assert!(
            fw_enabled
                .inspect_uds(&[0x14, 0xFF, 0xFF, 0xFF], "ecm", true, false)
                .is_ok()
        );
    }

    #[test]
    fn tier1_cleanup_always_allowed_activation_requires_authorization() {
        let fw = SafetyFirewall::new(false);
        // 0x2F ReturnControlToECU (0x00) always allowed
        assert!(
            fw.inspect_uds(&[0x2F, 0x12, 0x34, 0x00], "ecm", false, false)
                .is_ok()
        );
        // 0x2F ShortTermAdjustment (0x03) blocked without tier1_authorized
        assert!(
            fw.inspect_uds(&[0x2F, 0x12, 0x34, 0x03, 0x32], "ecm", false, false)
                .is_err()
        );
        assert!(
            fw.inspect_uds(&[0x2F, 0x12, 0x34, 0x03, 0x32], "ecm", false, true)
                .is_ok()
        );
        // 0x2F FreezeCurrentState (0x02) blocked even with tier1_authorized
        assert!(
            fw.inspect_uds(&[0x2F, 0x12, 0x34, 0x02], "ecm", false, true)
                .is_err()
        );

        // 0x31 StopRoutine (0x02) always allowed
        assert!(
            fw.inspect_uds(&[0x31, 0x02, 0xAB, 0xCD], "ecm", false, false)
                .is_ok()
        );
        // 0x31 StartRoutine (0x01) requires tier1_authorized
        assert!(
            fw.inspect_uds(&[0x31, 0x01, 0xAB, 0xCD], "ecm", false, false)
                .is_err()
        );
        assert!(
            fw.inspect_uds(&[0x31, 0x01, 0xAB, 0xCD], "ecm", false, true)
                .is_ok()
        );
    }
}
