//! SAE J2012 / ISO 14229-1 DTC encoding, decoding, and status-byte interpretation.

use std::collections::BTreeMap;

use obd_types::{ObdError, Result};
use serde::Serialize;

use crate::dtc_standard::lookup_standard_dtc;

/// Decoded ISO 14229-1 DTC status byte bits.
#[derive(Debug, Clone, Serialize)]
pub struct UdsDtcStatusFlags {
    pub test_failed: bool,
    pub test_failed_this_operation_cycle: bool,
    pub pending_dtc: bool,
    pub confirmed_dtc: bool,
    pub test_not_completed_since_last_clear: bool,
    pub test_failed_since_last_clear: bool,
    pub test_not_completed_this_operation_cycle: bool,
    pub warning_indicator_requested: bool,
}

/// Decode a 2-byte OBD II / UDS DTC high+low pair into a 5-character code (e.g. `P0671`, `U0252`).
pub fn decode_dtc_2bytes(b1: u8, b2: u8) -> Option<String> {
    if b1 == 0 && b2 == 0 {
        return None;
    }
    let prefix = match (b1 >> 6) & 0x03 {
        0 => 'P',
        1 => 'C',
        2 => 'B',
        _ => 'U',
    };
    let d1 = (b1 >> 4) & 0x03;
    let d2 = b1 & 0x0F;
    let d3 = (b2 >> 4) & 0x0F;
    let d4 = b2 & 0x0F;
    Some(format!("{prefix}{d1:X}{d2:X}{d3:X}{d4:X}"))
}

/// Encode a 5-character DTC (`P0101`) + Failure Type Byte into 3 UDS DTC bytes.
pub fn encode_dtc_3bytes(code: &str, ftb: u8) -> Result<[u8; 3]> {
    let clean = code.trim().to_ascii_uppercase();
    let Some((&first_byte, rest_bytes)) = clean.as_bytes().split_first() else {
        return Err(ObdError::InvalidArgument(format!(
            "Invalid DTC code '{code}' (expected 5 characters like 'P0101' or 'U0252')."
        )));
    };
    if rest_bytes.len() != 4 {
        return Err(ObdError::InvalidArgument(format!(
            "Invalid DTC code '{code}' (expected 5 characters like 'P0101' or 'U0252')."
        )));
    }
    let prefix_bits: u8 = match first_byte {
        b'P' => 0,
        b'C' => 1,
        b'B' => 2,
        b'U' => 3,
        _ => {
            return Err(ObdError::InvalidArgument(format!(
                "Invalid DTC prefix in '{code}' (must start with P, C, B, or U)."
            )));
        }
    };
    if !rest_bytes.iter().all(u8::is_ascii_hexdigit) {
        return Err(ObdError::InvalidArgument(format!(
            "Invalid hex digits in DTC code '{code}'."
        )));
    }
    let rest_str = std::str::from_utf8(rest_bytes).map_err(|_| {
        ObdError::InvalidArgument(format!("Invalid ASCII digits in DTC code '{code}'."))
    })?;
    let hex_part = u16::from_str_radix(rest_str, 16).map_err(|_| {
        ObdError::InvalidArgument(format!("Invalid hex digits in DTC code '{code}'."))
    })?;
    let d1 = ((hex_part >> 12) & 0x0F) as u8;
    if d1 > 3 {
        return Err(ObdError::InvalidArgument(format!(
            "First digit after prefix in '{code}' must be 0..=3."
        )));
    }
    let b1 = (prefix_bits << 6) | (d1 << 4) | (((hex_part >> 8) & 0x0F) as u8);
    let b2 = (hex_part & 0xFF) as u8;
    Ok([b1, b2, ftb])
}

/// Decode an ISO 14229-1 status byte into named boolean flags.
pub fn decode_uds_dtc_status(status: u8) -> UdsDtcStatusFlags {
    UdsDtcStatusFlags {
        test_failed: (status & 0x01) != 0,
        test_failed_this_operation_cycle: (status & 0x02) != 0,
        pending_dtc: (status & 0x04) != 0,
        confirmed_dtc: (status & 0x08) != 0,
        test_not_completed_since_last_clear: (status & 0x10) != 0,
        test_failed_since_last_clear: (status & 0x20) != 0,
        test_not_completed_this_operation_cycle: (status & 0x40) != 0,
        warning_indicator_requested: (status & 0x80) != 0,
    }
}

/// Resolve a DTC description: profile override -> built-in SAE J2012 -> generic category fallback.
pub fn lookup_dtc_description(code: &str, overrides: &BTreeMap<String, String>) -> String {
    let key = code.trim().to_ascii_uppercase();
    if let Some(desc) = overrides.get(&key) {
        return desc.clone();
    }
    if let Some(std_desc) = lookup_standard_dtc(&key) {
        return std_desc.to_string();
    }
    let domain = match key.as_bytes().first().copied() {
        Some(b'P') => "Powertrain",
        Some(b'C') => "Chassis",
        Some(b'B') => "Body",
        Some(b'U') => "Network / Communication",
        _ => "Diagnostic",
    };
    format!("{domain} fault code {key} (no local plaintext description in profile)")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_dtc_codes() {
        assert_eq!(decode_dtc_2bytes(0x06, 0x71).as_deref(), Some("P0671"));
        assert_eq!(decode_dtc_2bytes(0xC2, 0x52).as_deref(), Some("U0252"));
        assert_eq!(
            encode_dtc_3bytes("P0101", 0x16).unwrap(),
            [0x01, 0x01, 0x16]
        );
        assert_eq!(
            encode_dtc_3bytes("U0252", 0x00).unwrap(),
            [0xC2, 0x52, 0x00]
        );
    }
}
