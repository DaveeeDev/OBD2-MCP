//! ISO 14229-1 UDS Negative Response Code (NRC) decoder.

use obd_types::{ObdError, Result};

#[derive(Debug, Clone)]
pub struct NrcInfo {
    pub code: u8,
    pub name: String,
    pub explanation: String,
}

/// Decode a UDS NRC byte into human-readable English name and explanation.
pub fn decode_nrc(nrc: u8) -> NrcInfo {
    let (name, explanation) = match nrc {
        0x10 => ("generalReject", "General rejection by the ECU."),
        0x11 => (
            "serviceNotSupported",
            "This diagnostic service is not supported by this ECU.",
        ),
        0x12 => (
            "subFunctionNotSupported",
            "This sub-function or PID is not supported by this ECU.",
        ),
        0x13 => (
            "incorrectMessageLengthOrInvalidFormat",
            "Invalid message length or parameter format.",
        ),
        0x14 => (
            "responseTooLong",
            "ECU response exceeds the maximum buffer length.",
        ),
        0x21 => (
            "busyRepeatRequest",
            "ECU is temporarily busy — polling rate will be throttled.",
        ),
        0x22 => (
            "conditionsNotCorrect",
            "Preconditions not met (e.g. ignition off, engine running, or wrong state).",
        ),
        0x24 => (
            "requestSequenceError",
            "Invalid command sequence for this diagnostic workflow.",
        ),
        0x31 => (
            "requestOutOfRange",
            "Requested DID, PID, or parameter is out of range for this ECU.",
        ),
        0x33 => (
            "securityAccessDenied",
            "Access requires SecurityAccess (coding/write access is permanently blocked).",
        ),
        0x35 => ("invalidKey", "Invalid security key."),
        0x70 => ("uploadDownloadNotAccepted", "Upload/download rejected."),
        0x72 => ("generalProgrammingFailure", "Programming failure."),
        0x78 => (
            "requestCorrectlyReceivedResponsePending",
            "ECU is still processing the request (ResponsePending).",
        ),
        0x7E => (
            "subFunctionNotSupportedInActiveSession",
            "Sub-function not supported in the active diagnostic session.",
        ),
        0x7F => (
            "serviceNotSupportedInActiveSession",
            "Service not supported in the active diagnostic session.",
        ),
        _ => {
            return NrcInfo {
                code: nrc,
                name: format!("unknownNRC_0x{nrc:02X}"),
                explanation: format!("Manufacturer-specific or unknown NRC 0x{nrc:02X}."),
            };
        }
    };
    NrcInfo {
        code: nrc,
        name: name.to_string(),
        explanation: explanation.to_string(),
    }
}

/// Inspect a UDS/OBD response payload and return `ObdError::UdsNegativeResponse` on `0x7F`
/// or an unexpected positive response service ID.
pub fn check_negative_response(ecu_id: &str, expected_sid: u8, payload: &[u8]) -> Result<()> {
    if payload.len() >= 3 && payload[0] == 0x7F {
        let rejected_sid = payload[1];
        let nrc = payload[2];
        let info = decode_nrc(nrc);
        return Err(ObdError::UdsNegativeResponse {
            ecu_id: ecu_id.to_string(),
            service_id: rejected_sid,
            nrc,
            nrc_name: info.name,
            explanation: info.explanation,
            raw_hex: hex::encode_upper(payload),
        });
    }
    let positive_sid = expected_sid.wrapping_add(0x40);
    if payload.first().copied() != Some(positive_sid) {
        let got = payload
            .first()
            .map_or_else(|| "<empty>".to_string(), |b| format!("0x{b:02X}"));
        return Err(ObdError::UdsNegativeResponse {
            ecu_id: ecu_id.to_string(),
            service_id: expected_sid,
            nrc: 0x10,
            nrc_name: "unexpectedPositiveResponseId".into(),
            explanation: format!("Expected positive response 0x{positive_sid:02X}, got {got}."),
            raw_hex: hex::encode_upper(payload),
        });
    }
    Ok(())
}
