//! Hardware transport abstraction layer (Layer 6).
//!
//! Designed for J2534, `SocketCAN`, ELM327/STN, `DoIP`, and future raw-CAN OEM protocols
//! (e.g. Volvo P2 D2) without coupling transports to MCP, profiles, or safety policies.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, RwLock};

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

/// Rich capability map reported by the active transport backend.
///
/// Enables graceful degradation across heterogeneous adapters (J2534, `SocketCAN`,
/// future ELM327/STN, `DoIP`) and hot-swapping without coupling `obd-core` to any driver.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct AdapterCapabilities {
    pub supports_hs_can: bool,
    pub supports_ms_can: bool,
    pub supports_vbatt: bool,
    #[serde(default)]
    pub supports_pin_switching: bool,
    #[serde(default)]
    pub supports_29bit_can: bool,
    #[serde(default)]
    pub supports_isotp_extended_addr: bool,
    #[serde(default)]
    pub supports_multiframe_isotp: bool,
    #[serde(default)]
    pub supports_raw_can: bool,
    #[serde(default)]
    pub max_payload_bytes: u32,
    #[serde(default)]
    pub max_recommended_rps: u32,
    #[serde(default)]
    pub supports_active_tests: bool,
    #[serde(default)]
    pub supported_buses: Vec<String>,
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

    /// Lightweight capability snapshot (defaults to reading from `get_status()`).
    fn capabilities(&self) -> AdapterCapabilities {
        self.get_status().capabilities
    }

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

/// Thread-safe hot-swappable transport handle shared by `DiagnosticService` and protocol clients.
///
/// Allows runtime adapter switching (e.g. changing from `mock` to `j2534_native` or `socketcan`
/// in a GUI/tray app or future MCP tool) while keeping `Obd2Client`, `UdsClient`, `SignalRecorder`,
/// and `ActiveTestRegistry` pointing to the active hardware backend.
pub struct SwappableTransport {
    inner: RwLock<Arc<dyn TransportAdapter>>,
}

impl SwappableTransport {
    pub fn new(initial: Arc<dyn TransportAdapter>) -> Self {
        Self {
            inner: RwLock::new(initial),
        }
    }

    pub fn current(&self) -> Arc<dyn TransportAdapter> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Atomically replace the active transport backend and return the previous handle.
    pub fn swap(&self, next: Arc<dyn TransportAdapter>) -> Arc<dyn TransportAdapter> {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::replace(&mut *guard, next)
    }
}

impl TransportAdapter for SwappableTransport {
    fn backend_name(&self) -> &'static str {
        self.current().backend_name()
    }

    fn open(&self) -> Result<()> {
        let adapter = self.current();
        catch_unwind(AssertUnwindSafe(|| adapter.open())).unwrap_or_else(|_| {
            Err(ObdError::AdapterDisconnected(
                "Transport backend panicked during open(); recovered safely without crashing."
                    .into(),
            ))
        })
    }

    fn close(&self) {
        let adapter = self.current();
        let _ = catch_unwind(AssertUnwindSafe(|| adapter.close()));
    }

    fn is_bus_available(&self, bus: &str) -> bool {
        let adapter = self.current();
        catch_unwind(AssertUnwindSafe(|| adapter.is_bus_available(bus))).unwrap_or(false)
    }

    fn read_vbatt(&self) -> Option<f64> {
        let adapter = self.current();
        catch_unwind(AssertUnwindSafe(|| adapter.read_vbatt())).unwrap_or(None)
    }

    fn get_status(&self) -> AdapterStatus {
        let adapter = self.current();
        catch_unwind(AssertUnwindSafe(|| adapter.get_status())).unwrap_or_else(|_| AdapterStatus {
            backend: adapter.backend_name().into(),
            state: ConnectionState::AdapterDisconnected,
            connected: false,
            adapter_name: format!("{} (recovered)", adapter.backend_name()),
            driver_version: None,
            firmware_version: None,
            api_version: None,
            vbatt_v: None,
            usb_device_detected: false,
            usb_description: None,
            serial_device: None,
            serial_readable: false,
            available_tty_acm: Vec::new(),
            capabilities: AdapterCapabilities {
                degraded_reason: Some(
                    "Recovered from unexpected transport panic during get_status().".into(),
                ),
                ..AdapterCapabilities::default()
            },
            notes: vec!["Recovered from unexpected transport panic during get_status().".into()],
        })
    }

    fn capabilities(&self) -> AdapterCapabilities {
        let adapter = self.current();
        catch_unwind(AssertUnwindSafe(|| adapter.capabilities())).unwrap_or_default()
    }

    fn transact(&self, request: &IsoTpRequest) -> Result<IsoTpResponse> {
        let adapter = self.current();
        catch_unwind(AssertUnwindSafe(|| adapter.transact(request))).unwrap_or_else(|_| {
            Err(ObdError::AdapterDisconnected(
                "Transport backend panicked during transact(); recovered safely without crashing."
                    .into(),
            ))
        })
    }

    fn transact_raw(
        &self,
        frame: &RawCanFrame,
        rx_id: u32,
        timeout_ms: u32,
    ) -> Result<Vec<RawCanFrame>> {
        let adapter = self.current();
        catch_unwind(AssertUnwindSafe(|| {
            adapter.transact_raw(frame, rx_id, timeout_ms)
        }))
        .unwrap_or_else(|_| {
            Err(ObdError::AdapterDisconnected(
                "Transport backend panicked during transact_raw(); recovered safely without crashing."
                    .into(),
            ))
        })
    }
}
