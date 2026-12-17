//! Hardware transport abstraction layer (Layer 6).
//!
//! Designed for J2534, `SocketCAN`, ELM327/STN, `DoIP`, and future raw-CAN OEM protocols
//! (e.g. Volvo P2 D2) without coupling transports to MCP, profiles, or safety policies.

use serde::{Deserialize, Serialize};

use crate::error::{ObdError, Result};

/// High-level hardware and vehicle connection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConnectionState {
    AdapterDisconnected,
    AdapterReadyNoVehicle,
    VehicleConnected,
}

/// Capabilities reported by the active transport backend.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdapterCapabilities {
    pub supports_hs_can: bool,
    pub supports_ms_can: bool,
    pub supports_vbatt: bool,
    pub active_buses: Vec<String>,
    pub degraded_reason: Option<String>,
}

/// Hardware status snapshot returned by `TransportAdapter::get_status()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterStatus {
    pub backend: String,
    pub state: ConnectionState,
    pub connected: bool,
    pub adapter_name: String,
    pub driver_version: Option<String>,
    pub firmware_version: Option<String>,
    pub api_version: Option<String>,
    pub vbatt_v: Option<f64>,
    pub usb_device_detected: bool,
    pub usb_description: Option<String>,
    pub serial_device: Option<String>,
    pub serial_readable: bool,
    pub available_tty_acm: Vec<String>,
    pub capabilities: AdapterCapabilities,
    pub notes: Vec<String>,
}

/// Single ISO 15765-2 (ISO-TP) diagnostic request frame.
#[derive(Debug, Clone)]
pub struct IsoTpRequest {
    pub bus: String,
    pub tx_id: u32,
    pub rx_id: u32,
    pub payload: Vec<u8>,
    pub timeout_ms: u32,
    pub extended_addressing: bool,
    /// Optional ISO-TP extended target address byte (`N_TA`, e.g. BMW F30/E-series gateway routing).
    pub target_address: Option<u8>,
    /// Optional ISO-TP extended source address byte (`N_SA`).
    pub source_address: Option<u8>,
}

impl IsoTpRequest {
    pub fn new(bus: impl Into<String>, tx_id: u32, rx_id: u32, payload: Vec<u8>) -> Self {
        Self {
            bus: bus.into(),
            tx_id,
            rx_id,
            payload,
            timeout_ms: 1000,
            extended_addressing: false,
            target_address: None,
            source_address: None,
        }
    }
}

/// Single ISO 15765-2 diagnostic response payload.
#[derive(Debug, Clone)]
pub struct IsoTpResponse {
    pub rx_id: u32,
    pub payload: Vec<u8>,
    pub latency_ms: f64,
}

/// Raw CAN frame abstraction reserved for Phase 5 OEM protocols (e.g. Volvo P2 D2).
#[derive(Debug, Clone)]
pub struct RawCanFrame {
    pub bus: String,
    pub can_id: u32,
    pub extended: bool,
    pub data: Vec<u8>,
}

/// Pluggable transport backend trait (Mock, J2534, `SocketCAN`, ELM327, `DoIP`).
pub trait TransportAdapter: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn open(&self) -> Result<()>;
    fn close(&self);
    fn is_bus_available(&self, bus: &str) -> bool;
    fn read_vbatt(&self) -> Option<f64>;
    fn get_status(&self) -> AdapterStatus;
    fn transact(&self, request: &IsoTpRequest) -> Result<IsoTpResponse>;

    /// Optional raw CAN frame exchange for future OEM legacy protocols (Phase 5).
    fn transact_raw(
        &self,
        _frame: &RawCanFrame,
        _rx_id: u32,
        _timeout_ms: u32,
    ) -> Result<Vec<RawCanFrame>> {
        Err(ObdError::AdapterDisconnected(format!(
            "Raw CAN transactions are not supported by backend '{}'.",
            self.backend_name()
        )))
    }
}
