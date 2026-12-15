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
            "connection_status": service.get_connection_status(),
        }
        if args.probe_ecus:
            output["ecus"] = service.list_ecus(probe=True)
        print(json.dumps(output, indent=2, ensure_ascii=False))
    finally:
        service.close()


if __name__ == "__main__":
    bench_check_main(sys.argv[1:])
