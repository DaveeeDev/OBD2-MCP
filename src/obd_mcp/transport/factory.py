"""Factory creating the configured TransportAdapter backend."""

from __future__ import annotations

from pathlib import Path

from obd_mcp.config import TransportConfig
from obd_mcp.errors import ConfigurationError
from obd_mcp.transport.base import TransportAdapter
from obd_mcp.transport.j2534_dll_bridge import J2534DllBridgeTransport
from obd_mcp.transport.j2534_native import J2534NativeTransport
from obd_mcp.transport.socketcan import SocketCanTransport


def create_transport(config: TransportConfig, *, project_root: Path) -> TransportAdapter:
    """Instantiate the transport adapter configured in `config/server.yaml`."""
    if config.backend == "mock":
        try:
            from obd_mcp.transport.mock import MockVehicleTransport
        except ImportError as exc:
            raise ConfigurationError(
                "The 'mock' simulator backend is not included in this distribution. "
                "Set `transport.backend` in `config/server.yaml` to 'j2534_native', "
                "'j2534_dll_bridge', or 'socketcan'."
            ) from exc
        return MockVehicleTransport(
            scenario=config.mock.scenario,
            vbatt_v=config.mock.vbatt_v,
        )
    if config.backend == "j2534_native":
        return J2534NativeTransport(config.j2534_native)
    if config.backend == "j2534_dll_bridge":
        return J2534DllBridgeTransport(config.j2534_dll_bridge, project_root=project_root)
    if config.backend == "socketcan":
        return SocketCanTransport(config.socketcan)
    raise ConfigurationError(f"Unknown transport backend: {config.backend!r}")
