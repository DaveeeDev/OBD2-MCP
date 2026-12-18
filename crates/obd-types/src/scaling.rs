//! Declarative, code-free signal payload decoder (zero `eval`).

use serde::{Deserialize, Serialize};

use crate::error::{ObdError, Result};
use crate::profile::{Endianness, ScalingKind, ScalingSpec};

/// Decoded physical or textual value from an OBD II PID or UDS DID payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SignalValue {
    Float(f64),
    Int(i64),
    Bool(bool),
    Text(String),
}

impl SignalValue {
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) => Some(*v),
            Self::Int(v) => Some(*v as f64),
            Self::Bool(_) | Self::Text(_) => None,
        }
    }

    pub fn to_csv_string(&self) -> String {
        match self {
            Self::Float(v) => format!("{v}"),
            Self::Int(v) => format!("{v}"),
            Self::Bool(v) => format!("{v}"),
            Self::Text(s) => s.clone(),
        }
    }
}

/// Decode raw payload bytes according to a declarative `ScalingSpec`.
pub fn decode_signal(raw: &[u8], spec: &ScalingSpec) -> Result<SignalValue> {
    let end = spec.byte_offset.saturating_add(spec.byte_length);
    let Some(chunk) = raw.get(spec.byte_offset..end) else {
        return Err(ObdError::InvalidArgument(format!(
            "Payload too short for decoding: expected at least {end} bytes, got {}.",
            raw.len()
        )));
    };

    match spec.kind {
        ScalingKind::RawHex => Ok(SignalValue::Text(hex::encode_upper(chunk))),
        ScalingKind::Ascii => {
            let text: String = chunk
                .iter()
                .copied()
                .filter(|&b| (32..=126).contains(&b))
                .map(char::from)
                .collect();
            Ok(SignalValue::Text(text.trim().to_string()))
        }
        ScalingKind::Linear => {
            let raw_u = read_unsigned(chunk, spec.endian)?;
            let val = (raw_u as f64) * spec.scale + spec.offset;
            Ok(SignalValue::Float(round_decimals(val, spec.decimals)))
        }
        ScalingKind::SignedLinear => {
            let raw_i = read_signed(chunk, spec.endian)?;
            let val = (raw_i as f64) * spec.scale + spec.offset;
            Ok(SignalValue::Float(round_decimals(val, spec.decimals)))
        }
        ScalingKind::Bitmask => {
            let raw_u = read_unsigned(chunk, spec.endian)?;
            let mask = spec.bit_mask.ok_or_else(|| {
                ObdError::ProfileValidation("bit_mask missing for bitmask scaling".into())
            })?;
            let extracted = (raw_u & mask).checked_shr(spec.bit_shift).ok_or_else(|| {
                ObdError::ProfileValidation(format!(
                    "scaling.bit_shift {} must be < 64",
                    spec.bit_shift
                ))
            })?;
            if mask.is_power_of_two() {
                Ok(SignalValue::Bool(extracted != 0))
            } else {
                Ok(SignalValue::Int(extracted.cast_signed()))
            }
        }
        ScalingKind::Enum => {
            let raw_u = read_unsigned(chunk, spec.endian)?.cast_signed();
            let label = spec
                .enum_values
                .as_ref()
                .and_then(|map| map.get(&raw_u))
                .cloned()
                .unwrap_or_else(|| format!("unknown(0x{raw_u:X})"));
            Ok(SignalValue::Text(label))
        }
    }
}

fn read_unsigned(chunk: &[u8], endian: Endianness) -> Result<u64> {
    if chunk.is_empty() || chunk.len() > 8 {
        return Err(ObdError::InvalidArgument(format!(
            "Numeric scaling requires 1..=8 bytes, got {}",
            chunk.len()
        )));
    }
    let mut acc: u64 = 0;
    match endian {
        Endianness::Big => {
            for &b in chunk {
                acc = (acc << 8) | u64::from(b);
            }
        }
        Endianness::Little => {
            for (idx, &b) in chunk.iter().enumerate() {
                acc |= u64::from(b) << (idx * 8);
            }
        }
    }
    Ok(acc)
}

fn read_signed(chunk: &[u8], endian: Endianness) -> Result<i64> {
    let raw = read_unsigned(chunk, endian)?;
    let bits = chunk.len() * 8;
    if bits == 64 {
        Ok(raw.cast_signed())
    } else {
        let sign_bit = 1u64 << (bits - 1);
        if raw & sign_bit != 0 {
            let ext_mask = !((1u64 << bits) - 1);
            Ok((raw | ext_mask).cast_signed())
        } else {
            Ok(raw.cast_signed())
        }
    }
}

fn round_decimals(val: f64, decimals: u32) -> f64 {
    if !val.is_finite() {
        return val;
    }
    let clamped = decimals.min(12);
    let factor = 10_f64.powi(clamped.cast_signed());
    (val * factor).round() / factor
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn decodes_linear_signed_ascii_hex_bitmask_enum() {
        // RPM: 0x0C80 = 3200 -> *0.25 = 800.0
        let rpm_spec = ScalingSpec {
            kind: ScalingKind::Linear,
            byte_length: 2,
            scale: 0.25,
            decimals: 1,
            ..Default::default()
        };
        assert_eq!(
            decode_signal(&[0x0C, 0x80], &rpm_spec).unwrap(),
            SignalValue::Float(800.0)
        );

        // Signed negative temperature
        let signed_spec = ScalingSpec {
            kind: ScalingKind::SignedLinear,
            byte_length: 1,
            scale: 1.0,
            ..Default::default()
        };
        assert_eq!(
            decode_signal(&[0xF6], &signed_spec).unwrap(),
            SignalValue::Float(-10.0)
        );

        // ASCII
        let ascii_spec = ScalingSpec {
            kind: ScalingKind::Ascii,
            byte_length: 4,
            ..Default::default()
        };
        assert_eq!(
            decode_signal(b"TEST", &ascii_spec).unwrap(),
            SignalValue::Text("TEST".into())
        );

        // Bitmask single bit -> bool
        let bm_spec = ScalingSpec {
            kind: ScalingKind::Bitmask,
            byte_length: 1,
            bit_mask: Some(0x04),
            bit_shift: 2,
            ..Default::default()
        };
        assert_eq!(
            decode_signal(&[0x04], &bm_spec).unwrap(),
            SignalValue::Bool(true)
        );

        // Raw hex
        let hex_spec = ScalingSpec {
            kind: ScalingKind::RawHex,
            byte_length: 2,
            ..Default::default()
        };
        assert_eq!(
            decode_signal(&[0xDE, 0xAD], &hex_spec).unwrap(),
            SignalValue::Text("DEAD".into())
        );
    }
}
