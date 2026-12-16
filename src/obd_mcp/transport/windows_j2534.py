"""Windows SAE J2534-1/2 Registry driver discovery and 32-bit Python locator."""

from __future__ import annotations

import os
import shutil
import struct
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True, slots=True)
class WindowsJ2534Driver:
    """Metadata for a J2534 PassThru driver registered in the Windows Registry."""

    name: str
    vendor: str
    function_library: str
    arch: str
    iso15765_supported: bool
    can_supported: bool
    exists_on_disk: bool


def discover_windows_j2534_drivers() -> list[WindowsJ2534Driver]:
    """Enumerate installed J2534 PassThru drivers from Windows Registry (returns [] on non-Windows)."""
    if sys.platform != "win32":
        return []

    import winreg

    roots: list[tuple[str, str]] = [
        (r"SOFTWARE\WOW6432Node\PassThruSupport.04.04", "32bit"),
        (r"SOFTWARE\PassThruSupport.04.04", "64bit"),
    ]
    seen_paths: set[str] = set()
    drivers: list[WindowsJ2534Driver] = []

    for subkey_path, arch in roots:
        try:
            root_key = winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, subkey_path)
        except OSError:
            continue

        with root_key:
            idx = 0
            while True:
                try:
                    driver_key_name = winreg.EnumKey(root_key, idx)
                except OSError:
                    break
                idx += 1
                try:
                    drv_key = winreg.OpenKey(root_key, driver_key_name)
                except OSError:
                    continue
                with drv_key:
                    name = _read_reg_str(drv_key, "Name") or driver_key_name
                    vendor = _read_reg_str(drv_key, "Vendor") or "Unknown"
                    dll_path = _read_reg_str(drv_key, "FunctionLibrary") or ""
                    if not dll_path:
                        continue
                    norm_path = os.path.normcase(os.path.normpath(dll_path))
                    if norm_path in seen_paths:
                        continue
                    seen_paths.add(norm_path)
                    iso15765 = _read_reg_int(drv_key, "ISO15765") == 1
                    can = _read_reg_int(drv_key, "CAN") == 1
                    drivers.append(
                        WindowsJ2534Driver(
                            name=name,
                            vendor=vendor,
                            function_library=dll_path,
                            arch=arch,
                            iso15765_supported=iso15765,
                            can_supported=can,
                            exists_on_disk=Path(dll_path).is_file(),
                        )
                    )

    # Prefer existing ISO 15765-capable drivers first
    drivers.sort(key=lambda d: (not d.exists_on_disk, not d.iso15765_supported, d.name.lower()))
    return drivers


def _read_reg_str(key: object, value_name: str) -> str | None:
    if sys.platform != "win32":
        return None
    import winreg

    try:
        val, _ = winreg.QueryValueEx(key, value_name)
        return str(val).strip() if val is not None else None
    except OSError:
        return None


def _read_reg_int(key: object, value_name: str) -> int:
    if sys.platform != "win32":
        return 0
    import winreg

    try:
        val, _ = winreg.QueryValueEx(key, value_name)
        return int(val)
    except (OSError, ValueError, TypeError):
        return 0


def find_default_windows_j2534_dll() -> str | None:
    """Return the first existing J2534 FunctionLibrary DLL path from the Windows Registry."""
    for drv in discover_windows_j2534_drivers():
        if drv.exists_on_disk:
            return drv.function_library
    return None


def _probe_python_cmd(cmd: list[str]) -> str | None:
    """Run a candidate Python command to verify it exists and resolves to a 32-bit executable."""
    try:
        proc = subprocess.run(
            [*cmd, "-c", "import struct, sys; print(struct.calcsize('P') * 8); print(sys.executable)"],
            capture_output=True,
            text=True,
            timeout=5,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if proc.returncode != 0:
        return None
    lines = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
    if len(lines) >= 2 and lines[0] == "32" and Path(lines[1]).is_file():
        return lines[1]
    return None


def find_win32_python_executable(configured: str | None = None) -> str | None:
    """Locate a verified 32-bit Windows Python executable for loading 32-bit J2534 DLLs."""
    if configured:
        cfg_path = Path(configured)
        if cfg_path.name.lower() not in ("py", "py.exe") and cfg_path.is_file():
            verified = _probe_python_cmd([str(cfg_path)])
            if verified:
                return verified
    if sys.platform == "win32" and struct.calcsize("P") == 4:
        return sys.executable

    candidates: list[Path] = []
    local_app = os.environ.get("LOCALAPPDATA")
    if local_app:
        py_base = Path(local_app) / "Programs" / "Python"
        if py_base.is_dir():
            candidates.extend(sorted(py_base.glob("Python*-32/python.exe"), reverse=True))
    candidates.extend(sorted(Path("C:/").glob("Python*-32/python.exe"), reverse=True))
    for cand in candidates:
        if cand.is_file():
            verified = _probe_python_cmd([str(cand)])
            if verified:
                return verified

    py_launcher = shutil.which("py")
    if py_launcher:
        verified = _probe_python_cmd([py_launcher, "-3-32"])
        if verified:
            return verified

    uv_bin = shutil.which("uv")
    if uv_bin:
        for spec in ("3.12-x86", "3.11-x86", "3.13-x86"):
            try:
                proc = subprocess.run(
                    [uv_bin, "python", "find", spec],
                    capture_output=True,
                    text=True,
                    timeout=5,
                    check=False,
                )
            except (OSError, subprocess.SubprocessError):
                continue
            if proc.returncode == 0:
                found = proc.stdout.strip().splitlines()
                if found and Path(found[0].strip()).is_file():
                    return found[0].strip()

    return None
