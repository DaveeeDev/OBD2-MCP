"""Hardware transport layer: abstract adapter, mock simulator, native J2534, DLL bridge, SocketCAN."""

from obd_mcp.transport.base import (
    AdapterCapabilities,
    AdapterStatus,
    ConnectionState,
    IsoTpRequest,
    IsoTpResponse,
    TransportAdapter,
)
from obd_mcp.transport.factory import create_transport
from obd_mcp.transport.j2534_dll_bridge import J2534DllBridgeTransport
from obd_mcp.transport.j2534_native import J2534NativeTransport
from obd_mcp.transport.socketcan import SocketCanTransport
from obd_mcp.transport.usb_probe import UsbProbeResult, probe_mongoose_usb

__all__ = [
    "AdapterCapabilities",
    "AdapterStatus",
    "ConnectionState",
    "IsoTpRequest",
    "IsoTpResponse",
    "J2534DllBridgeTransport",
    "J2534NativeTransport",
    "SocketCanTransport",
    "TransportAdapter",
    "UsbProbeResult",
    "create_transport",
    "probe_mongoose_usb",
]
