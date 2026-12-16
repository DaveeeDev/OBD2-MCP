"""Linux USB & CDC-ACM hardware probe for Drew Technologies MongoosePro adapters."""

from __future__ import annotations

import os
import sys
from dataclasses import dataclass
from pathlib import Path

from obd_mcp.transport.windows_j2534 import discover_windows_j2534_drivers

DREW_TECH_VID = "18e1"
KNOWN_MONGOOSE_PIDS: dict[str, str] = {
    "0104": "Drew Technologies MongoosePro (JLR / ISO/CAN CDC-ACM)",
    "0102": "Drew Technologies MongoosePro",
    "0103": "Drew Technologies MongoosePro",
    "0105": "Drew Technologies MongoosePro",
}


@dataclass(frozen=True, slots=True)
class UsbProbeResult:
    """Result of inspecting Linux sysfs and /dev/ttyACM* for a plugged-in adapter."""

    detected: bool
    vid_pid: str | None = None
    description: str | None = None
    serial_number: str | None = None
    serial_device: str | None = None
    serial_readable: bool = False
    permission_hint: str | None = None
    available_tty_acm: list[str] | None = None


def _read_sysfs_text(path: Path) -> str | None:
    try:
        return path.read_text(encoding="utf-8", errors="ignore").strip()
    except OSError:
        return None


def probe_mongoose_usb(preferred_serial: str | None = "/dev/ttyACM0") -> UsbProbeResult:
    """Inspect Linux sysfs or Windows J2534 Registry for a connected diagnostic adapter."""
    if sys.platform == "win32":
        drivers = discover_windows_j2534_drivers()
        existing = [d for d in drivers if d.exists_on_disk]
        if existing:
            primary = existing[0]
            return UsbProbeResult(
                detected=True,
                description=f"{primary.vendor} — {primary.name} ({primary.arch} J2534 DLL)",
                serial_device=primary.function_library,
                serial_readable=True,
            )
        return UsbProbeResult(
            detected=False,
            permission_hint=(
                "No installed Windows J2534 PassThru driver found in Registry "
                "(HKLM\\SOFTWARE\\WOW6432Node\\PassThruSupport.04.04). "
                "Install your J2534 adapter driver and run `obd-mcp-setup`."
            ),
        )

    usb_root = Path("/sys/bus/usb/devices")
    detected_vid_pid: str | None = None
    description: str | None = None
    serial_number: str | None = None
    discovered_tty: str | None = None

    if usb_root.is_dir():
        for dev_dir in sorted(usb_root.iterdir()):
            vid = _read_sysfs_text(dev_dir / "idVendor")
            pid = _read_sysfs_text(dev_dir / "idProduct")
            if not vid or not pid:
                continue
            if vid.lower() == DREW_TECH_VID:
                pid_l = pid.lower()
                detected_vid_pid = f"{vid.lower()}:{pid_l}"
                manufacturer = _read_sysfs_text(dev_dir / "manufacturer") or "Drew Technologies"
                product = _read_sysfs_text(dev_dir / "product") or KNOWN_MONGOOSE_PIDS.get(
                    pid_l, "Mongoose J2534"
                )
                serial_number = _read_sysfs_text(dev_dir / "serial")
                description = f"{manufacturer} — {product} ({detected_vid_pid})"
                # Check child interface directories for bound ttyACM* device
                for tty_candidate in dev_dir.glob("*/tty/ttyACM*"):
                    discovered_tty = f"/dev/{tty_candidate.name}"
                    break
                break

    available_tty_acm = sorted(str(p) for p in Path("/dev").glob("ttyACM*"))

    serial_device = discovered_tty
    if serial_device is None and preferred_serial and Path(preferred_serial).exists():
        serial_device = preferred_serial

    serial_readable = False
    permission_hint: str | None = None
    if serial_device and Path(serial_device).exists():
        serial_readable = os.access(serial_device, os.R_OK | os.W_OK)
        if not serial_readable:
            permission_hint = (
                f"No read/write permission on {serial_device}. "
                "Add your Linux user to `dialout` (or `uucp` on Arch): "
                "`sudo usermod -aG dialout $USER` and re-login."
            )

    return UsbProbeResult(
        detected=detected_vid_pid is not None,
        vid_pid=detected_vid_pid,
        description=description,
        serial_number=serial_number,
        serial_device=serial_device,
        serial_readable=serial_readable,
        permission_hint=permission_hint,
        available_tty_acm=available_tty_acm,
    )
