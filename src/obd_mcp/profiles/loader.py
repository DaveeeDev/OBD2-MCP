"""Loader and cross-validator for layered vehicle YAML profiles."""

from __future__ import annotations

from pathlib import Path
from typing import TypeVar

import yaml
from pydantic import BaseModel, ValidationError

from obd_mcp.errors import ProfileValidationError
from obd_mcp.profiles.schema import (
    BaseSignalsFile,
    DtcOverridesFile,
    EcuDefinition,
    PlatformFile,
    SignalDefinition,
    VehicleFile,
    VehicleProfile,
)

TModel = TypeVar("TModel", bound=BaseModel)


def _load_yaml_model(path: Path, model_cls: type[TModel]) -> TModel:
    if not path.is_file():
        raise ProfileValidationError(f"Profildatei nicht gefunden: {path}")
    try:
        raw = yaml.safe_load(path.read_text(encoding="utf-8"))
    except (OSError, yaml.YAMLError) as exc:
        raise ProfileValidationError(f"YAML-Fehler in {path}: {exc}") from exc
    if not isinstance(raw, dict):
        raise ProfileValidationError(f"Profildatei muss ein YAML-Mapping sein: {path}")
    try:
        return model_cls.model_validate(raw)
    except ValidationError as exc:
        raise ProfileValidationError(f"Schema-Fehler in {path}:\n{exc}") from exc


def _resolve_profile_ref(ref: str, *, profiles_root: Path, relative_to: Path) -> Path:
    ref_path = Path(ref)
    if ref_path.is_absolute():
        return ref_path
    candidate_profiles = (profiles_root / ref_path).resolve()
    if candidate_profiles.is_file():
        return candidate_profiles
    candidate_rel = (relative_to.parent / ref_path).resolve()
    if candidate_rel.is_file():
        return candidate_rel
    return candidate_profiles


def _find_profiles_root(vehicle_path: Path) -> Path:
    for parent in vehicle_path.parents:
        if parent.name == "profiles":
            return parent
    return vehicle_path.parent


def load_vehicle_profile(vehicle_profile_path: str | Path) -> VehicleProfile:
    """Load and cross-validate a vehicle profile including base, platform, ECUs, and DTC texts."""
    v_path = Path(vehicle_profile_path).resolve()
    profiles_root = _find_profiles_root(v_path)

    vehicle = _load_yaml_model(v_path, VehicleFile)
    base_path = _resolve_profile_ref(
        vehicle.base_obd2, profiles_root=profiles_root, relative_to=v_path
    )
    base_signals_file = _load_yaml_model(base_path, BaseSignalsFile)

    platform_path = _resolve_profile_ref(
        vehicle.platform, profiles_root=profiles_root, relative_to=v_path
    )
    platform = _load_yaml_model(platform_path, PlatformFile)

    buses_by_id = {}
    for bus in platform.buses:
        if bus.id in buses_by_id:
            raise ProfileValidationError(f"Doppelte Bus-ID '{bus.id}' in {platform_path}")
        buses_by_id[bus.id] = bus

    ecus_by_id: dict[str, EcuDefinition] = {}
    ecu_source_paths: dict[str, str] = {}
    for ecu_ref in vehicle.ecus:
        ecu_path = _resolve_profile_ref(
            ecu_ref, profiles_root=profiles_root, relative_to=v_path
        )
        ecu = _load_yaml_model(ecu_path, EcuDefinition)
        if ecu.id in ecus_by_id:
            raise ProfileValidationError(f"Doppelte ECU-ID '{ecu.id}' in {v_path}")
        if ecu.bus not in buses_by_id:
            raise ProfileValidationError(
                f"ECU '{ecu.id}' referenziert unbekannten Bus '{ecu.bus}' "
                f"(verfügbar: {', '.join(sorted(buses_by_id))})"
            )

        merged_signals: dict[str, SignalDefinition] = {}
        if ecu.inherit_obd2_base:
            for base_sig in base_signals_file.signals:
                merged_signals[base_sig.id] = base_sig
        for ecu_sig in ecu.signals:
            if ecu_sig.id in merged_signals and not ecu.inherit_obd2_base:
                raise ProfileValidationError(
                    f"Doppelte Signal-ID '{ecu_sig.id}' in ECU '{ecu.id}'"
                )
            merged_signals[ecu_sig.id] = ecu_sig

        ecus_by_id[ecu.id] = ecu.model_copy(update={"signals": list(merged_signals.values())})
        ecu_source_paths[ecu.id] = str(ecu_path)

    if platform.gateway_ecu is not None and platform.gateway_ecu not in ecus_by_id:
        raise ProfileValidationError(
            f"Platform '{platform.id}' definiert gateway_ecu='{platform.gateway_ecu}', "
            f"aber diese ECU ist nicht im Fahrzeugprofil geladen."
        )

    dtc_descriptions: dict[str, str] = {
        code.upper(): desc for code, desc in platform.dtcs.items()
    }
    for dtc_ref in vehicle.dtc_overrides:
        dtc_path = _resolve_profile_ref(
            dtc_ref, profiles_root=profiles_root, relative_to=v_path
        )
        dtc_file = _load_yaml_model(dtc_path, DtcOverridesFile)
        for code, desc in dtc_file.dtcs.items():
            dtc_descriptions[code.upper()] = desc

    return VehicleProfile(
        id=vehicle.id,
        name=vehicle.name,
        make=vehicle.make,
        model=vehicle.model,
        year=vehicle.year,
        engine_code=vehicle.engine_code,
        notes=vehicle.notes,
        platform_id=platform.id,
        platform_name=platform.name,
        gateway_ecu=platform.gateway_ecu,
        buses=buses_by_id,
        ecus=ecus_by_id,
        dtc_descriptions=dtc_descriptions,
        source_path=str(v_path),
        platform_source_path=str(platform_path),
        ecu_source_paths=ecu_source_paths,
    )
