//! SAE J1979 (OBD II) and ISO 14229-1 (UDS) protocol clients and standard decoders.
//!
//! Strictly depends on `obd-types` and `obd-safety` only. Every outbound frame
//! passes through `SafetyFirewall` before reaching any `TransportAdapter`.

pub mod dtc;
pub mod dtc_standard;
pub mod nrc;
pub mod obd2;
pub mod uds;

use obd_types::EcuDefinition;

/// Compact addressing bundle passed to `Obd2Client` and `UdsClient`.
#[derive(Debug, Clone)]
pub struct EcuAddress {
    pub ecu_id: String,
    pub bus: String,
    pub tx_id: u32,
    pub rx_id: u32,
    pub extended_addressing: bool,
    pub target_address: Option<u8>,
    pub source_address: Option<u8>,
}

impl From<&EcuDefinition> for EcuAddress {
    fn from(ecu: &EcuDefinition) -> Self {
        Self {
            ecu_id: ecu.id.clone(),
            bus: ecu.bus.clone(),
            tx_id: ecu.tx_id,
            rx_id: ecu.rx_id,
            extended_addressing: ecu.extended_addressing,
            target_address: ecu.isotp_target_address,
            source_address: ecu.isotp_source_address,
        }
    }
}

pub use dtc::{
    UdsDtcStatusFlags, decode_dtc_2bytes, decode_uds_dtc_status, encode_dtc_3bytes,
    lookup_dtc_description,
};
pub use dtc_standard::{decode_ftb, lookup_standard_dtc};
pub use nrc::{NrcInfo, check_negative_response, decode_nrc};
pub use obd2::{Obd2Client, ObdPidResponse};
pub use uds::{
    RawUdsDtcRecord, UdsClient, UdsDidResponse, UdsExtendedDataParsed, UdsSnapshotHeader,
    parse_dtc_extended_data_record, parse_dtc_snapshot_header,
};
