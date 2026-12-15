"""Pure-stdlib Linux SocketCAN transport with software ISO 15765-2 (ISO-TP) framing.

Works directly with `mongoose-socketcan` (`can0`), standard Linux SocketCAN adapters,
or virtual CAN (`vcan0`) without extra third-party dependencies.
"""

from __future__ import annotations

import contextlib
import select
import socket
import struct
import time

from obd_mcp.config import SocketCanConfig
from obd_mcp.errors import AdapterDisconnectedError, NoVehicleResponseError, ProtocolTimeoutError
from obd_mcp.transport.base import (
    AdapterCapabilities,
    AdapterStatus,
    ConnectionState,
    IsoTpRequest,
    IsoTpResponse,
    TransportAdapter,
)

# Linux struct can_frame: <IB3x8s (can_id, can_dlc, pad[3], data[8])
_CAN_FRAME_FMT = "=IB3x8s"
_CAN_FRAME_SIZE = struct.calcsize(_CAN_FRAME_FMT)
_CAN_EFF_FLAG = 0x80000000
_CAN_ID_MASK = 0x1FFFFFFF
_CAN_PAD_BYTE = 0xCC


def _pack_can_frame(can_id: int, data: bytes, *, extended: bool = False) -> bytes:
    padded = data.ljust(8, bytes([_CAN_PAD_BYTE]))[:8]
    cid = (can_id | _CAN_EFF_FLAG) if extended else (can_id & 0x7FF)
    return struct.pack(_CAN_FRAME_FMT, cid, 8, padded)


def _unpack_can_frame(raw: bytes) -> tuple[int, bytes]:
    can_id, dlc, data = struct.unpack(_CAN_FRAME_FMT, raw)
    return can_id & _CAN_ID_MASK, data[:dlc]


