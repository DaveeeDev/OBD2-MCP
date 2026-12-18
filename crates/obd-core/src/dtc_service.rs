//! DTC reading, OBD II freeze frame & readiness, UDS snapshot/extended-data decoding,
//! and policy-gated two-phase DTC clearing with mandatory pre-clear backup.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use chrono::Utc;
use obd_protocol::{
    EcuAddress, Obd2Client, UdsClient, decode_dtc_2bytes, decode_ftb, encode_dtc_3bytes,
    lookup_dtc_description, parse_dtc_extended_data_record, parse_dtc_snapshot_header,
};
use obd_safety::{ConfirmationGate, clear_dtcs_warning_envelope, read_only_envelope};
use obd_types::{ObdError, Result, SignalDefinition, VehicleProfile, decode_signal};
use serde_json::{Map, Value, json};

use crate::audit::AuditLogger;

/// Options controlling which DTC categories and deduplication rules `read_dtcs` applies.
#[derive(Debug, Clone, Copy)]
pub struct ReadDtcsOptions {
    pub include_pending: bool,
    pub include_permanent: bool,
    pub include_inactive: bool,
    pub deduplicate: bool,
}

impl Default for ReadDtcsOptions {
    fn default() -> Self {
        Self {
            include_pending: true,
            include_permanent: true,
            include_inactive: false,
            deduplicate: true,
        }
    }
}

/// Read confirmed/pending/permanent OBD II DTCs and/or UDS `0x19 0x02` DTCs.
pub fn read_dtcs(
    profile: &VehicleProfile,
    obd2: &Obd2Client,
    uds: &UdsClient,
    audit: &AuditLogger,
    ecu_id: Option<&str>,
    options: ReadDtcsOptions,
) -> Result<Value> {
    let target_ecus = resolve_target_ecus(profile, ecu_id)?;
    let uds_status_mask: u8 = if options.include_inactive { 0xFF } else { 0x2F };

    let mut per_ecu = Vec::new();
    let mut total_dtcs: usize = 0;

    for ecu in target_ecus {
        let addr = EcuAddress::from(ecu);
        let mut entries = Vec::new();
        let mut notes = Vec::new();
        let mut uds_codes_seen: HashSet<String> = HashSet::new();

        if ecu.supports_uds {
            match uds.read_dtcs_by_status_mask(&addr, uds_status_mask) {
                Ok(records) => {
                    for rec in records {
                        uds_codes_seen.insert(rec.code.clone());
                        let desc = lookup_dtc_description(&rec.code, &profile.dtc_descriptions);
                        let ftb_desc = decode_ftb(rec.failure_type_byte);
                        entries.push(json!({
                            "code": rec.code,
                            "full_code": format!("{}-{:02X}", rec.code, rec.failure_type_byte),
                            "failure_type_byte": format!("0x{:02X}", rec.failure_type_byte),
                            "failure_type_description": ftb_desc,
                            "description": desc,
                            "source": "uds_0x19_0x02",
                            "status_byte": format!("0x{:02X}", rec.status_byte),
                            "status_flags": rec.status_flags,
                            "raw_hex": rec.raw_hex,
                        }));
                    }
                }
                Err(err) => notes.push(format!("UDS 0x19 0x02 unavailable: {err}")),
            }
        }

        if ecu.supports_obd2 {
            let mut modes = vec![(0x03u8, "obd2_confirmed")];
            if options.include_pending {
                modes.push((0x07, "obd2_pending"));
            }
            if options.include_permanent {
                modes.push((0x0A, "obd2_permanent"));
            }

            for (mode, label) in modes {
                match obd2.read_dtcs_by_mode(&addr, mode) {
                    Ok((codes, raw_hex)) => {
                        for code in codes {
                            if options.deduplicate && uds_codes_seen.contains(&code) {
                                continue;
                            }
                            let desc = lookup_dtc_description(&code, &profile.dtc_descriptions);
                            entries.push(json!({
                                "code": code,
                                "description": desc,
                                "source": label,
                                "raw_hex": raw_hex,
                            }));
                        }
                    }
                    Err(err) => notes.push(format!("OBD II Mode 0x{mode:02X}: {err}")),
                }
            }
        }

        total_dtcs += entries.len();
        per_ecu.push(json!({
            "ecu_id": ecu.id,
            "ecu_name": ecu.name,
            "bus": ecu.bus,
            "dtc_count": entries.len(),
            "dtcs": entries,
            "notes": notes,
        }));
    }

    audit.log(
        "read_dtcs",
        json!({
            "ecu_id": ecu_id,
            "total_dtcs": total_dtcs,
            "include_inactive": options.include_inactive,
        }),
    );

    Ok(json!({
        "vehicle_profile": profile.id,
        "uds_status_mask": format!("0x{uds_status_mask:02X}"),
        "deduplicated": options.deduplicate,
        "total_dtcs": total_dtcs,
        "ecus": per_ecu,
        "safety": read_only_envelope(),
    }))
}

