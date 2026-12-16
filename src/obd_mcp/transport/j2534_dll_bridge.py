"""Compatibility-layer transport for official 32-bit Windows J2534 DLLs under Linux.

Supports two configurable bridge modes in `config/server.yaml`:
1. `mode: "wine_stdio"` — Launches `scripts/j2534_win32_bridge.py` inside Wine (using
   32-bit Windows Python) and speaks newline-delimited JSON-RPC over stdin/stdout.
2. `mode: "tcp"` — Connects over TCP (`tcp_host:tcp_port`) to `scripts/j2534_win32_bridge.py`
   running on a lightweight Windows VM or local Wine session.
"""

from __future__ import annotations

import contextlib
import json
import os
import shutil
import socket
import subprocess
import time
from pathlib import Path
from typing import Any

from obd_mcp.config import J2534DllBridgeConfig
from obd_mcp.errors import AdapterDisconnectedError, NoVehicleResponseError, ProtocolTimeoutError
from obd_mcp.transport.base import (
    AdapterCapabilities,
    AdapterStatus,
    ConnectionState,
    IsoTpRequest,
    IsoTpResponse,
    TransportAdapter,
)
from obd_mcp.transport.usb_probe import probe_mongoose_usb
from obd_mcp.transport.windows_j2534 import (
    find_default_windows_j2534_dll,
    find_win32_python_executable,
)


