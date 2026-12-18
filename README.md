# OBD2-MCP [![M8ven Score](https://m8ven.ai/badge/mcp/daveeedev-obd2-mcp-zc9awv?v=72e6d3be3196f4cfa5fa311f1dd107d0)](https://m8ven.ai/mcp/daveeedev-obd2-mcp-zc9awv?s=readme)

A [Model Context Protocol (MCP)](https://modelcontextprotocol.io) server that lets your AI assistant safely read fault codes, freeze frames, readiness monitors, and live sensor data from your car over OBD II and UDS.

- **Read-only by default:** Coding, writing, flashing, and security unlocks are permanently blocked.
- **Safe live recording:** Multi-signal logging is rate-limited and auto-throttled so it cannot flood your car's CAN bus.
- **Controlled diagnostic tests:** Whitelisted (`verified: true`) ECU actuator and routine tests (`0x2F` / `0x31`) require live precondition checks (stationary, battery voltage, engine state), explicit confirmation, and a server-side watchdog auto-stop.
- **Optional fault clearing:** Disabled by default. Can be enabled in your local config with mandatory confirmation and automatic fault backup.

## Requirements

- **Linux** or **Windows** (Quick Setup handles `uv` and Python automatically; manual `.venv` setup requires Python 3.11+)
- A supported OBD II adapter and driver:
  - **J2534 PassThru** (tested on Linux with MongoosePro JLR `18e1:0104` via native `.so`; on Windows with any installed 32-bit J2534 PassThru driver)
  - **SocketCAN** (`can0` on Linux)

## Installation

1. **Download:** On GitHub, click **Code → Download ZIP** and extract the folder (or run `git clone https://github.com/DaveeeDev/OBD2-MCP.git`).
2. **Adapter driver:**
   - **Windows:** Install your J2534 adapter's official Windows driver. *(A 32-bit Python runtime is needed for 32-bit J2534 DLLs; Quick Setup installs it automatically via `uv`.)*
   - **Linux:** See [docs/LINUX_DRIVER_SETUP.md](docs/LINUX_DRIVER_SETUP.md) for `libmongoose_j2534.so`, `mongoose-socketcan`, or serial permissions.

### Option 1: Quick Setup (Recommended)

- **Windows:** Double-click `install.bat` inside the extracted folder.
- **Linux:** Open a terminal in the folder and run `./install.sh`.

The installer sets up everything automatically, detects your adapter/driver, writes `config/server.yaml` with safe read-only defaults, runs a quick desk check, and prints the JSON block to paste into your MCP client config.

### Option 2: Manual Setup (`uvx` or `.venv`)

Open PowerShell (Windows) or a terminal (Linux) inside the `OBD2-MCP` folder, then run one of the following:

#### With `uvx` (Linux & Windows)

```bash
uvx --from . obd-mcp-setup --uvx
uvx --from . obd-bench-check --short
```

#### With `.venv` on Linux

```bash
python3 -m venv .venv
.venv/bin/pip install -e .
.venv/bin/obd-mcp-setup
.venv/bin/obd-bench-check --short
```

#### With `.venv` on Windows (PowerShell)

```powershell
python -m venv .venv
.\.venv\Scripts\pip install -e .
.\.venv\Scripts\obd-mcp-setup
.\.venv\Scripts\obd-bench-check --short
```

`obd-mcp-setup` lists installed Windows J2534 drivers from the Registry and configures `mode: "win32_stdio"` (a local 32-bit subprocess over stdin/stdout — no Wine and no open TCP ports).

#### Connect to Your MCP Client (`.venv`)

Add the server to your MCP client config (VS Code `.vscode/mcp.json`, Claude Desktop, Antigravity, Cursor, etc.):

```json
{
  "mcpServers": {
    "obd2": {
      "command": "/path/to/OBD2-MCP/.venv/bin/obd-mcp-server",
      "args": ["--config", "/path/to/OBD2-MCP/config/server.yaml"]
    }
  }
}
```

*(On Windows, use `C:\path\to\OBD2-MCP\.venv\Scripts\obd-mcp-server.exe` and `C:\path\to\OBD2-MCP\config\server.yaml` — escape backslashes as `\\` inside JSON — or use the `uvx` config printed by `obd-mcp-setup`.)*

## Getting Started

1. **Plug into the car:** Connect the adapter to your car's OBD II port and turn **ignition ON** (or start the engine for live driving data).
2. **Start a guided session:** Open a new chat in your MCP client and invoke the `start_diagnosis` prompt (or ask: *"Check my OBD connection and vehicle context."*).
   - If this is your first session, the assistant asks for make, model, model year, engine, and transmission, then saves them in `config/vehicle_context.yaml`.
   - If no matching vehicle profile exists yet, it offers to scan your car's modules (`discover_ecus`) and save a profile under `profiles/platforms/<make_platform>/` and `profiles/vehicles/<profile>.yaml` (`save_discovered_profile`).
3. **Run diagnostics:** Once connected, ask naturally in chat, for example:
   - *"Read all fault codes, freeze frames, and emissions readiness monitors."*
   - *"Show available live signals and read coolant temperature, RPM, and battery voltage."*
   - *"Record RPM, vehicle speed, rail pressure, and EGR error for 30 seconds while I brake from 50 km/h, then inspect the stall window."*
   - *"Scan UDS DIDs in section `0xF180..0xF1FF` and add verified signals to the ECU profile."*
   - *"List available actuator tests for this vehicle and run a verified test safely."*

> **Safety note:** Never look at or operate your laptop while driving. Use a passenger or start a timed recording while stationary before driving.

See [PLAN.md](PLAN.md) for current feature status, live-tested functionality, and upcoming milestones. Your local `config/server.yaml`, `config/vehicle_context.yaml`, `logs/`, `recordings/`, and `backups/` are gitignored so private vehicle data stays on your machine.

## License

Licensed under [GPL-3.0](LICENSE). Building a commercial/closed-source app? Contact me via [GitHub Issues](https://github.com/DaveeeDev/OBD2-MCP/issues) for a commercial license.
