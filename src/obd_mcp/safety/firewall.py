"""Hardcoded protocol safety firewall (Default-Deny Allowlist).

This module enforces the unnegotiable safety invariants from ARCHITECTURE.md
and DESIGN_RULES.md directly ahead of the transport layer:
- Coding, flashing, EEPROM/memory writing, security unlock, ECU reset,
  communication control, and DTC setting control are PERMANENTLY BLOCKED.
- No vehicle profile or MCP tool parameter can weaken this firewall.
- Unknown service IDs are always rejected (strict allowlist / default-deny).
- DTC clearing (OBD Mode 0x04 / UDS 0x14) is only permitted when explicitly
  enabled in user config (`safety.allow_clear_dtcs = True`) AND authorized via
  a valid, freshly verified single-use confirmation token.
"""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
from typing import Final

from obd_mcp.errors import SafetyBlockedError

# --- Hardcoded Allowlists (NOT configurable via profiles or MCP) ---

OBD_READ_MODES: Final[frozenset[int]] = frozenset(
    {
        0x01,  # Show current data
        0x02,  # Show freeze frame data
        0x03,  # Show stored Diagnostic Trouble Codes
        0x06,  # Test results, other component/system monitoring
        0x07,  # Show pending Diagnostic Trouble Codes
        0x09,  # Request vehicle information
        0x0A,  # Permanent Diagnostic Trouble Codes
    }
)
OBD_CLEAR_DTC_MODE: Final[int] = 0x04

UDS_READ_SERVICES: Final[frozenset[int]] = frozenset(
    {
        0x19,  # ReadDTCInformation (read-only subfunctions checked below)
        0x22,  # ReadDataByIdentifier
        0x3E,  # TesterPresent (keep-alive)
    }
)
UDS_SESSION_CONTROL_SERVICE: Final[int] = 0x10
UDS_ALLOWED_SESSION_SUBFUNCTIONS: Final[frozenset[int]] = frozenset(
    {
        0x01,  # Default Session
        0x03,  # Extended Diagnostic Session
    }
)
UDS_ALLOWED_READ_DTC_SUBFUNCTIONS: Final[frozenset[int]] = frozenset(
    {
        0x01,  # reportNumberOfDTCByStatusMask
        0x02,  # reportDTCByStatusMask
        0x04,  # reportDTCSnapshotRecordByDTCNumber
        0x06,  # reportDTCExtDataRecordByDTCNumber
        0x0A,  # reportSupportedDTC
    }
)
UDS_CLEAR_DTC_SERVICE: Final[int] = 0x14
UDS_IO_CONTROL_SERVICE: Final[int] = 0x2F
UDS_ROUTINE_CONTROL_SERVICE: Final[int] = 0x31

# Explicitly documented permanently forbidden UDS services (also covered by default-deny).
HARD_BLOCKED_UDS_SERVICES: Final[dict[int, str]] = {
    0x11: "ECUReset (ECU reset is permanently blocked)",
    0x23: "ReadMemoryByAddress (raw memory access is permanently blocked)",
    0x27: "SecurityAccess (security unlock / coding access is permanently blocked)",
    0x28: "CommunicationControl (bus disable is permanently blocked)",
    0x2E: "WriteDataByIdentifier (coding/writing is permanently blocked)",
    0x34: "RequestDownload (flashing is permanently blocked)",
    0x35: "RequestUpload (flash readout is permanently blocked)",
    0x36: "TransferData (flashing/data transfer is permanently blocked)",
    0x37: "RequestTransferExit (flashing is permanently blocked)",
    0x3D: "WriteMemoryByAddress (memory writing is permanently blocked)",
    0x85: "ControlDTCSetting (disabling fault detection is permanently blocked)",
}


@dataclass(frozen=True, slots=True)
class FirewallDecision:
    """Result returned by the safety firewall for every inspected frame."""

    allowed: bool
    protocol: str
    service_id: int
    tier: str
    reason: str


AuditHook = Callable[[FirewallDecision, str], None]


