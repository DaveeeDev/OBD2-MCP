"""FastMCP server exposing safe, typed OBD II / UDS diagnostic tools."""

from __future__ import annotations

import argparse
import atexit
import signal
import sys
from collections.abc import Callable
from pathlib import Path
from typing import Any

from fastmcp import FastMCP
from mcp.types import ToolAnnotations

from obd_mcp.config import load_server_config, resolve_project_path
from obd_mcp.core.diagnostics import DiagnosticService
from obd_mcp.errors import ObdError
from obd_mcp.profiles.loader import load_vehicle_profile
from obd_mcp.profiles.schema import ScalingKind
from obd_mcp.safety.envelope import read_only_envelope
from obd_mcp.transport.factory import create_transport

READ_ONLY_ANNOTATIONS = ToolAnnotations(
    read_only_hint=True,
    destructive_hint=False,
    idempotent_hint=True,
    open_world_hint=False,
)
PREPARE_WARNED_ANNOTATIONS = ToolAnnotations(
    read_only_hint=True,
    destructive_hint=False,
    idempotent_hint=False,
    open_world_hint=False,
)
CLEANUP_ANNOTATIONS = ToolAnnotations(
    read_only_hint=False,
    destructive_hint=False,
    idempotent_hint=True,
    open_world_hint=False,
)
DESTRUCTIVE_WARNED_ANNOTATIONS = ToolAnnotations(
    read_only_hint=False,
    destructive_hint=True,
    idempotent_hint=False,
    open_world_hint=False,
)


def _run_safe(fn: Callable[[], dict[str, object]]) -> dict[str, object]:
    """Execute a DiagnosticService method and translate domain errors into structured payloads."""
    try:
        return fn()
    except ObdError as exc:
        return {
            "status": "error",
            "error_type": type(exc).__name__,
            "message": exc.message,
            "details": exc.details,
            "safety": read_only_envelope().model_dump(),
        }
    except (KeyError, ValueError, FileNotFoundError) as exc:
        return {
            "status": "error",
            "error_type": type(exc).__name__,
            "message": str(exc),
            "safety": read_only_envelope().model_dump(),
        }