/// Read OBD II Mode `0x02` freeze frame captured when a DTC was stored.
pub fn read_freeze_frame(
    profile: &VehicleProfile,
    obd2: &Obd2Client,
    ecu_id: &str,
    frame_number: u8,
) -> Result<Value> {
    let ecu = profile.get_ecu(ecu_id)?;
    if !ecu.supports_obd2 {
        return Err(ObdError::InvalidArgument(format!(
            "ECU '{}' does not support OBD II Mode 0x02 freeze frames.",
            ecu.id
        )));
    }
    let addr = EcuAddress::from(ecu);

    let trigger_dtc = match obd2.read_freeze_frame_pid(&addr, 0x02, frame_number) {
        Ok(resp) => match resp.data.as_slice() {
            [b0, b1, ..] => decode_dtc_2bytes(*b0, *b1).map(|code| {
                json!({
                    "code": code,
                    "description": lookup_dtc_description(&code, &profile.dtc_descriptions),
                })
            }),
            _ => None,
        },
        Err(_) => None,
    };

    let mut values = Map::new();
    for sig in &ecu.signals {
        let Some(pid) = sig.pid else { continue };
        if pid == 0x00 || pid == 0x01 || pid == 0x20 || pid == 0x40 {
            continue;
        }
        if let Ok(resp) = obd2.read_freeze_frame_pid(&addr, pid, frame_number)
            && let Ok(val) = decode_signal(&resp.data, &sig.scaling)
        {
            values.insert(
                sig.id.clone(),
                json!({
                    "name": sig.name,
                    "value": val,
                    "unit": sig.unit,
                }),
            );
        }
    }

    Ok(json!({
        "ecu_id": ecu.id,
        "frame_number": frame_number,
        "trigger_dtc": trigger_dtc,
        "signals": values,
        "safety": read_only_envelope(),
    }))
}

