"""ISO 14229-1 (UDS) protocol client routed strictly through SafetyFirewall."""

from __future__ import annotations

from dataclasses import dataclass
from typing import TYPE_CHECKING

from obd_mcp.profiles.scaling import decode_signal
from obd_mcp.protocol.dtc import decode_dtc_2bytes, decode_uds_dtc_status
from obd_mcp.protocol.nrc import raise_if_negative_response
from obd_mcp.safety.firewall import SafetyFirewall
from obd_mcp.transport.base import IsoTpRequest, TransportAdapter

if TYPE_CHECKING:
    from obd_mcp.profiles.schema import SignalDefinition


@dataclass(frozen=True, slots=True)
class UdsDidResponse:
    """Raw payload returned for a single UDS 0x22 ReadDataByIdentifier request."""

    did: int
    data: bytes
    latency_ms: float
    raw_hex: str


@dataclass(frozen=True, slots=True)
class RawUdsDtcRecord:
    """Raw parsed entry from UDS 0x19 0x02 (reportDTCByStatusMask)."""

    code: str
    failure_type_byte: int
    status_byte: int
    status_flags: dict[str, bool]
    raw_hex: str


class UdsClient:
    """Read-focused ISO 14229-1 UDS client. Every outbound frame passes SafetyFirewall."""

    def __init__(self, transport: TransportAdapter, firewall: SafetyFirewall) -> None:
        self._transport = transport
        self._firewall = firewall

    def _send(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        payload: bytes,
        timeout_ms: int = 1200,
        extended_addressing: bool = False,
        clear_authorized: bool = False,
        tier1_authorized: bool = False,
    ) -> tuple[bytes, float]:
        self._firewall.validate_uds_request(
            payload,
            target=ecu_id,
            clear_authorized=clear_authorized,
            tier1_authorized=tier1_authorized,
        )
        resp = self._transport.transact(
            IsoTpRequest(
                bus=bus,
                tx_id=tx_id,
                rx_id=rx_id,
                payload=payload,
                timeout_ms=timeout_ms,
                extended_addressing=extended_addressing,
            )
        )
        raise_if_negative_response(ecu_id, payload[0], resp.payload)
        return resp.payload, resp.latency_ms

    def tester_present(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        timeout_ms: int = 500,
        extended_addressing: bool = False,
    ) -> float:
        """Ping an ECU safely with UDS 0x3E 0x00 (TesterPresent) and return latency in ms."""
        _, latency = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=bytes([0x3E, 0x00]),
            timeout_ms=timeout_ms,
            extended_addressing=extended_addressing,
        )
        return latency

    def enter_session(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        session_type: int = 0x01,
        extended_addressing: bool = False,
    ) -> str:
        """Switch to Default (0x01) or Extended (0x03) session. Programming (0x02) is blocked."""
        raw, _ = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=bytes([0x10, session_type]),
            extended_addressing=extended_addressing,
        )
        return raw.hex().upper()

    def read_did(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        did: int,
        timeout_ms: int = 1200,
        extended_addressing: bool = False,
    ) -> UdsDidResponse:
        """Read a single 16-bit DID via UDS 0x22 (ReadDataByIdentifier)."""
        req = bytes([0x22, (did >> 8) & 0xFF, did & 0xFF])
        raw, latency = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=req,
            timeout_ms=timeout_ms,
            extended_addressing=extended_addressing,
        )
        if len(raw) < 3 or ((raw[1] << 8) | raw[2]) != did:
            raise ValueError(
                f"Unexpected UDS 0x22 response for DID 0x{did:04X}: {raw.hex().upper()}"
            )
        return UdsDidResponse(
            did=did,
            data=raw[3:],
            latency_ms=latency,
            raw_hex=raw.hex().upper(),
        )

    def read_multi_dids(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        dids_with_lengths: list[tuple[int, int]],
        timeout_ms: int = 1200,
        extended_addressing: bool = False,
    ) -> tuple[dict[int, bytes], float]:
        """Batch multiple fixed-length DIDs in one UDS 0x22 request (only when ECU supports it)."""
        req = bytearray([0x22])
        for did, _ in dids_with_lengths:
            req.extend(did.to_bytes(2, "big"))
        raw, latency = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=bytes(req),
            timeout_ms=timeout_ms,
            extended_addressing=extended_addressing,
        )
        parsed: dict[int, bytes] = {}
        cursor = 1
        for expected_did, expected_len in dids_with_lengths:
            if cursor + 2 + expected_len > len(raw):
                raise ValueError(
                    f"Multi-DID-Antwort zu kurz bei DID 0x{expected_did:04X}: {raw.hex().upper()}"
                )
            got_did = (raw[cursor] << 8) | raw[cursor + 1]
            if got_did != expected_did:
                raise ValueError(
                    f"Multi-DID-Antwort Reihenfolge/ID unerwartet: erwartet 0x{expected_did:04X}, "
                    f"erhalten 0x{got_did:04X}"
                )
            cursor += 2
            parsed[expected_did] = raw[cursor : cursor + expected_len]
            cursor += expected_len
        return parsed, latency

    def read_dtcs_by_status_mask(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        status_mask: int = 0xFF,
        extended_addressing: bool = False,
    ) -> tuple[list[RawUdsDtcRecord], str]:
        """Read DTCs from an ECU using UDS 0x19 0x02 (reportDTCByStatusMask)."""
        raw, _ = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=bytes([0x19, 0x02, status_mask & 0xFF]),
            extended_addressing=extended_addressing,
        )
        # Positive response: [0x59, 0x02, statusAvailabilityMask, (dtcHi, dtcMid, dtcLo/FTB, status)*]
        records: list[RawUdsDtcRecord] = []
        body = raw[3:]
        for idx in range(0, len(body) - 3, 4):
            b0, b1, ftb, status = body[idx], body[idx + 1], body[idx + 2], body[idx + 3]
            code = decode_dtc_2bytes(b0, b1)
            if code is None:
                continue
            records.append(
                RawUdsDtcRecord(
                    code=code,
                    failure_type_byte=ftb,
                    status_byte=status,
                    status_flags=decode_uds_dtc_status(status),
                    raw_hex=bytes([b0, b1, ftb, status]).hex().upper(),
                )
            )
        return records, raw.hex().upper()

    def read_dtc_snapshot_by_number(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        dtc_bytes: bytes,
        record_number: int = 0xFF,
        extended_addressing: bool = False,
    ) -> tuple[bytes, str]:
        """Read UDS 0x19 0x04 (reportDTCSnapshotRecordByDTCNumber) for a 3-byte DTC."""
        if len(dtc_bytes) != 3:
            raise ValueError("dtc_bytes must be exactly 3 bytes (ISO 14229-1).")
        payload = bytes([0x19, 0x04]) + dtc_bytes + bytes([record_number & 0xFF])
        raw, _ = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=payload,
            extended_addressing=extended_addressing,
        )
        # Positive response: [0x59, 0x04, dtcHi, dtcMid, dtcLo, statusOfDTC, snapshotRecords...]
        return raw[6:] if len(raw) >= 6 else b"", raw.hex().upper()

    def read_dtc_ext_data_by_number(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        dtc_bytes: bytes,
        record_number: int = 0xFF,
        extended_addressing: bool = False,
    ) -> tuple[bytes, str]:
        """Read UDS 0x19 0x06 (reportDTCExtDataRecordByDTCNumber) for a 3-byte DTC."""
        if len(dtc_bytes) != 3:
            raise ValueError("dtc_bytes must be exactly 3 bytes (ISO 14229-1).")
        payload = bytes([0x19, 0x06]) + dtc_bytes + bytes([record_number & 0xFF])
        raw, _ = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=payload,
            extended_addressing=extended_addressing,
        )
        # Positive response: [0x59, 0x06, dtcHi, dtcMid, dtcLo, statusOfDTC, extDataRecords...]
        return raw[6:] if len(raw) >= 6 else b"", raw.hex().upper()

    def io_control(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        did: int,
        control_param: int,
        control_state: bytes = b"",
        tier1_authorized: bool = False,
        extended_addressing: bool = False,
    ) -> str:
        """Send UDS 0x2F (InputOutputControlByIdentifier).

        `control_param=0x00` (ReturnControlToECU) is always allowed for cleanup;
        `control_param=0x03` (ShortTermAdjustment) requires `tier1_authorized=True`.
        """
        payload = bytes([0x2F, (did >> 8) & 0xFF, did & 0xFF, control_param & 0xFF]) + control_state
        raw, _ = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=payload,
            extended_addressing=extended_addressing,
            tier1_authorized=tier1_authorized,
        )
        return raw.hex().upper()

    def routine_control(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        subfunction: int,
        routine_id: int,
        option_record: bytes = b"",
        tier1_authorized: bool = False,
        extended_addressing: bool = False,
    ) -> str:
        """Send UDS 0x31 (RoutineControl).

        `subfunction=0x02` (StopRoutine) is always allowed for cleanup;
        `subfunction=0x01` (StartRoutine) requires `tier1_authorized=True`.
        """
        payload = (
            bytes([0x31, subfunction & 0xFF, (routine_id >> 8) & 0xFF, routine_id & 0xFF])
            + option_record
        )
        raw, _ = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=payload,
            extended_addressing=extended_addressing,
            tier1_authorized=tier1_authorized,
        )
        return raw.hex().upper()

    def clear_dtcs(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        clear_authorized: bool,
        group_of_dtc: int = 0xFFFFFF,
        extended_addressing: bool = False,
    ) -> str:
        """Send UDS 0x14 (ClearDiagnosticInformation) — requires firewall & user opt-in."""
        payload = bytes([0x14]) + group_of_dtc.to_bytes(3, "big")
        raw, _ = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=payload,
            extended_addressing=extended_addressing,
            clear_authorized=clear_authorized,
        )
        return raw.hex().upper()


