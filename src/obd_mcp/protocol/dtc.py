"""ISO 15031-6 / SAE J2012 & ISO 14229-1 DTC decoding helpers."""

from __future__ import annotations

from dataclasses import dataclass

from obd_mcp.protocol.dtc_standard import STANDARD_SAE_J2012_DTCS, decode_ftb

_DTC_PREFIXES = ("P", "C", "B", "U")
_DTC_PREFIX_ENCODE = {"P": 0, "C": 1, "B": 2, "U": 3}


@dataclass(frozen=True, slots=True)
class DecodedDtc:
    """Decoded Diagnostic Trouble Code with optional UDS status flags."""

    code: str
    category: str  # "stored" | "pending" | "permanent" | "uds"
    ecu_id: str
    description: str
    raw_hex: str
    status_byte: int | None = None
    status_flags: dict[str, bool] | None = None
    failure_type_byte: int | None = None


def decode_dtc_2bytes(b0: int, b1: int) -> str | None:
    """Decode 2 ISO 15031-6 bytes into a standard 5-character DTC (e.g. 'P0404').

    Returns None for 0x0000 padding entries.
    """
    if b0 == 0x00 and b1 == 0x00:
        return None
    prefix = _DTC_PREFIXES[(b0 >> 6) & 0x03]
    d1 = (b0 >> 4) & 0x03
    d2 = b0 & 0x0F
    d3 = (b1 >> 4) & 0x0F
    d4 = b1 & 0x0F
    return f"{prefix}{d1:X}{d2:X}{d3:X}{d4:X}"


def decode_uds_dtc_status(status: int) -> dict[str, bool]:
    """Decode ISO 14229-1 DTC status availability byte into readable boolean flags."""
    return {
        "test_failed": bool(status & 0x01),
        "test_failed_this_operation_cycle": bool(status & 0x02),
        "pending_dtc": bool(status & 0x04),
        "confirmed_dtc": bool(status & 0x08),
        "test_not_completed_since_last_clear": bool(status & 0x10),
        "test_failed_since_last_clear": bool(status & 0x20),
        "test_not_completed_this_operation_cycle": bool(status & 0x40),
        "warning_indicator_requested": bool(status & 0x80),
    }


def encode_dtc_3bytes(code: str, failure_type_byte: int = 0x00) -> bytes:
    """Encode a 5-character DTC (e.g. 'P0409') + FTB byte into 3 ISO 14229-1 bytes."""
    cleaned = code.strip().upper()
    if len(cleaned) != 5 or cleaned[0] not in _DTC_PREFIX_ENCODE:
        raise ValueError(f"Invalid DTC format: {code!r} (expected e.g. 'P0409' or 'U0252').")
    prefix = _DTC_PREFIX_ENCODE[cleaned[0]]
    d1 = int(cleaned[1], 16)
    if d1 > 3:
        raise ValueError(f"Invalid DTC second character in {code!r} (must be 0-3).")
    d2 = int(cleaned[2], 16)
    d3 = int(cleaned[3], 16)
    d4 = int(cleaned[4], 16)
    b0 = (prefix << 6) | (d1 << 4) | d2
    b1 = (d3 << 4) | d4
    return bytes([b0, b1, failure_type_byte & 0xFF])


def lookup_dtc_description(code: str, overrides: dict[str, str]) -> str:
    """Resolve a human-readable English description using profile overrides -> SAE J2012 fallback."""
    upper = code.upper()
    if upper in overrides:
        return overrides[upper]
    if upper in STANDARD_SAE_J2012_DTCS:
        return STANDARD_SAE_J2012_DTCS[upper]
    system_map = {
        "P": "Powertrain",
        "C": "Chassis",
        "B": "Body",
        "U": "Network / CAN Communication",
    }
    sys_text = system_map.get(upper[:1], "Generic")
    return f"{sys_text} DTC {upper} (no local or standard J2012 description available)"


__all__ = [
    "DecodedDtc",
    "decode_dtc_2bytes",
    "decode_ftb",
    "decode_uds_dtc_status",
    "encode_dtc_3bytes",
    "lookup_dtc_description",
]