/// Read UDS `0x19 0x04` (snapshot record) and `0x19 0x06` (extended data) for a specific DTC.
///
/// Profile-aware DID decoding lives here in `obd-core`, keeping `obd-protocol` purely byte-oriented.
pub fn read_uds_dtc_details(
    profile: &VehicleProfile,
    uds: &UdsClient,
    ecu_id: &str,
    dtc_code: &str,
    failure_type_byte: u8,
    record_number: u8,
) -> Result<Value> {
    let ecu = profile.get_ecu(ecu_id)?;
    if !ecu.supports_uds {
        return Err(ObdError::InvalidArgument(format!(
            "ECU '{}' does not support UDS 0x19 extended DTC details.",
            ecu.id
        )));
    }
    let dtc_bytes = encode_dtc_3bytes(dtc_code, failure_type_byte)?;
    let addr = EcuAddress::from(ecu);

    // Build DID lookup map from ECU signals (plus all profile ECUs as fallback for shared DIDs like 0xDD01)
    let mut did_map: BTreeMap<u16, &SignalDefinition> = BTreeMap::new();
    for other_ecu in profile.ecus.values() {
        for sig in &other_ecu.signals {
            if let Some(did) = sig.did {
                did_map.entry(did).or_insert(sig);
            }
        }
    }
    for sig in &ecu.signals {
        if let Some(did) = sig.did {
            did_map.insert(did, sig);
        }
    }

    let snapshot = match uds.read_dtc_snapshot_by_number(&addr, dtc_bytes, record_number) {
        Ok((body, raw_hex)) => {
            let parsed = parse_dtc_snapshot_header(&body).map(|hdr| {
                let decoded_dids =
                    decode_snapshot_dids(&hdr.payload_after_header, hdr.did_count, &did_map);
                json!({
                    "record_number": format!("0x{:02X}", hdr.record_number),
                    "did_count": hdr.did_count,
                    "dids": decoded_dids,
                })
            });
            json!({
                "available": true,
                "raw_hex": raw_hex,
                "parsed": parsed,
            })
        }
        Err(err) => json!({
            "available": false,
            "error": err.to_string(),
        }),
    };

    let extended_data = match uds.read_dtc_ext_data_by_number(&addr, dtc_bytes, record_number) {
        Ok((body, raw_hex)) => {
            let parsed = parse_dtc_extended_data_record(&body);
            json!({
                "available": true,
                "raw_hex": raw_hex,
                "parsed": parsed,
            })
        }
        Err(err) => json!({
            "available": false,
            "error": err.to_string(),
        }),
    };

    Ok(json!({
        "ecu_id": ecu.id,
        "dtc_code": dtc_code.to_ascii_uppercase(),
        "failure_type_byte": format!("0x{failure_type_byte:02X}"),
        "failure_type_description": decode_ftb(failure_type_byte),
        "description": lookup_dtc_description(dtc_code, &profile.dtc_descriptions),
        "record_number": format!("0x{record_number:02X}"),
        "snapshot": snapshot,
        "extended_data": extended_data,
        "safety": read_only_envelope(),
    }))
}

fn decode_snapshot_dids(
    payload: &[u8],
    did_count: u8,
    did_map: &BTreeMap<u16, &SignalDefinition>,
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    for _ in 0..did_count {
        let Some([hi, lo]) = payload.get(cursor..cursor.saturating_add(2)) else {
            break;
        };
        let did = u16::from_be_bytes([*hi, *lo]);
        cursor = cursor.saturating_add(2);
        if let Some(sig) = did_map.get(&did) {
            let need = sig
                .scaling
                .byte_offset
                .saturating_add(sig.scaling.byte_length);
            if let Some(slice) = payload.get(cursor..cursor.saturating_add(need)) {
                let decoded = decode_signal(slice, &sig.scaling).ok();
                out.push(json!({
                    "did": format!("0x{did:04X}"),
                    "signal_id": sig.id,
                    "name": sig.name,
                    "value": decoded,
                    "unit": sig.unit,
                    "raw_hex": hex::encode_upper(slice),
                }));
                cursor = cursor.saturating_add(need);
                continue;
            }
        }
        // Unknown DID length — emit remaining tail cleanly and stop scanning
        let rest = payload.get(cursor..).unwrap_or(&[]);
        out.push(json!({
            "did": format!("0x{did:04X}"),
            "signal_id": Value::Null,
            "raw_remaining_hex": hex::encode_upper(rest),
            "note": "Unknown DID length in snapshot; add DID to ECU profile for structured decoding.",
        }));
        break;
    }
    out
}

