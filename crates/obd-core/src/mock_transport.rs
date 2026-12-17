//! Deterministic offline simulator (`MockVehicleTransport`) for desk testing and CI.
//!
//! Simulates a multi-ECU vehicle (HS-CAN ECM + CEM, MS-CAN DIM) with realistic OBD II PIDs,
//! UDS `0x19` DTCs + snapshots + extended data, UDS `0x22` DIDs, and Tier-1 `0x2F`/`0x31`
//! responses so every diagnostic feature is verifiable without hardware.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Instant;

use obd_types::{
    AdapterCapabilities, AdapterStatus, ConnectionState, IsoTpRequest, IsoTpResponse,
    MockScenarioName, ObdError, Result, TransportAdapter,
};

struct MockState {
    opened: bool,
    started_at: Instant,
    dtcs_cleared: bool,
    active_session: u8,
    active_io_controls: HashMap<u16, Vec<u8>>,
    active_routines: HashMap<u16, bool>,
    rpm_override: Option<f64>,
    speed_override: Option<f64>,
    vbatt_override: Option<f64>,
}

/// Deterministic offline mock transport.
pub struct MockVehicleTransport {
    scenario: MockScenarioName,
    default_vbatt: f64,
    state: Mutex<MockState>,
}

impl MockVehicleTransport {
    pub fn new(scenario: MockScenarioName, vbatt_v: f64) -> Self {
        Self {
            scenario,
            default_vbatt: if scenario == MockScenarioName::NoVehicle {
                0.0
            } else {
                vbatt_v
            },
            state: Mutex::new(MockState {
                opened: false,
                started_at: Instant::now(),
                dtcs_cleared: false,
                active_session: 0x01,
                active_io_controls: HashMap::new(),
                active_routines: HashMap::new(),
                rpm_override: None,
                speed_override: None,
                vbatt_override: None,
            }),
        }
    }

    pub fn set_live_overrides(
        &self,
        rpm: Option<f64>,
        speed_kmh: Option<f64>,
        vbatt_v: Option<f64>,
    ) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.rpm_override = rpm;
        st.speed_override = speed_kmh;
        st.vbatt_override = vbatt_v;
    }

    fn current_rpm_speed(&self, st: &MockState) -> (f64, f64) {
        let elapsed = st.started_at.elapsed().as_secs_f64();
        let (default_rpm, default_speed) = match self.scenario {
            MockScenarioName::NormalIdle => (820.0, 0.0),
            MockScenarioName::BrakingStallD5 => {
                // Simulates braking from 50 km/h into an RPM stumble/stall around t=2.0s
                if elapsed < 1.5 {
                    (1650.0 - elapsed * 400.0, (50.0 - elapsed * 25.0).max(0.0))
                } else if elapsed < 2.5 {
                    (520.0 + ((elapsed * 12.0).sin() * 140.0), 5.0)
                } else {
                    (0.0, 0.0)
                }
            }
            MockScenarioName::NoVehicle => (0.0, 0.0),
        };
        (
            st.rpm_override.unwrap_or(default_rpm),
            st.speed_override.unwrap_or(default_speed),
        )
    }
}

