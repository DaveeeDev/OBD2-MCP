"""Interactive setup wizard (`obd-mcp-setup`) for Linux and Windows users."""

from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import sys
from pathlib import Path

import yaml

from obd_mcp.config import find_project_root
from obd_mcp.transport.usb_probe import probe_mongoose_usb
from obd_mcp.transport.windows_j2534 import (
    discover_windows_j2534_drivers,
    find_win32_python_executable,
)

GITHUB_REPO_URL = "git+https://github.com/DaveeeDev/OBD2-MCP.git"


def _prompt(text: str, default: str, *, non_interactive: bool) -> str:
    if non_interactive:
        return default
    raw = input(f"{text} [Enter = {default}]: ").strip()
    return raw if raw else default


def _maybe_install_uv_win32_python(*, non_interactive: bool) -> str | None:
    uv_bin = shutil.which("uv")
    if not uv_bin or non_interactive:
        return None
    answer = _prompt(
        "Install 32-bit Python via uv (`uv python install 3.12-x86`)? (y/n)",
        "y",
        non_interactive=non_interactive,
    )
    if answer.lower() not in ("y", "yes", "j", "ja"):
        return None
    print("Installing 32-bit Python via uv...")
    subprocess.run([uv_bin, "python", "install", "3.12-x86"], check=False)
    return find_win32_python_executable()


def _build_windows_transport(non_interactive: bool) -> dict[str, object]:
    drivers = discover_windows_j2534_drivers()
    existing = [d for d in drivers if d.exists_on_disk]
    selected_dll = "auto"

    print("\n[Step 1/2] Select Windows J2534 Adapter Driver")
    if existing:
        print("Found installed J2534 PassThru drivers:")
        for idx, drv in enumerate(existing, start=1):
            print(f"  {idx}. {drv.name} ({drv.vendor}, {drv.arch})")
            print(f"     DLL: {drv.function_library}")
        choice = _prompt(
            "Driver number or DLL path",
            "1",
            non_interactive=non_interactive,
        )
        if choice.isdigit() and 1 <= int(choice) <= len(existing):
            selected_dll = existing[int(choice) - 1].function_library
        else:
            selected_dll = choice
    else:
        print(
            "No installed Windows J2534 driver was found in the Registry "
            "(HKLM\\SOFTWARE\\WOW6432Node\\PassThruSupport.04.04)."
        )
        print("Install your adapter's official Windows driver first, or enter a DLL path below.")
        selected_dll = _prompt(
            "J2534 DLL path (or 'auto' for Registry lookup)",
            "auto",
            non_interactive=non_interactive,
        )

    print("\n[Step 2/2] 32-bit Python Runtime (required for 32-bit J2534 DLLs)")
    win32_py = find_win32_python_executable()
    if win32_py:
        print(f"Detected verified 32-bit Python: {win32_py}")
        if not non_interactive:
            custom_py = input("32-bit python.exe path [Enter = keep detected]: ").strip()
            if custom_py:
                win32_py = custom_py
    else:
        print("No 32-bit Python installation was found on this machine.")
        installed = _maybe_install_uv_win32_python(non_interactive=non_interactive)
        if installed:
            print(f"Installed 32-bit Python: {installed}")
            win32_py = installed
        else:
            print(
                "Note: A 32-bit Python runtime is needed to load 32-bit J2534 DLLs.\n"
                "Run `uv python install 3.12-x86` (recommended) or install 32-bit Python 3.11+ from python.org."
            )
            win32_py = _prompt(
                "32-bit python.exe path",
                r"C:\Python312-32\python.exe",
                non_interactive=non_interactive,
            )

    return {
        "backend": "j2534_dll_bridge",
        "j2534_dll_bridge": {
            "mode": "win32_stdio",
            "dll_path": selected_dll,
            "win32_python": win32_py,
            "enable_ms_can": True,
        },
    }


