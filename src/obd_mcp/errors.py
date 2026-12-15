"""Typed exception hierarchy for OBD MCP Server.

Every layer translates low-level OS, USB, J2534, ISO-TP, or UDS errors into one
of these explicit domain exceptions so errors are never silently swallowed.
"""

from __future__ import annotations


class ObdError(Exception):
    """Base class for all OBD MCP Server errors."""

    def __init__(self, message: str, *, details: dict[str, object] | None = None) -> None:
        super().__init__(message)
        self.message = message
        self.details: dict[str, object] = details or {}


class AdapterDisconnectedError(ObdError):
    """Hardware adapter is not connected, unavailable, or lost USB link."""


class NoVehicleResponseError(ObdError):
    """Adapter is ready, but no vehicle/ECU responded on the CAN bus."""


class SafetyBlockedError(ObdError):
    """Request was rejected by the hardcoded protocol safety firewall or policy gate."""

    def __init__(
        self,
        message: str,
        *,
        service_id: int | None = None,
        reason: str = "blocked_by_safety_firewall",
        details: dict[str, object] | None = None,
    ) -> None:
        merged: dict[str, object] = {"reason": reason}
        if service_id is not None:
            merged["service_id"] = f"0x{service_id:02X}"
        if details:
            merged.update(details)
        super().__init__(message, details=merged)
        self.service_id = service_id
        self.reason = reason


class PreconditionFailedError(ObdError):
    """Required physical or policy precondition was not met."""


class UdsNegativeResponseError(ObdError):
    """ECU returned a UDS Negative Response (0x7F)."""

    def __init__(
        self,
        *,
        ecu_id: str,
        service_id: int,
        nrc: int,
        nrc_name: str,
        explanation: str,
        raw_hex: str,
    ) -> None:
        message = (
            f"ECU '{ecu_id}' rejected service 0x{service_id:02X}: "
            f"NRC 0x{nrc:02X} ({nrc_name}) — {explanation}"
        )
        super().__init__(
            message,
            details={
                "ecu_id": ecu_id,
                "service_id": f"0x{service_id:02X}",
                "nrc": f"0x{nrc:02X}",
                "nrc_name": nrc_name,
                "explanation": explanation,
                "raw_hex": raw_hex,
            },
        )
        self.ecu_id = ecu_id
        self.service_id = service_id
        self.nrc = nrc
        self.nrc_name = nrc_name
        self.explanation = explanation
        self.raw_hex = raw_hex


class ProtocolTimeoutError(ObdError):
    """Timed out waiting for a transport or ECU response."""


class ProfileValidationError(ObdError):
    """Vehicle or platform YAML profile failed schema or consistency validation."""


class ConfigurationError(ObdError):
    """Server configuration file or environment override is invalid."""
