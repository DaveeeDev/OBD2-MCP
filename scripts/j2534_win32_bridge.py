#!/usr/bin/env python3
"""Standalone 32-bit Windows J2534 PassThru JSON-RPC Bridge.

Runs inside Wine (32-bit Windows Python) or a lightweight Windows VM using ONLY
the Python standard library (`ctypes.WinDLL`, `json`, `socket`).

Usage (Wine stdio — spawned automatically by J2534DllBridgeTransport):
    wine C:\\Python311-32\\python.exe scripts/j2534_win32_bridge.py --dll "C:\\...\\monpa432.dll" --stdio

Usage (TCP mode — e.g. inside a Windows VM with USB passthrough of 18e1:0104):
    py -3.11-32 scripts\\j2534_win32_bridge.py --dll "C:\\...\\monpa432.dll" --tcp 0.0.0.0:25340
"""

from __future__ import annotations

import argparse
import ctypes
import json
import socket
import sys
import time
from collections import OrderedDict
from typing import Any

PROTOCOL_ISO15765 = 0x06
PROTOCOL_ISO15765_PS = 0x8005
ISO15765_FRAME_PAD = 0x00000040
CAN_29BIT_ID = 0x00000100
FLOW_CONTROL_FILTER = 0x03
SET_CONFIG = 0x02
READ_VBATT = 0x03
CLEAR_TX_BUFFER = 0x07
CLEAR_RX_BUFFER = 0x08
J1962_PINS = 0x8001
MS_CAN_PINS_3_11 = 0x030B
STATUS_NOERROR = 0x00
ERR_TIMEOUT = 0x09
ERR_BUFFER_EMPTY = 0x10


class PassThruMsg(ctypes.Structure):
    _fields_ = [
        ("ProtocolID", ctypes.c_ulong),
        ("RxStatus", ctypes.c_ulong),
        ("TxFlags", ctypes.c_ulong),
        ("Timestamp", ctypes.c_ulong),
        ("DataSize", ctypes.c_ulong),
        ("ExtraDataIndex", ctypes.c_ulong),
        ("Data", ctypes.c_ubyte * 4128),
    ]


class SConfig(ctypes.Structure):
    _fields_ = [("Parameter", ctypes.c_ulong), ("Value", ctypes.c_ulong)]


class SConfigList(ctypes.Structure):
    _fields_ = [("NumOfParams", ctypes.c_ulong), ("ConfigPtr", ctypes.POINTER(SConfig))]


