# Linux Driver & Transport Setup (MongoosePro JLR `18e1:0104`)

On Linux, the Drew Technologies MongoosePro JLR (`18e1:0104`) binds automatically to the in-tree `cdc_acm` kernel driver and appears as `/dev/ttyACM0`.

This server supports both a **native Linux driver** (`j2534_native` / `socketcan`) and the **official 32-bit Windows J2534 DLL** (`j2534_dll_bridge`), selectable in `config/server.yaml`.

---

## Serial Port Permissions (Required Once)

Grant your user read/write access to `/dev/ttyACM0`:

```bash
ls -la /dev/ttyACM0
sudo usermod -aG dialout "$USER"   # Arch/Manjaro: use `uucp` instead of `dialout`
```

Log out and back in (or run `newgrp dialout`) for the group change to take effect.

---

## Option A: Native Linux Driver (`j2534_native` or `socketcan`)

Uses the open-source C++20 driver [dgcarr/Mongoose-USB-2-OBDII-Linux-Driver](https://github.com/dgcarr/Mongoose-USB-2-OBDII-Linux-Driver).
Supports raw CAN and 11-bit `ISO15765` on OBD II pins 6/14 (HS-CAN, 500 kbps). Pin-switched protocols (e.g. 125 kbps MS-CAN on pins 3/11) are not supported by this driver; `obd-mcp-server` automatically falls back to HS-CAN-only.

### Build the Driver

Install build tools:

```bash
# Debian / Ubuntu
sudo apt update && sudo apt install -y cmake build-essential pkg-config

# Arch / Manjaro
sudo pacman -S --needed cmake base-devel pkgconf

# Fedora
sudo dnf install -y cmake gcc-c++ make pkgconf-pkg-config
```

Clone and build outside this repository:

```bash
git clone https://github.com/dgcarr/Mongoose-USB-2-OBDII-Linux-Driver.git ~/src/mongoose-linux-driver
cd ~/src/mongoose-linux-driver
cmake -S . -B build && cmake --build build
```

Locate the compiled `.so` file:

```bash
find build -name "*.so"
```

### Configure `config/server.yaml`

```yaml
transport:
  backend: "j2534_native"
  j2534_native:
    library_path: "/home/<user>/src/mongoose-linux-driver/build/libj2534_mongoose.so"
    serial_device: "/dev/ttyACM0"
    device_name: null
    enable_ms_can: true
```

To use `mongoose-socketcan` instead, bring up `can0` with `mongoose-socketcan` and set `transport.backend: "socketcan"` with `socketcan.hs_can_interface: "can0"`.

### Desk Check

```bash
.venv/bin/obd-bench-check --backend j2534_native
```

Many MongoosePro JLR firmwares require 12 V on OBD pin 16 before opening CAN channels. On a desk without a vehicle, `ADAPTER_READY_NO_VEHICLE` (`vbatt_v: 0.0`) is expected.

---

## Option B: Windows 32-Bit J2534 DLL (`j2534_dll_bridge`)

Uses `scripts/j2534_win32_bridge.py` (Python standard library only, no third-party packages required inside Wine/Windows) to call the vendor's 32-bit DLL (`monpa432.dll`).

### Mode 1: Local Wine Subprocess (`wine_stdio`)

Initialize a 32-bit Wine prefix and map `/dev/ttyACM0` to `COM1`:

```bash
sudo apt install -y wine wine32
WINEARCH=win32 WINEPREFIX="$HOME/.wine-j2534" wineboot --init
ln -sf /dev/ttyACM0 "$HOME/.wine-j2534/dosdevices/com1"
```

Install 32-bit Windows Python (e.g. Python 3.11 32-bit) and the Mongoose J2534 DLL into that prefix, then configure `config/server.yaml`:

```yaml
transport:
  backend: "j2534_dll_bridge"
  j2534_dll_bridge:
    mode: "wine_stdio"
    dll_path: "C:\\Program Files\\Drew Technologies, Inc\\J2534\\MongoosePro JLR\\monpa432.dll"
    wine_binary: "wine"
    wine_prefix: "/home/<user>/.wine-j2534"
    win32_python: "C:\\Python311-32\\python.exe"
    bridge_script: "scripts/j2534_win32_bridge.py"
    enable_ms_can: true
```

If Wine USB/COM mapping fails for your DLL version, use Mode 2 below.

### Mode 2: Windows VM + TCP Bridge (`tcp`)

Pass USB device `18e1:0104` into a Windows VM with the official MongoosePro JLR driver and 32-bit Windows Python installed, then start the bridge inside Windows:

```powershell
py -3.11-32 scripts\j2534_win32_bridge.py --dll "C:\Program Files (x86)\Drew Technologies, Inc\J2534\MongoosePro JLR\monpa432.dll" --tcp 0.0.0.0:25340
```

Configure `config/server.yaml` on Linux:

```yaml
transport:
  backend: "j2534_dll_bridge"
  j2534_dll_bridge:
    mode: "tcp"
    dll_path: "C:\\Program Files (x86)\\Drew Technologies, Inc\\J2534\\MongoosePro JLR\\monpa432.dll"
    tcp_host: "127.0.0.1"   # or the Windows VM IP
    tcp_port: 25340
    enable_ms_can: true
```

---

## Switching Backends

Override `transport.backend` per command without editing `config/server.yaml`:

```bash
OBD_TRANSPORT_BACKEND=j2534_native .venv/bin/obd-bench-check --probe-ecus
OBD_TRANSPORT_BACKEND=j2534_dll_bridge .venv/bin/obd-bench-check --probe-ecus
OBD_TRANSPORT_BACKEND=socketcan .venv/bin/obd-bench-check --probe-ecus
OBD_TRANSPORT_BACKEND=mock .venv/bin/obd-bench-check --probe-ecus
```
