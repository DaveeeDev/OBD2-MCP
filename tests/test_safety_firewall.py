"""Exhaustive negative & positive tests for the hardcoded SafetyFirewall and ConfirmationGate."""

from __future__ import annotations

import time

import pytest

from obd_mcp.errors import SafetyBlockedError
from obd_mcp.safety.confirmation import ConfirmationGate
from obd_mcp.safety.firewall import (
    HARD_BLOCKED_UDS_SERVICES,
    OBD_READ_MODES,
    SafetyFirewall,
)


@pytest.mark.parametrize("allow_clear", [False, True])
@pytest.mark.parametrize("blocked_sid", sorted(HARD_BLOCKED_UDS_SERVICES))
def test_hard_blocked_uds_services_always_rejected(allow_clear: bool, blocked_sid: int) -> None:
    """Coding, flashing, writing, security unlock, reset, and unguarded actuators MUST NEVER pass."""
    fw = SafetyFirewall(allow_clear_dtcs=allow_clear)
    with pytest.raises(SafetyBlockedError):
        fw.validate_uds_request(bytes([blocked_sid, 0x01, 0x02, 0x03]), target="ecm")


@pytest.mark.parametrize("allow_clear", [False, True])
def test_programming_session_always_blocked(allow_clear: bool) -> None:
    """UDS 0x10 Sub-Function 0x02 (ProgrammingSession) and suppress-pos-rsp 0x82 MUST fail."""
    fw = SafetyFirewall(allow_clear_dtcs=allow_clear)
    for sub in (0x02, 0x82, 0x04, 0x40, 0x60):
        with pytest.raises(SafetyBlockedError):
            fw.validate_uds_request(bytes([0x10, sub]), target="ecm")

    # Default (0x01) and Extended (0x03) are allowed
    assert fw.validate_uds_request(bytes([0x10, 0x01]), target="ecm").allowed
    assert fw.validate_uds_request(bytes([0x10, 0x03]), target="ecm").allowed


def test_default_deny_for_every_unknown_uds_service() -> None:
    """Strict allowlist: every byte 0x00..0xFF outside {0x10, 0x14, 0x19, 0x22, 0x2F, 0x31, 0x3E} is blocked."""
    fw = SafetyFirewall(allow_clear_dtcs=True)
    allowed_sids = {0x10, 0x14, 0x19, 0x22, 0x2F, 0x31, 0x3E}
    for sid in range(0x100):
        if sid in allowed_sids:
            continue
        with pytest.raises(SafetyBlockedError):
            fw.validate_uds_request(bytes([sid, 0x01, 0x02, 0x03]), target="ecm")


def test_tier1_io_control_and_routine_control_gating() -> None:
    """0x2F ShortTermAdjustment & 0x31 StartRoutine require tier1_authorized=True; cleanup always allowed."""
    fw = SafetyFirewall(allow_clear_dtcs=False)

    # Blocked without tier1_authorized
    with pytest.raises(SafetyBlockedError):
        fw.validate_uds_request(bytes([0x2F, 0x12, 0x34, 0x03, 0x50]), target="ecm")
    with pytest.raises(SafetyBlockedError):
        fw.validate_uds_request(bytes([0x31, 0x01, 0x12, 0x34]), target="ecm")
    # Disallowed 0x2F control param (0x02 FreezeCurrentState) always blocked
    with pytest.raises(SafetyBlockedError):
        fw.validate_uds_request(
            bytes([0x2F, 0x12, 0x34, 0x02]), target="ecm", tier1_authorized=True
        )

    # Allowed WITH tier1_authorized=True
    assert fw.validate_uds_request(
        bytes([0x2F, 0x12, 0x34, 0x03, 0x50]), target="ecm", tier1_authorized=True
    ).allowed
    assert fw.validate_uds_request(
        bytes([0x31, 0x01, 0x12, 0x34]), target="ecm", tier1_authorized=True
    ).allowed

    # Safe cleanup (ReturnControlToECU 0x00 / StopRoutine 0x02) ALWAYS allowed without authorization
    assert fw.validate_uds_request(bytes([0x2F, 0x12, 0x34, 0x00]), target="ecm").allowed
    assert fw.validate_uds_request(bytes([0x31, 0x02, 0x12, 0x34]), target="ecm").allowed


def test_obd_modes_allowlist_and_clear_dtcs_gate() -> None:
    """Only verified OBD read modes pass freely; Mode 0x04 requires config opt-in + authorization."""
    fw_default = SafetyFirewall(allow_clear_dtcs=False)
    for mode in OBD_READ_MODES:
        assert fw_default.validate_obd_request(bytes([mode, 0x00])).allowed

    # Unknown OBD modes rejected
    for bad_mode in (0x00, 0x05, 0x08, 0x0B, 0x2E, 0xFF):
        with pytest.raises(SafetyBlockedError):
            fw_default.validate_obd_request(bytes([bad_mode]))

    # Clear DTC (0x04) blocked when config is False, even if clear_authorized=True
    with pytest.raises(SafetyBlockedError):
        fw_default.validate_obd_request(bytes([0x04]), clear_authorized=True)

    # Clear DTC (0x04) blocked when config is True WITHOUT clear_authorized=True
    fw_optin = SafetyFirewall(allow_clear_dtcs=True)
    with pytest.raises(SafetyBlockedError):
        fw_optin.validate_obd_request(bytes([0x04]), clear_authorized=False)

    # Only allowed when BOTH config=True AND clear_authorized=True
    assert fw_optin.validate_obd_request(bytes([0x04]), clear_authorized=True).allowed


def test_uds_clear_dtc_requires_config_and_confirmation() -> None:
    fw_off = SafetyFirewall(allow_clear_dtcs=False)
    with pytest.raises(SafetyBlockedError):
        fw_off.validate_uds_request(bytes([0x14, 0xFF, 0xFF, 0xFF]), target="ecm", clear_authorized=True)

    fw_on = SafetyFirewall(allow_clear_dtcs=True)
    with pytest.raises(SafetyBlockedError):
        fw_on.validate_uds_request(bytes([0x14, 0xFF, 0xFF, 0xFF]), target="ecm", clear_authorized=False)

    decision = fw_on.validate_uds_request(
        bytes([0x14, 0xFF, 0xFF, 0xFF]), target="ecm", clear_authorized=True
    )
    assert decision.allowed
    assert decision.tier == "tier1_optin_clear"


def test_confirmation_gate_single_use_scope_and_expiry() -> None:
    gate = ConfirmationGate(ttl_sec=1)
    tok = gate.issue(action_type="clear_dtcs", scope="ecm")

    # Wrong scope fails and does not consume token
    with pytest.raises(SafetyBlockedError):
        gate.verify_and_consume(tok.token, expected_action_type="clear_dtcs", expected_scope="cem")

    # Valid scope consumes token
    consumed = gate.verify_and_consume(tok.token, expected_action_type="clear_dtcs", expected_scope="ecm")
    assert consumed.token == tok.token

    # Replay MUST fail
    with pytest.raises(SafetyBlockedError):
        gate.verify_and_consume(tok.token, expected_action_type="clear_dtcs", expected_scope="ecm")

    # Expiry check
    tok2 = gate.issue(action_type="clear_dtcs", scope="ecm")
    tok2.expires_at_monotonic = time.monotonic() - 0.1
    with pytest.raises(SafetyBlockedError):
        gate.verify_and_consume(tok2.token, expected_action_type="clear_dtcs", expected_scope="ecm")
