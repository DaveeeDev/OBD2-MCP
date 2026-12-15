"""Tests for declarative vehicle profile loading, validation, and safe scaling."""

from __future__ import annotations

from pathlib import Path

import pytest

from obd_mcp.errors import ProfileValidationError
from obd_mcp.profiles.loader import load_vehicle_profile
from obd_mcp.profiles.scaling import decode_signal
from obd_mcp.profiles.schema import ScalingSpec

PROJECT_ROOT = Path(__file__).resolve().parents[1]


def test_load_generic_obd2_profile() -> None:
    profile = load_vehicle_profile(PROJECT_ROOT / "profiles/vehicles/generic_obd2.yaml")
    assert profile.id == "generic_obd2"
    assert set(profile.buses.keys()) == {"hs_can"}
    assert set(profile.ecus.keys()) == {"ecm"}

    ecm = profile.get_ecu("ecm")
    assert ecm.tx_id == 0x7E0
    assert ecm.rx_id == 0x7E8
    assert ecm.verified is True
    assert len(ecm.signals) >= 15
    assert all(sig.verified for sig in ecm.signals)


def test_scaling_decoder_all_modes() -> None:
    # Linear RPM: ((0x0C * 256) + 0x80) * 0.25 = 800.0
    rpm_spec = ScalingSpec(kind="linear", byte_offset=0, byte_length=2, scale=0.25)
    assert decode_signal(bytes([0x0C, 0x80]), rpm_spec) == 800.0

    # Coolant temp: 128 - 40 = 88.0 °C
    coolant_spec = ScalingSpec(kind="linear", byte_offset=0, byte_length=1, scale=1.0, offset=-40.0)
    assert decode_signal(bytes([128]), coolant_spec) == 88.0

    # Signed linear: -10 in int8 = 0xF6
    signed_spec = ScalingSpec(kind="signed_linear", byte_offset=0, byte_length=1, scale=0.5)
    assert decode_signal(bytes([0xF6]), signed_spec) == -5.0

    # Bitmask single-bit -> bool
    bit_spec = ScalingSpec(kind="bitmask", byte_offset=0, byte_length=1, bit_mask=0x04, bit_shift=2)
    assert decode_signal(bytes([0x04]), bit_spec) is True
    assert decode_signal(bytes([0x00]), bit_spec) is False

    # Enum
    enum_spec = ScalingSpec(kind="enum", byte_offset=0, byte_length=1, enum_values={0: "OFF", 1: "ON"})
    assert decode_signal(bytes([1]), enum_spec) == "ON"
    assert decode_signal(bytes([9]), enum_spec) == "UNKNOWN(0x9)"

    # ASCII
    ascii_spec = ScalingSpec(kind="ascii", byte_offset=0, byte_length=5)
    assert decode_signal(b"VOLVO", ascii_spec) == "VOLVO"

    # Short payload raises ValueError
    with pytest.raises(ValueError):
        decode_signal(bytes([0x01]), rpm_spec)


def test_invalid_profile_rejected(tmp_path: Path) -> None:
    bad_file = tmp_path / "broken_vehicle.yaml"
    bad_file.write_text("id: broken\nunknown_field: 123\n", encoding="utf-8")
    with pytest.raises(ProfileValidationError):
        load_vehicle_profile(bad_file)
