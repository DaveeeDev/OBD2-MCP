//! Read-only ECU identification, CAN bus ECU discovery (11-bit & 29-bit),
//! ad-hoc UDS DID reading, and bounded UDS DID range discovery.

use std::collections::BTreeSet;

use obd_protocol::{EcuAddress, Obd2Client, UdsClient};
use obd_safety::read_only_envelope;
use obd_types::{ObdError, Result, ScalingSpec, VehicleProfile, decode_signal};
use serde_json::{Map, Value, json};

use crate::audit::AuditLogger;
use crate::recorder::TokenBucket;

pub const MAX_DISCOVERY_RX_OFFSETS: usize = 4;
pub const MAX_EXTENDED_29BIT_SCAN_IDS: usize = 256;
pub const MAX_DISCOVER_UDS_DIDS: usize = 256;

const STANDARD_ID_DIDS: &[(u16, &str)] = &[
    (0xF190, "VIN"),
    (0xF180, "Boot Software Identification"),
    (0xF186, "Active Diagnostic Session"),
    (0xF187, "Manufacturer Spare Part Number"),
    (0xF188, "Manufacturer ECU Software Number"),
    (0xF189, "Manufacturer ECU Software Version"),
    (0xF18A, "System Supplier Identifier"),
    (0xF18B, "ECU Manufacturing Date"),
    (0xF18C, "ECU Serial Number"),
    (0xF191, "Manufacturer ECU Hardware Number"),
    (0xF192, "Supplier ECU Hardware Number"),
    (0xF193, "Supplier ECU Hardware Version"),
    (0xF194, "Supplier ECU Software Number"),
    (0xF195, "Supplier ECU Software Version"),
    (0xF197, "System Name or Engine Type"),
];

