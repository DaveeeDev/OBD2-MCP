# OBD2-MCP

A native Rust [Model Context Protocol (MCP)](https://modelcontextprotocol.io) server (`obd-mcp` v2.0.0) that lets your AI assistant safely read fault codes, freeze frames, readiness monitors, and live sensor data from your car over OBD II and UDS.

- **Read-only by default:** Coding, writing, flashing, and security unlocks are permanently blocked.
- **No-panic production build:** Strictly enforced at compile time (`unwrap`/`expect`/`panic`/unchecked indexing denied across all crates; `unsafe` isolated solely to FFI/socket transport boundaries).
- **Safe live recording:** Multi-signal logging is rate-limited and auto-throttled so it cannot flood your car's CAN bus.
- **Controlled diagnostic tests:** Whitelisted (`verified: true`) ECU actuator and routine tests (`0x2F` / `0x31`) require fail-closed live precondition checks (stationary, battery voltage, engine state), explicit confirmation, atomic ECU slot locking, and a server-side watchdog auto-stop.
- **Optional fault clearing:** Disabled by default. Can be enabled in your local `config/server.yaml` with mandatory confirmation and automatic pre-clear fault backup.

## Requirements

- **Rust toolchain** (1.88+, edition 2024) — to build from source (`cargo build --release`)
- **Linux** or **Windows**
- A supported OBD II adapter and driver:
  - **J2534 PassThru** (Linux: native `.so`; Windows: official J2534 `.dll` matching your binary architecture — build 32-bit `i686-pc-windows-msvc` for 32-bit DLLs)
  - **SocketCAN** (`can0` / `vcan0` on Linux)

## Build & Setup

This repository targets power users and developers who build the single `obd-mcp` binary from source and configure it once via wizard or directly in YAML.

### 1. Clone & Build

```bash
git clone https://github.com/DaveeeDev/OBD2-MCP.git
cd OBD2-MCP
cargo build --release --bin obd-mcp
```

*(On Linux, see [docs/LINUX_DRIVER_SETUP.md](docs/LINUX_DRIVER_SETUP.md) for `libmongoose_j2534.so`, `mongoose-socketcan`, and serial device permissions. On Windows, install your J2534 adapter driver; for 32-bit PassThru DLLs, build with `rustup target add i686-pc-windows-msvc` and `cargo build --release --target i686-pc-windows-msvc --bin obd-mcp`.)*

### 2. One-Time Configuration

Run the guided wizard to generate `config/server.yaml` and print the JSON snippet for your MCP client:

```bash
./target/release/obd-mcp setup
```

Or copy [config/server.example.yaml](config/server.example.yaml) to `config/server.yaml` and edit it directly:

- `transport.backend`: `j2534_native`, `socketcan` or `j2534_dll_bridge`
- `vehicle.profile`: path to your active vehicle profile under `profiles/vehicles/` (preset)
- `safety.allow_clear_dtcs`: `false` by default (can only be toggled locally in YAML, never via MCP)

### 3. Verify Adapter & Profile

```bash
./target/release/obd-mcp bench-check --short --probe-ecus
```

### 4. Connect to Your MCP Client

Paste the JSON snippet printed by `obd-mcp setup` into your MCP client config (VS Code `.vscode/mcp.json`, Claude Desktop, Antigravity, Cursor, etc.):

```json
{
  "servers": {
    "obd2": {
      "command": "/path/to/OBD2-MCP/target/release/obd-mcp",
      "args": [
        "serve",
        "--config",
        "/path/to/OBD2-MCP/config/server.yaml"
      ]
    }
  }
}
```

## Getting Started

1. **Plug into the car:** Connect the adapter to your car's OBD II port and turn **ignition ON** (or start the engine for live data).
2. **Choose your vehicle profile:** Either set `vehicle.profile` directly in `config/server.yaml` as your default preset, or let the LLM list and switch profiles at runtime (`list_vehicle_profiles` → `switch_vehicle_profile`).
3. **Start a guided session:** Open a new chat in your MCP client and invoke `start_diagnosis` (or ask: *"Check my OBD connection and vehicle context."*).
   - If no matching vehicle profile exists yet, the assistant can scan your car's ECUs (`discover_ecus`) and save a new profile under `profiles/platforms/` and `profiles/vehicles/` (`save_discovered_profile`).
4. **Run diagnostics:** Ask naturally in chat, for example:
   - *"Read all fault codes, freeze frames, and emissions readiness monitors."*
   - *"Show available live signals and read coolant temperature, RPM, and battery voltage."*
   - *"Record RPM, vehicle speed, rail pressure, and EGR error for 30 seconds while I brake from 50 km/h, then inspect the stall window."*
   - *"Scan UDS DIDs in section `0xF180..0xF1FF` and add verified signals to the ECU profile."*
   - *"List available actuator tests for this vehicle and run a verified test safely."*

> **Safety note:** Never look at or operate your laptop while driving. Use a passenger or start a timed recording while stationary before driving.

See [PLAN.md](PLAN.md) for current status and upcoming milestones (Windows tray/wizard `.exe` and extended protocols in Phase 7). Your local `config/server.yaml`, `config/vehicle_context.yaml`, `logs/`, `recordings/`, and `backups/` are gitignored so private vehicle data stays on your machine.

## License

Licensed under [GPL-3.0](LICENSE). Building a commercial/closed-source app? Contact me via [GitHub Issues](https://github.com/DaveeeDev/OBD2-MCP/issues) for a commercial license.
