//! Linux `SocketCAN` (`AF_CAN`) transport implementing `obd_types::TransportAdapter`.
//!
//! Works directly with `mongoose-socketcan` (`can0`), standard Linux `SocketCAN` adapters
//! (`can0`, `can1`), and virtual CAN (`vcan0`) with built-in software ISO 15765-2 framing.

pub mod isotp;
#[cfg(target_os = "linux")]
mod linux_can;

use std::collections::BTreeMap;
use std::sync::Mutex;

use obd_types::{
    AdapterCapabilities, AdapterStatus, ConnectionState, IsoTpRequest, IsoTpResponse, ObdError,
    RawCanFrame, Result, SocketCanConfig, TransportAdapter,
};

#[cfg(target_os = "linux")]
use crate::isotp::{execute_isotp_transaction, execute_raw_can_transaction};
#[cfg(target_os = "linux")]
use crate::linux_can::LinuxCanSocket;

#[cfg(target_os = "linux")]
type BusSocket = LinuxCanSocket;
#[cfg(not(target_os = "linux"))]
type BusSocket = ();

struct SocketCanState {
    sockets: BTreeMap<String, BusSocket>,
    degraded_reason: Option<String>,
}

/// Linux `SocketCAN` transport with built-in ISO 15765-2 framing and raw CAN support.
pub struct SocketCanTransport {
    config: SocketCanConfig,
    state: Mutex<SocketCanState>,
}

impl SocketCanTransport {
    pub fn new(config: SocketCanConfig) -> Self {
        Self {
            config,
            state: Mutex::new(SocketCanState {
                sockets: BTreeMap::new(),
                degraded_reason: None,
            }),
        }
    }

    fn build_capabilities(state: &SocketCanState, has_ms_config: bool) -> AdapterCapabilities {
        let active_buses: Vec<String> = state.sockets.keys().cloned().collect();
        let mut supported_buses = vec!["hs_can".to_string()];
        if has_ms_config {
            supported_buses.push("ms_can".to_string());
        }
        AdapterCapabilities {
            supports_hs_can: state.sockets.contains_key("hs_can"),
            supports_ms_can: state.sockets.contains_key("ms_can"),
            supports_vbatt: false,
            supports_pin_switching: false,
            supports_29bit_can: true,
            supports_isotp_extended_addr: true,
            supports_multiframe_isotp: true,
            supports_raw_can: true,
            max_payload_bytes: 4095,
            max_recommended_rps: 50,
            supports_active_tests: true,
            supported_buses,
            active_buses,
            degraded_reason: state.degraded_reason.clone(),
        }
    }

    #[cfg(target_os = "linux")]
    fn open_locked(&self, state: &mut SocketCanState) -> Result<()> {
        if !state.sockets.contains_key("hs_can") {
            let hs = LinuxCanSocket::open(&self.config.hs_can_interface)?;
            state.sockets.insert("hs_can".to_string(), hs);
        }
        if let Some(ms_iface) = self
            .config
            .ms_can_interface
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            && !state.sockets.contains_key("ms_can")
        {
            match LinuxCanSocket::open(ms_iface) {
                Ok(ms) => {
                    state.sockets.insert("ms_can".to_string(), ms);
                    state.degraded_reason = None;
                }
                Err(err) => {
                    state.degraded_reason = Some(format!("MS-CAN interface unavailable: {err}"));
                }
            }
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn open_locked(&self, _state: &mut SocketCanState) -> Result<()> {
        Err(ObdError::AdapterDisconnected(
            "SocketCAN (AF_CAN) is only supported on Linux.".into(),
        ))
    }
}

impl TransportAdapter for SocketCanTransport {
    fn backend_name(&self) -> &'static str {
        "socketcan"
    }

    fn open(&self) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.open_locked(&mut st)
    }

    fn close(&self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.sockets.clear();
    }

    fn is_bus_available(&self, bus: &str) -> bool {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.sockets.is_empty() {
            let _ = self.open_locked(&mut st);
        }
        st.sockets.contains_key(bus)
    }

    fn read_vbatt(&self) -> Option<f64> {
        // Raw SocketCAN does not expose OBD pin 16 battery voltage.
        None
    }

    fn capabilities(&self) -> AdapterCapabilities {
        let st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::build_capabilities(&st, self.config.ms_can_interface.is_some())
    }

