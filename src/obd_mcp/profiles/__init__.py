"""Vehicle profile engine: Pydantic schemas, safe signal scaling, and YAML loader."""

from obd_mcp.profiles.loader import load_vehicle_profile
from obd_mcp.profiles.scaling import decode_signal
from obd_mcp.profiles.schema import (
    BusDefinition,
    DiagnosticActionDefinition,
    EcuDefinition,
    PreconditionSpec,
    ScalingSpec,
    SignalDefinition,
    VehicleProfile,
)

__all__ = [
    "BusDefinition",
    "DiagnosticActionDefinition",
    "EcuDefinition",
    "PreconditionSpec",
    "ScalingSpec",
    "SignalDefinition",
    "VehicleProfile",
    "decode_signal",
    "load_vehicle_profile",
]
