//! ISO 14229-1 (UDS) protocol client routed strictly through `SafetyFirewall`.
//!
//! Pure protocol layer: zero dependency on YAML profile loaders or scaling specs.

use std::sync::Arc;

use obd_safety::SafetyFirewall;
use obd_types::{IsoTpRequest, ObdError, Result, TransportAdapter};
use serde::Serialize;

use crate::EcuAddress;
use crate::dtc::{UdsDtcStatusFlags, decode_dtc_2bytes, decode_uds_dtc_status};
use crate::nrc::check_negative_response;

#[derive(Debug, Clone)]
pub struct UdsDidResponse {
    pub did: u16,
    pub data: Vec<u8>,
    pub latency_ms: f64,
    pub raw_hex: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RawUdsDtcRecord {
    pub code: String,
    pub failure_type_byte: u8,
    pub status_byte: u8,
    pub status_flags: UdsDtcStatusFlags,
    pub raw_hex: String,
}

/// Raw ISO 14229-1 `0x19 0x04` snapshot header (profile-level DID decoding happens in `obd-core`).
#[derive(Debug, Clone, Serialize)]
pub struct UdsSnapshotHeader {
    pub record_number: u8,
    pub did_count: u8,
    pub payload_after_header: Vec<u8>,
}

/// Parsed ISO 14229-1 `0x19 0x06` extended data header and bytes.
#[derive(Debug, Clone, Serialize)]
pub struct UdsExtendedDataParsed {
    pub record_number: String,
    pub payload_hex: String,
    pub byte_values: Vec<u8>,
}

pub fn parse_dtc_snapshot_header(body: &[u8]) -> Option<UdsSnapshotHeader> {
    let [record_number, did_count, rest @ ..] = body else {
        return None;
    };
    Some(UdsSnapshotHeader {
        record_number: *record_number,
        did_count: *did_count,
        payload_after_header: rest.to_vec(),
    })
}

pub fn parse_dtc_extended_data_record(body: &[u8]) -> Option<UdsExtendedDataParsed> {
    let (&record_number, rest) = body.split_first()?;
    Some(UdsExtendedDataParsed {
        record_number: format!("0x{record_number:02X}"),
        payload_hex: hex::encode_upper(rest),
        byte_values: rest.to_vec(),
    })
}

#[derive(Clone)]
pub struct UdsClient {
    transport: Arc<dyn TransportAdapter>,
    firewall: SafetyFirewall,
}

impl UdsClient {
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
        tier1_authorized: bool,
    ) -> Result<(Vec<u8>, f64)> {
        self.firewall
            .inspect_uds(&payload, &addr.ecu_id, clear_authorized, tier1_authorized)?;
        let Some(&expected_sid) = payload.first() else {
            return Err(ObdError::InvalidArgument(
                "Empty UDS request payload.".into(),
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
        check_negative_response(&addr.ecu_id, expected_sid, &resp.payload)?;
        Ok((resp.payload, resp.latency_ms))
    }

    pub fn tester_present(&self, addr: &EcuAddress, timeout_ms: u32) -> Result<f64> {
        let (_, latency_ms) = self.send(addr, vec![0x3E, 0x00], timeout_ms, false, false)?;
        Ok(latency_ms)
    }

    pub fn diagnostic_session_control(&self, addr: &EcuAddress, session: u8) -> Result<String> {
        let (raw, _) = self.send(addr, vec![0x10, session], 1000, false, false)?;
        Ok(hex::encode_upper(&raw))
    }

    pub fn read_did(&self, addr: &EcuAddress, did: u16, timeout_ms: u32) -> Result<UdsDidResponse> {
        let [hi, lo] = did.to_be_bytes();
        let (raw, latency_ms) = self.send(addr, vec![0x22, hi, lo], timeout_ms, false, false)?;
        let [_, resp_hi, resp_lo, data @ ..] = raw.as_slice() else {
            return Err(ObdError::InvalidArgument(format!(
                "Unexpected UDS 0x22 response for DID 0x{did:04X}: {}",
                hex::encode_upper(&raw)
            )));
        };
        if u16::from_be_bytes([*resp_hi, *resp_lo]) != did {
            return Err(ObdError::InvalidArgument(format!(
                "Unexpected UDS 0x22 response for DID 0x{did:04X}: {}",
                hex::encode_upper(&raw)
            )));
        }
        Ok(UdsDidResponse {
            did,
            data: data.to_vec(),
            latency_ms,
            raw_hex: hex::encode_upper(&raw),
        })
    }

    pub fn read_dtcs_by_status_mask(
        &self,
        addr: &EcuAddress,
        status_mask: u8,
    ) -> Result<Vec<RawUdsDtcRecord>> {
        let (raw, _) = self.send(addr, vec![0x19, 0x02, status_mask], 2000, false, false)?;
        let Some(entries) = raw.get(3..) else {
            return Ok(Vec::new());
        };
        let mut records = Vec::new();
        for &[b0, b1, ftb, status] in entries.as_chunks::<4>().0 {
            if let Some(code) = decode_dtc_2bytes(b0, b1) {
                records.push(RawUdsDtcRecord {
                    code,
                    failure_type_byte: ftb,
                    status_byte: status,
                    status_flags: decode_uds_dtc_status(status),
                    raw_hex: hex::encode_upper([b0, b1, ftb, status]),
                });
            }
        }
        Ok(records)
    }

    pub fn read_dtc_snapshot_by_number(
        &self,
        addr: &EcuAddress,
        dtc_bytes: [u8; 3],
        record_number: u8,
    ) -> Result<(Vec<u8>, String)> {
        let [d0, d1, d2] = dtc_bytes;
        let payload = vec![0x19, 0x04, d0, d1, d2, record_number];
        let (raw, _) = self.send(addr, payload, 2000, false, false)?;
        let body = raw.get(6..).unwrap_or(&[]).to_vec();
        Ok((body, hex::encode_upper(&raw)))
    }

    pub fn read_dtc_ext_data_by_number(
        &self,
        addr: &EcuAddress,
        dtc_bytes: [u8; 3],
        record_number: u8,
    ) -> Result<(Vec<u8>, String)> {
        let [d0, d1, d2] = dtc_bytes;
        let payload = vec![0x19, 0x06, d0, d1, d2, record_number];
        let (raw, _) = self.send(addr, payload, 2000, false, false)?;
        let body = raw.get(6..).unwrap_or(&[]).to_vec();
        Ok((body, hex::encode_upper(&raw)))
    }

    pub fn io_control(
        &self,
        addr: &EcuAddress,
        did: u16,
        control_param: u8,
        control_state: &[u8],
        tier1_authorized: bool,
    ) -> Result<String> {
        let [hi, lo] = did.to_be_bytes();
        let mut payload = Vec::with_capacity(4 + control_state.len());
        payload.extend_from_slice(&[0x2F, hi, lo, control_param]);
        payload.extend_from_slice(control_state);
        let (raw, _) = self.send(addr, payload, 2000, false, tier1_authorized)?;
        Ok(hex::encode_upper(&raw))
    }

    pub fn routine_control(
        &self,
        addr: &EcuAddress,
        subfunction: u8,
        routine_id: u16,
        option_record: &[u8],
        tier1_authorized: bool,
    ) -> Result<String> {
        let [hi, lo] = routine_id.to_be_bytes();
        let mut payload = Vec::with_capacity(4 + option_record.len());
        payload.extend_from_slice(&[0x31, subfunction, hi, lo]);
        payload.extend_from_slice(option_record);
        let (raw, _) = self.send(addr, payload, 2000, false, tier1_authorized)?;
        Ok(hex::encode_upper(&raw))
    }

    pub fn clear_dtcs(
        &self,
        addr: &EcuAddress,
        group_of_dtc: u32,
        clear_authorized: bool,
    ) -> Result<String> {
        let [_, b1, b2, b3] = group_of_dtc.to_be_bytes();
        let payload = vec![0x14, b1, b2, b3];
        let (raw, _) = self.send(addr, payload, 2000, clear_authorized, false)?;
        Ok(hex::encode_upper(&raw))
    }
}