class SafetyFirewall:
    """Non-bypassable protocol-level firewall sitting right in front of transport."""

    def __init__(
        self,
        *,
        allow_clear_dtcs: bool = False,
        audit_hook: AuditHook | None = None,
    ) -> None:
        self._allow_clear_dtcs: bool = bool(allow_clear_dtcs)
        self._audit_hook = audit_hook

    @property
    def allow_clear_dtcs(self) -> bool:
        """Read-only exposure of user config policy."""
        return self._allow_clear_dtcs

    def _emit(self, decision: FirewallDecision, target: str) -> None:
        if self._audit_hook is not None:
            self._audit_hook(decision, target)

    def _reject(
        self,
        *,
        protocol: str,
        service_id: int,
        target: str,
        reason: str,
        message: str,
    ) -> None:
        decision = FirewallDecision(
            allowed=False,
            protocol=protocol,
            service_id=service_id,
            tier="blocked",
            reason=reason,
        )
        self._emit(decision, target)
        raise SafetyBlockedError(
            message,
            service_id=service_id,
            reason=reason,
            details={"protocol": protocol, "target": target},
        )

    def validate_obd_request(
        self,
        payload: bytes,
        *,
        target: str = "obd_functional",
        clear_authorized: bool = False,
    ) -> FirewallDecision:
        """Validate an outbound SAE J1979 OBD II request payload."""
        if not payload:
            self._reject(
                protocol="obd2",
                service_id=0x00,
                target=target,
                reason="empty_payload",
                message="Leerer OBD II-Request wurde von der Safety-Firewall abgelehnt.",
            )

        mode = payload[0]
        if mode in OBD_READ_MODES:
            decision = FirewallDecision(
                allowed=True,
                protocol="obd2",
                service_id=mode,
                tier="tier0_read",
                reason="allowed_obd_read_mode",
            )
            self._emit(decision, target)
            return decision

        if mode == OBD_CLEAR_DTC_MODE:
            if not self._allow_clear_dtcs:
                self._reject(
                    protocol="obd2",
                    service_id=mode,
                    target=target,
                    reason="clear_dtcs_disabled_by_config",
                    message=(
                        "OBD Mode 0x04 (DTCs löschen) ist deaktiviert. "
                        "Zum Aktivieren muss `safety.allow_clear_dtcs: true` in `config/server.yaml` gesetzt werden."
                    ),
                )
            if not clear_authorized:
                self._reject(
                    protocol="obd2",
                    service_id=mode,
                    target=target,
                    reason="clear_dtcs_missing_confirmation",
                    message=(
                        "OBD Mode 0x04 (DTCs löschen) wurde ohne gültige Zwei-Schritt-Bestätigung "
                        "und vorheriges Backup blockiert."
                    ),
                )
            decision = FirewallDecision(
                allowed=True,
                protocol="obd2",
                service_id=mode,
                tier="tier1_optin_clear",
                reason="allowed_obd_clear_dtc_confirmed",
            )
            self._emit(decision, target)
            return decision

        self._reject(
            protocol="obd2",
            service_id=mode,
            target=target,
            reason="obd_mode_not_in_allowlist",
            message=(
                f"OBD II Mode 0x{mode:02X} ist nicht in der Sicherheits-Allowlist "
                "und wurde hart blockiert."
            ),
        )
        raise AssertionError("unreachable")  # pragma: no cover

    def validate_uds_request(
        self,
        payload: bytes,
        *,
        target: str,
        clear_authorized: bool = False,
        tier1_authorized: bool = False,
    ) -> FirewallDecision:
        """Validate an outbound ISO 14229-1 UDS request payload."""
        if not payload:
            self._reject(
                protocol="uds",
                service_id=0x00,
                target=target,
                reason="empty_payload",
                message="Leerer UDS-Request wurde von der Safety-Firewall abgelehnt.",
            )

        sid = payload[0]

        # Explicit permanent blocklist check first for crystal-clear error reporting.
        if sid in HARD_BLOCKED_UDS_SERVICES:
            self._reject(
                protocol="uds",
                service_id=sid,
                target=target,
                reason="hard_blocked_uds_service",
                message=(
                    f"UDS Service 0x{sid:02X} hart blockiert: {HARD_BLOCKED_UDS_SERVICES[sid]}"
                ),
            )

        # DiagnosticSessionControl (0x10): ONLY Default (0x01) and Extended (0x03).
        if sid == UDS_SESSION_CONTROL_SERVICE:
            if len(payload) < 2:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="missing_session_subfunction",
                    message="UDS 0x10 ohne Sub-Function wurde blockiert.",
                )
            sub = payload[1] & 0x7F  # strip suppressPosRspMsgIndicationBit
            if sub == 0x02:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="programming_session_hard_blocked",
                    message=(
                        "UDS 0x10 Sub-Function 0x02 (ProgrammingSession / Flashen) "
                        "ist dauerhaft hart blockiert."
                    ),
                )
            if sub not in UDS_ALLOWED_SESSION_SUBFUNCTIONS:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="session_subfunction_not_in_allowlist",
                    message=(
                        f"UDS 0x10 Sub-Function 0x{sub:02X} ist nicht erlaubt "
                        "(nur 0x01 Default und 0x03 Extended zulässig)."
                    ),
                )
            decision = FirewallDecision(
                allowed=True,
                protocol="uds",
                service_id=sid,
                tier="tier0_read",
                reason=f"allowed_uds_session_0x{sub:02X}",
            )
            self._emit(decision, target)
            return decision

        # Read-only UDS services
        if sid in UDS_READ_SERVICES:
            if sid == 0x19:
                if len(payload) < 2:
                    self._reject(
                        protocol="uds",
                        service_id=sid,
                        target=target,
                        reason="missing_read_dtc_subfunction",
                        message="UDS 0x19 ohne Sub-Function wurde blockiert.",
                    )
                sub = payload[1] & 0x7F
                if sub not in UDS_ALLOWED_READ_DTC_SUBFUNCTIONS:
                    self._reject(
                        protocol="uds",
                        service_id=sid,
                        target=target,
                        reason="read_dtc_subfunction_not_in_allowlist",
                        message=(
                            f"UDS 0x19 Sub-Function 0x{sub:02X} ist nicht in der Lese-Allowlist."
                        ),
                    )
            if sid == 0x22 and len(payload) < 3:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="invalid_read_did_payload",
                    message="UDS 0x22 benötigt mindestens eine 2-Byte DID.",
                )
            decision = FirewallDecision(
                allowed=True,
                protocol="uds",
                service_id=sid,
                tier="tier0_read",
                reason=f"allowed_uds_read_0x{sid:02X}",
            )
            self._emit(decision, target)
            return decision

        # Opt-in ClearDiagnosticInformation (0x14)
        if sid == UDS_CLEAR_DTC_SERVICE:
            if not self._allow_clear_dtcs:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="clear_dtcs_disabled_by_config",
                    message=(
                        "UDS 0x14 (ClearDiagnosticInformation) ist deaktiviert. "
                        "Zum Aktivieren muss `safety.allow_clear_dtcs: true` in `config/server.yaml` gesetzt werden."
                    ),
                )
            if not clear_authorized:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="clear_dtcs_missing_confirmation",
                    message=(
                        "UDS 0x14 (DTCs löschen) wurde ohne gültige Zwei-Schritt-Bestätigung "
                        "und vorheriges Backup blockiert."
                    ),
                )
            decision = FirewallDecision(
                allowed=True,
                protocol="uds",
                service_id=sid,
                tier="tier1_optin_clear",
                reason="allowed_uds_clear_dtc_confirmed",
            )
            self._emit(decision, target)
            return decision

        # Gated Tier-1 InputOutputControlByIdentifier (0x2F)
        if sid == UDS_IO_CONTROL_SERVICE:
            if len(payload) < 4:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="invalid_io_control_payload",
                    message="UDS 0x2F requires 2-byte DID and 1-byte control parameter.",
                )
            ctrl_param = payload[3]
            # ReturnControlToECU (0x00) is always permitted for cleanup / watchdog / emergency stop
            if ctrl_param == 0x00:
                decision = FirewallDecision(
                    allowed=True,
                    protocol="uds",
                    service_id=sid,
                    tier="tier1_cleanup",
                    reason="allowed_io_return_control_to_ecu",
                )
                self._emit(decision, target)
                return decision
            if ctrl_param != 0x03:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="io_control_param_not_in_allowlist",
                    message=(
                        f"UDS 0x2F control parameter 0x{ctrl_param:02X} is blocked "
                        "(only 0x00 ReturnControlToECU and gated 0x03 ShortTermAdjustment allowed)."
                    ),
                )
            if not tier1_authorized:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="tier1_missing_authorization",
                    message=(
                        "UDS 0x2F ShortTermAdjustment blocked: requires verified profile whitelist, "
                        "live precondition checks, single-use confirmation token, and watchdog."
                    ),
                )
            decision = FirewallDecision(
                allowed=True,
                protocol="uds",
                service_id=sid,
                tier="tier1_active_test",
                reason="allowed_io_short_term_adjustment_confirmed",
            )
            self._emit(decision, target)
            return decision

        # Gated Tier-1 RoutineControl (0x31)
        if sid == UDS_ROUTINE_CONTROL_SERVICE:
            if len(payload) < 4:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="invalid_routine_control_payload",
                    message="UDS 0x31 requires 1-byte sub-function and 2-byte routine ID.",
                )
            sub = payload[1] & 0x7F
            # StopRoutine (0x02) is always permitted for cleanup / watchdog / emergency stop
            if sub == 0x02:
                decision = FirewallDecision(
                    allowed=True,
                    protocol="uds",
                    service_id=sid,
                    tier="tier1_cleanup",
                    reason="allowed_routine_stop",
                )
                self._emit(decision, target)
                return decision
            if sub not in (0x01, 0x03):
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="routine_subfunction_not_in_allowlist",
                    message=(
                        f"UDS 0x31 sub-function 0x{sub:02X} is not allowed "
                        "(only 0x01 StartRoutine, 0x02 StopRoutine, 0x03 RequestRoutineResults)."
                    ),
                )
            if sub == 0x01 and not tier1_authorized:
                self._reject(
                    protocol="uds",
                    service_id=sid,
                    target=target,
                    reason="tier1_missing_authorization",
                    message=(
                        "UDS 0x31 StartRoutine blocked: requires verified profile whitelist, "
                        "live precondition checks, single-use confirmation token, and watchdog."
                    ),
                )
            decision = FirewallDecision(
                allowed=True,
                protocol="uds",
                service_id=sid,
                tier="tier1_active_test" if sub == 0x01 else "tier0_read",
                reason=f"allowed_routine_0x{sub:02X}",
            )
            self._emit(decision, target)
            return decision

        # Strict Default-Deny for any unknown service ID
        self._reject(
            protocol="uds",
            service_id=sid,
            target=target,
            reason="uds_service_not_in_allowlist",
            message=(
                f"Unbekannter oder nicht freigegebener UDS-Service 0x{sid:02X} "
                "wurde durch Default-Deny blockiert."
            ),
        )
        raise AssertionError("unreachable")  # pragma: no cover
