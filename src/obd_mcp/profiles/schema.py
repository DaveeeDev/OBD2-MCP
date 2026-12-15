"""Strict Pydantic v2 schemas for declarative vehicle, platform, and ECU profiles."""

from __future__ import annotations

from typing import Literal

from pydantic import BaseModel, ConfigDict, Field, model_validator

ScalingKind = Literal["linear", "signed_linear", "bitmask", "enum", "ascii", "raw_hex"]
SignalProtocol = Literal["obd2", "uds"]
Endianness = Literal["big", "little"]


class ScalingSpec(BaseModel):
    """Declarative, code-free signal decoding specification (no eval)."""

    model_config = ConfigDict(extra="forbid")

    kind: ScalingKind = "linear"
    byte_offset: int = Field(default=0, ge=0, le=64)
    byte_length: int = Field(default=1, ge=1, le=64)
    endian: Endianness = "big"
    scale: float = 1.0
    offset: float = 0.0
    bit_mask: int | None = Field(default=None, ge=0)
    bit_shift: int = Field(default=0, ge=0, le=63)
    enum_values: dict[int, str] | None = None
    decimals: int = Field(default=2, ge=0, le=6)

    @model_validator(mode="after")
    def _validate_kind_fields(self) -> ScalingSpec:
        if self.kind == "bitmask" and self.bit_mask is None:
            raise ValueError("bit_mask is required when scaling.kind == 'bitmask'")
        if self.kind == "enum" and not self.enum_values:
            raise ValueError("enum_values is required when scaling.kind == 'enum'")
        return self


class SignalDefinition(BaseModel):
    """A single readable OBD II PID or UDS DID signal."""

    model_config = ConfigDict(extra="forbid")

    id: str = Field(min_length=1, pattern=r"^[a-z0-9_]+$")
    name: str = Field(min_length=1)
    description: str = ""
    protocol: SignalProtocol
    pid: int | None = Field(default=None, ge=0x00, le=0xFF)
    did: int | None = Field(default=None, ge=0x0000, le=0xFFFF)
    unit: str = ""
    category: str = "general"
    scaling: ScalingSpec = Field(default_factory=ScalingSpec)
    verified: bool = False
    source: str = "unspecified"

    @model_validator(mode="after")
    def _validate_identifier(self) -> SignalDefinition:
        if self.protocol == "obd2":
            if self.pid is None:
                raise ValueError(f"Signal '{self.id}' (obd2) requires 'pid'")
            if self.did is not None:
                raise ValueError(f"Signal '{self.id}' (obd2) must not set 'did'")
        elif self.protocol == "uds":
            if self.did is None:
                raise ValueError(f"Signal '{self.id}' (uds) requires 'did'")
            if self.pid is not None:
                raise ValueError(f"Signal '{self.id}' (uds) must not set 'pid'")
        return self


class BusDefinition(BaseModel):
    """Physical CAN bus definition within a vehicle platform."""

    model_config = ConfigDict(extra="forbid")

    id: str = Field(min_length=1, pattern=r"^[a-z0-9_]+$")
    name: str = Field(min_length=1)
    baudrate: int = Field(ge=10_000, le=1_000_000)
    obd_pins: list[int] = Field(min_length=2, max_length=2)
    j2534_protocol: Literal["ISO15765", "ISO15765_PS"] = "ISO15765"
    max_requests_per_sec: float = Field(default=20.0, gt=0.0, le=50.0)
    notes: str = ""


class EcuDefinition(BaseModel):
    """Declarative ECU definition (addresses, capabilities, signals)."""

    model_config = ConfigDict(extra="forbid")

    id: str = Field(min_length=1, pattern=r"^[a-z0-9_]+$")
    name: str = Field(min_length=1)
    role: str = ""
    bus: str = Field(min_length=1)
    tx_id: int = Field(ge=0x000, le=0x1FFFFFFF)
    rx_id: int = Field(ge=0x000, le=0x1FFFFFFF)
    extended_addressing: bool = False
    supports_obd2: bool = False
    supports_uds: bool = True
    supports_multi_did: bool = False
    max_dids_per_request: int = Field(default=1, ge=1, le=12)
    inherit_obd2_base: bool = False
    identification_dids: list[int] = Field(
        default_factory=lambda: [0xF190, 0xF187, 0xF188, 0xF191]
    )
    verified: bool = False
    source: str = "unspecified"
    notes: str = ""
    signals: list[SignalDefinition] = Field(default_factory=list)

    @model_validator(mode="after")
    def _validate_multi_did(self) -> EcuDefinition:
        if not self.supports_multi_did and self.max_dids_per_request > 1:
            raise ValueError(
                f"ECU '{self.id}': max_dids_per_request > 1 requires supports_multi_did=true"
            )
        return self


class BaseSignalsFile(BaseModel):
    model_config = ConfigDict(extra="forbid")

    name: str
    description: str = ""
    signals: list[SignalDefinition]


class PlatformFile(BaseModel):
    model_config = ConfigDict(extra="forbid")

    id: str = Field(min_length=1)
    name: str = Field(min_length=1)
    description: str = ""
    gateway_ecu: str | None = None
    buses: list[BusDefinition] = Field(min_length=1)


class DtcOverridesFile(BaseModel):
    model_config = ConfigDict(extra="forbid")

    description: str = ""
    dtcs: dict[str, str] = Field(default_factory=dict)


class VehicleFile(BaseModel):
    model_config = ConfigDict(extra="forbid")

    id: str = Field(min_length=1)
    name: str = Field(min_length=1)
    make: str = Field(min_length=1)
    model: str = Field(min_length=1)
    year: int = Field(ge=1996, le=2040)
    engine_code: str = ""
    notes: str = ""
    base_obd2: str
    platform: str
    ecus: list[str] = Field(min_length=1)
    dtc_overrides: list[str] = Field(default_factory=list)


class VehicleProfile(BaseModel):
    """Fully resolved and validated in-memory vehicle profile."""

    model_config = ConfigDict(extra="forbid")

    id: str
    name: str
    make: str
    model: str
    year: int
    engine_code: str = ""
    notes: str = ""
    platform_id: str
    platform_name: str
    gateway_ecu: str | None = None
    buses: dict[str, BusDefinition]
    ecus: dict[str, EcuDefinition]
    dtc_descriptions: dict[str, str] = Field(default_factory=dict)
    source_path: str = ""

    def get_ecu(self, ecu_id: str) -> EcuDefinition:
        key = ecu_id.lower()
        if key not in self.ecus:
            available = ", ".join(sorted(self.ecus))
            raise KeyError(f"Unbekannte ECU '{ecu_id}'. Verfügbar im Profil: {available}")
        return self.ecus[key]

    def get_bus(self, bus_id: str) -> BusDefinition:
        if bus_id not in self.buses:
            raise KeyError(f"Unbekannter Bus '{bus_id}'.")
        return self.buses[bus_id]

    def get_signal(self, ecu_id: str, signal_id: str) -> SignalDefinition:
        ecu = self.get_ecu(ecu_id)
        for sig in ecu.signals:
            if sig.id == signal_id:
                return sig
        raise KeyError(f"Unbekanntes Signal '{signal_id}' für ECU '{ecu.id}'.")
