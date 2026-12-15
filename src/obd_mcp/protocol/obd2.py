"""SAE J1979 (OBD II) protocol client routed strictly through SafetyFirewall."""

from __future__ import annotations

from dataclasses import dataclass

from obd_mcp.protocol.dtc import decode_dtc_2bytes
from obd_mcp.protocol.nrc import raise_if_negative_response
from obd_mcp.safety.firewall import SafetyFirewall
from obd_mcp.transport.base import IsoTpRequest, TransportAdapter


@dataclass(frozen=True, slots=True)
class ObdPidResponse:
    """Raw decoded response for a single OBD II Mode 0x01 / 0x02 PID request."""

    pid: int
    data: bytes
    latency_ms: float
    raw_hex: str


class Obd2Client:
    """Standard SAE J1979 OBD II client. Every outbound frame passes SafetyFirewall."""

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
        timeout_ms: int = 1000,
        extended_addressing: bool = False,
        clear_authorized: bool = False,
    ) -> tuple[bytes, float]:
        self._firewall.validate_obd_request(
            payload, target=ecu_id, clear_authorized=clear_authorized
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

    def read_pid(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        pid: int,
        timeout_ms: int = 1000,
        extended_addressing: bool = False,
    ) -> ObdPidResponse:
        """Read a single SAE J1979 Mode 0x01 live PID."""
        raw, latency = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=bytes([0x01, pid]),
            timeout_ms=timeout_ms,
            extended_addressing=extended_addressing,
        )
        if len(raw) < 2 or raw[1] != pid:
            raise ValueError(
                f"Unexpected OBD II Mode 0x01 response for PID 0x{pid:02X}: {raw.hex().upper()}"
            )
        return ObdPidResponse(
            pid=pid,
            data=raw[2:],
            latency_ms=latency,
            raw_hex=raw.hex().upper(),
        )

    def read_supported_pids(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        extended_addressing: bool = False,
    ) -> list[int]:
        """Discover live supported Mode 0x01 PIDs via bitmask PIDs 0x00, 0x20, 0x40, 0x60."""
        supported: list[int] = []
        for base_pid in (0x00, 0x20, 0x40, 0x60):
            try:
                resp = self.read_pid(
                    ecu_id=ecu_id,
                    bus=bus,
                    tx_id=tx_id,
                    rx_id=rx_id,
                    pid=base_pid,
                    timeout_ms=800,
                    extended_addressing=extended_addressing,
                )
            except Exception:
                break
            if len(resp.data) < 4:
                break
            bitmask = int.from_bytes(resp.data[:4], "big")
            for bit_idx in range(32):
                if bitmask & (1 << (31 - bit_idx)):
                    supported.append(base_pid + bit_idx + 1)
            # If the next-range indicator bit (LSB, i.e. base_pid + 0x20) is not set, stop.
            if not (bitmask & 0x01):
                break
        return supported

    def read_freeze_frame_pid(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        pid: int,
        frame_number: int = 0,
        extended_addressing: bool = False,
    ) -> ObdPidResponse:
        """Read a single SAE J1979 Mode 0x02 freeze-frame PID."""
        raw, latency = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=bytes([0x02, pid, frame_number]),
            extended_addressing=extended_addressing,
        )
        if len(raw) < 3 or raw[1] != pid:
            raise ValueError(
                f"Unexpected OBD II Mode 0x02 response for PID 0x{pid:02X}: {raw.hex().upper()}"
            )
        return ObdPidResponse(
            pid=pid,
            data=raw[3:],
            latency_ms=latency,
            raw_hex=raw.hex().upper(),
        )

    def read_dtcs_by_mode(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        mode: int,
        extended_addressing: bool = False,
    ) -> tuple[list[str], str]:
        """Read stored (0x03), pending (0x07), or permanent (0x0A) OBD II DTCs."""
        raw, _ = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=bytes([mode]),
            extended_addressing=extended_addressing,
        )
        # ISO 15765-4 CAN responses include a 1-byte DTC count after the positive mode byte:
        # [0x43, count, b0, b1, ...]. Some ECUs omit count when length is odd.
        data = raw[2:] if len(raw) >= 2 and (len(raw) - 2) % 2 == 0 else raw[1:]
        codes: list[str] = []
        for idx in range(0, len(data) - 1, 2):
            decoded = decode_dtc_2bytes(data[idx], data[idx + 1])
            if decoded is not None:
                codes.append(decoded)
        return codes, raw.hex().upper()

    def read_vin(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        extended_addressing: bool = False,
    ) -> str:
        """Read Vehicle Identification Number via OBD II Mode 0x09 PID 0x02."""
        raw, _ = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=bytes([0x09, 0x02]),
            extended_addressing=extended_addressing,
        )
        # Response format: [0x49, 0x02, num_items, <17 ASCII bytes>]
        text_bytes = raw[3:] if len(raw) >= 3 else raw[2:]
        cleaned = bytes(b for b in text_bytes if 32 <= b <= 126)
        return cleaned.decode("ascii", errors="ignore").strip()

    def clear_dtcs(
        self,
        *,
        ecu_id: str,
        bus: str,
        tx_id: int,
        rx_id: int,
        clear_authorized: bool,
        extended_addressing: bool = False,
    ) -> str:
        """Send OBD II Mode 0x04 (Clear/Reset Emission-Related Diagnostic Information)."""
        raw, _ = self._send(
            ecu_id=ecu_id,
            bus=bus,
            tx_id=tx_id,
            rx_id=rx_id,
            payload=bytes([0x04]),
            extended_addressing=extended_addressing,
            clear_authorized=clear_authorized,
        )
        return raw.hex().upper()
