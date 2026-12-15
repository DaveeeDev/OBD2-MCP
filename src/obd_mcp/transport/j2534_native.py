"""Native Linux SAE J2534 transport via ctypes (.so shared library).

Designed for native Linux J2534 drivers such as `libj2534_mongoose.so`
(e.g. from `dgcarr/Mongoose-USB-2-OBDII-Linux-Driver`) talking to `/dev/ttyACM0`.
"""

from __future__ import annotations

import contextlib
import ctypes
import time
from collections import OrderedDict
from pathlib import Path
from typing import Final

from obd_mcp.config import J2534NativeConfig
from obd_mcp.errors import AdapterDisconnectedError, NoVehicleResponseError, ProtocolTimeoutError
from obd_mcp.transport.base import (
    AdapterCapabilities,
    AdapterStatus,
    ConnectionState,
    IsoTpRequest,
    IsoTpResponse,
    TransportAdapter,
)
from obd_mcp.transport.j2534_defs import (
    CAN_29BIT_ID,
    CLEAR_RX_BUFFER,
    CLEAR_TX_BUFFER,
    ERR_BUFFER_EMPTY,
    ERR_TIMEOUT,
    FLOW_CONTROL_FILTER,
    ISO15765_FRAME_PAD,
    J1962_PINS,
    MS_CAN_PINS_3_11,
    PROTOCOL_ISO15765,
    PROTOCOL_ISO15765_PS,
    READ_VBATT,
    RX_STATUS_START_OF_MESSAGE,
    RX_STATUS_TX_MSG_TYPE,
    SET_CONFIG,
    STATUS_NOERROR,
    PassThruMsg,
    SConfig,
    SConfigList,
    describe_j2534_error,
)
from obd_mcp.transport.usb_probe import probe_mongoose_usb

MAX_ACTIVE_FILTERS_PER_CHANNEL: Final[int] = 8