def create_mcp_server(service: DiagnosticService) -> FastMCP:
    """Create and configure the FastMCP server bound to a DiagnosticService instance."""
    mcp = FastMCP(
        name="obd-mcp-server",
        instructions=(
            "Safe OBD II / UDS automotive diagnostics MCP server. Read-only by default (Tier 0). "
            "Coding, writing, and flashing are permanently blocked at the protocol layer. "
            "Always use the `obd2` MCP tools for diagnostics and context management instead of "
            "manually editing `config/vehicle_context.yaml` or `profiles/` files on disk. "
            "At the start of a diagnostic session, call `get_vehicle_context`, `list_vehicle_profiles`, "
            "and `get_connection_status`. If `missing_fields` is non-empty, ask the user for the missing "
            "vehicle details (make, model, model year, engine, transmission), compare them semantically "
            "against `list_vehicle_profiles` (accounting for generation aliases and facelift/year "
            "differences), and save confirmed details via `update_vehicle_context`. If no profile matches "
            "or ECUs are missing, offer to run `discover_ecus` (read-only) and optionally save a local "
            "profile draft with `save_discovered_profile`. Always inspect the `safety` object in tool "
            "responses and relay `user_warning` clearly before executing any warned action."
        ),
    )

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Check adapter status (mock, native Linux J2534, Windows DLL bridge, or SocketCAN), "
            "USB detection (18e1:0104), driver/firmware version, battery voltage (VBatt), "
            "loaded vehicle profile, and whether a vehicle responds on the CAN bus."
        ),
    )
    def get_connection_status() -> dict[str, object]:
        return _run_safe(service.get_connection_status)

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "List all ECUs defined in the loaded vehicle profile (bus, baudrate, CAN IDs, "
            "verification status). Set `probe=True` to safely ping each ECU (read-only)."
        ),
    )
    def list_ecus(probe: bool = False) -> dict[str, object]:
        return _run_safe(lambda: service.list_ecus(probe=probe))

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Read ECU identification data (VIN, part number, HW/SW version) and, for OBD II "
            "capable ECUs (e.g. 'ecm'), discover live supported Mode 0x01 PIDs."
        ),
    )
    def read_ecu_info(ecu_id: str = "ecm") -> dict[str, object]:
        return _run_safe(lambda: service.read_ecu_info(ecu_id))

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Read stored, pending, and permanent OBD II DTCs as well as UDS 0x19 DTCs with "
            "status flags, ISO 14229-1 FTB descriptions, and freeze-frame availability. "
            "Omit `ecu_id` to scan all reachable ECUs. Set `deduplicate=True` to group identical "
            "`(ecu_id, code)` entries across OBD II and UDS; set `include_inactive=True` to "
            "include non-fault UDS 0x40/0x50 status entries."
        ),
    )
    def read_dtcs(
        ecu_id: str | None = None,
        include_inactive: bool = False,
        deduplicate: bool = False,
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.read_dtcs(
                ecu_id,
                include_inactive=include_inactive,
                deduplicate=deduplicate,
            )
        )

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Read OBD II Mode 0x02 freeze-frame environmental readings (RPM, vehicle speed, "
            "rail pressure, EGR, coolant temp, battery voltage, etc.) captured at fault time."
        ),
    )
    def read_freeze_frame(ecu_id: str = "ecm", frame_number: int = 0) -> dict[str, object]:
        return _run_safe(lambda: service.read_freeze_frame(ecu_id=ecu_id, frame_number=frame_number))

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Read UDS 0x19 0x04 (snapshot/freeze-frame records) and 0x19 0x06 (extended data "
            "records such as occurrence/aging counters) for a specific UDS DTC on any UDS ECU "
            "(e.g. `ecm` P0409 FTB 0x38 or `cem` U0252 FTB 0x00)."
        ),
    )
    def read_uds_dtc_details(
        ecu_id: str,
        dtc_code: str,
        failure_type_byte: int = 0,
        record_number: int = 0xFF,
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.read_uds_dtc_details(
                ecu_id=ecu_id,
                dtc_code=dtc_code,
                failure_type_byte=failure_type_byte,
                record_number=record_number,
            )
        )

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "List configured signals for one or all ECUs (defaults to `include_unverified=False` "
            "to keep output concise; pass `include_unverified=True` to include unverified DIDs). "
            "Set `probe_live_obd_pids=True` to check which PIDs the connected vehicle supports."
        ),
    )
    def list_available_signals(
        ecu_id: str | None = None,
        probe_live_obd_pids: bool = False,
        include_unverified: bool = False,
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.list_available_signals(
                ecu_id=ecu_id,
                probe_live_obd_pids=probe_live_obd_pids,
                include_unverified=include_unverified,
            )
        )

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Read a single-shot live snapshot for one or more signals "
            "(e.g. ['coolant_temp_c', 'engine_rpm', 'control_module_voltage_v']). Max 12 signals."
        ),
    )
    def read_snapshot(signal_ids: list[str], ecu_id: str = "ecm") -> dict[str, object]:
        return _run_safe(lambda: service.read_snapshot(ecu_id=ecu_id, signal_ids=signal_ids))

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Record multiple time-correlated signals over `duration_sec` (hard cap 120 s) and `hz` "
            "(hard cap 10 Hz HS-CAN / 5 Hz MS-CAN, automatic bus-budget clamping & ECU auto-backoff), "
            "save raw CSV data to `recordings/`, and return a compact statistical summary + `recording_id`."
        ),
    )
    def record_signals(
        signal_ids: list[str],
        duration_sec: float = 15.0,
        hz: float = 5.0,
        ecu_id: str = "ecm",
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.record_signals(
                ecu_id=ecu_id,
                signal_ids=signal_ids,
                duration_sec=duration_sec,
                hz=hz,
            )
        )

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Query a specific time window (`start_sec` to `end_sec`) from a saved `record_signals` "
            "recording at full resolution (up to 500 points) to inspect transient events such as "
            "RPM hunting or stalling in detail."
        ),
    )
    def query_recording(
        recording_id: str,
        start_sec: float = 0.0,
        end_sec: float | None = None,
        signal_ids: list[str] | None = None,
        max_points: int = 200,
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.query_recording(
                recording_id=recording_id,
                start_sec=start_sec,
                end_sec=end_sec,
                signal_ids=signal_ids,
                max_points=max_points,
            )
        )

    @mcp.prompt(
        name="start_diagnosis",
        description=(
            "Guided start for a new vehicle diagnostic session: checks adapter connection, "
            "loads or asks for vehicle details, checks matching profiles, offers ECU discovery, "
            "and then hands over to the user."
        ),
    )
    def start_diagnosis() -> str:
        return (
            "Start a safe, structured vehicle diagnostic session using ONLY the `obd2` MCP tools "
            "(do not edit config files directly on disk):\n"
            "1. Call `get_vehicle_context`, `list_vehicle_profiles`, and `get_connection_status`.\n"
            "2. Report adapter & vehicle connection status concisely (including VBatt and active buses; "
            "if disconnected, explain the exact `troubleshooting_hints`).\n"
            "3. If `vehicle_context` has `missing_fields`, ask the user briefly for make, model, "
            "model year, engine, and transmission, deduce exact platform/engine specifics, and "
            "save them with `update_vehicle_context`.\n"
            "4. Compare the vehicle semantically against `list_vehicle_profiles`. If no profile "
            "matches or the user wants to map all ECUs on the bus, offer to run `discover_ecus` "
            "(read-only) and save a local profile draft with `save_discovered_profile`.\n"
            "5. Once the vehicle and connection are clear, hand over to the user and ask what they "
            "want to diagnose today (fault codes, live snapshot, or live drive recording)."
        )

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Read OBD II MIL status, emissions readiness monitors (Mode 0x01 PID 0x01), "
            "distance with MIL on (0x21), warm-ups since clear (0x30), and distance since clear (0x31)."
        ),
    )
    def read_obd_readiness(ecu_id: str = "ecm") -> dict[str, object]:
        return _run_safe(lambda: service.read_obd_readiness(ecu_id=ecu_id))

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Read a single UDS 0x22 Data Identifier (read-only, e.g. did='0xF190' or '0x1234') "
            "and return raw hex, ASCII preview, and endianness/integer decoding hints."
        ),
    )
    def read_uds_did(ecu_id: str, did: str) -> dict[str, object]:
        return _run_safe(lambda: service.read_uds_did(ecu_id=ecu_id, did=did))

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Safely scan a bounded section of UDS 0x22 DIDs (at most 256 DIDs per call, e.g. "
            "did_start='0xF180', did_end='0xF1FF' or '0x1000'..'0x10FF') within the bus token "
            "bucket (20 req/s HS-CAN, 8 req/s MS-CAN). Returns responding DIDs with hex, ASCII, "
            "and integer decoding hints."
        ),
    )
    def discover_uds_dids(
        ecu_id: str,
        did_start: str,
        did_end: str,
        timeout_ms: int = 150,
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.discover_uds_dids(
                ecu_id=ecu_id,
                did_start=did_start,
                did_end=did_end,
                timeout_ms=timeout_ms,
            )
        )

    @mcp.tool(
        annotations=ToolAnnotations(
            read_only_hint=False,
            destructive_hint=False,
            idempotent_hint=True,
            open_world_hint=False,
        ),
        description=(
            "Add or update a read-only UDS 0x22 signal directly in the active ECU's platform YAML "
            "file (in compact format, omitting redundant defaults) and hot-reload the profile so "
            "`read_snapshot` and `record_signals` can use it immediately. Refuses edits to "
            "`profiles/base/`."
        ),
    )
    def add_ecu_signal(
        ecu_id: str,
        signal_id: str,
        name: str,
        did: str,
        scaling_kind: ScalingKind = "linear",
        byte_length: int = 1,
        byte_offset: int = 0,
        endian: str = "big",
        scale: float = 1.0,
        offset: float = 0.0,
        bit_mask: int | None = None,
        bit_shift: int = 0,
        enum_values: dict[int, str] | None = None,
        decimals: int = 2,
        unit: str = "",
        category: str = "general",
        description: str = "",
        verified: bool = False,
        source: str = "live_uds_discovery",
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.add_ecu_signal(
                ecu_id=ecu_id,
                signal_id=signal_id,
                name=name,
                did=did,
                scaling_kind=scaling_kind,
                byte_length=byte_length,
                byte_offset=byte_offset,
                endian=endian,
                scale=scale,
                offset=offset,
                bit_mask=bit_mask,
                bit_shift=bit_shift,
                enum_values=enum_values,
                decimals=decimals,
                unit=unit,
                category=category,
                description=description,
                verified=verified,
                source=source,
            )
        )

    @mcp.tool(
        annotations=ToolAnnotations(
            read_only_hint=False,
            destructive_hint=False,
            idempotent_hint=True,
            open_world_hint=False,
        ),
        description=(
            "Batch add/update up to 256 read-only UDS 0x22 signals in the active ECU's platform "
            "YAML with a single write and hot-reload. Each entry accepts the same keys as "
            "`add_ecu_signal` (`signal_id`, `name`, `did`, `scaling_kind`, `byte_length`, etc.). "
            "Refuses edits to `profiles/base/`."
        ),
    )
    def add_ecu_signals_batch(ecu_id: str, signals: list[dict[str, object]]) -> dict[str, object]:
        return _run_safe(lambda: service.add_ecu_signals_batch(ecu_id=ecu_id, signals=signals))

    @mcp.tool(
        annotations=ToolAnnotations(
            read_only_hint=False,
            destructive_hint=False,
            idempotent_hint=True,
            open_world_hint=False,
        ),
        description=(
            "Add manufacturer-specific DTC descriptions (e.g. {'P1234': '...'}) directly to "
            "the active platform's `platform.yaml` (`dtcs:`) and hot-reload. Refuses edits to "
            "`profiles/base/`."
        ),
    )
    def add_platform_dtcs(dtcs: dict[str, str]) -> dict[str, object]:
        return _run_safe(lambda: service.add_platform_dtcs(dtcs=dtcs))

    @mcp.tool(
        annotations=ToolAnnotations(
            read_only_hint=False,
            destructive_hint=False,
            idempotent_hint=True,
            open_world_hint=False,
        ),
        description=(
            "Add a UDS 0x22 identification DID (e.g. '0xF180', '0xF18C') to the active ECU's "
            "platform YAML (`identification_dids:`) and hot-reload so `read_ecu_info` includes it. "
            "Refuses edits to `profiles/base/`."
        ),
    )
    def add_ecu_identification_did(ecu_id: str, did: str) -> dict[str, object]:
        return _run_safe(lambda: service.add_ecu_identification_did(ecu_id=ecu_id, did=did))

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Safely scan diagnostic CAN IDs (default 11-bit 0x700..0x7F7, rx = tx + 8) using "
            "read-only UDS 0x3E TesterPresent (plus OBD II 0x01 0x00 on 0x7E0..0x7E7), then "
            "read standard identification DIDs on every responding module. Supports multiple "
            "`rx_offsets` and optional 29-bit `extended_addressing=True`."
        ),
    )
    def discover_ecus(
        bus: str = "hs_can",
        tx_start: int = 0x700,
        tx_end: int = 0x7F7,
        rx_offset: int = 8,
        rx_offsets: list[int] | None = None,
        extended_addressing: bool = False,
        timeout_ms: int = 60,
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.discover_ecus(
                bus=bus,
                tx_start=tx_start,
                tx_end=tx_end,
                rx_offset=rx_offset,
                rx_offsets=rx_offsets,
                extended_addressing=extended_addressing,
                timeout_ms=timeout_ms,
            )
        )

    @mcp.tool(
        annotations=ToolAnnotations(
            read_only_hint=False,
            destructive_hint=False,
            idempotent_hint=True,
            open_world_hint=False,
        ),
        description=(
            "Save a schema-validated vehicle profile from `discover_ecus` results into the "
            "standard `profiles/` layout: platform and ECUs under `profiles/platforms/<make_platform>/` "
            "(reusing existing platform/ECU files when present) and the vehicle entry under "
            "`profiles/vehicles/<profile_id>.yaml`. Pass `platform` (e.g. 'P3') or `base_platform`. "
            "When `activate=True` (default), immediately hot-reloads the saved profile in this session."
        ),
    )
    def save_discovered_profile(
        profile_id: str,
        name: str,
        make: str,
        model: str,
        year: int,
        engine_code: str,
        ecus: list[dict[str, object]],
        platform: str = "",
        base_platform: str | None = None,
        notes: str = "",
        activate: bool = True,
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.save_discovered_profile(
                profile_id=profile_id,
                name=name,
                make=make,
                model=model,
                year=year,
                engine_code=engine_code,
                ecus=ecus,
                platform=platform,
                base_platform=base_platform,
                notes=notes,
                activate=activate,
            )
        )

    @mcp.tool(
        annotations=ToolAnnotations(
            read_only_hint=False,
            destructive_hint=False,
            idempotent_hint=True,
            open_world_hint=False,
        ),
        description=(
            "Hot-reload another validated vehicle profile from `profiles/vehicles/` without "
            "restarting the MCP server (e.g. 'profiles/vehicles/2007_volvo_v70_p3_d5244t4.yaml')."
        ),
    )
    def switch_vehicle_profile(profile_path: str) -> dict[str, object]:
        return _run_safe(lambda: service.switch_vehicle_profile(profile_path))

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "List all available vehicle profiles in `profiles/vehicles/` with full metadata "
            "(make, model, year, engine_code, platform, ECUs, notes) alongside the current "
            "`vehicle_context` so the assistant can semantically evaluate whether a profile matches "
            "the user's car (including generation aliases and facelift/year differences)."
        ),
    )
    def list_vehicle_profiles() -> dict[str, object]:
        return _run_safe(service.list_vehicle_profiles)

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "Read the persistent local vehicle context (`config/vehicle_context.yaml`) containing "
            "confirmed make, model, model year, platform, engine code, transmission, confirmed ECUs, "
            "signal encoding notes, and general notes."
        ),
    )
    def get_vehicle_context() -> dict[str, object]:
        return _run_safe(service.get_vehicle_context)

    @mcp.tool(
        annotations=ToolAnnotations(
            read_only_hint=False,
            destructive_hint=False,
            idempotent_hint=True,
            open_world_hint=False,
        ),
        description=(
            "Save or update lean car-specific context locally in `config/vehicle_context.yaml` "
            "(make, model, model_year, platform, engine_code, transmission, fuel_type, `add_note`, "
            "and optional `signal_notes` for unprofiled encoding/word-order quirks). ECU definitions "
            "belong in `profiles/`, not here."
        ),
    )
    def update_vehicle_context(
        make: str | None = None,
        model: str | None = None,
        model_year: int | None = None,
        platform: str | None = None,
        engine_code: str | None = None,
        transmission: str | None = None,
        fuel_type: str | None = None,
        add_note: str | None = None,
        signal_notes: dict[str, dict[str, object]] | None = None,
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.update_vehicle_context(
                make=make,
                model=model,
                model_year=model_year,
                platform=platform,
                engine_code=engine_code,
                transmission=transmission,
                fuel_type=fuel_type,
                add_note=add_note,
                signal_notes=signal_notes,
            )
        )

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "List currently active Tier-1 two-phase diagnostic sessions, remaining watchdog "
            "auto-stop countdown, and any recent watchdog auto-stop events."
        ),
    )
    def get_active_diagnostic_sessions() -> dict[str, object]:
        return _run_safe(service.get_active_diagnostic_sessions)

    # --- Tier-1 Controlled Diagnostic / Actuator Functions (0x2F / 0x31) ---

    @mcp.tool(
        annotations=READ_ONLY_ANNOTATIONS,
        description=(
            "List all profile-whitelisted Tier-1 diagnostic/actuator actions (0x2F / 0x31) "
            "including risk level, physical preconditions, `verified` status, and user warnings."
        ),
    )
    def list_diagnostic_actions(ecu_id: str | None = None) -> dict[str, object]:
        return _run_safe(lambda: service.list_diagnostic_actions(ecu_id=ecu_id))

    @mcp.tool(
        annotations=PREPARE_WARNED_ANNOTATIONS,
        description=(
            "Step 1 for Tier-1 diagnostic/actuator tests (read-only): checks `verified: true` "
            "whitelist, live physical preconditions (VBatt, RPM=0, speed=0), returns mandatory "
            "`user_warning`, and issues a short-lived single-use `confirmation_token`. "
            "Executes NOTHING on the vehicle."
        ),
    )
    def prepare_diagnostic_action(
        ecu_id: str,
        action_id: str,
        param_value: int | None = None,
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.prepare_diagnostic_action(
                ecu_id=ecu_id,
                action_id=action_id,
                param_value=param_value,
            )
        )

    @mcp.tool(
        annotations=DESTRUCTIVE_WARNED_ANNOTATIONS,
        description=(
            "WARNING (Tier-1 active test): Executes a prepared actuator/routine test (0x2F / 0x31) "
            "ONLY with a valid `confirmation_token` after explicit user confirmation. Arms a "
            "server-side watchdog auto-stop and returns `session_id` — you MUST call "
            "`stop_diagnostic_action(session_id)` once finished."
        ),
    )
    def execute_diagnostic_action(
        ecu_id: str,
        action_id: str,
        confirmation_token: str,
    ) -> dict[str, object]:
        return _run_safe(
            lambda: service.execute_diagnostic_action(
                ecu_id=ecu_id,
                action_id=action_id,
                confirmation_token=confirmation_token,
            )
        )

    @mcp.tool(
        annotations=CLEANUP_ANNOTATIONS,
        description=(
            "Cleanly stop a running Tier-1 diagnostic session (`ReturnControlToECU` / `StopRoutine` "
            "+ return to Default Session 0x10 0x01)."
        ),
    )
    def stop_diagnostic_action(session_id: str) -> dict[str, object]:
        return _run_safe(lambda: service.stop_diagnostic_action(session_id=session_id))

    @mcp.tool(
        annotations=CLEANUP_ANNOTATIONS,
        description=(
            "Emergency stop (no confirmation needed): immediately stops ALL active Tier-1 "
            "diagnostic/actuator sessions across every ECU and returns all ECUs to Default Session."
        ),
    )
    def emergency_stop_all() -> dict[str, object]:
        return _run_safe(service.emergency_stop_all)

    # --- Opt-in DTC Clearing (only registered if enabled by human in config/server.yaml) ---
    if service.allow_clear_dtcs:

        @mcp.tool(
            annotations=PREPARE_WARNED_ANNOTATIONS,
            description=(
                "Step 1 for clearing DTCs (read-only): previews all currently stored DTCs, "
                "returns a mandatory user warning, and issues a short-lived single-use "
                "`confirmation_token` for `clear_dtcs`."
            ),
        )
        def prepare_clear_dtcs(ecu_id: str = "ecm") -> dict[str, object]:
            return _run_safe(lambda: service.prepare_clear_dtcs(ecu_id=ecu_id))

        @mcp.tool(
            annotations=DESTRUCTIVE_WARNED_ANNOTATIONS,
            description=(
                "WARNING (Tier 1 opt-in): Clears DTCs (OBD Mode 0x04 / UDS 0x14) ONLY after "
                "`prepare_clear_dtcs`, explicit user confirmation, and automatic DTC + freeze-frame "
                "backup. Resets emissions readiness monitors."
            ),
        )
        def clear_dtcs(confirmation_token: str, ecu_id: str = "ecm") -> dict[str, object]:
            return _run_safe(
                lambda: service.clear_dtcs(
                    ecu_id=ecu_id,
                    confirmation_token=confirmation_token,
                )
            )

    return mcp


