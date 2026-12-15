"""Safe, declarative byte-to-engineering-value decoder (no dynamic eval)."""

from __future__ import annotations

from typing import Literal

from obd_mcp.profiles.schema import ScalingSpec


def decode_signal(raw: bytes, spec: ScalingSpec) -> float | int | str | bool:
    """Decode raw payload bytes according to a validated ScalingSpec.

    Raises ValueError if the payload is shorter than required by byte_offset/byte_length.
    """
    end = spec.byte_offset + spec.byte_length
    if len(raw) < end:
        raise ValueError(
            f"Payload zu kurz für Dekodierung: erwartet mindestens {end} Bytes, erhalten {len(raw)}."
        )

    chunk = raw[spec.byte_offset : end]

    if spec.kind == "raw_hex":
        return chunk.hex().upper()

    if spec.kind == "ascii":
        cleaned = bytes(b for b in chunk if 32 <= b <= 126)
        return cleaned.decode("ascii", errors="ignore").strip()

    byteorder: Literal["big", "little"] = "big" if spec.endian == "big" else "little"

    if spec.kind == "linear":
        raw_int = int.from_bytes(chunk, byteorder=byteorder, signed=False)
        value = raw_int * spec.scale + spec.offset
        return round(value, spec.decimals)

    if spec.kind == "signed_linear":
        raw_int = int.from_bytes(chunk, byteorder=byteorder, signed=True)
        value = raw_int * spec.scale + spec.offset
        return round(value, spec.decimals)

    if spec.kind == "bitmask":
        raw_int = int.from_bytes(chunk, byteorder=byteorder, signed=False)
        mask = spec.bit_mask if spec.bit_mask is not None else 0xFF
        extracted = (raw_int & mask) >> spec.bit_shift
        if mask == (1 << spec.bit_shift):
            return bool(extracted)
        return extracted

    if spec.kind == "enum":
        raw_int = int.from_bytes(chunk, byteorder=byteorder, signed=False)
        if spec.bit_mask is not None:
            raw_int = (raw_int & spec.bit_mask) >> spec.bit_shift
        mapping = spec.enum_values or {}
        return mapping.get(raw_int, f"UNKNOWN(0x{raw_int:X})")

    raise ValueError(f"Unbekannter Scaling-Typ: {spec.kind}")