/// Read standard identification DIDs, OBD II VIN, and supported OBD II PIDs for an ECU.
pub fn read_ecu_info(
    profile: &VehicleProfile,
    obd2: &Obd2Client,
    uds: &UdsClient,
    ecu_id: &str,
) -> Result<Value> {
    let ecu = profile.get_ecu(ecu_id)?;
    let addr = EcuAddress::from(ecu);

    let mut did_set: BTreeSet<u16> = ecu.identification_dids.iter().copied().collect();
    for &(std_did, _) in &[
        (0xF190u16, "VIN"),
        (0xF180, "Boot"),
        (0xF187, "Part"),
        (0xF188, "SW"),
        (0xF18C, "SN"),
        (0xF191, "HW"),
    ] {
        did_set.insert(std_did);
    }

    let mut id_dids = Vec::new();
    if ecu.supports_uds {
        for did in did_set {
            let label = STANDARD_ID_DIDS
                .iter()
                .find(|(d, _)| *d == did)
                .map_or("Custom Identification DID", |(_, name)| *name);
            match uds.read_did(&addr, did, 800) {
                Ok(resp) => {
                    id_dids.push(json!({
                        "did": format!("0x{did:04X}"),
                        "label": label,
                        "ascii": bytes_to_clean_ascii(&resp.data),
                        "raw_hex": hex::encode_upper(&resp.data),
                        "byte_length": resp.data.len(),
                    }));
                }
                Err(err @ ObdError::AdapterDisconnected(_)) => return Err(err),
                Err(_) => {}
            }
        }
    }

    let obd2_vin = if ecu.supports_obd2 {
        match obd2.read_vin(&addr) {
            Ok(v) => v,
            Err(err @ ObdError::AdapterDisconnected(_)) => return Err(err),
            Err(_) => None,
        }
    } else {
        None
    };

    let supported_pids: Vec<String> = if ecu.supports_obd2 {
        match obd2.read_supported_pids(&addr) {
            Ok(pids) => pids.into_iter().map(|p| format!("0x{p:02X}")).collect(),
            Err(err @ ObdError::AdapterDisconnected(_)) => return Err(err),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };

    let reachable = !id_dids.is_empty() || obd2_vin.is_some() || !supported_pids.is_empty();

    Ok(json!({
        "ecu_id": ecu.id,
        "ecu_name": ecu.name,
        "bus": ecu.bus,
        "tx_id": format!("0x{:03X}", ecu.tx_id),
        "rx_id": format!("0x{:03X}", ecu.rx_id),
        "reachable": reachable,
        "obd2_vin": obd2_vin,
        "supported_obd2_pids": supported_pids,
        "identification_dids": id_dids,
        "safety": read_only_envelope(),
    }))
}

/// Discover responding ECUs on a bus using read-only UDS `TesterPresent` (`0x3E 0x00`).
#[allow(clippy::too_many_arguments)]
pub fn discover_ecus(
    profile: &VehicleProfile,
    uds: &UdsClient,
    audit: &AuditLogger,
    bus: &str,
    start_id: u32,
    end_id: u32,
    rx_offsets: &[i32],
    extended_addressing: bool,
    timeout_ms: u32,
) -> Result<Value> {
    let bus_def = profile.get_bus(bus)?;
    if start_id > end_id {
        return Err(ObdError::InvalidArgument(format!(
            "start_id (0x{start_id:X}) must be <= end_id (0x{end_id:X})."
        )));
    }
    if extended_addressing {
        if end_id > 0x1FFF_FFFF {
            return Err(ObdError::InvalidArgument(
                "29-bit CAN IDs must be <= 0x1FFFFFFF.".into(),
            ));
        }
        let count = (end_id - start_id) as usize + 1;
        if count > MAX_EXTENDED_29BIT_SCAN_IDS {
            return Err(ObdError::InvalidArgument(format!(
                "29-bit ECU discovery is limited to {MAX_EXTENDED_29BIT_SCAN_IDS} IDs per call (requested {count})."
            )));
        }
    } else if start_id < 0x700 || end_id > 0x7F7 {
        return Err(ObdError::InvalidArgument(
            "11-bit ECU discovery range must stay within 0x700..=0x7F7.".into(),
        ));
    }

    let offsets: Vec<i32> = if rx_offsets.is_empty() {
        vec![8]
    } else if rx_offsets.len() > MAX_DISCOVERY_RX_OFFSETS {
        return Err(ObdError::InvalidArgument(format!(
            "At most {MAX_DISCOVERY_RX_OFFSETS} rx_offsets allowed per discovery call."
        )));
    } else {
        rx_offsets.to_vec()
    };

    // Prioritize standard OBD II range 0x7E0..=0x7E7 first when scanning 11-bit IDs
    let mut scan_order = Vec::new();
    if extended_addressing {
        for id in start_id..=end_id {
            scan_order.push(id);
        }
    } else {
        for id in 0x7E0..=0x7E7 {
            if id >= start_id && id <= end_id {
                scan_order.push(id);
            }
        }
        for id in start_id..=end_id {
            if !(0x7E0..=0x7E7).contains(&id) {
                scan_order.push(id);
            }
        }
    }

    let max_rps = bus_def.max_requests_per_sec.min(15.0);
    let mut bucket = TokenBucket::new(max_rps);
    let clamped_timeout = timeout_ms.clamp(40, 1000);
    let mut found = Vec::new();

    for tx_id in scan_order {
        for &offset in &offsets {
            let rx_signed = i64::from(tx_id) + i64::from(offset);
            let max_id = if extended_addressing {
                0x1FFF_FFFFi64
            } else {
                0x7FFi64
            };
            if rx_signed < 0 || rx_signed > max_id {
                continue;
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let rx_id = rx_signed as u32;
            bucket.acquire();

            let addr = EcuAddress {
                ecu_id: format!("probe_{tx_id:X}"),
                bus: bus.to_string(),
                tx_id,
                rx_id,
                extended_addressing,
                target_address: None,
                source_address: None,
            };

            if let Ok(latency_ms) = uds.tester_present(&addr, clamped_timeout) {
                let mut id_info = Map::new();
                for &(did, key) in &[
                    (0xF190u16, "vin"),
                    (0xF187, "part_number"),
                    (0xF188, "software_number"),
                    (0xF191, "hardware_number"),
                ] {
                    bucket.acquire();
                    if let Ok(resp) = uds.read_did(&addr, did, clamped_timeout) {
                        id_info.insert(key.into(), json!(bytes_to_clean_ascii(&resp.data)));
                    }
                }
                found.push(json!({
                    "bus": bus,
                    "tx_id": format!("0x{tx_id:03X}"),
                    "rx_id": format!("0x{rx_id:03X}"),
                    "tx_id_int": tx_id,
                    "rx_id_int": rx_id,
                    "rx_offset": offset,
                    "extended_addressing": extended_addressing,
                    "latency_ms": (latency_ms * 100.0).round() / 100.0,
                    "identification": id_info,
                }));
                break; // Found responding RX offset for this TX ID
            }
        }
    }

    audit.log(
        "discover_ecus",
        json!({
            "bus": bus,
            "start_id": format!("0x{start_id:X}"),
            "end_id": format!("0x{end_id:X}"),
            "found_count": found.len(),
        }),
    );

    Ok(json!({
        "bus": bus,
        "range": format!("0x{start_id:X}..=0x{end_id:X}"),
        "extended_addressing": extended_addressing,
        "found_count": found.len(),
        "ecus": found,
        "safety": read_only_envelope(),
    }))
}

/// Read an arbitrary UDS `0x22` Data Identifier from an ECU with optional declarative decoding.
pub fn read_uds_did(
    profile: &VehicleProfile,
    uds: &UdsClient,
    ecu_id: &str,
    did: u16,
    scaling: Option<&ScalingSpec>,
) -> Result<Value> {
    let ecu = profile.get_ecu(ecu_id)?;
    if !ecu.supports_uds {
        return Err(ObdError::InvalidArgument(format!(
            "ECU '{}' does not support UDS 0x22 ReadDataByIdentifier.",
            ecu.id
        )));
    }
    let addr = EcuAddress::from(ecu);
    let resp = uds.read_did(&addr, did, 1500)?;

    let decoded = if let Some(spec) = scaling {
        spec.validate()?;
        Some(decode_signal(&resp.data, spec)?)
    } else {
        None
    };

    Ok(json!({
        "ecu_id": ecu.id,
        "did": format!("0x{did:04X}"),
        "did_int": did,
        "byte_length": resp.data.len(),
        "data_hex": hex::encode_upper(&resp.data),
        "raw_response_hex": resp.raw_hex,
        "latency_ms": (resp.latency_ms * 100.0).round() / 100.0,
        "decoded_value": decoded,
        "interpretations": preview_bytes(&resp.data),
        "safety": read_only_envelope(),
    }))
}

/// Bounded read-only UDS `0x22` DID range scan (max 256 DIDs per call, rate-limited).
pub fn discover_uds_dids(
    profile: &VehicleProfile,
    uds: &UdsClient,
    audit: &AuditLogger,
    ecu_id: &str,
    start_did: u16,
    end_did: u16,
    timeout_ms: u32,
) -> Result<Value> {
    if start_did > end_did {
        return Err(ObdError::InvalidArgument(format!(
            "start_did (0x{start_did:04X}) must be <= end_did (0x{end_did:04X})."
        )));
    }
    let count = usize::from(end_did - start_did) + 1;
    if count > MAX_DISCOVER_UDS_DIDS {
        return Err(ObdError::InvalidArgument(format!(
            "UDS DID discovery is capped at {MAX_DISCOVER_UDS_DIDS} DIDs per call (requested {count})."
        )));
    }

    let ecu = profile.get_ecu(ecu_id)?;
    if !ecu.supports_uds {
        return Err(ObdError::InvalidArgument(format!(
            "ECU '{}' does not support UDS 0x22.",
            ecu.id
        )));
    }
    let bus = profile.get_bus(&ecu.bus)?;
    let mut bucket = TokenBucket::new(bus.max_requests_per_sec.min(12.0));
    let addr = EcuAddress::from(ecu);
    let clamped_timeout = timeout_ms.clamp(40, 1000);

    let mut supported = Vec::new();
    for did in start_did..=end_did {
        bucket.acquire();
        if let Ok(resp) = uds.read_did(&addr, did, clamped_timeout) {
            supported.push(json!({
                "did": format!("0x{did:04X}"),
                "did_int": did,
                "byte_length": resp.data.len(),
                "data_hex": hex::encode_upper(&resp.data),
                "interpretations": preview_bytes(&resp.data),
            }));
        }
    }

    audit.log(
        "discover_uds_dids",
        json!({
            "ecu_id": ecu.id,
            "start_did": format!("0x{start_did:04X}"),
            "end_did": format!("0x{end_did:04X}"),
            "found_count": supported.len(),
        }),
    );

    Ok(json!({
        "ecu_id": ecu.id,
        "range": format!("0x{start_did:04X}..=0x{end_did:04X}"),
        "scanned_count": count,
        "found_count": supported.len(),
        "dids": supported,
        "safety": read_only_envelope(),
    }))
}

fn bytes_to_clean_ascii(data: &[u8]) -> Option<String> {
    let printable: String = data
        .iter()
        .copied()
        .filter(|&b| (32..=126).contains(&b))
        .map(char::from)
        .collect();
    let trimmed = printable.trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn preview_bytes(data: &[u8]) -> Value {
    let mut map = Map::new();
    if let Some(ascii) = bytes_to_clean_ascii(data)
        && ascii.len() * 2 >= data.len()
    {
        map.insert("ascii".into(), json!(ascii));
    }
    match data {
        [b0] => {
            map.insert("u8".into(), json!(*b0));
            map.insert("i8".into(), json!(i8::from_be_bytes([*b0])));
        }
        [b0, b1] => {
            let arr = [*b0, *b1];
            map.insert("u16_be".into(), json!(u16::from_be_bytes(arr)));
            map.insert("i16_be".into(), json!(i16::from_be_bytes(arr)));
            map.insert("u16_le".into(), json!(u16::from_le_bytes(arr)));
        }
        [b0, b1, b2, b3] => {
            let arr = [*b0, *b1, *b2, *b3];
            map.insert("u32_be".into(), json!(u32::from_be_bytes(arr)));
            map.insert("i32_be".into(), json!(i32::from_be_bytes(arr)));
        }
        _ => {}
    }
    Value::Object(map)
}
