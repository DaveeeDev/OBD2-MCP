//! Standardized safety feedback envelope embedded in every MCP tool response.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    ReadOnly,
    Caution,
    ActiveTest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyEnvelope {
    pub risk_level: RiskLevel,
    pub is_dangerous: bool,
    pub is_two_phase: bool,
    pub user_warning: Option<String>,
    pub assistant_instruction: Option<String>,
    pub active_sessions: Vec<String>,
    pub auto_stop_in_sec: Option<u64>,
}

pub fn read_only_envelope() -> SafetyEnvelope {
    SafetyEnvelope {
        risk_level: RiskLevel::ReadOnly,
        is_dangerous: false,
        is_two_phase: false,
        user_warning: None,
        assistant_instruction: None,
        active_sessions: Vec::new(),
        auto_stop_in_sec: None,
    }
}

pub fn clear_dtcs_warning_envelope(phase: &str) -> SafetyEnvelope {
    if phase == "prepare" {
        SafetyEnvelope {
            risk_level: RiskLevel::Caution,
            is_dangerous: true,
            is_two_phase: true,
            user_warning: Some(
                "Clearing fault memory deletes stored DTCs, freeze frames, and resets OBD II readiness monitors (which may affect emissions inspection until drive cycles complete)."
                    .into(),
            ),
            assistant_instruction: Some(
                "Inform the user of this warning and ask for explicit confirmation BEFORE calling `clear_dtcs` with the confirmation token."
                    .into(),
            ),
            active_sessions: Vec::new(),
            auto_stop_in_sec: None,
        }
    } else {
        SafetyEnvelope {
            risk_level: RiskLevel::Caution,
            is_dangerous: true,
            is_two_phase: false,
            user_warning: Some(
                "Fault memory was cleared. A pre-clear backup of DTCs and freeze frames was written under `backups/`."
                    .into(),
            ),
            assistant_instruction: Some(
                "Report the backup file path to the user and note that readiness monitors are now reset."
                    .into(),
            ),
            active_sessions: Vec::new(),
            auto_stop_in_sec: None,
        }
    }
}

pub fn active_test_envelope(
    phase: &str,
    user_warning: &str,
    is_two_phase: bool,
    active_sessions: Vec<String>,
    auto_stop_in_sec: Option<u64>,
) -> SafetyEnvelope {
    let instruction = match phase {
        "prepare" => Some(
            "Present the warning and preconditions clearly to the user and wait for explicit confirmation before calling `execute_diagnostic_action`."
                .into(),
        ),
        "execute" => Some(
            "An active ECU actuator/routine test is now running. Monitor the vehicle and call `stop_diagnostic_action` (or `emergency_stop_all`) once the check finishes; the server watchdog will also auto-stop it."
                .into(),
        ),
        _ => Some("Confirm to the user that ECU control has been returned to normal operation.".into()),
    };
    SafetyEnvelope {
        risk_level: RiskLevel::ActiveTest,
        is_dangerous: phase != "stop",
        is_two_phase,
        user_warning: Some(user_warning.to_string()),
        assistant_instruction: instruction,
        active_sessions,
        auto_stop_in_sec,
    }
}
