"""UDS Negative Response Code (ISO 14229-1) decoder into human-readable English."""

from __future__ import annotations

from dataclasses import dataclass

from obd_mcp.errors import UdsNegativeResponseError


@dataclass(frozen=True, slots=True)
class NrcInfo:
    code: int
    name: str
    explanation: str


UDS_NRC_TABLE: dict[int, tuple[str, str]] = {
    0x10: ("generalReject", "General rejection by the ECU."),
    0x11: ("serviceNotSupported", "This diagnostic service is not supported by this ECU."),
    0x12: ("subFunctionNotSupported", "This sub-function or PID is not supported by this ECU."),
    0x13: ("incorrectMessageLengthOrInvalidFormat", "Invalid message length or parameter format."),
    0x14: ("responseTooLong", "ECU response exceeds the maximum buffer length."),
    0x21: ("busyRepeatRequest", "ECU is temporarily busy — polling rate will be throttled."),
    0x22: ("conditionsNotCorrect", "Preconditions not met (e.g. ignition off, engine running, or wrong state)."),
    0x24: ("requestSequenceError", "Invalid command sequence for this diagnostic workflow."),
    0x31: ("requestOutOfRange", "Requested DID, PID, or parameter is out of range for this ECU."),
    0x33: ("securityAccessDenied", "Access requires SecurityAccess (coding/write access is permanently blocked)."),
    0x35: ("invalidKey", "Invalid security key."),
    0x70: ("uploadDownloadNotAccepted", "Upload/download rejected."),
    0x72: ("generalProgrammingFailure", "Programming failure."),
    0x78: ("requestCorrectlyReceivedResponsePending", "ECU is still processing the request (ResponsePending)."),
    0x7E: ("subFunctionNotSupportedInActiveSession", "Sub-function not supported in the active diagnostic session."),
    0x7F: ("serviceNotSupportedInActiveSession", "Service not supported in the active diagnostic session."),
}


def decode_nrc(nrc: int) -> NrcInfo:
    """Decode a UDS Negative Response Code byte into name and English explanation."""
    name, explanation = UDS_NRC_TABLE.get(
        nrc,
        (f"unknownNRC_0x{nrc:02X}", f"Manufacturer-specific or unknown NRC 0x{nrc:02X}."),
    )
    return NrcInfo(code=nrc, name=name, explanation=explanation)


def raise_if_negative_response(ecu_id: str, expected_sid: int, payload: bytes) -> None:
    """Inspect a UDS/OBD response payload and raise UdsNegativeResponseError on 0x7F."""
    if len(payload) >= 3 and payload[0] == 0x7F:
        rejected_sid = payload[1]
        nrc = payload[2]
        info = decode_nrc(nrc)
        raise UdsNegativeResponseError(
            ecu_id=ecu_id,
            service_id=rejected_sid,
            nrc=nrc,
            nrc_name=info.name,
            explanation=info.explanation,
            raw_hex=payload.hex().upper(),
        )
    if not payload or payload[0] != (expected_sid + 0x40):
        got = f"0x{payload[0]:02X}" if payload else "<empty>"
        raise UdsNegativeResponseError(
            ecu_id=ecu_id,
            service_id=expected_sid,
            nrc=0x10,
            nrc_name="unexpectedPositiveResponseId",
            explanation=f"Expected positive response 0x{expected_sid + 0x40:02X}, got {got}.",
            raw_hex=payload.hex().upper(),
        )