impl TransportAdapter for MockVehicleTransport {
    fn backend_name(&self) -> &'static str {
        "mock"
    }

    fn open(&self) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.opened = true;
        Ok(())
    }

    fn close(&self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.opened = false;
    }

    fn is_bus_available(&self, bus: &str) -> bool {
        matches!(bus, "hs_can" | "ms_can")
    }

    fn read_vbatt(&self) -> Option<f64> {
        let st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(st.vbatt_override.unwrap_or(self.default_vbatt))
    }

    fn get_status(&self) -> AdapterStatus {
        let vbatt = self.read_vbatt();
        let state = if self.scenario == MockScenarioName::NoVehicle {
            ConnectionState::AdapterReadyNoVehicle
        } else {
            ConnectionState::VehicleConnected
        };
        let mut notes = vec![
            format!(
                "Offline simulator active (scenario: {}).",
                self.scenario.as_str()
            ),
            "No real vehicle communication — ideal for safe desk testing.".into(),
        ];
        if self.scenario == MockScenarioName::NoVehicle {
            notes.push("Simulated state: adapter ready, no vehicle on OBD port.".into());
        }
        AdapterStatus {
            backend: "mock".into(),
            state,
            connected: true,
            adapter_name: "MockVehicleTransport (Offline Simulator)".into(),
            driver_version: Some("mock-1.1.1".into()),
            firmware_version: Some("sim-1.0".into()),
            api_version: Some("J2534-MOCK".into()),
            vbatt_v: vbatt,
            usb_device_detected: false,
            usb_description: None,
            serial_device: None,
            serial_readable: false,
            available_tty_acm: Vec::new(),
            capabilities: AdapterCapabilities {
                supports_hs_can: true,
                supports_ms_can: true,
                supports_vbatt: true,
                active_buses: vec!["hs_can".into(), "ms_can".into()],
                degraded_reason: None,
            },
            notes,
        }
    }

    fn transact(&self, request: &IsoTpRequest) -> Result<IsoTpResponse> {
        if self.scenario == MockScenarioName::NoVehicle {
            return Err(ObdError::NoVehicleResponse(
                "Adapter is ready, but no vehicle responds on the CAN bus (VBatt ~ 0.0 V).".into(),
            ));
        }

        let valid_target = matches!(
            (request.bus.as_str(), request.tx_id),
            ("hs_can", 0x7E0 | 0x726 | 0x760) | ("ms_can", 0x720 | 0x733)
        );
        if !valid_target {
            return Err(ObdError::NoVehicleResponse(format!(
                "No response from CAN ID 0x{:03X} on bus '{}'.",
                request.tx_id, request.bus
            )));
        }

        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (rpm, speed) = self.current_rpm_speed(&st);
        let vbatt = st.vbatt_override.unwrap_or(self.default_vbatt);

        let payload = &request.payload;
        let sid = *payload.first().unwrap_or(&0);
        let resp_bytes: Vec<u8> = match sid {
            // OBD II Mode 0x01 (Live PIDs on ECM 0x7E0)
            0x01 if request.tx_id == 0x7E0 && payload.len() >= 2 => match payload[1] {
                0x00 => vec![0x41, 0x00, 0xBE, 0x3E, 0xB8, 0x11],
                0x01 => {
                    let count = u8::from(!st.dtcs_cleared);
                    vec![0x41, 0x01, count, 0x07, 0x65, 0x00]
                }
                0x04 => vec![0x41, 0x04, 0x50], // ~31.4% load
                0x05 => vec![0x41, 0x05, 0x7D], // 85 °C coolant
                0x0B => vec![0x41, 0x0B, 0x64], // 100 kPa MAP
                0x0C => {
                    let raw = (rpm * 4.0).clamp(0.0, 65535.0) as u16;
                    let [hi, lo] = raw.to_be_bytes();
                    vec![0x41, 0x0C, hi, lo]
                }
                0x0D => vec![0x41, 0x0D, speed.clamp(0.0, 255.0) as u8],
                0x0F => vec![0x41, 0x0F, 0x3C],       // 20 °C IAT
                0x10 => vec![0x41, 0x10, 0x04, 0xB0], // 12.0 g/s MAF
                0x11 => vec![0x41, 0x11, 0x20],
                0x1F => vec![0x41, 0x1F, 0x00, 0x78], // 120 s runtime
                0x20 => vec![0x41, 0x20, 0xA0, 0x00, 0xB0, 0x01],
                0x21 => vec![0x41, 0x21, 0x00, 0x00],
                0x23 => vec![0x41, 0x23, 0x0E, 0x10], // 36000 kPa rail pressure
                0x2C => vec![0x41, 0x2C, 0x80],       // 50% EGR
                0x2D => vec![0x41, 0x2D, 0x80],       // 0% EGR error
                0x30 => vec![0x41, 0x30, 0x17],       // 23 warmups
                0x31 => vec![0x41, 0x31, 0x01, 0x90], // 400 km
                0x33 => vec![0x41, 0x33, 0x64],       // 100 kPa baro
                0x40 => vec![0x41, 0x40, 0x40, 0x00, 0x00, 0x00],
                0x42 => {
                    let mv = (vbatt * 1000.0).clamp(0.0, 65535.0) as u16;
                    let [hi, lo] = mv.to_be_bytes();
                    vec![0x41, 0x42, hi, lo]
                }
                _ => vec![0x7F, 0x01, 0x12],
            },
            // OBD II Mode 0x02 (Freeze Frame)
            0x02 if request.tx_id == 0x7E0 && payload.len() >= 3 => {
                if st.dtcs_cleared || payload[2] != 0 {
                    vec![0x7F, 0x02, 0x31]
                } else {
                    match payload[1] {
                        0x02 => vec![0x42, 0x02, 0x00, 0x06, 0x71], // P0671
                        0x0C => vec![0x42, 0x0C, 0x00, 0x0D, 0x98], // 870 rpm
                        0x0D => vec![0x42, 0x0D, 0x00, 0x00],       // 0 km/h
                        0x05 => vec![0x42, 0x05, 0x00, 0x31],       // 9 °C
                        0x42 => vec![0x42, 0x42, 0x00, 0x2C, 0x4C], // 11.34 V
                        _ => vec![0x7F, 0x02, 0x12],
                    }
                }
            }
            // OBD II Mode 0x03 / 0x07 / 0x0A
            0x03 if request.tx_id == 0x7E0 => {
                if st.dtcs_cleared {
                    vec![0x43, 0x00]
                } else {
                    vec![0x43, 0x01, 0x06, 0x71] // P0671
                }
            }
            0x07 if request.tx_id == 0x7E0 => {
                if st.dtcs_cleared {
                    vec![0x47, 0x00]
                } else {
                    vec![0x47, 0x01, 0x06, 0x71]
                }
            }
            0x0A if request.tx_id == 0x7E0 => vec![0x7F, 0x0A, 0x11],
            // OBD II Mode 0x04 Clear
            0x04 if request.tx_id == 0x7E0 => {
                st.dtcs_cleared = true;
                vec![0x44]
            }
            // OBD II Mode 0x09 VIN
            0x09 if request.tx_id == 0x7E0 && payload.get(1) == Some(&0x02) => {
                let mut v = vec![0x49, 0x02, 0x01];
                v.extend_from_slice(b"SIMVIN00000000001");
                v
            }
            // UDS 0x3E TesterPresent
            0x3E => vec![0x7E, 0x00],
            // UDS 0x10 DiagnosticSessionControl
            0x10 if payload.len() >= 2 => {
                st.active_session = payload[1] & 0x7F;
                vec![0x50, st.active_session, 0x00, 0x32, 0x01, 0xF4]
            }
            // UDS 0x14 ClearDiagnosticInformation
            0x14 => {
                st.dtcs_cleared = true;
                vec![0x54]
            }
            // UDS 0x19 ReadDTCInformation
            0x19 if payload.len() >= 2 => match payload[1] {
                0x02 => {
                    let mask = payload.get(2).copied().unwrap_or(0xFF);
                    let mut out = vec![0x59, 0x02, 0xFF];
                    if !st.dtcs_cleared {
                        if request.tx_id == 0x7E0 {
                            for rec in [
                                [0x01, 0x01, 0x16, 0x65], // P0101-16
                                [0x04, 0x09, 0x38, 0x25], // P0409-38
                                [0x06, 0x71, 0x00, 0x2B], // P0671-00
                            ] {
                                if (rec[3] & mask) != 0 {
                                    out.extend_from_slice(&rec);
                                }
                            }
                        } else if request.tx_id == 0x726 {
                            let rec = [0xC2, 0x52, 0x00, 0x2C]; // U0252-00
                            if (rec[3] & mask) != 0 {
                                out.extend_from_slice(&rec);
                            }
                        }
                    }
                    out
                }
                0x04 if payload.len() >= 6 => {
                    if request.tx_id == 0x726 && !st.dtcs_cleared {
                        let mut out = vec![0x59, 0x04, payload[2], payload[3], payload[4], 0x2C];
                        // Record 0x10, 1 DID (0xDD01 = 4 bytes odometer 408078)
                        out.extend_from_slice(&[0x10, 0x01, 0xDD, 0x01, 0x00, 0x06, 0x3A, 0x0E]);
                        out
                    } else {
                        vec![0x7F, 0x19, 0x31]
                    }
                }
                0x06 if payload.len() >= 6 => {
                    if st.dtcs_cleared {
                        vec![0x7F, 0x19, 0x31]
                    } else {
                        vec![
                            0x59, 0x06, payload[2], payload[3], payload[4], 0x2C, 0x10, 0x80,
                        ]
                    }
                }
                _ => vec![0x7F, 0x19, 0x12],
            },
            // UDS 0x22 ReadDataByIdentifier
            0x22 if payload.len() >= 3 => {
                let did = u16::from_be_bytes([payload[1], payload[2]]);
                let mut out = vec![0x62, payload[1], payload[2]];
                match did {
                    0xF190 => {
                        out.extend_from_slice(b"SIMVIN00000000001");
                        out
                    }
                    0xF180 => {
                        out.extend_from_slice(b"SIM-BOOT-1.0");
                        out
                    }
                    0xF188 => {
                        out.extend_from_slice(b"SIM-SW-001");
                        out
                    }
                    0xF18C => {
                        out.extend_from_slice(b"SIM-SN-0001");
                        out
                    }
                    0xF191 => {
                        out.extend_from_slice(b"SIM-HW-001");
                        out
                    }
                    0xDD01 => {
                        out.extend_from_slice(&408_078u32.to_be_bytes());
                        out
                    }
                    _ => vec![0x7F, 0x22, 0x31],
                }
            }
            // UDS 0x2F InputOutputControlByIdentifier
            0x2F if payload.len() >= 4 => {
                let did = u16::from_be_bytes([payload[1], payload[2]]);
                let ctrl = payload[3];
                if ctrl == 0x00 {
                    st.active_io_controls.remove(&did);
                } else if ctrl == 0x03 {
                    st.active_io_controls.insert(did, payload[4..].to_vec());
                }
                vec![0x6F, payload[1], payload[2], ctrl]
            }
            // UDS 0x31 RoutineControl
            0x31 if payload.len() >= 4 => {
                let sub = payload[1];
                let rid = u16::from_be_bytes([payload[2], payload[3]]);
                if sub == 0x01 {
                    st.active_routines.insert(rid, true);
                } else if sub == 0x02 {
                    st.active_routines.remove(&rid);
                }
                vec![0x71, sub, payload[2], payload[3], 0x00]
            }
            _ => vec![0x7F, sid, 0x11],
        };

        Ok(IsoTpResponse {
            rx_id: request.rx_id,
            payload: resp_bytes,
            latency_ms: 4.5,
        })
    }
}