class Win32J2534Session:
    """Thin wrapper around a Windows 32-bit J2534 DLL."""

    def __init__(self, default_dll_path: str) -> None:
        self._default_dll = default_dll_path
        self._dll: Any = None
        self._device_id: int | None = None
        self._channels: dict[str, int] = {}
        self._protocols: dict[str, int] = {}
        self._filters: OrderedDict[tuple[str, int, int], int] = OrderedDict()

    def _load(self, dll_path: str) -> Any:
        if self._dll is not None:
            return self._dll
        win_dll_loader = getattr(ctypes, "WinDLL", ctypes.CDLL)
        dll = win_dll_loader(dll_path)
        dll.PassThruOpen.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_ulong)]
        dll.PassThruOpen.restype = ctypes.c_long
        dll.PassThruClose.argtypes = [ctypes.c_ulong]
        dll.PassThruClose.restype = ctypes.c_long
        dll.PassThruConnect.argtypes = [
            ctypes.c_ulong,
            ctypes.c_ulong,
            ctypes.c_ulong,
            ctypes.c_ulong,
            ctypes.POINTER(ctypes.c_ulong),
        ]
        dll.PassThruConnect.restype = ctypes.c_long
        dll.PassThruDisconnect.argtypes = [ctypes.c_ulong]
        dll.PassThruDisconnect.restype = ctypes.c_long
        dll.PassThruReadMsgs.argtypes = [
            ctypes.c_ulong,
            ctypes.POINTER(PassThruMsg),
            ctypes.POINTER(ctypes.c_ulong),
            ctypes.c_ulong,
        ]
        dll.PassThruReadMsgs.restype = ctypes.c_long
        dll.PassThruWriteMsgs.argtypes = [
            ctypes.c_ulong,
            ctypes.POINTER(PassThruMsg),
            ctypes.POINTER(ctypes.c_ulong),
            ctypes.c_ulong,
        ]
        dll.PassThruWriteMsgs.restype = ctypes.c_long
        dll.PassThruStartMsgFilter.argtypes = [
            ctypes.c_ulong,
            ctypes.c_ulong,
            ctypes.POINTER(PassThruMsg),
            ctypes.POINTER(PassThruMsg),
            ctypes.POINTER(PassThruMsg),
            ctypes.POINTER(ctypes.c_ulong),
        ]
        dll.PassThruStartMsgFilter.restype = ctypes.c_long
        dll.PassThruStopMsgFilter.argtypes = [ctypes.c_ulong, ctypes.c_ulong]
        dll.PassThruStopMsgFilter.restype = ctypes.c_long
        dll.PassThruIoctl.argtypes = [
            ctypes.c_ulong,
            ctypes.c_ulong,
            ctypes.c_void_p,
            ctypes.c_void_p,
        ]
        dll.PassThruIoctl.restype = ctypes.c_long
        dll.PassThruReadVersion.argtypes = [
            ctypes.c_ulong,
            ctypes.c_char_p,
            ctypes.c_char_p,
            ctypes.c_char_p,
        ]
        dll.PassThruReadVersion.restype = ctypes.c_long
        self._dll = dll
        return dll

    def handle(self, method: str, params: dict[str, Any]) -> dict[str, Any]:
        if method == "open":
            dll_path = str(params.get("dll_path") or self._default_dll)
            enable_ms = bool(params.get("enable_ms_can", True))
            dll = self._load(dll_path)
            dev_id = ctypes.c_ulong(0)
            rc = int(dll.PassThruOpen(None, ctypes.byref(dev_id)))
            if rc != STATUS_NOERROR:
                raise RuntimeError(f"PassThruOpen fehlgeschlagen (rc={rc})")
            self._device_id = int(dev_id.value)

            fw = ctypes.create_string_buffer(256)
            dv = ctypes.create_string_buffer(256)
            av = ctypes.create_string_buffer(256)
            fw_s = dv_s = av_s = None
            if int(dll.PassThruReadVersion(self._device_id, fw, dv, av)) == STATUS_NOERROR:
                fw_s = fw.value.decode("ascii", errors="ignore").strip() or None
                dv_s = dv.value.decode("ascii", errors="ignore").strip() or None
                av_s = av.value.decode("ascii", errors="ignore").strip() or None

            degraded: str | None = None
            hs_ch = ctypes.c_ulong(0)
            rc_hs = int(
                dll.PassThruConnect(self._device_id, PROTOCOL_ISO15765, 0, 500_000, ctypes.byref(hs_ch))
            )
            if rc_hs == STATUS_NOERROR:
                self._channels["hs_can"] = int(hs_ch.value)
                self._protocols["hs_can"] = PROTOCOL_ISO15765
            else:
                degraded = f"HS-CAN Connect rc={rc_hs}"

            if enable_ms:
                ms_ch = ctypes.c_ulong(0)
                rc_ms = int(
                    dll.PassThruConnect(
                        self._device_id, PROTOCOL_ISO15765_PS, 0, 125_000, ctypes.byref(ms_ch)
                    )
                )
                if rc_ms == STATUS_NOERROR:
                    cfg = SConfig(Parameter=J1962_PINS, Value=MS_CAN_PINS_3_11)
                    cfg_list = SConfigList(NumOfParams=1, ConfigPtr=ctypes.pointer(cfg))
                    if int(dll.PassThruIoctl(ms_ch.value, SET_CONFIG, ctypes.byref(cfg_list), None)) == STATUS_NOERROR:
                        self._channels["ms_can"] = int(ms_ch.value)
                        self._protocols["ms_can"] = PROTOCOL_ISO15765_PS
                    else:
                        dll.PassThruDisconnect(ms_ch.value)
                        degraded = "MS-CAN Pin-Switching (3/11) nicht unterstützt — HS-CAN-only"
                else:
                    degraded = f"MS-CAN nicht unterstützt (rc={rc_ms}) — HS-CAN-only"

            return {
                "active_buses": sorted(self._channels),
                "degraded_reason": degraded,
                "firmware_version": fw_s,
                "dll_version": dv_s,
                "api_version": av_s,
            }

        if method == "close":
            if self._dll is not None:
                for ch in list(self._channels.values()):
                    self._dll.PassThruDisconnect(ch)
                if self._device_id is not None:
                    self._dll.PassThruClose(self._device_id)
            self._channels.clear()
            self._protocols.clear()
            self._filters.clear()
            self._device_id = None
            return {"closed": True}

        if method == "read_vbatt":
            if self._dll is None or self._device_id is None:
                return {"vbatt_v": None}
            mv = ctypes.c_ulong(0)
            rc = int(self._dll.PassThruIoctl(self._device_id, READ_VBATT, None, ctypes.byref(mv)))
            return {"vbatt_v": round(mv.value / 1000.0, 2) if rc == STATUS_NOERROR else None}

        if method == "transact":
            if self._dll is None or self._device_id is None:
                raise RuntimeError("Adapter nicht geöffnet")
            bus = str(params["bus"])
            tx_id = int(params["tx_id"])
            rx_id = int(params["rx_id"])
            payload = bytes.fromhex(str(params["payload_hex"]))
            timeout_ms = int(params.get("timeout_ms", 1000))
            extended = bool(params.get("extended_addressing", False))
            if bus not in self._channels:
                raise RuntimeError(f"Bus '{bus}' nicht geöffnet")

            ch = self._channels[bus]
            proto = self._protocols[bus]
            flags = ISO15765_FRAME_PAD | (CAN_29BIT_ID if extended else 0)
            key = (bus, tx_id, rx_id)
            if key in self._filters:
                self._filters.move_to_end(key)
            else:
                bus_keys = [k for k in self._filters if k[0] == bus]
                while len(bus_keys) >= 8:
                    old_key = bus_keys.pop(0)
                    old_fid = self._filters.pop(old_key)
                    self._dll.PassThruStopMsgFilter(ch, old_fid)
                mask = PassThruMsg(ProtocolID=proto, TxFlags=flags, DataSize=4)
                pat = PassThruMsg(ProtocolID=proto, TxFlags=flags, DataSize=4)
                fc = PassThruMsg(ProtocolID=proto, TxFlags=flags, DataSize=4)
                mb = (0x1FFFFFFF if extended else 0x000007FF).to_bytes(4, "big")
                rb = rx_id.to_bytes(4, "big")
                tb = tx_id.to_bytes(4, "big")
                for i in range(4):
                    mask.Data[i] = mb[i]
                    pat.Data[i] = rb[i]
                    fc.Data[i] = tb[i]
                fid = ctypes.c_ulong(0)
                rc_f = int(
                    self._dll.PassThruStartMsgFilter(
                        ch, FLOW_CONTROL_FILTER, ctypes.byref(mask), ctypes.byref(pat), ctypes.byref(fc), ctypes.byref(fid)
                    )
                )
                if rc_f != STATUS_NOERROR:
                    raise RuntimeError(f"FlowControl-Filter fehlgeschlagen (rc={rc_f})")
                self._filters[key] = int(fid.value)

            self._dll.PassThruIoctl(ch, CLEAR_RX_BUFFER, None, None)
            self._dll.PassThruIoctl(ch, CLEAR_TX_BUFFER, None, None)

            tx_msg = PassThruMsg(ProtocolID=proto, TxFlags=flags, DataSize=4 + len(payload))
            for i, b in enumerate(tx_id.to_bytes(4, "big") + payload):
                tx_msg.Data[i] = b
            n_tx = ctypes.c_ulong(1)
            t0 = time.monotonic()
            rc_tx = int(self._dll.PassThruWriteMsgs(ch, ctypes.byref(tx_msg), ctypes.byref(n_tx), timeout_ms))
            if rc_tx != STATUS_NOERROR:
                raise TimeoutError(f"PassThruWriteMsgs rc={rc_tx}")

            deadline = t0 + timeout_ms / 1000.0
            rx_msg = PassThruMsg()
            while time.monotonic() < deadline:
                rem = max(10, int((deadline - time.monotonic()) * 1000))
                n_rx = ctypes.c_ulong(1)
                rc_rx = int(self._dll.PassThruReadMsgs(ch, ctypes.byref(rx_msg), ctypes.byref(n_rx), rem))
                if rc_rx in (ERR_BUFFER_EMPTY, ERR_TIMEOUT):
                    break
                if rc_rx != STATUS_NOERROR:
                    raise RuntimeError(f"PassThruReadMsgs rc={rc_rx}")
                if n_rx.value == 0 or rx_msg.DataSize <= 4:
                    continue
                raw = bytes(rx_msg.Data[: rx_msg.DataSize])
                got_id = int.from_bytes(raw[:4], "big")
                if got_id == rx_id:
                    return {
                        "rx_id": got_id,
                        "payload_hex": raw[4:].hex(),
                        "latency_ms": round((time.monotonic() - t0) * 1000.0, 2),
                    }
            raise LookupError(f"Keine Antwort von 0x{rx_id:X} innerhalb von {timeout_ms} ms")

        raise ValueError(f"Unbekannte RPC-Methode: {method}")