class SocketCanTransport(TransportAdapter):
    """Linux AF_CAN transport with built-in ISO 15765-2 Single/Multi-Frame ISO-TP."""

    def __init__(self, config: SocketCanConfig) -> None:
        self._config = config
        self._sockets: dict[str, socket.socket] = {}
        self._degraded_reason: str | None = None

    @property
    def backend_name(self) -> str:
        return "socketcan"

    def _open_interface(self, iface: str) -> socket.socket:
        af_can = getattr(socket, "AF_CAN", None)
        can_raw = getattr(socket, "CAN_RAW", None)
        if af_can is None or can_raw is None:
            raise AdapterDisconnectedError("SocketCAN (AF_CAN) wird auf diesem Betriebssystem nicht unterstützt.")
        sock = socket.socket(af_can, socket.SOCK_RAW, can_raw)
        try:
            sock.bind((iface,))
            sock.setblocking(False)
        except OSError as exc:
            sock.close()
            raise AdapterDisconnectedError(
                f"SocketCAN-Interface '{iface}' konnte nicht geöffnet werden: {exc}"
            ) from exc
        return sock

    def open(self) -> None:
        if "hs_can" not in self._sockets:
            self._sockets["hs_can"] = self._open_interface(self._config.hs_can_interface)
        if self._config.ms_can_interface and "ms_can" not in self._sockets:
            try:
                self._sockets["ms_can"] = self._open_interface(self._config.ms_can_interface)
            except AdapterDisconnectedError as exc:
                self._degraded_reason = f"MS-CAN Interface nicht verfügbar: {exc.message}"

    def close(self) -> None:
        for sock in list(self._sockets.values()):
            with contextlib.suppress(OSError):
                sock.close()
        self._sockets.clear()

    def read_vbatt(self) -> float | None:
        # Raw SocketCAN does not expose OBD pin 16 battery voltage.
        return None

    def is_bus_available(self, bus: str) -> bool:
        if not self._sockets:
            with contextlib.suppress(AdapterDisconnectedError):
                self.open()
        return bus in self._sockets

    def get_status(self) -> AdapterStatus:
        notes: list[str] = []
        if not self._sockets:
            try:
                self.open()
            except AdapterDisconnectedError as exc:
                notes.append(exc.message)
                return AdapterStatus(
                    backend=self.backend_name,
                    state=ConnectionState.ADAPTER_DISCONNECTED,
                    connected=False,
                    adapter_name=f"SocketCAN ({self._config.hs_can_interface})",
                    capabilities=AdapterCapabilities(
                        supports_hs_can=False,
                        supports_ms_can=False,
                        supports_vbatt=False,
                        active_buses=[],
                        degraded_reason=exc.message,
                    ),
                    notes=notes,
                )
        if self._degraded_reason:
            notes.append(self._degraded_reason)
        notes.append("SocketCAN liest keine Batteriespannung (VBatt); Fahrzeugstatus per CAN-Abfrage prüfen.")
        return AdapterStatus(
            backend=self.backend_name,
            state=ConnectionState.ADAPTER_READY_NO_VEHICLE,
            connected=True,
            adapter_name=f"SocketCAN ({self._config.hs_can_interface})",
            capabilities=AdapterCapabilities(
                supports_hs_can="hs_can" in self._sockets,
                supports_ms_can="ms_can" in self._sockets,
                supports_vbatt=False,
                active_buses=sorted(self._sockets),
                degraded_reason=self._degraded_reason,
            ),
            notes=notes,
        )

    def _drain_rx(self, sock: socket.socket) -> None:
        while True:
            rlist, _, _ = select.select([sock], [], [], 0.0)
            if not rlist:
                return
            try:
                sock.recv(_CAN_FRAME_SIZE)
            except BlockingIOError:
                return

    def _recv_matching(
        self, sock: socket.socket, expected_id: int, deadline: float
    ) -> bytes | None:
        while True:
            rem = deadline - time.monotonic()
            if rem <= 0:
                return None
            rlist, _, _ = select.select([sock], [], [], rem)
            if not rlist:
                return None
            raw = sock.recv(_CAN_FRAME_SIZE)
            if len(raw) != _CAN_FRAME_SIZE:
                continue
            cid, data = _unpack_can_frame(raw)
            if cid == expected_id and len(data) >= 1:
                return data

    def transact(self, request: IsoTpRequest) -> IsoTpResponse:
        if request.bus not in self._sockets:
            self.open()
        if request.bus not in self._sockets:
            raise AdapterDisconnectedError(f"SocketCAN Bus '{request.bus}' nicht verfügbar.")

        sock = self._sockets[request.bus]
        self._drain_rx(sock)
        t0 = time.monotonic()
        deadline = t0 + request.timeout_ms / 1000.0

        # Send Single Frame (<= 7 bytes) or First Frame + Consecutive Frames
        payload = request.payload
        if len(payload) <= 7:
            sf = bytes([len(payload)]) + payload
            sock.send(_pack_can_frame(request.tx_id, sf, extended=request.extended_addressing))
        else:
            total_len = len(payload)
            ff = bytes([0x10 | ((total_len >> 8) & 0x0F), total_len & 0xFF]) + payload[:6]
            sock.send(_pack_can_frame(request.tx_id, ff, extended=request.extended_addressing))
            fc = self._recv_matching(sock, request.rx_id, deadline)
            if fc is None or (fc[0] & 0xF0) != 0x30:
                raise ProtocolTimeoutError("Kein ISO-TP Flow-Control-Frame vom Steuergerät erhalten.")
            st_min_ms = fc[2] if len(fc) >= 3 and fc[2] <= 0x7F else 0
            offset = 6
            seq = 1
            while offset < total_len:
                chunk = payload[offset : offset + 7]
                cf = bytes([0x20 | (seq & 0x0F)]) + chunk
                sock.send(_pack_can_frame(request.tx_id, cf, extended=request.extended_addressing))
                offset += len(chunk)
                seq = (seq + 1) & 0x0F
                if st_min_ms > 0 and offset < total_len:
                    time.sleep(st_min_ms / 1000.0)

        # Receive Single Frame or Multi-Frame response
        first = self._recv_matching(sock, request.rx_id, deadline)
        if first is None:
            raise NoVehicleResponseError(
                f"Keine CAN-Antwort von 0x{request.rx_id:X} auf '{request.bus}' innerhalb von {request.timeout_ms} ms."
            )

        pci_type = (first[0] & 0xF0) >> 4
        if pci_type == 0x0:
            length = first[0] & 0x0F
            resp_payload = first[1 : 1 + length]
            return IsoTpResponse(
                rx_id=request.rx_id,
                payload=resp_payload,
                latency_ms=round((time.monotonic() - t0) * 1000.0, 2),
            )

        if pci_type == 0x1:
            total_len = ((first[0] & 0x0F) << 8) | first[1]
            assembled = bytearray(first[2:])
            # Send Flow Control (CTS, BS=0, STmin=0)
            fc_frame = bytes([0x30, 0x00, 0x00])
            sock.send(_pack_can_frame(request.tx_id, fc_frame, extended=request.extended_addressing))
            expected_seq = 1
            while len(assembled) < total_len:
                cf_rx = self._recv_matching(sock, request.rx_id, deadline)
                if cf_rx is None:
                    raise ProtocolTimeoutError("ISO-TP Multi-Frame-Empfang abgebrochen (Timeout).")
                if ((cf_rx[0] & 0xF0) >> 4) != 0x2 or (cf_rx[0] & 0x0F) != expected_seq:
                    raise ProtocolTimeoutError(
                        f"Ungültige ISO-TP Sequenznummer erhalten (erwartet {expected_seq}, erhalten 0x{cf_rx[0]:02X})."
                    )
                assembled.extend(cf_rx[1:])
                expected_seq = (expected_seq + 1) & 0x0F
            return IsoTpResponse(
                rx_id=request.rx_id,
                payload=bytes(assembled[:total_len]),
                latency_ms=round((time.monotonic() - t0) * 1000.0, 2),
            )

        raise ProtocolTimeoutError(f"Unerwarteter ISO-TP PCI-Typ: 0x{first[0]:02X}")