    fn get_status(&self) -> AdapterStatus {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut notes = Vec::new();
        if st.sockets.is_empty()
            && let Err(err) = self.open_locked(&mut st)
        {
            let msg = err.to_string();
            notes.push(msg.clone());
            return AdapterStatus {
                backend: self.backend_name().into(),
                state: ConnectionState::AdapterDisconnected,
                connected: false,
                adapter_name: format!("SocketCAN ({})", self.config.hs_can_interface),
                driver_version: None,
                firmware_version: None,
                api_version: Some("Linux AF_CAN".into()),
                vbatt_v: None,
                usb_device_detected: false,
                usb_description: None,
                serial_device: Some(self.config.hs_can_interface.clone()),
                serial_readable: false,
                available_tty_acm: Vec::new(),
                capabilities: AdapterCapabilities {
                    supports_hs_can: false,
                    supports_ms_can: false,
                    supports_vbatt: false,
                    supports_pin_switching: false,
                    supports_29bit_can: true,
                    supports_isotp_extended_addr: true,
                    supports_multiframe_isotp: true,
                    supports_raw_can: true,
                    max_payload_bytes: 4095,
                    max_recommended_rps: 50,
                    supports_active_tests: true,
                    supported_buses: vec!["hs_can".into()],
                    active_buses: Vec::new(),
                    degraded_reason: Some(msg),
                },
                notes,
            };
        }

        if let Some(reason) = &st.degraded_reason {
            notes.push(reason.clone());
        }
        notes.push(
            "SocketCAN does not read battery voltage (VBatt); check vehicle state via CAN query."
                .into(),
        );

        AdapterStatus {
            backend: self.backend_name().into(),
            state: ConnectionState::AdapterReadyNoVehicle,
            connected: true,
            adapter_name: format!("SocketCAN ({})", self.config.hs_can_interface),
            driver_version: None,
            firmware_version: None,
            api_version: Some("Linux AF_CAN".into()),
            vbatt_v: None,
            usb_device_detected: true,
            usb_description: Some(format!(
                "SocketCAN interface {}",
                self.config.hs_can_interface
            )),
            serial_device: Some(self.config.hs_can_interface.clone()),
            serial_readable: true,
            available_tty_acm: Vec::new(),
            capabilities: Self::build_capabilities(&st, self.config.ms_can_interface.is_some()),
            notes,
        }
    }

    #[cfg(target_os = "linux")]
    fn transact(&self, request: &IsoTpRequest) -> Result<IsoTpResponse> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !st.sockets.contains_key(&request.bus) {
            self.open_locked(&mut st)?;
        }
        let Some(sock) = st.sockets.get_mut(&request.bus) else {
            let active: Vec<&str> = st.sockets.keys().map(String::as_str).collect();
            return Err(ObdError::AdapterDisconnected(format!(
                "SocketCAN bus '{}' is unavailable (active buses: {active:?}).",
                request.bus
            )));
        };
        let result = execute_isotp_transaction(sock, request);
        if matches!(result, Err(ObdError::AdapterDisconnected(_))) {
            st.sockets.remove(&request.bus);
        }
        result
    }

    #[cfg(not(target_os = "linux"))]
    fn transact(&self, _request: &IsoTpRequest) -> Result<IsoTpResponse> {
        Err(ObdError::AdapterDisconnected(
            "SocketCAN (AF_CAN) is only supported on Linux.".into(),
        ))
    }

    #[cfg(target_os = "linux")]
    fn transact_raw(
        &self,
        frame: &RawCanFrame,
        rx_id: u32,
        timeout_ms: u32,
    ) -> Result<Vec<RawCanFrame>> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !st.sockets.contains_key(&frame.bus) {
            self.open_locked(&mut st)?;
        }
        let sock = st.sockets.get_mut(&frame.bus).ok_or_else(|| {
            ObdError::AdapterDisconnected(format!("SocketCAN bus '{}' is unavailable.", frame.bus))
        })?;
        let result = execute_raw_can_transaction(sock, frame, rx_id, timeout_ms);
        if matches!(result, Err(ObdError::AdapterDisconnected(_))) {
            st.sockets.remove(&frame.bus);
        }
        result
    }
}
