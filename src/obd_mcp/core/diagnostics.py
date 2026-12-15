"""High-level diagnostic orchestrator implementing all Milestone 1 workflows."""

from __future__ import annotations

import json
import re
from dataclasses import asdict
from datetime import UTC, datetime
from pathlib import Path

import yaml

from obd_mcp.config import ServerConfig, resolve_project_path
from obd_mcp.core.active_tests import ActiveTestRegistry
from obd_mcp.core.audit import AuditLogger
from obd_mcp.core.recorder import (
    HARD_MAX_REQ_PER_SEC_HS_CAN,
    HARD_MAX_REQ_PER_SEC_MS_CAN,
    HARD_MAX_SIGNALS,
    SignalRecorder,
    TokenBucket,
)
from obd_mcp.core.vehicle_context import VehicleContextStore
from obd_mcp.errors import (
    AdapterDisconnectedError,
    NoVehicleResponseError,
    ObdError,
    PreconditionFailedError,
    ProfileValidationError,
    SafetyBlockedError,
    UdsNegativeResponseError,
)
from obd_mcp.profiles.loader import load_vehicle_profile
from obd_mcp.profiles.scaling import decode_signal
from obd_mcp.profiles.schema import (
    DiagnosticActionDefinition,
    EcuDefinition,
    ScalingKind,
    ScalingSpec,
    SignalDefinition,
    VehicleProfile,
)
from obd_mcp.protocol.dtc import (
    decode_dtc_2bytes,
    decode_ftb,
    encode_dtc_3bytes,
    lookup_dtc_description,
)
from obd_mcp.protocol.obd2 import Obd2Client
from obd_mcp.protocol.uds import (
    UdsClient,
    parse_dtc_extended_data_record,
    parse_dtc_snapshot_record,
)
from obd_mcp.safety.confirmation import ConfirmationGate
from obd_mcp.safety.envelope import (
    active_test_envelope,
    clear_dtcs_warning_envelope,
    read_only_envelope,
)
from obd_mcp.safety.firewall import FirewallDecision, SafetyFirewall
from obd_mcp.transport.base import ConnectionState, TransportAdapter
from obd_mcp.transport.usb_probe import probe_mongoose_usb

STANDARD_ID_DID_NAMES: dict[int, str] = {
    0xF190: "vin",
    0xF180: "boot_software_id",
    0xF187: "spare_part_number",
    0xF188: "software_number",
    0xF189: "ecu_software_version",
    0xF18C: "ecu_serial_number",
    0xF191: "hardware_number",
}

FREEZE_FRAME_DEFAULT_SIGNALS: tuple[str, ...] = (
    "engine_rpm",
    "vehicle_speed_kmh",
    "coolant_temp_c",
    "engine_load_pct",
    "fuel_rail_gauge_pressure_kpa",
    "maf_g_s",
    "intake_manifold_pressure_kpa",
    "commanded_egr_pct",
    "egr_error_pct",
    "control_module_voltage_v",
)