class J2534DllBridgeTransport(TransportAdapter):
    """Transport talking to a 32-bit Windows J2534 DLL via Wine stdio or TCP JSON-RPC bridge."""

    def __init__(self, config: J2534DllBridgeConfig, *, project_root: Path) -> None:
        self._config = config
        self._project_root = project_root
        self._proc: subprocess.Popen[str] | None = None
        self._sock: socket.socket | None = None
        self._sock_rfile: Any = None
        self._sock_wfile: Any = None
        self._req_id = 0
        self._opened = False
        self._active_buses: list[str] = []
        self._degraded_reason: str | None = None
        self._driver_version: str | None = None
        self._firmware_version: str | None = None
        self._api_version: str | None = None

    @property
    def backend_name(self) -> str:
        return "j2534_dll_bridge"

    def _resolve_dll_path(self) -> str:
        raw = self._config.dll_path.strip()
        if raw and raw.lower() != "auto":
            return raw
        discovered = find_default_windows_j2534_dll()
        if discovered:
            return discovered
        raise AdapterDisconnectedError(
            "No Windows J2534 DLL configured and none found in Windows Registry "
            "(PassThruSupport.04.04). Set `transport.j2534_dll_bridge.dll_path` or run `obd-mcp-setup`."
        )

    def _resolve_bridge_script(self) -> Path:
        script_path = Path(self._config.bridge_script)
        if not script_path.is_absolute():
            script_path = (self._project_root / script_path).resolve()
        if script_path.is_file():
            return script_path
        # Fallback to packaged script when installed via pip / uvx
        packaged = Path(__file__).resolve().with_name("win32_bridge_worker.py")
        if packaged.is_file():
            return packaged
        raise AdapterDisconnectedError(f"J2534 bridge script not found: {script_path}")

    def _start_connection(self) -> None:
        if self._config.mode == "win32_stdio":
            if self._proc is not None and self._proc.poll() is None:
                return
            py_exe = find_win32_python_executable(self._config.win32_python)
            if py_exe is None:
                raise AdapterDisconnectedError(
                    "No 32-bit Windows Python executable found for `win32_stdio` J2534 bridge. "
                    "Install 32-bit Python 3.11+ or set `transport.j2534_dll_bridge.win32_python`."
                )
            script_path = self._resolve_bridge_script()
            dll_path = self._resolve_dll_path()
            cmd = (
                [py_exe, "-3-32", str(script_path), "--dll", dll_path, "--stdio"]
                if Path(py_exe).name.lower() in ("py", "py.exe")
                else [py_exe, str(script_path), "--dll", dll_path, "--stdio"]
            )
            try:
                self._proc = subprocess.Popen(
                    cmd,
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    bufsize=1,
                )
            except OSError as exc:
                raise AdapterDisconnectedError(
                    f"Failed to start local Windows 32-bit J2534 bridge: {exc}"
                ) from exc
            return

        if self._config.mode == "wine_stdio":
            if self._proc is not None and self._proc.poll() is None:
                return
            wine_bin = shutil.which(self._config.wine_binary)
            if wine_bin is None:
                raise AdapterDisconnectedError(
                    f"Wine binary '{self._config.wine_binary}' not found. "
                    "See `docs/LINUX_DRIVER_SETUP.md` (Option B) for the DLL compatibility layer."
                )
            script_path = self._resolve_bridge_script()
            dll_path = self._resolve_dll_path()

            env = os.environ.copy()
            if self._config.wine_prefix:
                env["WINEPREFIX"] = self._config.wine_prefix
            env.setdefault("WINEDEBUG", "-all")

            cmd = [
                wine_bin,
                self._config.win32_python,
                str(script_path),
                "--dll",
                dll_path,
                "--stdio",
            ]
            try:
                self._proc = subprocess.Popen(
                    cmd,
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    bufsize=1,
                    env=env,
                )
            except OSError as exc:
                raise AdapterDisconnectedError(
                    f"Failed to start Wine J2534 bridge: {exc}"
                ) from exc
            return

        # mode == "tcp"
        if self._sock is not None:
            return
        try:
            sock = socket.create_connection(
                (self._config.tcp_host, self._config.tcp_port),
                timeout=self._config.rpc_timeout_sec,
            )
            sock.settimeout(self._config.rpc_timeout_sec)
        except OSError as exc:
            raise AdapterDisconnectedError(
                f"TCP connection to Windows J2534 bridge ({self._config.tcp_host}:{self._config.tcp_port}) "
                f"failed: {exc}"
            ) from exc
        self._sock = sock
        self._sock_rfile = sock.makefile("r", encoding="utf-8")
        self._sock_wfile = sock.makefile("w", encoding="utf-8")

    def _rpc(self, method: str, params: dict[str, object] | None = None) -> dict[str, Any]:
        self._start_connection()
        self._req_id += 1
        req = {"id": self._req_id, "method": method, "params": params or {}}
        line = json.dumps(req) + "\n"

        try:
            if self._config.mode in ("wine_stdio", "win32_stdio"):
                assert self._proc is not None
                assert self._proc.stdin is not None and self._proc.stdout is not None
                self._proc.stdin.write(line)
                self._proc.stdin.flush()
                raw_resp = self._proc.stdout.readline()
                if not raw_resp:
                    stderr_out = ""
                    if self._proc.stderr is not None:
                        stderr_out = self._proc.stderr.read().strip()
                    raise AdapterDisconnectedError(
                        f"J2534 DLL bridge exited unexpectedly. Details: {stderr_out or 'no output'}"
                    )
            else:
                assert self._sock_wfile is not None and self._sock_rfile is not None
                self._sock_wfile.write(line)
                self._sock_wfile.flush()
                raw_resp = self._sock_rfile.readline()
                if not raw_resp:
                    raise AdapterDisconnectedError(
                        "TCP connection to Windows J2534 bridge was closed."
                    )
        except TimeoutError as exc:
            raise ProtocolTimeoutError(
                f"J2534 DLL bridge timeout on '{method}' after {self._config.rpc_timeout_sec}s."
            ) from exc
        except OSError as exc:
            raise AdapterDisconnectedError(f"J2534 DLL bridge I/O error: {exc}") from exc

        try:
            parsed: dict[str, Any] = json.loads(raw_resp)
        except json.JSONDecodeError as exc:
            raise AdapterDisconnectedError(
                f"Invalid JSON response from J2534 DLL bridge: {raw_resp!r}"
            ) from exc

        if not parsed.get("ok", False):
            err_kind = str(parsed.get("error_kind", "adapter"))
            err_msg = str(parsed.get("error", "Unknown bridge error"))
            if err_kind == "no_vehicle":
                raise NoVehicleResponseError(err_msg)
            if err_kind == "timeout":
                raise ProtocolTimeoutError(err_msg)
            raise AdapterDisconnectedError(err_msg)

        result = parsed.get("result")
        return result if isinstance(result, dict) else {}

    def open(self) -> None:
        if self._opened:
            return
        last_exc: AdapterDisconnectedError | None = None
        for attempt in range(2):
            try:
                resolved_dll = (
                    self._resolve_dll_path()
                    if self._config.mode in ("win32_stdio", "wine_stdio")
                    else self._config.dll_path
                )
                res = self._rpc(
                    "open",
                    {
                        "dll_path": resolved_dll,
                        "enable_ms_can": self._config.enable_ms_can,
                    },
                )
                self._opened = True
                self._active_buses = list(res.get("active_buses", []))
                self._degraded_reason = res.get("degraded_reason")
                self._driver_version = res.get("dll_version")
                self._firmware_version = res.get("firmware_version")
                self._api_version = res.get("api_version")
                return
            except AdapterDisconnectedError as exc:
                last_exc = exc
                if attempt == 0:
                    time.sleep(0.4)
        assert last_exc is not None
        raise last_exc

    def close(self) -> None:
        try:
            if self._opened:
                with contextlib.suppress(Exception):
                    self._rpc("close")
        finally:
            self._opened = False
            self._active_buses = []
            if self._proc is not None:
                try:
                    self._proc.terminate()
                    self._proc.wait(timeout=2.0)
                except Exception:
                    self._proc.kill()
                self._proc = None
            if self._sock_rfile is not None:
                with contextlib.suppress(Exception):
                    self._sock_rfile.close()
                self._sock_rfile = None
            if self._sock_wfile is not None:
                with contextlib.suppress(Exception):
                    self._sock_wfile.close()
                self._sock_wfile = None
            if self._sock is not None:
                with contextlib.suppress(Exception):
                    self._sock.close()
                self._sock = None

    def read_vbatt(self) -> float | None:
        if not self._opened:
            return None
        res = self._rpc("read_vbatt")
        val = res.get("vbatt_v")
        return float(val) if isinstance(val, (int, float)) else None

    def is_bus_available(self, bus: str) -> bool:
        if not self._opened:
            with contextlib.suppress(AdapterDisconnectedError):
                self.open()
        return bus in self._active_buses

    def get_status(self) -> AdapterStatus:
        usb = probe_mongoose_usb()
        notes: list[str] = [f"DLL compatibility layer active (mode: {self._config.mode})."]
        if usb.permission_hint:
            notes.append(usb.permission_hint)

        if not self._opened:
            try:
                self.open()
            except AdapterDisconnectedError as exc:
                notes.append(exc.message)
                return AdapterStatus(
                    backend=self.backend_name,
                    state=ConnectionState.ADAPTER_DISCONNECTED,
                    connected=False,
                    adapter_name=f"J2534 DLL Bridge ({self._config.mode})",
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
        if self._degraded_reason:
            notes.append(self._degraded_reason)
        has_power = vbatt is not None and vbatt >= 6.0
        state = (
            ConnectionState.VEHICLE_CONNECTED
            if (has_power and bool(self._active_buses))
            else ConnectionState.ADAPTER_READY_NO_VEHICLE
        )
        return AdapterStatus(
            backend=self.backend_name,
            state=state,
            connected=True,
            adapter_name=f"J2534 DLL Bridge ({self._config.mode})",
            driver_version=self._driver_version,
            firmware_version=self._firmware_version,
            api_version=self._api_version,
            vbatt_v=vbatt,
            usb_device_detected=usb.detected,
            usb_description=usb.description,
            serial_device=usb.serial_device,
            capabilities=AdapterCapabilities(
                supports_hs_can="hs_can" in self._active_buses,
                supports_ms_can="ms_can" in self._active_buses,
                supports_vbatt=vbatt is not None,
                active_buses=list(self._active_buses),
                degraded_reason=self._degraded_reason,
            ),
            notes=notes,
        )

    def transact(self, request: IsoTpRequest) -> IsoTpResponse:
        if not self._opened:
            self.open()
        start = time.monotonic()
        res = self._rpc(
            "transact",
            {
                "bus": request.bus,
                "tx_id": request.tx_id,
                "rx_id": request.rx_id,
                "payload_hex": request.payload.hex(),
                "timeout_ms": request.timeout_ms,
                "extended_addressing": request.extended_addressing,
            },
        )
        elapsed_ms = (time.monotonic() - start) * 1000.0
        payload_hex = str(res.get("payload_hex", ""))
        rx_id = int(res.get("rx_id", request.rx_id))
        latency = float(res.get("latency_ms", elapsed_ms))
        return IsoTpResponse(
            rx_id=rx_id,
            payload=bytes.fromhex(payload_hex),
            latency_ms=round(latency, 2),
        )