/// Read OBD II Mode `0x01` PID `0x01` MIL status and emission readiness monitors.
pub fn read_obd_readiness(
    profile: &VehicleProfile,
    obd2: &Obd2Client,
    ecu_id: &str,
) -> Result<Value> {
    let ecu = profile.get_ecu(ecu_id)?;
    if !ecu.supports_obd2 {
        return Err(ObdError::InvalidArgument(format!(
            "ECU '{}' does not support OBD II readiness (Mode 0x01 PID 0x01).",
            ecu.id
        )));
    }
    let addr = EcuAddress::from(ecu);
    let resp = obd2.read_pid(&addr, 0x01, 1000)?;
    let [a, b, c, d, ..] = resp.data.as_slice() else {
        return Err(ObdError::InvalidArgument(format!(
            "PID 0x01 response too short: {}",
            resp.raw_hex
        )));
    };
    let (a, b, c, d) = (*a, *b, *c, *d);
    let mil_on = (a & 0x80) != 0;
    let dtc_count = a & 0x7F;
    let ignition_bit_raw = (b >> 3) & 1;
    let is_compression = ignition_bit_raw == 1;

    let mut monitors = Vec::new();
    let base_monitors = [
        ("misfire", 0u8, 4u8),
        ("fuel_system", 1, 5),
        ("components", 2, 6),
    ];
    for (name, avail_bit, inc_bit) in base_monitors {
        let supported = (b & (1 << avail_bit)) != 0;
        let incomplete = (b & (1 << inc_bit)) != 0;
        monitors.push(json!({
            "monitor": name,
            "supported": supported,
            "complete": supported && !incomplete,
        }));
    }

    let specific_names: [&str; 8] = if is_compression {
        [
            "nmhc_catalyst",
            "nox_scr_aftertreatment",
            "reserved_2",
            "boost_pressure",
            "reserved_4",
            "exhaust_gas_sensor",
            "pm_filter_dpf",
            "egr_or_vvt_system",
        ]
    } else {
        [
            "catalyst",
            "heated_catalyst",
            "evaporative_system",
            "secondary_air_system",
            "ac_refrigerant",
            "oxygen_sensor",
            "oxygen_sensor_heater",
            "egr_or_vvt_system",
        ]
    };

    for (bit, name) in specific_names.iter().enumerate() {
        let supported = (c & (1 << bit)) != 0;
        let incomplete = (d & (1 << bit)) != 0;
        if supported {
            monitors.push(json!({
                "monitor": name,
                "supported": true,
                "complete": !incomplete,
            }));
        }
    }

    Ok(json!({
        "ecu_id": ecu.id,
        "mil_on": mil_on,
        "confirmed_dtc_count": dtc_count,
        "ignition_type": if is_compression { "compression_diesel" } else { "spark_petrol" },
        "ignition_type_bit_raw": ignition_bit_raw,
        "ignition_type_note": "Byte B bit 3 reports 0=spark / 1=compression. Some Euro-4 diesel ECUs report bit 3 = 0 despite being compression-ignition; verify against engine code.",
        "monitors": monitors,
        "raw_hex": resp.raw_hex,
        "safety": read_only_envelope(),
    }))
}

/// Phase 1 of clearing DTCs: issue a short-lived single-use confirmation token (requires `allow_clear_dtcs = true`).
pub fn prepare_clear_dtcs(
    profile: &VehicleProfile,
    confirmation: &ConfirmationGate,
    audit: &AuditLogger,
    allow_clear_dtcs: bool,
    ecu_id: Option<&str>,
    reason: &str,
) -> Result<Value> {
    if !allow_clear_dtcs {
        return Err(ObdError::SafetyBlocked {
            message:
                "Clearing DTCs is disabled by configuration (`safety.allow_clear_dtcs = false`)."
                    .into(),
            reason: "allow_clear_dtcs_disabled".into(),
        });
    }
    if reason.trim().len() < 4 {
        return Err(ObdError::InvalidArgument(
            "Provide a brief diagnostic reason (at least 4 characters) before clearing DTCs."
                .into(),
        ));
    }
    let scope = ecu_id.unwrap_or("all");
    if let Some(eid) = ecu_id {
        let _ = profile.get_ecu(eid)?;
    }

    let pending = confirmation.issue(
        "clear_dtcs",
        scope,
        json!({ "ecu_id": ecu_id, "reason": reason.trim() }),
    );
    audit.log(
        "prepare_clear_dtcs",
        json!({ "scope": scope, "reason": reason.trim() }),
    );

    Ok(json!({
        "status": "confirmation_required",
        "confirmation_token": pending.token,
        "expires_in_sec": pending.expires_in_sec,
        "scope": scope,
        "reason": reason.trim(),
        "safety": clear_dtcs_warning_envelope("prepare"),
    }))
}

