"""Abstract TransportAdapter interface and transport status models.

Strictly independent of MCP and VehicleProfile layers (per DESIGN_RULES.md §6.1).
"""

from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from enum import StrEnum
from types import TracebackType


class ConnectionState(StrEnum):
    """Explicit adapter/vehicle lifecycle states."""

    ADAPTER_DISCONNECTED = "ADAPTER_DISCONNECTED"
    ADAPTER_READY_NO_VEHICLE = "ADAPTER_READY_NO_VEHICLE"
    VEHICLE_CONNECTED = "VEHICLE_CONNECTED"


@dataclass(slots=True)
class AdapterCapabilities:
    """Hardware channel capabilities discovered at connect time."""

    supports_hs_can: bool = True
    supports_ms_can: bool = False
    supports_vbatt: bool = False
    active_buses: list[str] = field(default_factory=list)
    degraded_reason: str | None = None


@dataclass(slots=True)
class AdapterStatus:
    """Snapshot of the transport adapter and vehicle bus state."""

    backend: str
    state: ConnectionState
    connected: bool
    adapter_name: str
    driver_version: str | None = None
    firmware_version: str | None = None
    api_version: str | None = None
    vbatt_v: float | None = None
    usb_device_detected: bool = False
    usb_description: str | None = None
    serial_device: str | None = None
    capabilities: AdapterCapabilities = field(default_factory=AdapterCapabilities)
    notes: list[str] = field(default_factory=list)


@dataclass(frozen=True, slots=True)
class IsoTpRequest:
    """Single ISO-TP (ISO 15765-2) request transaction."""

    bus: str
    tx_id: int
    rx_id: int
    payload: bytes
    timeout_ms: int = 1000
    extended_addressing: bool = False


@dataclass(frozen=True, slots=True)
class IsoTpResponse:
    """Single ISO-TP response payload with measured round-trip latency."""

    rx_id: int
    payload: bytes
    latency_ms: float


class TransportAdapter(ABC):
    """Uniform hardware transport abstraction (Mock, Native J2534, Wine/Win32 DLL Bridge, SocketCAN)."""

    @property
    @abstractmethod
    def backend_name(self) -> str:
        """Short identifier of the active transport backend."""

    @abstractmethod
    def open(self) -> None:
        """Open the underlying adapter/channels if not already open."""

    @abstractmethod
    def close(self) -> None:
        """Deterministically release all hardware handles and channels."""

    @abstractmethod
    def get_status(self) -> AdapterStatus:
        """Inspect current adapter state, USB/driver status, VBatt, and capabilities."""

    @abstractmethod
    def read_vbatt(self) -> float | None:
        """Read OBD pin 16 battery voltage if supported by the adapter."""

    @abstractmethod
    def is_bus_available(self, bus: str) -> bool:
        """Return True if the requested logical CAN bus (e.g. hs_can, ms_can) is open."""

    @abstractmethod
    def transact(self, request: IsoTpRequest) -> IsoTpResponse:
        """Send an ISO-TP payload and wait for the matching response frame(s)."""

    def __enter__(self) -> TransportAdapter:
        self.open()
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_val: BaseException | None,
        exc_tb: TracebackType | None,
    ) -> None:
        self.close()
