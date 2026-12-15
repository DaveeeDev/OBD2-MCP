"""Persistent local vehicle context for the AI assistant (`config/vehicle_context.yaml`).

Kept intentionally lean: ECU definitions belong in `profiles/`. This file stores only
car-specific facts (make, model, model_year, platform, engine_code, transmission),
diagnostic notes, and optional signal-encoding notes (e.g. swapped byte order).
"""

from __future__ import annotations

from datetime import UTC, datetime
from pathlib import Path

import yaml
from pydantic import BaseModel, ConfigDict, Field, ValidationError


class SignalEncodingNote(BaseModel):
    """Optional encoding/word-order note for signals not yet captured in a profile."""

    model_config = ConfigDict(extra="forbid")

    ecu_id: str = ""
    identifier: str = ""
    represents: str = ""
    unit: str = ""
    encoding_notes: str = ""


class VehicleContext(BaseModel):
    """Lean vehicle context persisted locally in YAML."""

    model_config = ConfigDict(extra="forbid")

    make: str = ""
    model: str = ""
    model_year: int | None = Field(default=None, ge=1980, le=2040)
    platform: str = ""
    engine_code: str = ""
    transmission: str = ""
    fuel_type: str = ""
    notes: list[str] = Field(default_factory=list)
    signal_notes: dict[str, SignalEncodingNote] = Field(default_factory=dict)
    updated_at: str | None = None

    def missing_core_fields(self) -> list[str]:
        """Return core identification fields that are still unset."""
        missing: list[str] = []
        if not self.make:
            missing.append("make")
        if not self.model:
            missing.append("model")
        if self.model_year is None:
            missing.append("model_year")
        if not self.platform:
            missing.append("platform")
        if not self.engine_code:
            missing.append("engine_code")
        return missing


class VehicleContextStore:
    """Loads and saves VehicleContext to a local gitignored YAML file."""

    def __init__(self, path: Path) -> None:
        self._path = path

    @property
    def path(self) -> Path:
        return self._path

    def load(self) -> VehicleContext:
        if not self._path.is_file():
            return VehicleContext()
        try:
            raw = yaml.safe_load(self._path.read_text(encoding="utf-8"))
        except (OSError, yaml.YAMLError):
            return VehicleContext()
        if not isinstance(raw, dict):
            return VehicleContext()
        # Gracefully ignore legacy keys (e.g. confirmed_ecus, verified_facts) from earlier files
        allowed_keys = set(VehicleContext.model_fields.keys())
        filtered = {k: v for k, v in raw.items() if k in allowed_keys}
        try:
            return VehicleContext.model_validate(filtered)
        except ValidationError:
            return VehicleContext()

    def update(
        self,
        *,
        make: str | None = None,
        model: str | None = None,
        model_year: int | None = None,
        platform: str | None = None,
        engine_code: str | None = None,
        transmission: str | None = None,
        fuel_type: str | None = None,
        add_note: str | None = None,
        signal_notes: dict[str, dict[str, object]] | None = None,
    ) -> VehicleContext:
        """Merge non-None updates into the local vehicle context and write to disk."""
        current = self.load()
        notes = list(current.notes)
        if add_note:
            cleaned = add_note.strip()
            if cleaned and cleaned not in notes:
                notes.append(cleaned)

        signals = dict(current.signal_notes)
        if signal_notes:
            for sig_key, sig_data in signal_notes.items():
                existing_sig = signals.get(sig_key.lower())
                merged_sig = (
                    {**existing_sig.model_dump(), **sig_data}
                    if existing_sig is not None
                    else dict(sig_data)
                )
                signals[sig_key.lower()] = SignalEncodingNote.model_validate(merged_sig)

        updated = current.model_copy(
            update={
                "make": make.strip() if make is not None else current.make,
                "model": model.strip() if model is not None else current.model,
                "model_year": model_year if model_year is not None else current.model_year,
                "platform": platform.strip() if platform is not None else current.platform,
                "engine_code": engine_code.strip() if engine_code is not None else current.engine_code,
                "transmission": transmission.strip() if transmission is not None else current.transmission,
                "fuel_type": fuel_type.strip() if fuel_type is not None else current.fuel_type,
                "notes": notes,
                "signal_notes": signals,
                "updated_at": datetime.now(tz=UTC).isoformat(),
            }
        )
        self._path.parent.mkdir(parents=True, exist_ok=True)
        self._path.write_text(
            yaml.safe_dump(updated.model_dump(), sort_keys=False, allow_unicode=True),
            encoding="utf-8",
        )
        return updated