class J2534NativeTransport(TransportAdapter):
    """SAE J2534 transport loading a native Linux `.so` driver directly via ctypes."""

    def __init__(self, config: J2534NativeConfig) -> None:
        self._config = config
        self._lib: ctypes.CDLL | None = None
        self._device_id: int | None = None
        self._channels: dict[str, int] = {}
        self._channel_protocols: dict[str, int] = {}
        self._filters: OrderedDict[tuple[str, int, int], int] = OrderedDict()
        self._firmware_version: str | None = None
        self._dll_version: str | None = None
        self._api_version: str | None = None
        self._degraded_reason: str | None = None
        self._last_error: str | None = None

    @property
    def backend_name(self) -> str:
        return "j2534_native"

    def _load_library(self) -> ctypes.CDLL:
        if self._lib is not None:
            return self._lib
        lib_path = Path(self._config.library_path)
        if not lib_path.is_file():
            raise AdapterDisconnectedError(
                f"Nativer Linux-J2534-Treiber nicht gefunden: {lib_path}. "
                "Siehe `docs/LINUX_DRIVER_SETUP.md` (Option A) oder wechsle in `config/server.yaml` "
                "auf `j2534_dll_bridge` bzw. `mock`."
            )
        try:
            lib = ctypes.CDLL(str(lib_path))
        except OSError as exc:
            raise AdapterDisconnectedError(
                f"Nativer J2534-Treiber konnte nicht geladen werden ({lib_path}): {exc}"
            ) from exc

        # Configure C function prototypes
        lib.PassThruOpen.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_uint32)]
        lib.PassThruOpen.restype = ctypes.c_long
        lib.PassThruClose.argtypes = [ctypes.c_uint32]
        lib.PassThruClose.restype = ctypes.c_long
        lib.PassThruConnect.argtypes = [
            ctypes.c_uint32,
            ctypes.c_uint32,
            ctypes.c_uint32,
            ctypes.c_uint32,
            ctypes.POINTER(ctypes.c_uint32),
        ]
        lib.PassThruConnect.restype = ctypes.c_long
        lib.PassThruDisconnect.argtypes = [ctypes.c_uint32]
        lib.PassThruDisconnect.restype = ctypes.c_long
        lib.PassThruReadMsgs.argtypes = [
            ctypes.c_uint32,
            ctypes.POINTER(PassThruMsg),
            ctypes.POINTER(ctypes.c_uint32),
            ctypes.c_uint32,
        ]
        lib.PassThruReadMsgs.restype = ctypes.c_long
        lib.PassThruWriteMsgs.argtypes = [
            ctypes.c_uint32,
            ctypes.POINTER(PassThruMsg),
            ctypes.POINTER(ctypes.c_uint32),
            ctypes.c_uint32,
        ]
        lib.PassThruWriteMsgs.restype = ctypes.c_long
        lib.PassThruStartMsgFilter.argtypes = [
            ctypes.c_uint32,
            ctypes.c_uint32,
            ctypes.POINTER(PassThruMsg),
            ctypes.POINTER(PassThruMsg),
            ctypes.POINTER(PassThruMsg),
            ctypes.POINTER(ctypes.c_uint32),
        ]
        lib.PassThruStartMsgFilter.restype = ctypes.c_long
        lib.PassThruStopMsgFilter.argtypes = [ctypes.c_uint32, ctypes.c_uint32]
        lib.PassThruStopMsgFilter.restype = ctypes.c_long
        lib.PassThruIoctl.argtypes = [
            ctypes.c_uint32,
            ctypes.c_uint32,
            ctypes.c_void_p,
            ctypes.c_void_p,
        ]
        lib.PassThruIoctl.restype = ctypes.c_long
        lib.PassThruReadVersion.argtypes = [
            ctypes.c_uint32,
            ctypes.c_char_p,
            ctypes.c_char_p,
            ctypes.c_char_p,
        ]
        lib.PassThruReadVersion.restype = ctypes.c_long

        self._lib = lib
        return lib

    def open(self) -> None:
        if self._device_id is not None:
            return

        lib = self._load_library()
        device_id = ctypes.c_uint32(0)
        name_arg: ctypes.c_char_p | None = (
            ctypes.c_char_p(self._config.device_name.encode("ascii"))
            if self._config.device_name
            else None
        )
        # Retry briefly on transient ERR_DEVICE_NOT_CONNECTED (0x08) / ERR_FAILED (0x07)
        # when the USB CDC-ACM adapter is still settling after a previous close.
        usb_present = probe_mongoose_usb(self._config.serial_device).detected
        max_attempts = 3 if usb_present else 1
        rc = STATUS_NOERROR
        for attempt in range(max_attempts):
            rc = int(lib.PassThruOpen(name_arg, ctypes.byref(device_id)))
            if rc == STATUS_NOERROR:
                break
            if rc not in (0x07, 0x08) or attempt + 1 >= max_attempts:
                break
            time.sleep(0.4)

        if rc != STATUS_NOERROR:
            self._last_error = describe_j2534_error(rc)
            raise AdapterDisconnectedError(
                f"PassThruOpen failed ({rc}): {self._last_error}"
            )
        self._device_id = int(device_id.value)
        self._last_error = None

        # Read version strings (best-effort)
        fw_buf = ctypes.create_string_buffer(256)
        dll_buf = ctypes.create_string_buffer(256)
        api_buf = ctypes.create_string_buffer(256)
        if int(lib.PassThruReadVersion(self._device_id, fw_buf, dll_buf, api_buf)) == STATUS_NOERROR:
            self._firmware_version = fw_buf.value.decode("ascii", errors="ignore").strip() or None
            self._dll_version = dll_buf.value.decode("ascii", errors="ignore").strip() or None
            self._api_version = api_buf.value.decode("ascii", errors="ignore").strip() or None

        # Open primary HS-CAN (500 kbps, ISO15765)
        hs_ch = ctypes.c_uint32(0)
        rc_hs = int(
            lib.PassThruConnect(
                self._device_id,
                PROTOCOL_ISO15765,
                0,
                500_000,
                ctypes.byref(hs_ch),
            )
        )
        if rc_hs == STATUS_NOERROR:
            self._channels["hs_can"] = int(hs_ch.value)
            self._channel_protocols["hs_can"] = PROTOCOL_ISO15765
        else:
            # Note: Some Mongoose firmwares refuse channel open when VBatt == 0 V (desk mode).
            # Keep device open so get_connection_status can still report ADAPTER_READY_NO_VEHICLE.
            self._last_error = f"HS-CAN Connect: {describe_j2534_error(rc_hs)}"

        # Optionally attempt MS-CAN (125 kbps, J2534-2 Pin-Switched Pins 3/11)
        if self._config.enable_ms_can:
            self._try_connect_ms_can(lib)

    def _try_connect_ms_can(self, lib: ctypes.CDLL) -> None:
        if self._device_id is None:
            return
        ms_ch = ctypes.c_uint32(0)
        rc_ms = int(
            lib.PassThruConnect(
                self._device_id,
                PROTOCOL_ISO15765_PS,
                0,
                125_000,
                ctypes.byref(ms_ch),
            )
        )
        if rc_ms != STATUS_NOERROR:
            self._degraded_reason = (
                f"MS-CAN (pins 3/11, 125 kbps) unavailable ({describe_j2534_error(rc_ms)}) "
                "— cleanly degraded to HS-CAN-only."
            )
            return

        cfg_item = SConfig(Parameter=J1962_PINS, Value=MS_CAN_PINS_3_11)
        cfg_list = SConfigList(NumOfParams=1, ConfigPtr=ctypes.pointer(cfg_item))
        rc_pins = int(
            lib.PassThruIoctl(ms_ch.value, SET_CONFIG, ctypes.byref(cfg_list), None)
        )
        if rc_pins != STATUS_NOERROR:
            lib.PassThruDisconnect(ms_ch.value)
            self._degraded_reason = (
                f"MS-CAN pin switching (3/11) failed ({describe_j2534_error(rc_pins)}) "
                "— cleanly degraded to HS-CAN-only."
            )
            return

        self._channels["ms_can"] = int(ms_ch.value)
        self._channel_protocols["ms_can"] = PROTOCOL_ISO15765_PS
        self._degraded_reason = None

    def close(self) -> None:
        lib = self._lib
        try:
            if lib is not None:
                for ch_id in list(self._channels.values()):
                    with contextlib.suppress(OSError):
                        lib.PassThruDisconnect(ch_id)
                if self._device_id is not None:
                    with contextlib.suppress(OSError):
                        lib.PassThruClose(self._device_id)
        finally:
            self._channels.clear()
            self._channel_protocols.clear()
            self._filters.clear()
            self._device_id = None

    def read_vbatt(self) -> float | None:
        if self._lib is None or self._device_id is None:
            return None
        mv = ctypes.c_uint32(0)
        rc = int(self._lib.PassThruIoctl(self._device_id, READ_VBATT, None, ctypes.byref(mv)))
        if rc != STATUS_NOERROR:
            return None
        return round(mv.value / 1000.0, 2)

    def is_bus_available(self, bus: str) -> bool:
        if self._device_id is None:
            with contextlib.suppress(AdapterDisconnectedError):
                self.open()
        return bus in self._channels

    def get_status(self) -> AdapterStatus:
        usb = probe_mongoose_usb(self._config.serial_device)
        notes: list[str] = []
        if usb.permission_hint:
            notes.append(usb.permission_hint)

        if self._device_id is None:
            try:
                self.open()
            except AdapterDisconnectedError as exc:
                notes.append(exc.message)
                return AdapterStatus(
                    backend=self.backend_name,
                    state=ConnectionState.ADAPTER_DISCONNECTED,
                    connected=False,
                    adapter_name=f"J2534 Native ({self._config.library_path})",
                    usb_device_detected=usb.detected,
                    usb_description=usb.description,
                    serial_device=usb.serial_device,
                    capabilities=AdapterCapabilities(
                        supports_hs_can=False,
                        supports_ms_can=False,
                        supports_vbatt=False,
                        active_buses=[],
                        degraded_reason=exc.message,
                    ),
                    notes=notes,
                )

        vbatt = self.read_vbatt()
        if self._last_error:
            notes.append(self._last_error)
        if self._degraded_reason:
            notes.append(self._degraded_reason)

        has_vehicle_power = vbatt is not None and vbatt >= 6.0
        state = (
            ConnectionState.VEHICLE_CONNECTED
            if (has_vehicle_power and bool(self._channels))
            else ConnectionState.ADAPTER_READY_NO_VEHICLE
        )
        if state == ConnectionState.ADAPTER_READY_NO_VEHICLE:
            notes.append(
                "Adapter is open, but no vehicle battery voltage (VBatt < 6 V) or active CAN channel detected."
            )

        return AdapterStatus(
            backend=self.backend_name,
            state=state,
            connected=True,
            adapter_name=f"J2534 Native ({Path(self._config.library_path).name})",
            driver_version=self._dll_version,
            firmware_version=self._firmware_version,
            api_version=self._api_version,
            vbatt_v=vbatt,
            usb_device_detected=usb.detected,
            usb_description=usb.description,
            serial_device=usb.serial_device,
            capabilities=AdapterCapabilities(
                supports_hs_can="hs_can" in self._channels,
                supports_ms_can="ms_can" in self._channels,
                supports_vbatt=vbatt is not None,
                active_buses=sorted(self._channels),
                degraded_reason=self._degraded_reason,
            ),
            notes=notes,
        )

    def _ensure_flow_control_filter(self, bus: str, tx_id: int, rx_id: int, extended: bool) -> None:
        key = (bus, tx_id, rx_id)
        if key in self._filters:
            self._filters.move_to_end(key)
            return
        if self._lib is None or bus not in self._channels:
            raise AdapterDisconnectedError(f"CAN channel '{bus}' is not open.")

        ch_id = self._channels[bus]
        # Evict oldest filter on this bus to stay within J2534 hardware filter limits (often ~8-10)
        bus_keys = [k for k in self._filters if k[0] == bus]
        while len(bus_keys) >= MAX_ACTIVE_FILTERS_PER_CHANNEL:
            oldest_key = bus_keys.pop(0)
            old_fid = self._filters.pop(oldest_key)
            with contextlib.suppress(OSError):
                self._lib.PassThruStopMsgFilter(ch_id, old_fid)

        proto = self._channel_protocols[bus]
        flags = ISO15765_FRAME_PAD | (CAN_29BIT_ID if extended else 0)

        mask_msg = PassThruMsg(ProtocolID=proto, TxFlags=flags, DataSize=4)
        pattern_msg = PassThruMsg(ProtocolID=proto, TxFlags=flags, DataSize=4)
        fc_msg = PassThruMsg(ProtocolID=proto, TxFlags=flags, DataSize=4)

        mask_bytes = (0x1FFFFFFF if extended else 0x000007FF).to_bytes(4, "big")
        rx_bytes = rx_id.to_bytes(4, "big")
        tx_bytes = tx_id.to_bytes(4, "big")

        for i in range(4):
            mask_msg.Data[i] = mask_bytes[i]
            pattern_msg.Data[i] = rx_bytes[i]
            fc_msg.Data[i] = tx_bytes[i]

        filter_id = ctypes.c_uint32(0)
        rc = int(
            self._lib.PassThruStartMsgFilter(
                ch_id,
                FLOW_CONTROL_FILTER,
                ctypes.byref(mask_msg),
                ctypes.byref(pattern_msg),
                ctypes.byref(fc_msg),
                ctypes.byref(filter_id),
            )
        )
        if rc != STATUS_NOERROR:
            raise AdapterDisconnectedError(
                f"ISO-15765 Flow-Control-Filter für 0x{tx_id:X}/0x{rx_id:X} fehlgeschlagen: "
                f"{describe_j2534_error(rc)}"
            )
        self._filters[key] = int(filter_id.value)

    def transact(self, request: IsoTpRequest) -> IsoTpResponse:
        if self._device_id is None:
            self.open()
        if self._lib is None or request.bus not in self._channels:
            raise AdapterDisconnectedError(
                f"Bus '{request.bus}' ist über nativen J2534-Treiber nicht geöffnet "
                f"(aktive Busse: {sorted(self._channels)})."
            )

        self._ensure_flow_control_filter(
            request.bus, request.tx_id, request.rx_id, request.extended_addressing
        )
        ch_id = self._channels[request.bus]
        proto = self._channel_protocols[request.bus]
        flags = ISO15765_FRAME_PAD | (CAN_29BIT_ID if request.extended_addressing else 0)

        # Clear stale RX/TX messages before transaction
        self._lib.PassThruIoctl(ch_id, CLEAR_RX_BUFFER, None, None)
        self._lib.PassThruIoctl(ch_id, CLEAR_TX_BUFFER, None, None)

        tx_msg = PassThruMsg(
            ProtocolID=proto,
            TxFlags=flags,
            DataSize=4 + len(request.payload),
        )
        tx_bytes = request.tx_id.to_bytes(4, "big") + request.payload
        for idx, b in enumerate(tx_bytes):
            tx_msg.Data[idx] = b

        num_tx = ctypes.c_uint32(1)
        start = time.monotonic()
        rc_tx = int(
            self._lib.PassThruWriteMsgs(
                ch_id, ctypes.byref(tx_msg), ctypes.byref(num_tx), request.timeout_ms
            )
        )
        if rc_tx != STATUS_NOERROR:
            raise ProtocolTimeoutError(
                f"PassThruWriteMsgs fehlgeschlagen ({rc_tx}): {describe_j2534_error(rc_tx)}"
            )

        deadline = start + (request.timeout_ms / 1000.0)
        rx_msg = PassThruMsg()
        while time.monotonic() < deadline:
            remaining_ms = max(10, int((deadline - time.monotonic()) * 1000))
            num_rx = ctypes.c_uint32(1)
            rc_rx = int(
                self._lib.PassThruReadMsgs(
                    ch_id, ctypes.byref(rx_msg), ctypes.byref(num_rx), remaining_ms
                )
            )
            if rc_rx in (ERR_BUFFER_EMPTY, ERR_TIMEOUT):
                break
            if rc_rx != STATUS_NOERROR:
                raise AdapterDisconnectedError(
                    f"PassThruReadMsgs fehlgeschlagen ({rc_rx}): {describe_j2534_error(rc_rx)}"
                )
            if num_rx.value == 0 or rx_msg.DataSize <= 4:
                continue
            # Ignore TX loopback echoes and ISO 15765 first-frame indications
            if rx_msg.RxStatus & (RX_STATUS_TX_MSG_TYPE | RX_STATUS_START_OF_MESSAGE):
                continue
            raw_bytes = bytes(rx_msg.Data[: rx_msg.DataSize])
            rx_can_id = int.from_bytes(raw_bytes[:4], "big")
            if rx_can_id != request.rx_id:
                continue

            resp_payload = raw_bytes[4:]
            # Wait for follow-up response on UDS NRC 0x78 (ResponsePending)
            if len(resp_payload) >= 3 and resp_payload[0] == 0x7F and resp_payload[2] == 0x78:
                deadline = max(deadline, time.monotonic() + 2.0)
                continue

            # Ignore stale responses from a previous request (mismatched SID / DID)
            req_sid = request.payload[0]
            if resp_payload and resp_payload[0] not in (req_sid + 0x40, 0x7F):
                continue
            if (
                req_sid == 0x22
                and len(request.payload) == 3
                and len(resp_payload) >= 3
                and resp_payload[0] == 0x62
                and resp_payload[1:3] != request.payload[1:3]
            ):
                continue

            latency_ms = (time.monotonic() - start) * 1000.0
            return IsoTpResponse(
                rx_id=rx_can_id,
                payload=resp_payload,
                latency_ms=round(latency_ms, 2),
            )

        raise NoVehicleResponseError(
            f"Keine ISO-TP-Antwort von 0x{request.rx_id:X} auf Bus '{request.bus}' "
            f"innerhalb von {request.timeout_ms} ms."
        )