def build_runtime(
    config_path: str | Path | None = None,
) -> tuple[FastMCP, DiagnosticService]:
    """Load config, vehicle profile, transport adapter, and construct the FastMCP server."""
    config, project_root = load_server_config(config_path)
    profile_path = resolve_project_path(config.vehicle.profile, project_root)
    profile = load_vehicle_profile(profile_path)
    transport = create_transport(config.transport, project_root=project_root)
    service = DiagnosticService(
        config=config,
        profile=profile,
        transport=transport,
        project_root=project_root,
    )
    mcp = create_mcp_server(service)
    return mcp, service


def main(argv: list[str] | None = None) -> None:
    """CLI entrypoint for `obd-mcp-server`."""
    parser = argparse.ArgumentParser(description="OBD II / UDS MCP Server")
    parser.add_argument(
        "--config",
        default=None,
        help="Path to server.yaml (default: OBD_CONFIG_PATH or config/server.yaml)",
    )
    parser.add_argument(
        "--transport",
        choices=["stdio", "http"],
        default="stdio",
        help="MCP transport (default: stdio)",
    )
    parser.add_argument("--host", default="127.0.0.1", help="HTTP host (only for --transport http)")
    parser.add_argument("--port", type=int, default=8765, help="HTTP port (only for --transport http)")
    args = parser.parse_args(argv)

    mcp, service = build_runtime(args.config)

    def _cleanup() -> None:
        service.close()

    def _on_signal(_signum: int, _frame: Any) -> None:
        service.close()
        sys.exit(0)

    atexit.register(_cleanup)
    signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGTERM, _on_signal)

    if args.transport == "http":
        mcp.run(transport="streamable-http", host=args.host, port=args.port)
    else:
        mcp.run(transport="stdio")


if __name__ == "__main__":
    main()