class DiagnosticService:
    """Orchestrates VehicleProfile, SafetyFirewall, Protocol Clients, Recorder, and Audit."""

    def __init__(
        self,
        *,
        config: ServerConfig,
        profile: VehicleProfile,
        transport: TransportAdapter,
        project_root: Path,
    ) -> None:
        self._config = config
        self._profile = profile
        self._transport = transport
        self._project_root = project_root

        logs_dir = resolve_project_path(config.storage.logs_dir, project_root)
        recordings_dir = resolve_project_path(config.storage.recordings_dir, project_root)
        self._backups_dir = resolve_project_path(config.storage.backups_dir, project_root)
        self._backups_dir.mkdir(parents=True, exist_ok=True)
        context_path = resolve_project_path(config.vehicle.context_file, project_root)
        self._vehicle_context = VehicleContextStore(context_path)

        self._audit = AuditLogger(logs_dir)
        self._firewall = SafetyFirewall(
            allow_clear_dtcs=config.safety.allow_clear_dtcs,
            audit_hook=self._on_firewall_decision,
        )
        self._confirmation = ConfirmationGate(ttl_sec=config.safety.confirmation_token_ttl_sec)
        self._active_tests = ActiveTestRegistry(self._audit)
        self._obd = Obd2Client(transport, self._firewall)
        self._uds = UdsClient(transport, self._firewall)
        self._recorder = SignalRecorder(
            obd_client=self._obd,
            uds_client=self._uds,
            recordings_dir=recordings_dir,
            audit=self._audit,
        )

    @property
    def profile(self) -> VehicleProfile:
        return self._profile

    @property
    def firewall(self) -> SafetyFirewall:
        return self._firewall

    @property
    def allow_clear_dtcs(self) -> bool:
        return self._firewall.allow_clear_dtcs

    @property
    def audit(self) -> AuditLogger:
        return self._audit

    def close(self) -> None:
        """Stop all active Tier-1 diagnostic sessions and deterministically close transport."""
        try:
            self._active_tests.emergency_stop_all()
        finally:
            self._transport.close()

    def _on_firewall_decision(self, decision: FirewallDecision, target: str) -> None:
        if not decision.allowed or decision.tier != "tier0_read":
            self._audit.log(
                "firewall_decision",
                allowed=decision.allowed,
                protocol=decision.protocol,
                service_id=f"0x{decision.service_id:02X}",
                tier=decision.tier,
                reason=decision.reason,
                target=target,
            )

    def _probe_ecu_responsive(self, ecu: EcuDefinition) -> tuple[bool, float | None, str | None]:
        """Safely probe whether an ECU responds (Tier 0 read-only)."""
        if not self._transport.is_bus_available(ecu.bus):
            return False, None, f"Bus '{ecu.bus}' is not active."
        if ecu.supports_uds:
            try:
                lat = self._uds.tester_present(
                    ecu_id=ecu.id,
                    bus=ecu.bus,
                    tx_id=ecu.tx_id,
                    rx_id=ecu.rx_id,
                    timeout_ms=400,
                    extended_addressing=ecu.extended_addressing,
                )
                return True, lat, None
            except ObdError as exc:
                if not ecu.supports_obd2:
                    return False, None, exc.message
        if ecu.supports_obd2:
            try:
                resp = self._obd.read_pid(
                    ecu_id=ecu.id,
                    bus=ecu.bus,
                    tx_id=ecu.tx_id,
                    rx_id=ecu.rx_id,
                    pid=0x00,
                    timeout_ms=400,
                    extended_addressing=ecu.extended_addressing,
                )
                return True, resp.latency_ms, None
            except ObdError as exc:
                return False, None, exc.message
        return False, None, "No supported diagnostic protocol configured."

    def get_connection_status(self) -> dict[str, object]:
        """Check adapter connection, USB detection, VBatt, vehicle response, and active profile."""
        status = self._transport.get_status()
        usb = probe_mongoose_usb()
        vehicle_responding = False
        probe_latency_ms: float | None = None

        troubleshooting_hints: list[str] = []
        if not status.connected:
            if not usb.detected:
                troubleshooting_hints.append(
                    "No Drew Technologies USB adapter (18e1:*) detected in /sys/bus/usb/devices. "
                    "Check USB cable/port (`lsusb | grep 18e1`) and `dmesg | tail -n 20`."
                )
            elif usb.permission_hint:
                troubleshooting_hints.append(usb.permission_hint)
            elif not usb.serial_device:
                troubleshooting_hints.append(
                    "USB adapter detected, but no /dev/ttyACM* serial node is bound. "
                    "Check `lsmod | grep cdc_acm` and `dmesg | tail -n 20`."
                )

        if status.connected and status.capabilities.active_buses:
            # Safely ping the first OBD/HS-CAN ECU to verify actual CAN communication
            primary = next(
                (e for e in self._profile.ecus.values() if e.supports_obd2),
                next(iter(self._profile.ecus.values())),
            )
            vehicle_responding, probe_latency_ms, _ = self._probe_ecu_responsive(primary)
            if vehicle_responding:
                status.state = ConnectionState.VEHICLE_CONNECTED
            elif status.state == ConnectionState.VEHICLE_CONNECTED:
                status.state = ConnectionState.ADAPTER_READY_NO_VEHICLE
                status.notes.append(
                    "Battery voltage detected, but no ECU responded (check that ignition is ON)."
                )

        self._audit.log(
            "get_connection_status",
            backend=status.backend,
            state=status.state.value,
            vbatt_v=status.vbatt_v,
            vehicle_responding=vehicle_responding,
        )
        return {
            "state": status.state.value,
            "connected": status.connected,
            "vehicle_responding": vehicle_responding,
            "probe_latency_ms": probe_latency_ms,
            "backend": status.backend,
            "adapter": {
                "name": status.adapter_name,
                "driver_version": status.driver_version,
                "firmware_version": status.firmware_version,
                "api_version": status.api_version,
                "vbatt_v": status.vbatt_v,
                "usb_device_detected": status.usb_device_detected,
                "usb_description": status.usb_description,
                "serial_device": status.serial_device,
                "serial_readable": usb.serial_readable,
                "available_tty_acm": usb.available_tty_acm or [],
                "capabilities": asdict(status.capabilities),
            },
            "troubleshooting_hints": troubleshooting_hints,
            "vehicle_profile": {
                "id": self._profile.id,
                "name": self._profile.name,
                "platform": self._profile.platform_name,
                "ecu_count": len(self._profile.ecus),
            },
            "safety_policy": {
                "read_only_default": True,
                "coding_and_flashing": "PERMANENTLY_BLOCKED",
                "allow_clear_dtcs": self._firewall.allow_clear_dtcs,
            },
            "notes": status.notes,
            "safety": read_only_envelope().model_dump(),
        }

    def list_ecus(self, *, probe: bool = False) -> dict[str, object]:
        """List all ECUs defined in the loaded vehicle profile, optionally probing reachability."""
        items: list[dict[str, object]] = []
        for ecu in self._profile.ecus.values():
            bus = self._profile.get_bus(ecu.bus)
            entry: dict[str, object] = {
                "id": ecu.id,
                "name": ecu.name,
                "role": ecu.role,
                "bus": ecu.bus,
                "bus_baudrate": bus.baudrate,
                "tx_id": f"0x{ecu.tx_id:03X}",
                "rx_id": f"0x{ecu.rx_id:03X}",
                "supports_obd2": ecu.supports_obd2,
                "supports_uds": ecu.supports_uds,
                "supports_multi_did": ecu.supports_multi_did,
                "signal_count": len(ecu.signals),
                "verified": ecu.verified,
                "source": ecu.source,
            }
            if probe:
                ok, lat, err = self._probe_ecu_responsive(ecu)
                entry["reachable"] = ok
                entry["latency_ms"] = lat
                if err:
                    entry["probe_note"] = err
            items.append(entry)

        self._audit.log("list_ecus", probe=probe, count=len(items))
        return {
            "vehicle": self._profile.name,
            "ecus": items,
            "safety": read_only_envelope().model_dump(),
        }

    def discover_ecus(
        self,
        *,
        bus: str = "hs_can",
        tx_start: int = 0x700,
        tx_end: int = 0x7F7,
        rx_offset: int = 8,
        rx_offsets: list[int] | None = None,
        extended_addressing: bool = False,
        timeout_ms: int = 60,
    ) -> dict[str, object]:
        """Safely scan diagnostic CAN IDs (Tier-0 read-only).

        Supports standard 11-bit IDs (0x700..0x7F7), multiple `rx_offsets` (e.g. [8, 0x6A]),
        and optional 29-bit extended addressing (`extended_addressing=True`, e.g. 0x18DA00F1).
        """
        known_buses = set(self._profile.buses.keys()) | {"hs_can", "ms_can"}
        if bus not in known_buses:
            available = ", ".join(sorted(known_buses))
            raise ValueError(f"Unknown bus '{bus}'. Supported buses: {available}")
        if extended_addressing:
            if tx_start < 0x00000000 or tx_end > 0x1FFFFFFF or tx_start > tx_end:
                raise ValueError("Invalid 29-bit CAN ID range (must be 0x0..0x1FFFFFFF).")
            if (tx_end - tx_start) > 256:
                raise ValueError("29-bit scan range is capped at 256 IDs per call for bus safety.")
        elif tx_start < 0x700 or tx_end > 0x7F7 or tx_start > tx_end:
            raise ValueError(
                "11-bit scan range must stay within standard diagnostic IDs 0x700..0x7F7 "
                "(with tx_start <= tx_end)."
            )

        offsets = rx_offsets if rx_offsets else [rx_offset]
        if len(offsets) > 4:
            raise ValueError("At most 4 rx_offsets may be scanned per call.")
        for off in offsets:
            if off < 1 or off > 0x10000:
                raise ValueError(f"Invalid rx_offset {off} (must be 1..0x10000).")
        clamped_timeout = max(30, min(timeout_ms, 250))

        if not self._transport.is_bus_available(bus):
            raise AdapterDisconnectedError(
                f"Bus '{bus}' is not active on the connected adapter. "
                "Check `get_connection_status` first."
            )

        existing_by_addr = {
            (e.bus, e.tx_id, e.rx_id): e.id for e in self._profile.ecus.values()
        }
        discovered: list[dict[str, object]] = []
        scanned_count = 0

        if extended_addressing:
            scan_order = list(range(tx_start, tx_end + 1))
        else:
            # Prioritize standard OBD II powertrain IDs (0x7E0..0x7E7) first
            priority_ids = [
                tid for tid in range(max(tx_start, 0x7E0), min(tx_end, 0x7E7) + 1)
            ]
            other_ids = [
                tid
                for tid in range(tx_start, tx_end + 1)
                if tid != 0x7DF and not (0x7E0 <= tid <= 0x7EF)
            ]
            scan_order = priority_ids + other_ids

        max_can_id = 0x1FFFFFFF if extended_addressing else 0x7FF
        for tx_id in scan_order:
            for cur_offset in offsets:
                rx_id = tx_id + cur_offset
                if rx_id > max_can_id:
                    continue
                scanned_count += 1
                probe_label = f"scan_0x{tx_id:X}"
                is_std_obd = (not extended_addressing) and (0x7E0 <= tx_id <= 0x7E7)
                probe_timeout = max(clamped_timeout, 120) if is_std_obd else clamped_timeout

                latency_ms: float | None = None
                responded_via: str | None = None
                try:
                    latency_ms = self._uds.tester_present(
                        ecu_id=probe_label,
                        bus=bus,
                        tx_id=tx_id,
                        rx_id=rx_id,
                        timeout_ms=probe_timeout,
                        extended_addressing=extended_addressing,
                    )
                    responded_via = "uds_0x3E"
                except UdsNegativeResponseError:
                    latency_ms = 0.0
                    responded_via = "uds_nrc"
                except ObdError:
                    if is_std_obd:
                        try:
                            obd_resp = self._obd.read_pid(
                                ecu_id=probe_label,
                                bus=bus,
                                tx_id=tx_id,
                                rx_id=rx_id,
                                pid=0x00,
                                timeout_ms=probe_timeout,
                                extended_addressing=extended_addressing,
                            )
                            latency_ms = obd_resp.latency_ms
                            responded_via = "obd2_0x01"
                        except ObdError:
                            continue
                    else:
                        continue

                ident: dict[str, str] = {}
                supported_id_dids: list[str] = []
                for did, field_name in STANDARD_ID_DID_NAMES.items():
                    try:
                        did_resp = self._uds.read_did(
                            ecu_id=probe_label,
                            bus=bus,
                            tx_id=tx_id,
                            rx_id=rx_id,
                            did=did,
                            timeout_ms=500,
                            extended_addressing=extended_addressing,
                        )
                        text = (
                            bytes(b for b in did_resp.data if 32 <= b <= 126)
                            .decode("ascii")
                            .strip()
                        )
                        if did == 0xF190:
                            text = re.sub(r"[^A-HJ-NPR-Z0-9]", "", text.upper())[:17]
                        if text:
                            ident[field_name] = text
                            supported_id_dids.append(f"0x{did:04X}")
                    except (ObdError, ValueError):
                        continue

                supports_obd2 = False
                supported_obd_pids: list[str] = []
                if is_std_obd:
                    pids = self._obd.read_supported_pids(
                        ecu_id=probe_label,
                        bus=bus,
                        tx_id=tx_id,
                        rx_id=rx_id,
                        extended_addressing=extended_addressing,
                    )
                    if pids:
                        supports_obd2 = True
                        supported_obd_pids = [f"0x{p:02X}" for p in pids]

                discovered.append(
                    {
                        "bus": bus,
                        "tx_id": f"0x{tx_id:03X}",
                        "rx_id": f"0x{rx_id:03X}",
                        "rx_offset": cur_offset,
                        "extended_addressing": extended_addressing,
                        "latency_ms": latency_ms,
                        "responded_via": responded_via,
                        "supports_obd2": supports_obd2,
                        "supported_obd2_pid_count": len(supported_obd_pids),
                        "identification": ident,
                        "supported_id_dids": supported_id_dids,
                        "already_in_profile_as": existing_by_addr.get((bus, tx_id, rx_id)),
                    }
                )
                break  # Found a valid rx_offset for this tx_id; move to next tx_id

        self._audit.log(
            "discover_ecus",
            bus=bus,
            tx_range=f"0x{tx_start:03X}-0x{tx_end:03X}",
            scanned_count=scanned_count,
            discovered_count=len(discovered),
        )
        return {
            "bus": bus,
            "tx_range": f"0x{tx_start:03X}..0x{tx_end:03X}",
            "rx_offset": rx_offset,
            "scanned_count": scanned_count,
            "discovered_count": len(discovered),
            "discovered_ecus": discovered,
            "assistant_hint": (
                "Review the discovered ECUs, identify each module from its CAN ID and "
                "identification strings (HW/SW/VIN), save confirmed ECUs with "
                "`update_vehicle_context`, or export a local profile draft with "
                "`save_discovered_profile`."
            ),
            "safety": read_only_envelope().model_dump(),
        }

    @staticmethod
    def _slugify(value: str) -> str:
        slug = re.sub(r"[^a-z0-9]+", "_", value.strip().lower()).strip("_")
        return re.sub(r"_+", "_", slug)

    def save_discovered_profile(
        self,
        *,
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
        """Generate and schema-validate a vehicle YAML profile from discovered ECUs.

        Organizes platform and ECU definitions cleanly under `profiles/platforms/<make_platform>/`
        (e.g. `profiles/platforms/volvo_p3/ecm.yaml`) and the vehicle entry under
        `profiles/vehicles/<profile_id>.yaml`. Reuses existing `platform.yaml`,
        `dtc_overrides.yaml`, and matching ECU files when present.
        """
        if not re.fullmatch(r"[a-z0-9_]{3,64}", profile_id):
            raise ValueError(
                "profile_id must be 3-64 lowercase alphanumeric/underscore characters "
                "(e.g. '2007_volvo_v70_p3_d5')."
            )
        if not ecus:
            raise ValueError("At least one discovered ECU is required to save a vehicle profile.")

        profiles_root = self._project_root / "profiles"
        reused_platform = False
        dtc_overrides: list[str] = []
        platform_ecu_by_addr: dict[tuple[str, int, int], str] = {}

        if base_platform:
            if ".." in base_platform or Path(base_platform).is_absolute():
                raise ValueError("base_platform must be a relative path inside `profiles/`.")
            platform_rel = base_platform
            platform_file = (profiles_root / platform_rel).resolve()
            if not platform_file.is_file():
                raise ValueError(f"base_platform not found under profiles/: {base_platform}")
            plat_dir = platform_file.parent
        else:
            make_slug = self._slugify(make) or "generic"
            plat_part = self._slugify(platform or model) or "default"
            if plat_part == make_slug or plat_part.startswith(f"{make_slug}_"):
                platform_slug = plat_part
            else:
                platform_slug = f"{make_slug}_{plat_part}"
            plat_dir = profiles_root / "platforms" / platform_slug
            platform_rel = f"platforms/{platform_slug}/platform.yaml"
            platform_file = plat_dir / "platform.yaml"

        if platform_file.is_file():
            reused_platform = True
            cand_dtc = plat_dir / "dtc_overrides.yaml"
            if cand_dtc.is_file():
                dtc_overrides.append(str(cand_dtc.relative_to(profiles_root)))
            if plat_dir.is_dir():
                for existing_ecu_file in sorted(plat_dir.glob("*.yaml")):
                    if existing_ecu_file.name in {"platform.yaml", "dtc_overrides.yaml"}:
                        continue
                    try:
                        parsed = yaml.safe_load(existing_ecu_file.read_text(encoding="utf-8"))
                        if isinstance(parsed, dict) and {"bus", "tx_id", "rx_id"}.issubset(parsed):
                            key = (
                                str(parsed["bus"]),
                                int(parsed["tx_id"]),
                                int(parsed["rx_id"]),
                            )
                            platform_ecu_by_addr[key] = str(
                                existing_ecu_file.relative_to(profiles_root)
                            )
                    except (OSError, yaml.YAMLError, ValueError):
                        continue
        else:
            plat_dir.mkdir(parents=True, exist_ok=True)
            plat_short_id = self._slugify(platform) if platform else plat_dir.name
            plat_label = f"{make} {platform}".strip() if platform else f"{make} {model}".strip()
            platform_doc = {
                "id": plat_short_id,
                "name": f"{plat_label} Platform",
                "description": f"Generic platform definition for {plat_label} vehicles.",
                "gateway_ecu": None,
                "buses": [b.model_dump() for b in self._profile.buses.values()],
            }
            platform_file.write_text(
                yaml.safe_dump(platform_doc, sort_keys=False, allow_unicode=True),
                encoding="utf-8",
            )

        ecu_refs: list[str] = []
        reused_ecus: list[str] = []
        created_ecus: list[str] = []
        engine_slug = self._slugify(engine_code)

        for idx, raw_ecu in enumerate(ecus):
            ecu_id = str(raw_ecu.get("id", f"ecu_{idx}")).strip().lower()
            if not re.fullmatch(r"[a-z0-9_]+", ecu_id):
                raise ValueError(f"Invalid ECU id: {ecu_id!r}")
            bus_id = str(raw_ecu.get("bus") or "hs_can")
            tx_raw = raw_ecu["tx_id"]
            rx_raw = raw_ecu["rx_id"]
            tx_int = int(tx_raw, 0) if isinstance(tx_raw, str) else int(str(tx_raw))
            rx_int = int(rx_raw, 0) if isinstance(rx_raw, str) else int(str(rx_raw))

            variant_specific = ecu_id in {"ecm", "tcm"} and bool(engine_slug)
            ecu_filename = f"{ecu_id}_{engine_slug}.yaml" if variant_specific else f"{ecu_id}.yaml"
            target_ecu_file = plat_dir / ecu_filename

            if variant_specific:
                # Only reuse an engine-specific ECU file if that exact variant file already exists
                if target_ecu_file.is_file():
                    existing_rel = str(target_ecu_file.relative_to(profiles_root))
                    ecu_refs.append(existing_rel)
                    reused_ecus.append(existing_rel)
                    continue
            else:
                shared_rel = platform_ecu_by_addr.get((bus_id, tx_int, rx_int))
                if shared_rel is not None:
                    ecu_refs.append(shared_rel)
                    reused_ecus.append(shared_rel)
                    continue

            id_dids_raw = raw_ecu.get("identification_dids", [])
            id_dids: list[int] = []
            if isinstance(id_dids_raw, list):
                for d in id_dids_raw:
                    id_dids.append(int(d, 0) if isinstance(d, str) else int(str(d)))

            supports_obd2 = bool(raw_ecu.get("supports_obd2", False))
            ecu_doc = {
                "id": ecu_id,
                "name": str(raw_ecu.get("name") or f"ECU {ecu_id.upper()}"),
                "role": str(raw_ecu.get("role") or "Auto-discovered ECU"),
                "bus": bus_id,
                "tx_id": tx_int,
                "rx_id": rx_int,
                "supports_obd2": supports_obd2,
                "supports_uds": True,
                "supports_multi_did": False,
                "max_dids_per_request": 1,
                "inherit_obd2_base": supports_obd2,
                "identification_dids": id_dids,
                "verified": True,
                "source": f"Auto-discovered live on {name}",
                "notes": str(raw_ecu.get("notes") or ""),
                "signals": [],
            }
            plat_dir.mkdir(parents=True, exist_ok=True)
            target_ecu_file.write_text(
                yaml.safe_dump(ecu_doc, sort_keys=False, allow_unicode=True),
                encoding="utf-8",
            )
            ecu_rel = str(target_ecu_file.relative_to(profiles_root))
            ecu_refs.append(ecu_rel)
            created_ecus.append(ecu_rel)

        vehicle_path = profiles_root / "vehicles" / f"{profile_id}.yaml"
        vehicle_path.parent.mkdir(parents=True, exist_ok=True)
        vehicle_doc = {
            "id": profile_id,
            "name": name,
            "make": make,
            "model": model,
            "year": year,
            "engine_code": engine_code,
            "notes": notes or f"Auto-discovered local vehicle profile for {name}.",
            "base_obd2": "base/obd2_generic.yaml",
            "platform": platform_rel,
            "ecus": ecu_refs,
            "dtc_overrides": dtc_overrides,
        }
        vehicle_path.write_text(
            yaml.safe_dump(vehicle_doc, sort_keys=False, allow_unicode=True),
            encoding="utf-8",
        )

        # Strictly validate generated YAML before returning
        validated = load_vehicle_profile(vehicle_path)
        if activate:
            self._profile = validated
        rel_vehicle_path = str(vehicle_path.relative_to(self._project_root))
        self._audit.log(
            "save_discovered_profile",
            profile_id=validated.id,
            vehicle_file=rel_vehicle_path,
            reused_platform=reused_platform,
            activated=activate,
            ecu_count=len(validated.ecus),
        )
        return {
            "status": "saved",
            "profile_id": validated.id,
            "profile_path": rel_vehicle_path,
            "platform": platform_rel,
            "reused_platform": reused_platform,
            "reused_ecus": reused_ecus,
            "created_ecus": created_ecus,
            "ecu_count": len(validated.ecus),
            "activated": activate,
            "next_step": (
                f"Profile '{validated.id}' is now active in this session. To make it persistent "
                f"across restarts, set `vehicle.profile: \"{rel_vehicle_path}\"` in `config/server.yaml`."
                if activate
                else f"Call `switch_vehicle_profile(profile_path='{rel_vehicle_path}')` to activate it live."
            ),
            "safety": read_only_envelope().model_dump(),
        }

    def switch_vehicle_profile(self, profile_path: str) -> dict[str, object]:
        """Hot-reload another validated vehicle YAML profile inside `profiles/vehicles/`."""
        if ".." in profile_path or Path(profile_path).is_absolute():
            raise ValueError(
                "profile_path must be a relative path inside `profiles/vehicles/` "
                "(e.g. 'profiles/vehicles/2007_volvo_v70_p3_d5244t4.yaml')."
            )
        resolved = (self._project_root / profile_path).resolve()
        vehicles_root = (self._project_root / "profiles" / "vehicles").resolve()
        if vehicles_root not in resolved.parents or not resolved.is_file():
            raise FileNotFoundError(
                f"Vehicle profile not found under profiles/vehicles/: {profile_path}"
            )
        previous_id = self._profile.id
        loaded = load_vehicle_profile(resolved)
        self._profile = loaded
        self._audit.log(
            "switch_vehicle_profile",
            previous_profile=previous_id,
            new_profile=loaded.id,
            profile_path=profile_path,
        )
        return {
            "status": "switched",
            "previous_profile_id": previous_id,
            "active_profile_id": loaded.id,
            "active_profile_name": loaded.name,
            "ecu_ids": sorted(loaded.ecus.keys()),
            "buses": sorted(loaded.buses.keys()),
            "safety": read_only_envelope().model_dump(),
        }

    def read_ecu_info(self, ecu_id: str) -> dict[str, object]:
        """Read ECU identification DIDs (VIN, HW/SW/part number) and optional live OBD PIDs."""
        ecu = self._profile.get_ecu(ecu_id)
        ident: dict[str, object] = {}
        errors: list[str] = []

        if ecu.supports_uds:
            for did in ecu.identification_dids:
                field_name = STANDARD_ID_DID_NAMES.get(did, f"did_0x{did:04X}")
                try:
                    resp = self._uds.read_did(
                        ecu_id=ecu.id,
                        bus=ecu.bus,
                        tx_id=ecu.tx_id,
                        rx_id=ecu.rx_id,
                        did=did,
                        extended_addressing=ecu.extended_addressing,
                    )
                    text = bytes(b for b in resp.data if 32 <= b <= 126).decode("ascii").strip()
                    ident[field_name] = {
                        "value": text or resp.data.hex().upper(),
                        "did": f"0x{did:04X}",
                        "raw_hex": resp.raw_hex,
                    }
                except (UdsNegativeResponseError, ValueError, ObdError) as exc:
                    errors.append(f"DID 0x{did:04X}: {exc}")

        if "vin" not in ident and ecu.supports_obd2:
            try:
                vin = self._obd.read_vin(
                    ecu_id=ecu.id,
                    bus=ecu.bus,
                    tx_id=ecu.tx_id,
                    rx_id=ecu.rx_id,
                    extended_addressing=ecu.extended_addressing,
                )
                if vin:
                    ident["vin"] = {"value": vin, "source": "OBD II Mode 0x09 PID 0x02"}
            except ObdError as exc:
                errors.append(f"OBD VIN: {exc.message}")

        supported_obd_pids: list[str] = []
        if ecu.supports_obd2:
            pids = self._obd.read_supported_pids(
                ecu_id=ecu.id,
                bus=ecu.bus,
                tx_id=ecu.tx_id,
                rx_id=ecu.rx_id,
                extended_addressing=ecu.extended_addressing,
            )
            supported_obd_pids = [f"0x{p:02X}" for p in pids]

        self._audit.log("read_ecu_info", ecu_id=ecu.id, fields=list(ident.keys()))
        return {
            "ecu_id": ecu.id,
            "ecu_name": ecu.name,
            "bus": ecu.bus,
            "identification": ident,
            "supported_obd2_pids": supported_obd_pids,
            "warnings": errors,
            "safety": read_only_envelope().model_dump(),
        }

    def read_dtcs(
        self,
        ecu_id: str | None = None,
        *,
        include_inactive: bool = False,
        deduplicate: bool = False,
    ) -> dict[str, object]:
        """Read OBD II (stored/pending/permanent) and UDS 0x19 DTCs with plaintext descriptions.

        By default, UDS 0x19 0x02 queries status mask 0x2F (active, pending, confirmed, or
        failed-since-last-clear) so healthy monitors with only 0x40/0x10 ('not completed')
        bits are filtered out. Set `include_inactive=True` to query mask 0xFF.
        """
        targets = (
            [self._profile.get_ecu(ecu_id)]
            if ecu_id is not None
            else list(self._profile.ecus.values())
        )
        uds_mask = 0xFF if include_inactive else 0x2F
        all_dtcs: list[dict[str, object]] = []
        ecu_notes: dict[str, str] = {}

        for ecu in targets:
            if not self._transport.is_bus_available(ecu.bus):
                ecu_notes[ecu.id] = f"Skipped: bus '{ecu.bus}' is not active."
                continue

            found_for_ecu = False
            if ecu.supports_obd2:
                for mode, cat in ((0x03, "stored"), (0x07, "pending"), (0x0A, "permanent")):
                    try:
                        codes, raw_hex = self._obd.read_dtcs_by_mode(
                            ecu_id=ecu.id,
                            bus=ecu.bus,
                            tx_id=ecu.tx_id,
                            rx_id=ecu.rx_id,
                            mode=mode,
                            extended_addressing=ecu.extended_addressing,
                        )
                        found_for_ecu = True
                        for code in codes:
                            all_dtcs.append(
                                {
                                    "ecu_id": ecu.id,
                                    "protocol": "obd2",
                                    "category": cat,
                                    "code": code,
                                    "description": lookup_dtc_description(
                                        code, self._profile.dtc_descriptions
                                    ),
                                    "freeze_frame_possible": cat == "stored",
                                    "raw_hex": raw_hex,
                                }
                            )
                    except (NoVehicleResponseError, UdsNegativeResponseError) as exc:
                        ecu_notes[f"{ecu.id}_obd_0x{mode:02X}"] = exc.message

            if ecu.supports_uds:
                try:
                    records, _raw = self._uds.read_dtcs_by_status_mask(
                        ecu_id=ecu.id,
                        bus=ecu.bus,
                        tx_id=ecu.tx_id,
                        rx_id=ecu.rx_id,
                        status_mask=uds_mask,
                        extended_addressing=ecu.extended_addressing,
                    )
                    found_for_ecu = True
                    for rec in records:
                        all_dtcs.append(
                            {
                                "ecu_id": ecu.id,
                                "protocol": "uds",
                                "category": "uds_0x19",
                                "code": rec.code,
                                "description": lookup_dtc_description(
                                    rec.code, self._profile.dtc_descriptions
                                ),
                                "failure_type_byte": f"0x{rec.failure_type_byte:02X}",
                                "failure_type_description": decode_ftb(rec.failure_type_byte),
                                "status_byte": f"0x{rec.status_byte:02X}",
                                "status_flags": rec.status_flags,
                                "freeze_frame_possible": bool(
                                    rec.status_flags.get("confirmed_dtc")
                                ),
                                "raw_hex": rec.raw_hex,
                            }
                        )
                except (NoVehicleResponseError, UdsNegativeResponseError, AdapterDisconnectedError) as exc:
                    if not found_for_ecu:
                        ecu_notes[ecu.id] = exc.message

        if deduplicate and all_dtcs:
            grouped: dict[tuple[str, str], dict[str, object]] = {}
            for item in all_dtcs:
                key = (str(item["ecu_id"]), str(item["code"]))
                source_tag = f"{item['protocol']}:{item['category']}"
                if key not in grouped:
                    grouped[key] = {
                        "ecu_id": item["ecu_id"],
                        "code": item["code"],
                        "description": item["description"],
                        "sources": [source_tag],
                        "freeze_frame_possible": bool(item.get("freeze_frame_possible", False)),
                    }
                    if "failure_type_byte" in item:
                        grouped[key]["failure_type_byte"] = item["failure_type_byte"]
                        grouped[key]["failure_type_description"] = item["failure_type_description"]
                    if "status_byte" in item:
                        grouped[key]["status_byte"] = item["status_byte"]
                        grouped[key]["status_flags"] = item["status_flags"]
                else:
                    existing = grouped[key]
                    sources = existing["sources"]
                    if isinstance(sources, list) and source_tag not in sources:
                        sources.append(source_tag)
                    if item.get("freeze_frame_possible"):
                        existing["freeze_frame_possible"] = True
                    if "status_byte" in item and "status_byte" not in existing:
                        existing["status_byte"] = item["status_byte"]
                        existing["status_flags"] = item["status_flags"]
                    if "failure_type_byte" in item and "failure_type_byte" not in existing:
                        existing["failure_type_byte"] = item["failure_type_byte"]
                        existing["failure_type_description"] = item["failure_type_description"]
            all_dtcs = list(grouped.values())

        self._audit.log(
            "read_dtcs",
            ecu_id=ecu_id or "all",
            dtc_count=len(all_dtcs),
            deduplicate=deduplicate,
        )
        return {
            "ecu_scope": ecu_id or "all",
            "deduplicated": deduplicate,
            "dtc_count": len(all_dtcs),
            "dtcs": all_dtcs,
            "ecu_notes": ecu_notes,
            "safety": read_only_envelope().model_dump(),
        }

    def read_freeze_frame(self, ecu_id: str = "ecm", frame_number: int = 0) -> dict[str, object]:
        """Read OBD II Mode 0x02 freeze-frame environmental values."""
        ecu = self._profile.get_ecu(ecu_id)
        if not ecu.supports_obd2:
            return {
                "ecu_id": ecu.id,
                "frame_number": frame_number,
                "available": False,
                "note": f"ECU '{ecu.id}' does not support standard OBD II Mode 0x02 freeze frames.",
                "safety": read_only_envelope().model_dump(),
            }

        trigger_dtc: str | None = None
        try:
            dtc_resp = self._obd.read_freeze_frame_pid(
                ecu_id=ecu.id,
                bus=ecu.bus,
                tx_id=ecu.tx_id,
                rx_id=ecu.rx_id,
                pid=0x02,
                frame_number=frame_number,
                extended_addressing=ecu.extended_addressing,
            )
            if len(dtc_resp.data) >= 2:
                trigger_dtc = decode_dtc_2bytes(dtc_resp.data[0], dtc_resp.data[1])
        except UdsNegativeResponseError:
            return {
                "ecu_id": ecu.id,
                "frame_number": frame_number,
                "available": False,
                "note": "No freeze frame stored in ECU.",
                "safety": read_only_envelope().model_dump(),
            }

        readings: dict[str, dict[str, object]] = {}
        sig_by_id = {s.id: s for s in ecu.signals if s.protocol == "obd2"}
        for sig_id in FREEZE_FRAME_DEFAULT_SIGNALS:
            sig = sig_by_id.get(sig_id)
            if sig is None or sig.pid is None:
                continue
            try:
                resp = self._obd.read_freeze_frame_pid(
                    ecu_id=ecu.id,
                    bus=ecu.bus,
                    tx_id=ecu.tx_id,
                    rx_id=ecu.rx_id,
                    pid=sig.pid,
                    frame_number=frame_number,
                    extended_addressing=ecu.extended_addressing,
                )
                readings[sig.id] = {
                    "name": sig.name,
                    "value": decode_signal(resp.data, sig.scaling),
                    "unit": sig.unit,
                }
            except ObdError:
                continue

        self._audit.log(
            "read_freeze_frame",
            ecu_id=ecu.id,
            frame_number=frame_number,
            trigger_dtc=trigger_dtc,
        )
        return {
            "ecu_id": ecu.id,
            "frame_number": frame_number,
            "available": True,
            "trigger_dtc": trigger_dtc,
            "trigger_dtc_description": (
                lookup_dtc_description(trigger_dtc, self._profile.dtc_descriptions)
                if trigger_dtc
                else None
            ),
            "readings": readings,
            "safety": read_only_envelope().model_dump(),
        }

    def read_uds_dtc_details(
        self,
        *,
        ecu_id: str,
        dtc_code: str,
        failure_type_byte: int = 0x00,
        record_number: int = 0xFF,
    ) -> dict[str, object]:
        """Read UDS 0x19 0x04 (snapshot/freeze frame) and 0x19 0x06 (extended data) for a DTC."""
        ecu = self._profile.get_ecu(ecu_id)
        if not ecu.supports_uds:
            raise ValueError(f"ECU '{ecu.id}' does not support UDS 0x19.")
        if not self._transport.is_bus_available(ecu.bus):
            raise AdapterDisconnectedError(f"Bus '{ecu.bus}' is not active on the adapter.")

        dtc_bytes = encode_dtc_3bytes(dtc_code, failure_type_byte)
        snapshot_data: dict[str, object] = {"available": False}
        ext_data: dict[str, object] = {"available": False}
        warnings: list[str] = []

        try:
            snap_body, snap_raw = self._uds.read_dtc_snapshot_by_number(
                ecu_id=ecu.id,
                bus=ecu.bus,
                tx_id=ecu.tx_id,
                rx_id=ecu.rx_id,
                dtc_bytes=dtc_bytes,
                record_number=record_number,
                extended_addressing=ecu.extended_addressing,
            )
            snapshot_data = {
                "available": len(snap_body) > 0,
                "record_bytes_hex": snap_body.hex().upper(),
                "raw_hex": snap_raw,
                "parsed": parse_dtc_snapshot_record(snap_body, ecu.signals) if snap_body else None,
            }
        except (ObdError, ValueError) as exc:
            warnings.append(f"UDS 0x19 0x04 (snapshot): {exc}")

        try:
            ext_body, ext_raw = self._uds.read_dtc_ext_data_by_number(
                ecu_id=ecu.id,
                bus=ecu.bus,
                tx_id=ecu.tx_id,
                rx_id=ecu.rx_id,
                dtc_bytes=dtc_bytes,
                record_number=record_number,
                extended_addressing=ecu.extended_addressing,
            )
            ext_data = {
                "available": len(ext_body) > 0,
                "record_bytes_hex": ext_body.hex().upper(),
                "raw_hex": ext_raw,
                "parsed": parse_dtc_extended_data_record(ext_body) if ext_body else None,
            }
        except (ObdError, ValueError) as exc:
            warnings.append(f"UDS 0x19 0x06 (extended data): {exc}")

        self._audit.log(
            "read_uds_dtc_details",
            ecu_id=ecu.id,
            dtc_code=dtc_code.upper(),
            ftb=f"0x{failure_type_byte & 0xFF:02X}",
        )
        return {
            "ecu_id": ecu.id,
            "dtc_code": dtc_code.upper(),
            "dtc_description": lookup_dtc_description(dtc_code, self._profile.dtc_descriptions),
            "failure_type_byte": f"0x{failure_type_byte & 0xFF:02X}",
            "failure_type_description": decode_ftb(failure_type_byte),
            "snapshot_0x19_0x04": snapshot_data,
            "extended_data_0x19_0x06": ext_data,
            "warnings": warnings,
            "safety": read_only_envelope().model_dump(),
        }

    def read_obd_readiness(self, ecu_id: str = "ecm") -> dict[str, object]:
        """Read OBD II MIL status, readiness monitors (PID 0x01), and clear/MIL counters."""
        ecu = self._profile.get_ecu(ecu_id)
        if not ecu.supports_obd2:
            raise ValueError(f"ECU '{ecu.id}' does not support OBD II Mode 0x01 readiness.")
        if not self._transport.is_bus_available(ecu.bus):
            raise AdapterDisconnectedError(f"Bus '{ecu.bus}' is not active on the adapter.")

        pid01 = self._obd.read_pid(
            ecu_id=ecu.id,
            bus=ecu.bus,
            tx_id=ecu.tx_id,
            rx_id=ecu.rx_id,
            pid=0x01,
            extended_addressing=ecu.extended_addressing,
        )
        if len(pid01.data) < 4:
            raise ValueError(f"Unexpected PID 0x01 payload length: {len(pid01.data)}")

        b_a, b_b, b_c, b_d = pid01.data[0], pid01.data[1], pid01.data[2], pid01.data[3]
        mil_on = bool(b_a & 0x80)
        dtc_count = b_a & 0x7F
        is_compression = bool(b_b & 0x08)

        monitors: dict[str, dict[str, bool]] = {
            "misfire": {"supported": bool(b_b & 0x01), "complete": not bool(b_b & 0x10)},
            "fuel_system": {"supported": bool(b_b & 0x02), "complete": not bool(b_b & 0x20)},
            "components": {"supported": bool(b_b & 0x04), "complete": not bool(b_b & 0x40)},
        }
        if is_compression:
            comp_names = [
                ("nmhc_catalyst", 0),
                ("nox_scr_monitor", 1),
                ("boost_pressure", 3),
                ("exhaust_gas_sensor", 5),
                ("pm_filter_dpf", 6),
                ("egr_vvt_system", 7),
            ]
            for name, bit in comp_names:
                monitors[name] = {
                    "supported": bool(b_c & (1 << bit)),
                    "complete": not bool(b_d & (1 << bit)),
                }
        else:
            spark_names = [
                ("catalyst", 0),
                ("heated_catalyst", 1),
                ("evaporative_system", 2),
                ("secondary_air_system", 3),
                ("oxygen_sensor", 5),
                ("oxygen_sensor_heater", 6),
                ("egr_vvt_system", 7),
            ]
            for name, bit in spark_names:
                monitors[name] = {
                    "supported": bool(b_c & (1 << bit)),
                    "complete": not bool(b_d & (1 << bit)),
                }

        counters: dict[str, int | None] = {}
        for pid, key, byte_len in (
            (0x21, "distance_with_mil_km", 2),
            (0x30, "warmups_since_clear", 1),
            (0x31, "distance_since_clear_km", 2),
        ):
            try:
                resp = self._obd.read_pid(
                    ecu_id=ecu.id,
                    bus=ecu.bus,
                    tx_id=ecu.tx_id,
                    rx_id=ecu.rx_id,
                    pid=pid,
                    extended_addressing=ecu.extended_addressing,
                )
                counters[key] = (
                    int.from_bytes(resp.data[:byte_len], "big")
                    if len(resp.data) >= byte_len
                    else None
                )
            except ObdError:
                counters[key] = None

        self._audit.log("read_obd_readiness", ecu_id=ecu.id, mil_on=mil_on, dtc_count=dtc_count)
        return {
            "ecu_id": ecu.id,
            "mil_on": mil_on,
            "obd_dtc_count": dtc_count,
            "ignition_type": "compression_diesel" if is_compression else "spark_petrol",
            "ignition_type_bit_raw": int(is_compression),
            "ignition_type_note": (
                None
                if is_compression
                else "Decoded from SAE J1979 PID 0x01 Byte B bit 3 = 0 (some older Euro 4 diesels also report 0)."
            ),
            "monitors": monitors,
            "counters": counters,
            "raw_hex": pid01.raw_hex,
            "safety": read_only_envelope().model_dump(),
        }

    def read_uds_did(self, *, ecu_id: str, did: int | str) -> dict[str, object]:
        """Read a single UDS 0x22 Data Identifier (Tier-0 read-only) with safe decodings."""
        ecu = self._profile.get_ecu(ecu_id)
        if not ecu.supports_uds:
            raise ValueError(f"ECU '{ecu.id}' does not support UDS 0x22.")
        if not self._transport.is_bus_available(ecu.bus):
            raise AdapterDisconnectedError(f"Bus '{ecu.bus}' is not active on the adapter.")

        did_int = int(did, 0) if isinstance(did, str) else int(did)
        if did_int < 0x0000 or did_int > 0xFFFF:
            raise ValueError(f"DID must be in 0x0000..0xFFFF (got {did!r}).")

        resp = self._uds.read_did(
            ecu_id=ecu.id,
            bus=ecu.bus,
            tx_id=ecu.tx_id,
            rx_id=ecu.rx_id,
            did=did_int,
            extended_addressing=ecu.extended_addressing,
        )
        data = resp.data
        printable = bytes(b for b in data if 32 <= b <= 126).decode("ascii", errors="ignore").strip()
        decoded_hints: dict[str, object] = {}
        if len(data) == 1:
            decoded_hints["uint8"] = data[0]
            decoded_hints["int8"] = int.from_bytes(data, "big", signed=True)
        elif len(data) == 2:
            decoded_hints["uint16_be"] = int.from_bytes(data, "big", signed=False)
            decoded_hints["uint16_le"] = int.from_bytes(data, "little", signed=False)
            decoded_hints["int16_be"] = int.from_bytes(data, "big", signed=True)
            decoded_hints["int16_le"] = int.from_bytes(data, "little", signed=True)
        elif len(data) == 4:
            decoded_hints["uint32_be"] = int.from_bytes(data, "big", signed=False)
            decoded_hints["uint32_le"] = int.from_bytes(data, "little", signed=False)

        self._audit.log("read_uds_did", ecu_id=ecu.id, did=f"0x{did_int:04X}", length=len(data))
        return {
            "ecu_id": ecu.id,
            "did": f"0x{did_int:04X}",
            "byte_length": len(data),
            "data_hex": data.hex().upper(),
            "ascii_preview": printable or None,
            "decoded_hints": decoded_hints,
            "latency_ms": resp.latency_ms,
            "raw_hex": resp.raw_hex,
            "safety": read_only_envelope().model_dump(),
        }

    def discover_uds_dids(
        self,
        *,
        ecu_id: str,
        did_start: int | str,
        did_end: int | str,
        timeout_ms: int = 150,
    ) -> dict[str, object]:
        """Scan a bounded section of UDS 0x22 DIDs (max 256 per call) within the bus token bucket."""
        ecu = self._profile.get_ecu(ecu_id)
        if not ecu.supports_uds:
            raise ValueError(f"ECU '{ecu.id}' does not support UDS 0x22.")
        if not self._transport.is_bus_available(ecu.bus):
            raise AdapterDisconnectedError(f"Bus '{ecu.bus}' is not active on the adapter.")

        start_int = int(did_start, 0) if isinstance(did_start, str) else int(did_start)
        end_int = int(did_end, 0) if isinstance(did_end, str) else int(did_end)
        if start_int < 0x0000 or end_int > 0xFFFF or start_int > end_int:
            raise ValueError("DID range must be within 0x0000..0xFFFF with did_start <= did_end.")
        span = end_int - start_int + 1
        if span > 256:
            raise ValueError(
                f"DID section too large ({span} DIDs). Scan in sections of at most 256 DIDs "
                "(e.g. 0xF180..0xF1FF or 0x1000..0x10FF) to stay bus-safe."
            )

        bus = self._profile.get_bus(ecu.bus)
        hard_budget = (
            HARD_MAX_REQ_PER_SEC_HS_CAN if bus.baudrate >= 250_000 else HARD_MAX_REQ_PER_SEC_MS_CAN
        )
        bucket = TokenBucket(min(hard_budget, bus.max_requests_per_sec))
        clamped_timeout = max(50, min(timeout_ms, 500))
        existing_by_did = {s.did: s.id for s in ecu.signals if s.did is not None}

        found: list[dict[str, object]] = []
        busy_events = 0
        for did in range(start_int, end_int + 1):
            bucket.acquire(1.0)
            try:
                resp = self._uds.read_did(
                    ecu_id=ecu.id,
                    bus=ecu.bus,
                    tx_id=ecu.tx_id,
                    rx_id=ecu.rx_id,
                    did=did,
                    timeout_ms=clamped_timeout,
                    extended_addressing=ecu.extended_addressing,
                )
            except UdsNegativeResponseError as exc:
                if exc.nrc == 0x21:
                    busy_events += 1
                    bucket.acquire(2.0)
                continue
            except ObdError:
                continue

            data = resp.data
            printable = bytes(b for b in data if 32 <= b <= 126).decode("ascii", errors="ignore").strip()
            hints: dict[str, object] = {}
            if len(data) == 1:
                hints["uint8"] = data[0]
            elif len(data) == 2:
                hints["uint16_be"] = int.from_bytes(data, "big", signed=False)
                hints["uint16_le"] = int.from_bytes(data, "little", signed=False)
            elif len(data) == 4:
                hints["uint32_be"] = int.from_bytes(data, "big", signed=False)
                hints["uint32_le"] = int.from_bytes(data, "little", signed=False)

            found.append(
                {
                    "did": f"0x{did:04X}",
                    "byte_length": len(data),
                    "data_hex": data.hex().upper(),
                    "ascii_preview": printable or None,
                    "decoded_hints": hints,
                    "already_in_profile_as": existing_by_did.get(did),
                }
            )

        self._audit.log(
            "discover_uds_dids",
            ecu_id=ecu.id,
            range=f"0x{start_int:04X}-0x{end_int:04X}",
            scanned=span,
            found=len(found),
            busy_events=busy_events,
        )
        return {
            "ecu_id": ecu.id,
            "did_range": f"0x{start_int:04X}..0x{end_int:04X}",
            "scanned_count": span,
            "found_count": len(found),
            "busy_events": busy_events,
            "discovered_dids": found,
            "safety": read_only_envelope().model_dump(),
        }

    def _resolve_editable_ecu_path(self, ecu_id: str) -> tuple[EcuDefinition, Path]:
        ecu = self._profile.get_ecu(ecu_id)
        raw_ecu_path = self._profile.ecu_source_paths.get(ecu.id)
        if not raw_ecu_path:
            raise ValueError(f"No source YAML path recorded for ECU '{ecu.id}'.")
        ecu_path = Path(raw_ecu_path).resolve()
        base_dir = (self._project_root / "profiles" / "base").resolve()
        if base_dir in ecu_path.parents:
            raise ValueError(
                "Cannot modify shared generic baseline under `profiles/base/`. "
                "Switch to or save a vehicle-specific profile first."
            )
        return ecu, ecu_path

    def add_ecu_identification_did(
        self,
        *,
        ecu_id: str,
        did: int | str,
    ) -> dict[str, object]:
        """Add an identification DID (e.g. 0xF180, 0xF18C) to an ECU's platform YAML & hot-reload."""
        ecu, ecu_path = self._resolve_editable_ecu_path(ecu_id)
        did_int = int(did, 0) if isinstance(did, str) else int(did)
        if did_int < 0x0000 or did_int > 0xFFFF:
            raise ValueError(f"DID must be in 0x0000..0xFFFF (got {did!r}).")

        raw_doc = yaml.safe_load(ecu_path.read_text(encoding="utf-8"))
        if not isinstance(raw_doc, dict):
            raise ValueError(f"ECU YAML is not a mapping: {ecu_path}")

        existing_raw = list(raw_doc.get("identification_dids") or [])
        existing_ints = [int(x, 0) if isinstance(x, str) else int(x) for x in existing_raw]
        already_present = did_int in existing_ints
        if not already_present:
            existing_ints.append(did_int)
        raw_doc["identification_dids"] = existing_ints

        ecu_path.write_text(
            yaml.safe_dump(raw_doc, sort_keys=False, allow_unicode=True),
            encoding="utf-8",
        )
        self._profile = load_vehicle_profile(self._profile.source_path)
        self._audit.log(
            "add_ecu_identification_did",
            ecu_id=ecu.id,
            did=f"0x{did_int:04X}",
            already_present=already_present,
        )
        return {
            "status": "already_present" if already_present else "added",
            "ecu_id": ecu.id,
            "did": f"0x{did_int:04X}",
            "did_name": STANDARD_ID_DID_NAMES.get(did_int, f"did_0x{did_int:04X}"),
            "identification_dids": [f"0x{d:04X}" for d in existing_ints],
            "ecu_file": str(ecu_path.relative_to(self._project_root)),
            "safety": read_only_envelope().model_dump(),
        }

    def _build_compact_signal_entry(
        self,
        *,
        signal_id: str,
        name: str,
        did: int | str,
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
    ) -> tuple[SignalDefinition, dict[str, object]]:
        did_int = int(did, 0) if isinstance(did, str) else int(did)
        scaling = ScalingSpec(
            kind=scaling_kind,
            byte_offset=byte_offset,
            byte_length=byte_length,
            endian="little" if endian == "little" else "big",
            scale=scale,
            offset=offset,
            bit_mask=bit_mask,
            bit_shift=bit_shift,
            enum_values=enum_values,
            decimals=decimals,
        )
        validated_sig = SignalDefinition(
            id=signal_id.strip().lower(),
            name=name.strip(),
            description=description.strip(),
            did=did_int,
            unit=unit.strip(),
            category=category.strip() or "general",
            scaling=scaling,
            verified=verified,
            source=source.strip() or "live_uds_discovery",
        )

        # Build compact YAML representation omitting redundant defaults (e.g. protocol: uds)
        compact_scaling: dict[str, object] = {"kind": scaling.kind}
        if scaling.byte_offset != 0:
            compact_scaling["byte_offset"] = scaling.byte_offset
        if scaling.byte_length != 1 or scaling.kind != "linear":
            compact_scaling["byte_length"] = scaling.byte_length
        if scaling.endian != "big":
            compact_scaling["endian"] = scaling.endian
        if scaling.scale != 1.0:
            compact_scaling["scale"] = scaling.scale
        if scaling.offset != 0.0:
            compact_scaling["offset"] = scaling.offset
        if scaling.bit_mask is not None:
            compact_scaling["bit_mask"] = scaling.bit_mask
        if scaling.bit_shift != 0:
            compact_scaling["bit_shift"] = scaling.bit_shift
        if scaling.enum_values:
            compact_scaling["enum_values"] = scaling.enum_values
        if scaling.decimals != 2 and scaling.kind in ("linear", "signed_linear"):
            compact_scaling["decimals"] = scaling.decimals

        sig_entry: dict[str, object] = {
            "id": validated_sig.id,
            "name": validated_sig.name,
            "did": validated_sig.did,
        }
        if validated_sig.unit:
            sig_entry["unit"] = validated_sig.unit
        if validated_sig.category != "general":
            sig_entry["category"] = validated_sig.category
        if validated_sig.description:
            sig_entry["description"] = validated_sig.description
        sig_entry["scaling"] = compact_scaling
        sig_entry["verified"] = validated_sig.verified
        if validated_sig.source and validated_sig.source != "unspecified":
            sig_entry["source"] = validated_sig.source
        return validated_sig, sig_entry

    def add_ecu_signal(
        self,
        *,
        ecu_id: str,
        signal_id: str,
        name: str,
        did: int | str,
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
        """Add or update a compact UDS 0x22 signal directly in the ECU's platform YAML & hot-reload."""
        ecu, ecu_path = self._resolve_editable_ecu_path(ecu_id)
        validated_sig, sig_entry = self._build_compact_signal_entry(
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

        raw_doc = yaml.safe_load(ecu_path.read_text(encoding="utf-8"))
        if not isinstance(raw_doc, dict):
            raise ValueError(f"ECU YAML is not a mapping: {ecu_path}")
        existing_signals = list(raw_doc.get("signals") or [])
        replaced = False
        for idx, item in enumerate(existing_signals):
            if isinstance(item, dict) and item.get("id") == validated_sig.id:
                existing_signals[idx] = sig_entry
                replaced = True
                break
        if not replaced:
            existing_signals.append(sig_entry)
        raw_doc["signals"] = existing_signals

        ecu_path.write_text(
            yaml.safe_dump(raw_doc, sort_keys=False, allow_unicode=True),
            encoding="utf-8",
        )
        # Re-validate full vehicle profile and hot-reload
        self._profile = load_vehicle_profile(self._profile.source_path)
        did_int = validated_sig.did or 0
        self._audit.log(
            "add_ecu_signal",
            ecu_id=ecu.id,
            signal_id=validated_sig.id,
            did=f"0x{did_int:04X}",
            replaced=replaced,
        )
        return {
            "status": "updated" if replaced else "added",
            "ecu_id": ecu.id,
            "signal_id": validated_sig.id,
            "did": f"0x{did_int:04X}",
            "ecu_file": str(ecu_path.relative_to(self._project_root)),
            "hot_reloaded": True,
            "safety": read_only_envelope().model_dump(),
        }

    def add_ecu_signals_batch(
        self,
        *,
        ecu_id: str,
        signals: list[dict[str, object]],
    ) -> dict[str, object]:
        """Batch add/update multiple compact UDS 0x22 signals in one YAML write & hot-reload."""
        if not signals:
            raise ValueError("At least one signal definition must be provided.")
        if len(signals) > 256:
            raise ValueError(f"Batch too large ({len(signals)} signals); max 256 per call.")
        ecu, ecu_path = self._resolve_editable_ecu_path(ecu_id)

        raw_doc = yaml.safe_load(ecu_path.read_text(encoding="utf-8"))
        if not isinstance(raw_doc, dict):
            raise ValueError(f"ECU YAML is not a mapping: {ecu_path}")
        existing_signals = list(raw_doc.get("signals") or [])
        index_by_id: dict[str, int] = {
            str(item["id"]): idx
            for idx, item in enumerate(existing_signals)
            if isinstance(item, dict) and "id" in item
        }

        added = 0
        updated = 0
        for item in signals:
            validated_sig, sig_entry = self._build_compact_signal_entry(**item)  # type: ignore[arg-type]
            if validated_sig.id in index_by_id:
                existing_signals[index_by_id[validated_sig.id]] = sig_entry
                updated += 1
            else:
                index_by_id[validated_sig.id] = len(existing_signals)
                existing_signals.append(sig_entry)
                added += 1

        raw_doc["signals"] = existing_signals
        ecu_path.write_text(
            yaml.safe_dump(raw_doc, sort_keys=False, allow_unicode=True),
            encoding="utf-8",
        )
        self._profile = load_vehicle_profile(self._profile.source_path)
        self._audit.log("add_ecu_signals_batch", ecu_id=ecu.id, added=added, updated=updated)
        return {
            "status": "saved",
            "ecu_id": ecu.id,
            "added": added,
            "updated": updated,
            "total_processed": added + updated,
            "ecu_file": str(ecu_path.relative_to(self._project_root)),
            "hot_reloaded": True,
            "safety": read_only_envelope().model_dump(),
        }

    def add_platform_dtcs(self, dtcs: dict[str, str]) -> dict[str, object]:
        """Add manufacturer-specific DTC descriptions directly to `platform.yaml` & hot-reload."""
        if not dtcs:
            raise ValueError("At least one DTC code -> description mapping is required.")
        if not self._profile.platform_source_path:
            raise ValueError("No platform source YAML path recorded for active profile.")
        platform_path = Path(self._profile.platform_source_path).resolve()
        base_dir = (self._project_root / "profiles" / "base").resolve()
        if base_dir in platform_path.parents:
            raise ValueError(
                "Cannot add manufacturer DTCs to shared `profiles/base/generic_platform.yaml`. "
                "Switch to a platform-specific profile first."
            )

        normalized: dict[str, str] = {}
        for code, desc in dtcs.items():
            c = code.strip().upper()
            if not re.fullmatch(r"[PCBU][0-3][0-9A-F]{3}", c):
                raise ValueError(f"Invalid DTC code format: {code!r} (expected e.g. 'P1234' or 'U0252').")
            cleaned_desc = desc.strip()
            if not cleaned_desc:
                raise ValueError(f"Empty description for DTC {c}.")
            normalized[c] = cleaned_desc

        raw_doc = yaml.safe_load(platform_path.read_text(encoding="utf-8"))
        if not isinstance(raw_doc, dict):
            raise ValueError(f"Platform YAML is not a mapping: {platform_path}")
        existing_dtcs = dict(raw_doc.get("dtcs") or {})
        existing_dtcs.update(normalized)
        raw_doc["dtcs"] = dict(sorted(existing_dtcs.items()))

        platform_path.write_text(
            yaml.safe_dump(raw_doc, sort_keys=False, allow_unicode=True),
            encoding="utf-8",
        )
        self._profile = load_vehicle_profile(self._profile.source_path)
        self._audit.log(
            "add_platform_dtcs",
            platform_id=self._profile.platform_id,
            added_codes=sorted(normalized.keys()),
        )
        return {
            "status": "saved",
            "platform_id": self._profile.platform_id,
            "platform_file": str(platform_path.relative_to(self._project_root)),
            "saved_dtcs": normalized,
            "total_platform_dtcs": len(raw_doc["dtcs"]),
            "hot_reloaded": True,
            "safety": read_only_envelope().model_dump(),
        }

    def list_available_signals(
        self,
        ecu_id: str | None = None,
        *,
        probe_live_obd_pids: bool = False,
        include_unverified: bool = False,
    ) -> dict[str, object]:
        """List signals available in the vehicle profile (optionally filtered by live ECU support)."""
        targets = (
            [self._profile.get_ecu(ecu_id)]
            if ecu_id is not None
            else list(self._profile.ecus.values())
        )
        result_by_ecu: dict[str, list[dict[str, object]]] = {}
        omitted_unverified_by_ecu: dict[str, int] = {}
        for ecu in targets:
            live_pids: set[int] | None = None
            if probe_live_obd_pids and ecu.supports_obd2 and self._transport.is_bus_available(ecu.bus):
                live_pids = set(
                    self._obd.read_supported_pids(
                        ecu_id=ecu.id,
                        bus=ecu.bus,
                        tx_id=ecu.tx_id,
                        rx_id=ecu.rx_id,
                        extended_addressing=ecu.extended_addressing,
                    )
                )

            entries: list[dict[str, object]] = []
            omitted = 0
            for sig in ecu.signals:
                if not include_unverified and not sig.verified:
                    omitted += 1
                    continue
                live_supported: bool | None = None
                if live_pids is not None and sig.protocol == "obd2" and sig.pid is not None:
                    live_supported = sig.pid in live_pids
                entries.append(
                    {
                        "id": sig.id,
                        "name": sig.name,
                        "description": sig.description,
                        "protocol": sig.protocol,
                        "identifier": (
                            f"PID 0x{sig.pid:02X}" if sig.pid is not None else f"DID 0x{sig.did:04X}"
                        ),
                        "unit": sig.unit,
                        "category": sig.category,
                        "verified": sig.verified,
                        "source": sig.source,
                        "live_supported": live_supported,
                    }
                )
            result_by_ecu[ecu.id] = entries
            if omitted > 0:
                omitted_unverified_by_ecu[ecu.id] = omitted

        return {
            "vehicle": self._profile.name,
            "probe_live_obd_pids": probe_live_obd_pids,
            "include_unverified": include_unverified,
            "omitted_unverified_by_ecu": omitted_unverified_by_ecu,
            "signals_by_ecu": result_by_ecu,
            "safety": read_only_envelope().model_dump(),
        }

    def _resolve_signals(self, ecu: EcuDefinition, signal_ids: list[str]) -> list[SignalDefinition]:
        if not signal_ids:
            raise ValueError("At least one signal ID must be specified.")
        if len(signal_ids) > HARD_MAX_SIGNALS:
            raise ValueError(
                f"Maximum {HARD_MAX_SIGNALS} signals allowed per query (requested: {len(signal_ids)})."
            )
        return [self._profile.get_signal(ecu.id, sid) for sid in signal_ids]

    def read_snapshot(self, ecu_id: str, signal_ids: list[str]) -> dict[str, object]:
        """Single-shot live read of one or more signals (e.g. coolant temp, RPM, rail pressure)."""
        ecu = self._profile.get_ecu(ecu_id)
        signals = self._resolve_signals(ecu, signal_ids)
        values, max_lat_ms, _busy, warnings = self._recorder.read_single_sample(
            ecu=ecu,
            signals=signals,
            uses_multi_did_batching=ecu.supports_multi_did and ecu.max_dids_per_request > 1,
        )
        readings = {
            sig.id: {
                "name": sig.name,
                "value": values.get(sig.id),
                "unit": sig.unit,
                "verified": sig.verified,
            }
            for sig in signals
        }
        self._audit.log("read_snapshot", ecu_id=ecu.id, signals=signal_ids, latency_ms=max_lat_ms)
        return {
            "ecu_id": ecu.id,
            "timestamp_utc": datetime.now(tz=UTC).isoformat(),
            "max_latency_ms": max_lat_ms,
            "readings": readings,
            "warnings": warnings,
            "safety": read_only_envelope().model_dump(),
        }

    def record_signals(
        self,
        *,
        ecu_id: str,
        signal_ids: list[str],
        duration_sec: float = 15.0,
        hz: float = 5.0,
    ) -> dict[str, object]:
        """Record time-correlated signals with hardcoded bus limits and return compact summary."""
        ecu = self._profile.get_ecu(ecu_id)
        bus = self._profile.get_bus(ecu.bus)
        signals = self._resolve_signals(ecu, signal_ids)
        result = self._recorder.record(
            ecu=ecu,
            bus=bus,
            signals=signals,
            duration_sec=duration_sec,
            hz=hz,
        )
        return {
            **result,
            "safety": read_only_envelope().model_dump(),
        }

    def query_recording(
        self,
        *,
        recording_id: str,
        start_sec: float = 0.0,
        end_sec: float | None = None,
        signal_ids: list[str] | None = None,
        max_points: int = 200,
    ) -> dict[str, object]:
        """Zoom into a specific time window of a stored recording."""
        result = self._recorder.query(
            recording_id=recording_id,
            start_sec=start_sec,
            end_sec=end_sec,
            signal_ids=signal_ids,
            max_points=max_points,
        )
        return {
            **result,
            "safety": read_only_envelope().model_dump(),
        }

    def get_active_diagnostic_sessions(self) -> dict[str, object]:
        """Report currently active Tier-1 diagnostic sessions and recent watchdog auto-stops."""
        active = self._active_tests.list_active()
        auto_stops = self._active_tests.drain_recent_auto_stops()
        env = read_only_envelope()
        env.active_sessions = active
        if active:
            min_rem = min(float(str(s["auto_stop_in_sec"])) for s in active)
            env.auto_stop_in_sec = min_rem
        return {
            "active_sessions": active,
            "recent_watchdog_auto_stops": auto_stops,
            "safety": env.model_dump(),
        }

    # --- Tier-1 Active Diagnostic / Actuator Functions (0x2F / 0x31) ---

    def _evaluate_preconditions(self, action: DiagnosticActionDefinition) -> dict[str, object]:
        """Perform live vehicle reads to verify every physical precondition of a Tier-1 action."""
        pre = action.preconditions
        checks: dict[str, object] = {}
        failures: list[str] = []

        # 1. Battery voltage (adapter READ_VBATT or OBD PID 0x42 fallback)
        vbatt = self._transport.read_vbatt()
        obd_ecm = next((e for e in self._profile.ecus.values() if e.supports_obd2), None)
        if vbatt is None and obd_ecm is not None and self._transport.is_bus_available(obd_ecm.bus):
            try:
                sig_v = self._profile.get_signal(obd_ecm.id, "control_module_voltage_v")
                if sig_v.pid is not None:
                    resp_v = self._obd.read_pid(
                        ecu_id=obd_ecm.id,
                        bus=obd_ecm.bus,
                        tx_id=obd_ecm.tx_id,
                        rx_id=obd_ecm.rx_id,
                        pid=sig_v.pid,
                        extended_addressing=obd_ecm.extended_addressing,
                    )
                    decoded_v = decode_signal(resp_v.data, sig_v.scaling)
                    if isinstance(decoded_v, (int, float)):
                        vbatt = float(decoded_v)
            except (KeyError, ObdError, ValueError):
                pass

        vbatt_ok = vbatt is not None and vbatt >= pre.min_vbatt_v
        checks["vbatt_v"] = vbatt
        checks["min_vbatt_v"] = pre.min_vbatt_v
        checks["vbatt_ok"] = vbatt_ok
        if not vbatt_ok:
            failures.append(
                f"Battery voltage check failed: got {vbatt} V, requires >= {pre.min_vbatt_v} V."
            )

        # 2. Engine state ('off' | 'running' | 'any')
        checks["required_engine_state"] = pre.engine_state
        if pre.engine_state in ("off", "running"):
            rpm: float | None = None
            if obd_ecm is not None and self._transport.is_bus_available(obd_ecm.bus):
                try:
                    sig_rpm = self._profile.get_signal(obd_ecm.id, "engine_rpm")
                    if sig_rpm.pid is not None:
                        resp_rpm = self._obd.read_pid(
                            ecu_id=obd_ecm.id,
                            bus=obd_ecm.bus,
                            tx_id=obd_ecm.tx_id,
                            rx_id=obd_ecm.rx_id,
                            pid=sig_rpm.pid,
                            extended_addressing=obd_ecm.extended_addressing,
                        )
                        decoded_rpm = decode_signal(resp_rpm.data, sig_rpm.scaling)
                        if isinstance(decoded_rpm, (int, float)):
                            rpm = float(decoded_rpm)
                except (KeyError, ObdError, ValueError):
                    pass
            checks["rpm"] = rpm
            if pre.engine_state == "off":
                engine_ok = rpm is not None and rpm <= 50.0
                checks["engine_state_ok"] = engine_ok
                if not engine_ok:
                    failures.append(
                        f"Engine-off precondition failed: measured RPM={rpm} (must be <= 50 / ignition ON, engine OFF)."
                    )
            else:
                engine_ok = rpm is not None and rpm >= 400.0
                checks["engine_state_ok"] = engine_ok
                if not engine_ok:
                    failures.append(
                        f"Engine-running precondition failed: measured RPM={rpm} (must be >= 400 / engine idling)."
                    )
        else:
            checks["engine_state_ok"] = True

        # 3. Vehicle speed (must be stationary / <= max_vehicle_speed_kmh)
        speed: float | None = None
        if obd_ecm is not None and self._transport.is_bus_available(obd_ecm.bus):
            try:
                sig_spd = self._profile.get_signal(obd_ecm.id, "vehicle_speed_kmh")
                if sig_spd.pid is not None:
                    resp_spd = self._obd.read_pid(
                        ecu_id=obd_ecm.id,
                        bus=obd_ecm.bus,
                        tx_id=obd_ecm.tx_id,
                        rx_id=obd_ecm.rx_id,
                        pid=sig_spd.pid,
                        extended_addressing=obd_ecm.extended_addressing,
                    )
                    decoded_spd = decode_signal(resp_spd.data, sig_spd.scaling)
                    if isinstance(decoded_spd, (int, float)):
                        speed = float(decoded_spd)
            except (KeyError, ObdError, ValueError):
                pass
        speed_ok = speed is not None and speed <= pre.max_vehicle_speed_kmh
        checks["vehicle_speed_kmh"] = speed
        checks["max_vehicle_speed_kmh"] = pre.max_vehicle_speed_kmh
        checks["speed_ok"] = speed_ok
        if not speed_ok:
            failures.append(
                f"Vehicle speed check failed: measured {speed} km/h (must be <= {pre.max_vehicle_speed_kmh} km/h)."
            )

        checks["all_ok"] = len(failures) == 0
        checks["failures"] = failures
        return checks

    def _build_action_param_bytes(
        self, action: DiagnosticActionDefinition, param_value: int | None
    ) -> bytes:
        if param_value is None:
            return bytes.fromhex(action.default_params_hex) if action.default_params_hex else b""
        if action.allowed_param_min is None or action.allowed_param_max is None:
            raise ValueError(
                f"Action '{action.id}' does not accept a custom numeric `param_value`."
            )
        if not (action.allowed_param_min <= param_value <= action.allowed_param_max):
            raise ValueError(
                f"param_value={param_value} out of allowed bounds "
                f"[{action.allowed_param_min}..{action.allowed_param_max}] for action '{action.id}'."
            )
        return bytes([param_value])

    def list_diagnostic_actions(self, ecu_id: str | None = None) -> dict[str, object]:
        """List all profile-whitelisted Tier-1 diagnostic/actuator actions."""
        targets = (
            [self._profile.get_ecu(ecu_id)]
            if ecu_id is not None
            else list(self._profile.ecus.values())
        )
        actions_by_ecu: dict[str, list[dict[str, object]]] = {}
        for ecu in targets:
            actions_by_ecu[ecu.id] = [
                {
                    "id": act.id,
                    "name": act.name,
                    "description": act.description,
                    "service": act.service,
                    "identifier": f"0x{act.identifier:04X}",
                    "risk_level": act.risk_level,
                    "is_two_phase": act.is_two_phase,
                    "max_duration_sec": act.max_duration_sec,
                    "preconditions": act.preconditions.model_dump(),
                    "user_warning": act.user_warning,
                    "verified": act.verified,
                    "source": act.source,
                }
                for act in ecu.diagnostic_actions
            ]
        return {
            "vehicle": self._profile.name,
            "actions_by_ecu": actions_by_ecu,
            "safety": read_only_envelope().model_dump(),
        }

    def prepare_diagnostic_action(
        self,
        *,
        ecu_id: str,
        action_id: str,
        param_value: int | None = None,
    ) -> dict[str, object]:
        """Step 1 (read-only): check whitelist, verified flag, live preconditions, and issue token."""
        ecu = self._profile.get_ecu(ecu_id)
        action = self._profile.get_diagnostic_action(ecu.id, action_id)
        if not action.verified:
            raise SafetyBlockedError(
                f"Diagnostic action '{ecu.id}.{action.id}' is not verified (`verified: false`). "
                "Unverified Tier-1 actuator/routine actions are permanently blocked.",
                reason="unverified_diagnostic_action",
            )
        if not self._transport.is_bus_available(ecu.bus):
            raise AdapterDisconnectedError(f"Bus '{ecu.bus}' is not active on the adapter.")

        self._active_tests.assert_ecu_idle(ecu.id)
        param_bytes = self._build_action_param_bytes(action, param_value)
        preconditions = self._evaluate_preconditions(action)

        self._audit.log(
            "prepare_diagnostic_action",
            ecu_id=ecu.id,
            action_id=action.id,
            all_ok=preconditions["all_ok"],
            failures=preconditions["failures"],
        )
        if not preconditions["all_ok"]:
            return {
                "status": "preconditions_failed",
                "action": f"{ecu.id}.{action.id}",
                "preconditions": preconditions,
                "safety": active_test_envelope(
                    phase="prepare",
                    risk_level=action.risk_level,
                    is_two_phase=action.is_two_phase,
                    user_warning=action.user_warning,
                    active_sessions=self._active_tests.list_active(),
                ).model_dump(),
            }

        token = self._confirmation.issue(
            action_type="diagnostic_action",
            scope=f"{ecu.id}.{action.id}",
            metadata={
                "ecu_id": ecu.id,
                "action_id": action.id,
                "param_hex": param_bytes.hex(),
            },
        )
        return {
            "status": "prepared",
            "action": f"{ecu.id}.{action.id}",
            "name": action.name,
            "service": action.service,
            "identifier": f"0x{action.identifier:04X}",
            "confirmation_token": token.token,
            "expires_in_sec": token.expires_in_sec,
            "max_duration_sec": action.max_duration_sec,
            "preconditions": preconditions,
            "safety": active_test_envelope(
                phase="prepare",
                risk_level=action.risk_level,
                is_two_phase=action.is_two_phase,
                user_warning=action.user_warning,
                active_sessions=self._active_tests.list_active(),
            ).model_dump(),
        }

    def execute_diagnostic_action(
        self,
        *,
        ecu_id: str,
        action_id: str,
        confirmation_token: str,
        duration_sec: float | None = None,
    ) -> dict[str, object]:
        """Step 2 (Tier-1 destructive): verify token & preconditions, execute, arm watchdog."""
        ecu = self._profile.get_ecu(ecu_id)
        action = self._profile.get_diagnostic_action(ecu.id, action_id)
        if not action.verified:
            raise SafetyBlockedError(
                f"Diagnostic action '{ecu.id}.{action.id}' is not verified (`verified: false`).",
                reason="unverified_diagnostic_action",
            )

        consumed = self._confirmation.verify_and_consume(
            confirmation_token,
            expected_action_type="diagnostic_action",
            expected_scope=f"{ecu.id}.{action.id}",
        )
        self._active_tests.assert_ecu_idle(ecu.id)

        preconditions = self._evaluate_preconditions(action)
        if not preconditions["all_ok"]:
            raise PreconditionFailedError(
                f"Live preconditions failed right before execution: {preconditions['failures']}"
            )

        param_hex = str(consumed.metadata.get("param_hex", ""))
        param_bytes = bytes.fromhex(param_hex) if param_hex else b""
        # Server hard-cap: never exceed action.max_duration_sec (which itself is <= 60 s)
        effective_duration = float(action.max_duration_sec)
        if duration_sec is not None:
            effective_duration = max(0.1, min(float(duration_sec), float(action.max_duration_sec)))

        if action.requires_extended_session:
            self._uds.enter_session(
                ecu_id=ecu.id,
                bus=ecu.bus,
                tx_id=ecu.tx_id,
                rx_id=ecu.rx_id,
                session_type=0x03,
                extended_addressing=ecu.extended_addressing,
            )

        if action.service == "io_control_0x2f":
            raw_resp = self._uds.io_control(
                ecu_id=ecu.id,
                bus=ecu.bus,
                tx_id=ecu.tx_id,
                rx_id=ecu.rx_id,
                did=action.identifier,
                control_param=0x03,  # ShortTermAdjustment
                control_state=param_bytes,
                tier1_authorized=True,
                extended_addressing=ecu.extended_addressing,
            )
        else:
            raw_resp = self._uds.routine_control(
                ecu_id=ecu.id,
                bus=ecu.bus,
                tx_id=ecu.tx_id,
                rx_id=ecu.rx_id,
                subfunction=0x01,  # StartRoutine
                routine_id=action.identifier,
                option_record=param_bytes,
                tier1_authorized=True,
                extended_addressing=ecu.extended_addressing,
            )

        def _cleanup() -> dict[str, object]:
            cleanup_out: dict[str, object] = {}
            try:
                if action.service == "io_control_0x2f":
                    cleanup_out["return_control_raw"] = self._uds.io_control(
                        ecu_id=ecu.id,
                        bus=ecu.bus,
                        tx_id=ecu.tx_id,
                        rx_id=ecu.rx_id,
                        did=action.identifier,
                        control_param=0x00,  # ReturnControlToECU
                        extended_addressing=ecu.extended_addressing,
                    )
                else:
                    cleanup_out["stop_routine_raw"] = self._uds.routine_control(
                        ecu_id=ecu.id,
                        bus=ecu.bus,
                        tx_id=ecu.tx_id,
                        rx_id=ecu.rx_id,
                        subfunction=0x02,  # StopRoutine
                        routine_id=action.identifier,
                        extended_addressing=ecu.extended_addressing,
                    )
            except ObdError as exc:
                cleanup_out["stop_error"] = exc.message
            try:
                cleanup_out["default_session_raw"] = self._uds.enter_session(
                    ecu_id=ecu.id,
                    bus=ecu.bus,
                    tx_id=ecu.tx_id,
                    rx_id=ecu.rx_id,
                    session_type=0x01,  # DefaultSession
                    extended_addressing=ecu.extended_addressing,
                )
            except ObdError as exc:
                cleanup_out["session_reset_error"] = exc.message
            return cleanup_out

        session = self._active_tests.register(
            ecu_id=ecu.id,
            action_id=action.id,
            service=action.service,
            identifier=action.identifier,
            is_two_phase=action.is_two_phase,
            max_duration_sec=effective_duration,
            cleanup_fn=_cleanup,
        )
        active_list = self._active_tests.list_active()
        self._audit.log(
            "execute_diagnostic_action",
            ecu_id=ecu.id,
            action_id=action.id,
            session_id=session.session_id,
            max_duration_sec=effective_duration,
        )
        return {
            "status": "running",
            "session_id": session.session_id,
            "action": f"{ecu.id}.{action.id}",
            "auto_stop_in_sec": session.remaining_sec,
            "required_cleanup_tool": "stop_diagnostic_action",
            "raw_response": raw_resp,
            "safety": active_test_envelope(
                phase="running",
                risk_level=action.risk_level,
                is_two_phase=action.is_two_phase,
                user_warning=action.user_warning,
                active_sessions=active_list,
                auto_stop_in_sec=session.remaining_sec,
            ).model_dump(),
        }

    def stop_diagnostic_action(self, session_id: str) -> dict[str, object]:
        """Cleanly stop a running Tier-1 diagnostic session and return control to the ECU."""
        result = self._active_tests.stop_session(session_id)
        return {
            **result,
            "safety": active_test_envelope(
                phase="stopped",
                risk_level="read_only",
                is_two_phase=True,
                user_warning="Active diagnostic function stopped.",
                active_sessions=self._active_tests.list_active(),
            ).model_dump(),
        }

    def emergency_stop_all(self) -> dict[str, object]:
        """Immediately stop all active Tier-1 diagnostic tests across all ECUs (no token needed)."""
        stopped = self._active_tests.emergency_stop_all()
        return {
            "status": "all_stopped",
            "stopped_count": len(stopped),
            "stopped_sessions": stopped,
            "safety": active_test_envelope(
                phase="stopped",
                risk_level="read_only",
                is_two_phase=True,
                user_warning="Emergency stop executed: all active diagnostic tests stopped.",
                active_sessions=[],
            ).model_dump(),
        }

    # --- Persistent Local Vehicle Context ---

    def get_vehicle_context(self) -> dict[str, object]:
        """Return the saved local vehicle context and any missing core fields."""
        ctx = self._vehicle_context.load()
        missing = ctx.missing_core_fields()
        return {
            "context_file": str(self._vehicle_context.path),
            "configured": len(missing) == 0,
            "missing_fields": missing,
            "vehicle_context": ctx.model_dump(),
            "loaded_profile": {
                "id": self._profile.id,
                "name": self._profile.name,
                "make": self._profile.make,
                "model": self._profile.model,
                "year": self._profile.year,
                "engine_code": self._profile.engine_code,
            },
            "assistant_hint": (
                "Ask the user for any missing vehicle details (especially model year, engine, "
                "and transmission) before diagnosing, deduce exact platform/engine specifics "
                "where applicable, and save them via `update_vehicle_context`."
                if missing
                else "Vehicle context is complete; use these confirmed details when interpreting data."
            ),
            "safety": read_only_envelope().model_dump(),
        }

    def list_vehicle_profiles(self) -> dict[str, object]:
        """List all available vehicle YAML profiles with full metadata for semantic LLM matching.

        Intentionally avoids brittle regex matching so the assistant can reason about model
        aliases (e.g. 'V70 III' vs 'V70 P3') and model-year/facelift differences (e.g. DIM).
        """
        vehicles_dir = self._project_root / "profiles" / "vehicles"
        profiles_list: list[dict[str, object]] = []
        load_errors: list[dict[str, str]] = []

        if vehicles_dir.is_dir():
            for yaml_path in sorted(vehicles_dir.glob("*.yaml")):
                try:
                    loaded = load_vehicle_profile(yaml_path)
                except ProfileValidationError as exc:
                    load_errors.append({"file": str(yaml_path.name), "error": exc.message})
                    continue

                rel_path = str(yaml_path.relative_to(self._project_root))
                profiles_list.append(
                    {
                        "id": loaded.id,
                        "name": loaded.name,
                        "make": loaded.make,
                        "model": loaded.model,
                        "year": loaded.year,
                        "engine_code": loaded.engine_code,
                        "platform_id": loaded.platform_id,
                        "platform_name": loaded.platform_name,
                        "ecu_ids": sorted(loaded.ecus.keys()),
                        "verified_ecus": sorted(
                            e.id for e in loaded.ecus.values() if e.verified
                        ),
                        "notes": loaded.notes,
                        "profile_path": rel_path,
                        "is_currently_loaded": loaded.id == self._profile.id,
                    }
                )

        ctx = self._vehicle_context.load()
        return {
            "currently_loaded_profile_id": self._profile.id,
            "available_profiles": profiles_list,
            "load_errors": load_errors,
            "vehicle_context": ctx.model_dump(),
            "assistant_hint": (
                "Compare `vehicle_context` (make, model, model_year, platform, engine_code) "
                "semantically against `available_profiles`. Watch for generation aliases "
                "(e.g. V70 III == V70 P3) and facelift/year differences (e.g. cluster/DIM "
                "revisions). If no profile matches cleanly, rely on generic OBD II PIDs and "
                "record confirmed ECUs or signal encoding quirks in `update_vehicle_context`."
            ),
            "safety": read_only_envelope().model_dump(),
        }

    def update_vehicle_context(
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
    ) -> dict[str, object]:
        """Persist lean car-specific facts and signal encoding notes locally."""
        updated = self._vehicle_context.update(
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
        self._audit.log(
            "update_vehicle_context",
            make=updated.make,
            model=updated.model,
            model_year=updated.model_year,
            platform=updated.platform,
            engine_code=updated.engine_code,
            signal_note_count=len(updated.signal_notes),
        )
        return {
            "status": "saved",
            "context_file": str(self._vehicle_context.path),
            "missing_fields": updated.missing_core_fields(),
            "vehicle_context": updated.model_dump(),
            "safety": read_only_envelope().model_dump(),
        }

    # --- Opt-In Tier-1 DTC Clearing (Two-Step Confirmed + Automatic Backup) ---

    def prepare_clear_dtcs(self, ecu_id: str = "ecm") -> dict[str, object]:
        """Step 1 of opt-in DTC clearing: verify policy, preview DTCs, issue confirmation token."""
        if not self._firewall.allow_clear_dtcs:
            raise SafetyBlockedError(
                "DTC clearing is disabled. Set `safety.allow_clear_dtcs: true` "
                "in your local `config/server.yaml` to enable this feature.",
                reason="clear_dtcs_disabled_by_config",
            )
        ecu = self._profile.get_ecu(ecu_id)
        preview = self.read_dtcs(ecu.id)
        token = self._confirmation.issue(
            action_type="clear_dtcs",
            scope=ecu.id,
            metadata={"dtc_count": preview["dtc_count"]},
        )
        self._audit.log(
            "prepare_clear_dtcs",
            ecu_id=ecu.id,
            dtc_count=preview["dtc_count"],
            expires_in_sec=token.expires_in_sec,
        )
        return {
            "status": "prepared",
            "action": "clear_dtcs",
            "ecu_id": ecu.id,
            "current_dtc_count": preview["dtc_count"],
            "current_dtcs": preview["dtcs"],
            "confirmation_token": token.token,
            "expires_in_sec": token.expires_in_sec,
            "safety": clear_dtcs_warning_envelope(phase="prepare").model_dump(),
        }

    def clear_dtcs(self, *, ecu_id: str, confirmation_token: str) -> dict[str, object]:
        """Step 2 of opt-in DTC clearing: validate token, backup DTCs + freeze frame, then clear."""
        if not self._firewall.allow_clear_dtcs:
            raise SafetyBlockedError(
                "DTC clearing is disabled in `config/server.yaml`.",
                reason="clear_dtcs_disabled_by_config",
            )
        ecu = self._profile.get_ecu(ecu_id)
        self._confirmation.verify_and_consume(
            confirmation_token,
            expected_action_type="clear_dtcs",
            expected_scope=ecu.id,
        )

        # Mandatory pre-clear backup of all current DTCs and freeze frames
        dtcs_snapshot = self.read_dtcs(ecu.id)
        freeze_snapshot = self.read_freeze_frame(ecu.id) if ecu.supports_obd2 else None
        ts_slug = datetime.now(tz=UTC).strftime("%Y%m%dT%H%M%SZ")
        backup_path = self._backups_dir / f"dtc_backup_{ecu.id}_{ts_slug}.json"
        backup_payload = {
            "created_at": datetime.now(tz=UTC).isoformat(),
            "vehicle": self._profile.id,
            "ecu_id": ecu.id,
            "dtcs": dtcs_snapshot,
            "freeze_frame": freeze_snapshot,
        }
        backup_path.write_text(
            json.dumps(backup_payload, indent=2, ensure_ascii=False), encoding="utf-8"
        )

        cleared_via: list[str] = []
        raw_responses: dict[str, str] = {}
        if ecu.supports_obd2:
            raw_responses["obd2_0x04"] = self._obd.clear_dtcs(
                ecu_id=ecu.id,
                bus=ecu.bus,
                tx_id=ecu.tx_id,
                rx_id=ecu.rx_id,
                clear_authorized=True,
                extended_addressing=ecu.extended_addressing,
            )
            cleared_via.append("OBD II Mode 0x04")
        if ecu.supports_uds:
            raw_responses["uds_0x14"] = self._uds.clear_dtcs(
                ecu_id=ecu.id,
                bus=ecu.bus,
                tx_id=ecu.tx_id,
                rx_id=ecu.rx_id,
                clear_authorized=True,
                extended_addressing=ecu.extended_addressing,
            )
            cleared_via.append("UDS 0x14")

        self._audit.log(
            "clear_dtcs_executed",
            ecu_id=ecu.id,
            backup_file=str(backup_path),
            cleared_via=cleared_via,
        )
        return {
            "status": "cleared",
            "ecu_id": ecu.id,
            "cleared_via": cleared_via,
            "backup_file": str(backup_path),
            "previous_dtc_count": dtcs_snapshot["dtc_count"],
            "raw_responses": raw_responses,
            "safety": clear_dtcs_warning_envelope(phase="executed").model_dump(),
        }