def _dispatch_line(session: Win32J2534Session, raw_line: str) -> str:
    req = json.loads(raw_line)
    req_id = req.get("id")
    try:
        result = session.handle(str(req["method"]), dict(req.get("params") or {}))
        return json.dumps({"id": req_id, "ok": True, "result": result})
    except LookupError as exc:
        return json.dumps({"id": req_id, "ok": False, "error_kind": "no_vehicle", "error": str(exc)})
    except TimeoutError as exc:
        return json.dumps({"id": req_id, "ok": False, "error_kind": "timeout", "error": str(exc)})
    except Exception as exc:
        return json.dumps({"id": req_id, "ok": False, "error_kind": "adapter", "error": str(exc)})


def main() -> None:
    parser = argparse.ArgumentParser(description="Windows 32-bit J2534 JSON-RPC Bridge")
    parser.add_argument("--dll", required=True, help="Path to the Windows 32-bit J2534 DLL")
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--stdio", action="store_true", help="JSON-Lines over stdin/stdout")
    group.add_argument("--tcp", help="Listen address HOST:PORT (e.g. 0.0.0.0:25340)")
    args = parser.parse_args()

    session = Win32J2534Session(args.dll)
    if args.stdio:
        for line in sys.stdin:
            line = line.strip()
            if not line:
                continue
            sys.stdout.write(_dispatch_line(session, line) + "\n")
            sys.stdout.flush()
        return

    host, port_s = args.tcp.rsplit(":", 1)
    port = int(port_s)
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind((host, port))
    srv.listen(1)
    print(f"J2534 Win32 Bridge listening on {host}:{port} (DLL: {args.dll})", flush=True)
    while True:
        conn, _addr = srv.accept()
        with conn:
            rfile = conn.makefile("r", encoding="utf-8")
            wfile = conn.makefile("w", encoding="utf-8")
            for line in rfile:
                line = line.strip()
                if not line:
                    continue
                wfile.write(_dispatch_line(session, line) + "\n")
                wfile.flush()


if __name__ == "__main__":
    main()
