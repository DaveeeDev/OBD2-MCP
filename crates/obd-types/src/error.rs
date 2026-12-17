//! Structured error hierarchy for OBD2-MCP.

use thiserror::Error;

/// Unified result alias across all OBD2-MCP crates.
pub type Result<T> = std::result::Result<T, ObdError>;

/// Structured, human-readable error types returned by the diagnostic core.
#[derive(Debug, Error)]
pub enum ObdError {
    /// Request blocked by the hardcoded `SafetyFirewall` allowlist.
    #[error("{message}")]
    SafetyBlocked { message: String, reason: String },

    /// Missing, expired, or invalid single-use confirmation token.
    #[error("{0}")]
    Confirmation(String),

    /// Physical vehicle precondition failed before Tier-1 execution.
    #[error("{0}")]
    PreconditionFailed(String),

    /// Hardware adapter or bus is disconnected or unavailable.
    #[error("{0}")]
    AdapterDisconnected(String),

    /// Adapter is ready, but no ECU responded on the vehicle bus.
    #[error("{0}")]
    NoVehicleResponse(String),

    /// ISO-TP / protocol transaction timed out.
    #[error("{0}")]
    ProtocolTimeout(String),

    /// ECU responded with UDS/OBD negative response (`0x7F`).
    #[error(
        "ECU '{ecu_id}' rejected service 0x{service_id:02X}: NRC 0x{nrc:02X} ({nrc_name}) - {explanation}"
    )]
    UdsNegativeResponse {
        ecu_id: String,
        service_id: u8,
        nrc: u8,
        nrc_name: String,
        explanation: String,
        raw_hex: String,
    },

    /// YAML vehicle/platform/ECU profile failed schema or consistency checks.
    #[error("{0}")]
    ProfileValidation(String),

    /// Invalid `config/server.yaml` or environment override.
    #[error("{0}")]
    Configuration(String),

    /// Requested ECU, bus, signal, recording, or action does not exist.
    #[error("{0}")]
    NotFound(String),

    /// Invalid caller input or out-of-range parameter.
    #[error("{0}")]
    InvalidArgument(String),

    /// Conflicting state (e.g. duplicate resource or active session already running).
    #[error("{0}")]
    Conflict(String),

    /// Internal runtime or serialization error.
    #[error("{0}")]
    Internal(String),

    /// Underlying filesystem or I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl ObdError {
    /// Short machine-readable error code matching MCP error responses.
    pub fn code(&self) -> &'static str {
        match self {
            Self::SafetyBlocked { .. } => "safety_blocked",
            Self::Confirmation(_) => "confirmation_error",
            Self::PreconditionFailed(_) => "precondition_failed",
            Self::AdapterDisconnected(_) => "adapter_disconnected",
            Self::NoVehicleResponse(_) => "no_vehicle_response",
            Self::ProtocolTimeout(_) => "protocol_timeout",
            Self::UdsNegativeResponse { .. } => "uds_negative_response",
            Self::ProfileValidation(_) => "profile_validation",
            Self::Configuration(_) => "configuration_error",
            Self::NotFound(_) => "not_found",
            Self::InvalidArgument(_) => "invalid_argument",
            Self::Conflict(_) => "conflict",
            Self::Internal(_) => "internal_error",
            Self::Io(_) => "io_error",
        }
    }
}