def _build_linux_transport(non_interactive: bool) -> dict[str, object]:
    usb = probe_mongoose_usb()
    print("\n[Step 1/2] Select Linux Transport Backend")
    if usb.detected:
        print(f"Detected USB adapter: {usb.description} ({usb.serial_device})")
        if usb.permission_hint:
            print(f"Warning: {usb.permission_hint}")
    else:
        print("No MongoosePro USB adapter currently detected on /sys/bus/usb/devices.")

    default_so = "/usr/local/lib/libmongoose_j2534.so"
    for cand in (
        Path.home() / "src" / "mongoose-linux-driver" / "build" / "libmongoose_j2534.so",
        Path("/usr/local/lib/libmongoose_j2534.so"),
    ):
        if cand.is_file():
            default_so = str(cand)
            break

    print("Available backends:")
    print("  1. j2534_native (native Linux .so driver, e.g. libmongoose_j2534.so)")
    print("  2. socketcan    (Linux SocketCAN interface, e.g. can0)")
    choice = _prompt(
        "Backend (1 or 2)",
        "1",
        non_interactive=non_interactive,
    )

    print("\n[Step 2/2] Adapter Driver / Interface Settings")
    if choice == "2":
        iface = _prompt(
            "SocketCAN interface",
            "can0",
            non_interactive=non_interactive,
        )
        return {
            "backend": "socketcan",
            "socketcan": {
                "hs_can_interface": iface,
                "ms_can_interface": None,
            },
        }

    lib_path = _prompt(
        "Native J2534 .so path",
        default_so,
        non_interactive=non_interactive,
    )
    serial_dev = _prompt(
        "Adapter serial device",
        usb.serial_device or "/dev/ttyACM0",
        non_interactive=non_interactive,
    )
    return {
        "backend": "j2534_native",
        "j2534_native": {
            "library_path": lib_path,
            "serial_device": serial_dev,
            "device_name": None,
            "enable_ms_can": True,
        },
    }


def build_mcp_client_snippet(*, project_root: Path, use_uvx: bool) -> dict[str, object]:
    """Generate a ready-to-paste MCP server entry for VS Code / Claude Desktop."""
    config_file = str((project_root / "config" / "server.yaml").resolve())
    if use_uvx:
        args = ["--from", GITHUB_REPO_URL, "obd-mcp-server", "--config", config_file]
        if sys.platform == "win32":
            args = ["--python", "cpython-windows-x86_64", *args]
        return {
            "obd2": {
                "command": "uvx",
                "args": args,
            }
        }
    venv_bin = (
        project_root / ".venv" / "Scripts" / "obd-mcp-server.exe"
        if sys.platform == "win32"
        else project_root / ".venv" / "bin" / "obd-mcp-server"
    )
    return {
        "obd2": {
            "command": str(venv_bin.resolve()),
            "args": ["--config", config_file],
        }
    }


def setup_main(argv: list[str] | None = None) -> None:
    """Entry point for `obd-mcp-setup`."""
    parser = argparse.ArgumentParser(
        prog="obd-mcp-setup",
        description="Interactive setup wizard for OBD2-MCP (Linux & Windows).",
    )
    parser.add_argument(
        "--project-root",
        default=None,
        help="Target project directory (defaults to repo root or current working directory).",
    )
    parser.add_argument(
        "--non-interactive",
        action="store_true",
        help="Accept detected defaults without prompting.",
    )
    parser.add_argument(
        "--uvx",
        action="store_true",
        help="Print MCP client configuration using `uvx` instead of local `.venv`.",
    )
    args = parser.parse_args(argv)

    root = Path(args.project_root).resolve() if args.project_root else find_project_root()
    config_path = root / "config" / "server.yaml"
    config_path.parent.mkdir(parents=True, exist_ok=True)

    print("========================================")
    print(f"  OBD2-MCP Setup Wizard ({sys.platform})")
    print("========================================")

    transport_cfg = (
        _build_windows_transport(args.non_interactive)
        if sys.platform == "win32"
        else _build_linux_transport(args.non_interactive)
    )

    doc: dict[str, object] = {
        "vehicle": {
            "profile": str((root / "profiles" / "vehicles" / "generic_obd2.yaml").resolve()),
            "context_file": str((root / "config" / "vehicle_context.yaml").resolve()),
        },
        "transport": transport_cfg,
        "safety": {
            "allow_clear_dtcs": False,
            "confirmation_token_ttl_sec": 60,
        },
        "storage": {
            "logs_dir": str((root / "logs").resolve()),
            "recordings_dir": str((root / "recordings").resolve()),
            "backups_dir": str((root / "backups").resolve()),
        },
    }

    config_path.write_text(yaml.safe_dump(doc, sort_keys=False), encoding="utf-8")

    use_uvx = args.uvx or not (root / ".venv").is_dir()
    snippet = {"servers": build_mcp_client_snippet(project_root=root, use_uvx=use_uvx)}
    check_cmd = "uvx --from . obd-bench-check --short" if use_uvx else "obd-bench-check --short"

    print("\n----------------------------------------")
    print(f"Saved configuration: {config_path}")
    print(f"Backend:             {transport_cfg.get('backend')}")
    print("Safety default:      read-only (allow_clear_dtcs: false)")
    print("----------------------------------------")
    print("\nPaste this into your MCP client config (under `mcpServers` or `servers`):")
    print(json.dumps(snippet, indent=2))
    print(f"\nNext step: run `{check_cmd}` to verify your adapter connection.")


if __name__ == "__main__":
    setup_main()
