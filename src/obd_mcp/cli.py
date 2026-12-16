"""Safe read-only CLI bench check (`obd-bench-check`) for adapter & vehicle verification."""

from __future__ import annotations

import argparse
import json
import os
import sys

from obd_mcp.config import load_server_config, resolve_project_path
from obd_mcp.core.diagnostics import DiagnosticService
from obd_mcp.profiles.loader import load_vehicle_profile
from obd_mcp.transport.factory import create_transport
from obd_mcp.transport.usb_probe import probe_mongoose_usb


def bench_check_main(argv: list[str] | None = None) -> None:
    """Inspect USB hardware, active transport backend, connection state, and optional ECU probe."""
    parser = argparse.ArgumentParser(
        description="Safe read-only hardware & connection bench check for obd-mcp-server"
    )
    parser.add_argument("--config", default=None, help="Path to YAML configuration file")
    parser.add_argument(
        "--backend",
        choices=["mock", "j2534_native", "j2534_dll_bridge", "socketcan"],
        default=None,
        help="Temporarily override transport backend (e.g. j2534_native or j2534_dll_bridge)",
    )
    parser.add_argument(
        "--probe-ecus",
        action="store_true",
        help="Safely ping all ECUs defined in the loaded vehicle profile (read-only)",
    )
    parser.add_argument(
        "--short",
        action="store_true",
        help="Print a concise human-readable summary instead of full JSON",
    )
    args = parser.parse_args(argv)

    if args.backend:
        os.environ["OBD_TRANSPORT_BACKEND"] = args.backend

    usb = probe_mongoose_usb()
    config, root = load_server_config(args.config)
    profile = load_vehicle_profile(resolve_project_path(config.vehicle.profile, root))
    transport = create_transport(config.transport, project_root=root)
    service = DiagnosticService(
        config=config,
        profile=profile,
        transport=transport,
        project_root=root,
    )
    try:
        status = service.get_connection_status()
        if args.short:
            _print_short_summary(usb_detected=usb.detected, usb_desc=usb.description, status=status)
            if args.probe_ecus:
                ecus = service.list_ecus(probe=True)
                ecu_list = ecus.get("ecus", [])
                if isinstance(ecu_list, list):
                    print("ECUs:")
                    for item in ecu_list:
                        if isinstance(item, dict):
                            print(
                                f"  - {item.get('id')}: reachable={item.get('reachable')} "
                                f"(latency={item.get('latency_ms')} ms)"
                            )
            return

        output: dict[str, object] = {
            "usb_probe": {
                "detected": usb.detected,
                "vid_pid": usb.vid_pid,
                "description": usb.description,
                "serial_number": usb.serial_number,
                "serial_device": usb.serial_device,
                "serial_readable": usb.serial_readable,
                "permission_hint": usb.permission_hint,
            },
            "connection_status": status,
        }
        if args.probe_ecus:
            output["ecus"] = service.list_ecus(probe=True)
        print(json.dumps(output, indent=2, ensure_ascii=False))
    finally:
        service.close()


def _print_short_summary(
    *,
    usb_detected: bool,
    usb_desc: str | None,
    status: dict[str, object],
) -> None:
    adapter = status.get("adapter")
    adapter_dict = adapter if isinstance(adapter, dict) else {}
    caps = adapter_dict.get("capabilities")
    caps_dict = caps if isinstance(caps, dict) else {}
    profile = status.get("vehicle_profile")
    profile_dict = profile if isinstance(profile, dict) else {}

    buses = caps_dict.get("active_buses")
    buses_str = ", ".join(str(b) for b in buses) if isinstance(buses, list) and buses else "none"
    vbatt = adapter_dict.get("vbatt_v")
    vbatt_str = f"{vbatt} V" if vbatt is not None else "n/a"
    adapter_label = usb_desc or adapter_dict.get("name") or "unknown"

    print(
        f"State:   {status.get('state')} "
        f"(connected={status.get('connected')}, vehicle_responding={status.get('vehicle_responding')})"
    )
    print(f"Backend: {status.get('backend')} | USB/Driver detected: {usb_detected}")
    print(f"Adapter: {adapter_label}")
    print(f"Buses:   {buses_str} | VBatt: {vbatt_str} | Profile: {profile_dict.get('id')}")

    degraded = caps_dict.get("degraded_reason")
    if degraded:
        print(f"Issue:   {degraded}")
    hints = status.get("troubleshooting_hints")
    if isinstance(hints, list):
        for hint in hints:
            print(f"Hint:    {hint}")


if __name__ == "__main__":
    bench_check_main(sys.argv[1:])
