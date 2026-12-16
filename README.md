# OBD2-MCP

A [Model Context Protocol (MCP)](https://modelcontextprotocol.io) server that lets your AI assistant safely read fault codes, freeze frames, readiness monitors, and live sensor data from your car over OBD II and UDS.

- **Read-only by default:** Coding, writing, flashing, and security unlocks are permanently blocked.
- **Safe live recording:** Multi-signal logging is rate-limited and auto-throttled so it cannot flood your car's CAN bus.
- **Controlled diagnostic tests:** Whitelisted (`verified: true`) ECU actuator and routine tests (`0x2F` / `0x31`) require live precondition checks (stationary, battery voltage, engine state), explicit confirmation, and a server-side watchdog auto-stop.
- **Optional fault clearing:** Disabled by default. Can be enabled in your local config with mandatory confirmation and automatic fault backup.

## Requirements

- **Linux** or **Windows** (Python 3.11+, or [`uv`](https://docs.astral.sh/uv/) for one-command `uvx` launch)
- A supported OBD II adapter:
  - **J2534 PassThru** (tested on Linux with MongoosePro JLR `18e1:0104` via native `.so`; on Windows with any installed 32-bit J2534 PassThru driver via local `win32_stdio` bridge)
  - **SocketCAN** (`can0` on Linux)

## Installation

Download the repository (via `git clone https://github.com/DaveeeDev/OBD2-MCP.git` or GitHub **Code → Download ZIP** and extract it), then open a terminal (Linux) or PowerShell (Windows) inside the `OBD2-MCP` folder.

- **Windows prerequisites:** Install your J2534 adapter's official Windows driver and 32-bit Python 3.11+ (needed to load 32-bit J2534 vendor DLLs).
- **Linux prerequisites:** See [docs/LINUX_DRIVER_SETUP.md](docs/LINUX_DRIVER_SETUP.md) for `libmongoose_j2534.so`, `mongoose-socketcan`, or serial permissions.

### Option 1: Quick Setup with `uvx` (Recommended)

Install [`uv`](https://docs.astral.sh/uv/) if you do not have it yet, then run setup and the desk check:

```bash
uvx --from . obd-mcp-setup --uvx
uvx --from . obd-bench-check
```

`obd-mcp-setup` detects your OS and installed drivers (Windows Registry `PassThruSupport.04.04` or Linux native `.so` / SocketCAN), writes `config/server.yaml` with safe read-only defaults, and prints the ready-to-paste MCP client config:

```json
{
  "mcpServers": {
    "obd2": {
      "command": "uvx",
      "args": [
        "--from",
        "git+https://github.com/DaveeeDev/OBD2-MCP.git",
        "obd-mcp-server",
        "--config",
        "/path/to/OBD2-MCP/config/server.yaml"
      ]
    }
  }
}
```

### Option 2: Manual Setup with `.venv`

#### Linux

```bash
python3 -m venv .venv
.venv/bin/pip install -e .
.venv/bin/obd-mcp-setup
.venv/bin/obd-bench-check
```

#### Windows (PowerShell)

```powershell
python -m venv .venv
.\.venv\Scripts\pip install -e .
.\.venv\Scripts\obd-mcp-setup
.\.venv\Scripts\obd-bench-check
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