/// Phase 2 of clearing DTCs: verify token, write mandatory pre-clear DTC backup, then execute clear.
#[allow(clippy::too_many_arguments)]
pub fn clear_dtcs(
    profile: &VehicleProfile,
    obd2: &Obd2Client,
    uds: &UdsClient,
    confirmation: &ConfirmationGate,
    audit: &AuditLogger,
    backups_dir: &Path,
    allow_clear_dtcs: bool,
    confirmation_token: &str,
    ecu_id: Option<&str>,
) -> Result<Value> {
    if !allow_clear_dtcs {
        return Err(ObdError::SafetyBlocked {
            message:
                "Clearing DTCs is disabled by configuration (`safety.allow_clear_dtcs = false`)."
                    .into(),
            reason: "allow_clear_dtcs_disabled".into(),
        });
    }
    let scope = ecu_id.unwrap_or("all");
    confirmation.verify_and_consume(confirmation_token, "clear_dtcs", scope)?;

    // Mandatory pre-clear DTC backup snapshot
    let pre_clear_snapshot = read_dtcs(
        profile,
        obd2,
        uds,
        audit,
        ecu_id,
        ReadDtcsOptions {
            include_pending: true,
            include_permanent: true,
            include_inactive: true,
            deduplicate: false,
        },
    )?;
    // Refuse to clear if every single target ECU failed pre-clear backup readout
    if let Some(ecu_results) = pre_clear_snapshot.get("ecus").and_then(Value::as_array)
        && !ecu_results.is_empty()
        && ecu_results.iter().all(|e| {
            e.get("error").is_some_and(|v| !v.is_null())
                && e.get("dtcs")
                    .and_then(Value::as_array)
                    .is_none_or(Vec::is_empty)
        })
    {
        return Err(ObdError::NoVehicleResponse(
            "Pre-clear DTC backup could not read any target ECU; aborting clear_dtcs for safety."
                .into(),
        ));
    }

    let _ = fs::create_dir_all(backups_dir);
    let safe_profile_id: String = profile
        .id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let backup_path = backups_dir.join(format!(
        "dtc_backup_{safe_profile_id}_{}.json",
        Utc::now().format("%Y%m%d_%H%M%S_%3f")
    ));
    let backup_text = serde_json::to_string_pretty(&pre_clear_snapshot)
        .map_err(|e| ObdError::Internal(format!("Failed to serialize DTC backup: {e}")))?;
    fs::write(&backup_path, backup_text).map_err(|e| {
        ObdError::Internal(format!(
            "Mandatory pre-clear DTC backup failed at '{}': {e}",
            backup_path.display()
        ))
    })?;

    let target_ecus = resolve_target_ecus(profile, ecu_id)?;
    let mut cleared = Vec::new();
    for ecu in target_ecus {
        let addr = EcuAddress::from(ecu);
        let uds_res = if ecu.supports_uds {
            Some(uds.clear_dtcs(&addr, 0x00FF_FFFF, true))
        } else {
            None
        };
        let obd_res = if ecu.supports_obd2 {
            Some(obd2.clear_dtcs(&addr, true))
        } else {
            None
        };
        cleared.push(json!({
            "ecu_id": ecu.id,
            "uds_0x14": uds_res.map(|r| match r {
                Ok(raw) => json!({ "ok": true, "raw_hex": raw }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }),
            "obd2_0x04": obd_res.map(|r| match r {
                Ok(raw) => json!({ "ok": true, "raw_hex": raw }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            }),
        }));
    }

    audit.log(
        "clear_dtcs_executed",
        json!({
            "scope": scope,
            "backup_path": backup_path.display().to_string(),
            "results": cleared,
        }),
    );

    Ok(json!({
        "status": "cleared",
        "scope": scope,
        "backup_path": backup_path.display().to_string(),
        "results": cleared,
        "safety": clear_dtcs_warning_envelope("clear"),
    }))
}

fn resolve_target_ecus<'a>(
    profile: &'a VehicleProfile,
    ecu_id: Option<&str>,
) -> Result<Vec<&'a obd_types::EcuDefinition>> {
    if let Some(eid) = ecu_id {
        Ok(vec![profile.get_ecu(eid)?])
    } else {
        Ok(profile.ecus.values().collect())
    }
}
