//! SAE J1979 (OBD II) protocol client routed strictly through `SafetyFirewall`.

use std::sync::Arc;

use obd_safety::SafetyFirewall;
use obd_types::{IsoTpRequest, ObdError, Result, TransportAdapter};

use crate::EcuAddress;
use crate::dtc::decode_dtc_2bytes;
use crate::nrc::check_negative_response;

#[derive(Debug, Clone)]
pub struct ObdPidResponse {
    pub pid: u8,
    pub data: Vec<u8>,
    pub latency_ms: f64,
    pub raw_hex: String,
}

#[derive(Clone)]
pub struct Obd2Client {
    transport: Arc<dyn TransportAdapter>,
    firewall: SafetyFirewall,
}

impl Obd2Client {
    pub fn new(transport: Arc<dyn TransportAdapter>, firewall: SafetyFirewall) -> Self {
        Self {
            transport,
            firewall,
        }
    }

    fn send(
        &self,
        addr: &EcuAddress,
        payload: Vec<u8>,
        timeout_ms: u32,
        clear_authorized: bool,
    ) -> Result<(Vec<u8>, f64)> {
        self.firewall
            .inspect_obd2(&payload, &addr.ecu_id, clear_authorized)?;
        let Some(&expected_mode) = payload.first() else {
            return Err(ObdError::InvalidArgument(
                "Empty OBD II request payload.".into(),
            ));
        };
        let req = IsoTpRequest {
            bus: addr.bus.clone(),
            tx_id: addr.tx_id,
            rx_id: addr.rx_id,
            payload,
            timeout_ms,
            extended_addressing: addr.extended_addressing,
            target_address: addr.target_address,
            source_address: addr.source_address,
        };
        let resp = self.transport.transact(&req)?;
        check_negative_response(&addr.ecu_id, expected_mode, &resp.payload)?;
        Ok((resp.payload, resp.latency_ms))
    }

    pub fn read_pid(&self, addr: &EcuAddress, pid: u8, timeout_ms: u32) -> Result<ObdPidResponse> {
        let (raw, latency_ms) = self.send(addr, vec![0x01, pid], timeout_ms, false)?;
        let [_, resp_pid, data @ ..] = raw.as_slice() else {
            return Err(ObdError::InvalidArgument(format!(
                "Unexpected OBD II Mode 0x01 response for PID 0x{pid:02X}: {}",
                hex::encode_upper(&raw)
            )));
        };
        if *resp_pid != pid {
            return Err(ObdError::InvalidArgument(format!(
                "Unexpected OBD II Mode 0x01 response for PID 0x{pid:02X}: {}",
                hex::encode_upper(&raw)
            )));
        }
        Ok(ObdPidResponse {
            pid,
            data: data.to_vec(),
            latency_ms,
            raw_hex: hex::encode_upper(&raw),
        })
    }

    pub fn read_supported_pids(&self, addr: &EcuAddress) -> Result<Vec<u8>> {
        let mut supported = Vec::new();
        for base in [0x00u8, 0x20, 0x40, 0x60, 0x80] {
            let Ok(resp) = self.read_pid(addr, base, 1000) else {
                break;
            };
            let [b0, b1, b2, b3, ..] = resp.data.as_slice() else {
                break;
            };
            let mask = u32::from_be_bytes([*b0, *b1, *b2, *b3]);
            for bit in 0..32u8 {
                if (mask & (1u32 << (31 - bit))) != 0 {
                    supported.push(base + bit + 1);
                }
            }
            if (mask & 1) == 0 {
                break;
            }
        }
        Ok(supported)
    }

    pub fn read_dtcs_by_mode(&self, addr: &EcuAddress, mode: u8) -> Result<(Vec<String>, String)> {
        let (raw, _) = self.send(addr, vec![mode], 1500, false)?;
        let raw_hex = hex::encode_upper(&raw);
        let body = if raw.len() > 2 && raw.len().is_multiple_of(2) {
            raw.get(2..).unwrap_or(&[])
        } else {
            raw.get(1..).unwrap_or(&[])
        };
        let mut codes = Vec::new();
        for &[b1, b2] in body.as_chunks::<2>().0 {
            if let Some(code) = decode_dtc_2bytes(b1, b2) {
                codes.push(code);
            }
        }
        Ok((codes, raw_hex))
    }

    pub fn read_freeze_frame_pid(
        &self,
        addr: &EcuAddress,
        pid: u8,
        frame_number: u8,
    ) -> Result<ObdPidResponse> {
        let (raw, latency_ms) = self.send(addr, vec![0x02, pid, frame_number], 1000, false)?;
        let [_, resp_pid, _, data @ ..] = raw.as_slice() else {
            return Err(ObdError::InvalidArgument(format!(
                "Unexpected OBD II Mode 0x02 response for PID 0x{pid:02X}: {}",
                hex::encode_upper(&raw)
            )));
        };
        if *resp_pid != pid {
            return Err(ObdError::InvalidArgument(format!(
                "Unexpected OBD II Mode 0x02 response for PID 0x{pid:02X}: {}",
                hex::encode_upper(&raw)
            )));
        }
        Ok(ObdPidResponse {
            pid,
            data: data.to_vec(),
            latency_ms,
            raw_hex: hex::encode_upper(&raw),
        })
    }

    pub fn read_vin(&self, addr: &EcuAddress) -> Result<Option<String>> {
        let (raw, _) = self.send(addr, vec![0x09, 0x02], 1500, false)?;
        if raw.len() < 4 {
            return Ok(None);
        }
        let body = if raw.len() >= 20 {
            raw.get(3..).unwrap_or(&[])
        } else {
            raw.get(2..).unwrap_or(&[])
        };
        let vin: String = body
            .iter()
            .copied()
            .filter(|&b| (32..=126).contains(&b))
            .map(char::from)
            .collect();
        let trimmed = vin.trim().to_string();
        Ok((!trimmed.is_empty()).then_some(trimmed))
    }

    pub fn clear_dtcs(&self, addr: &EcuAddress, clear_authorized: bool) -> Result<String> {
        let (raw, _) = self.send(addr, vec![0x04], 2000, clear_authorized)?;
        Ok(hex::encode_upper(&raw))
    }
}
