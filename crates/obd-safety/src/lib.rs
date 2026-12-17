//! Unbypassable safety layer: hardcoded default-deny protocol firewall,
//! single-use TTL confirmation gate, and mandatory MCP safety feedback envelopes.

pub mod confirmation;
pub mod envelope;
pub mod firewall;

pub use confirmation::{ConfirmationGate, IssuedToken};
pub use envelope::{
    RiskLevel, SafetyEnvelope, active_test_envelope, clear_dtcs_warning_envelope,
    read_only_envelope,
};
pub use firewall::{FirewallDecision, SafetyFirewall};