def parse_dtc_snapshot_record(
    body: bytes,
    known_signals: list[SignalDefinition] | None = None,
) -> dict[str, object]:
    """Parse an ISO 14229-1 0x19 0x04 DTCSnapshotRecord header and any profile-known DIDs."""
    if len(body) < 2:
        return {"raw_hex": body.hex().upper()}

    record_number = body[0]
    did_count = body[1]
    sig_by_did: dict[int, SignalDefinition] = {}
    if known_signals:
        for sig in known_signals:
            if sig.protocol == "uds" and sig.did is not None and sig.did not in sig_by_did:
                sig_by_did[sig.did] = sig

    decoded_dids: list[dict[str, object]] = []
    pos = 2
    for _ in range(did_count):
        if pos + 2 > len(body):
            break
        did = (body[pos] << 8) | body[pos + 1]
        pos += 2
        matched_sig = sig_by_did.get(did)
        if matched_sig is None:
            # Snapshot DIDs carry no inline length; stop cleanly when encountering an unknown DID.
            return {
                "record_number": f"0x{record_number:02X}",
                "did_count": did_count,
                "decoded_dids": decoded_dids,
                "next_unknown_did": f"0x{did:04X}",
                "unparsed_tail_hex": body[pos - 2 :].hex().upper(),
            }
        required_len = matched_sig.scaling.byte_offset + matched_sig.scaling.byte_length
        if pos + required_len > len(body):
            return {
                "record_number": f"0x{record_number:02X}",
                "did_count": did_count,
                "decoded_dids": decoded_dids,
                "unparsed_tail_hex": body[pos - 2 :].hex().upper(),
            }
        chunk = body[pos : pos + required_len]
        pos += required_len
        decoded_dids.append(
            {
                "did": f"0x{did:04X}",
                "signal_id": matched_sig.id,
                "name": matched_sig.name,
                "value": decode_signal(chunk, matched_sig.scaling),
                "unit": matched_sig.unit,
                "raw_hex": chunk.hex().upper(),
            }
        )

    result: dict[str, object] = {
        "record_number": f"0x{record_number:02X}",
        "did_count": did_count,
        "decoded_dids": decoded_dids,
    }
    if pos < len(body):
        result["unparsed_tail_hex"] = body[pos:].hex().upper()
    return result


def parse_dtc_extended_data_record(body: bytes) -> dict[str, object]:
    """Parse an ISO 14229-1 0x19 0x06 DTCExtendedDataRecord header and payload bytes."""
    if not body:
        return {"raw_hex": ""}
    record_number = body[0]
    payload = body[1:]
    return {
        "record_number": f"0x{record_number:02X}",
        "payload_hex": payload.hex().upper(),
        "byte_values": list(payload),
    }
