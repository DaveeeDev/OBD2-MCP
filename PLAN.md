# Project Plan (`PLAN.md`)

Development roadmap, current status, and hardware verification checklist for `OBD2-MCP`.

---

## Phase 0 — Foundation & Safety Architecture (Done)

- [x] Python 3.11+ package layout (`FastMCP`, `pydantic` v2, `ruff`, `mypy --strict`, `pytest`)
- [x] Hardcoded default-deny protocol firewall (`src/obd_mcp/safety/firewall.py`) permanently blocking coding, writing, flashing, `SecurityAccess`, `ECUReset`, `ProgrammingSession`, and unknown service IDs
- [x] Single-use TTL confirmation token gate and mandatory `safety` warning envelope
- [x] Declarative YAML vehicle profile engine (`base/` -> `platforms/` -> `vehicles/`) with Pydantic validation and code-free `ScalingSpec` decoding
- [x] Layered transport abstraction (`TransportAdapter`): native Linux J2534 (`.so`), Windows 32-bit J2534 DLL bridge (`win32_stdio`, Wine `wine_stdio` & VM `tcp`), and Linux SocketCAN (`AF_CAN` + software ISO-TP)
- [x] JSONL audit logging (`logs/audit.jsonl`) and strict gitignore separation for personal data (`config/server.yaml`, `config/vehicle_context.yaml`, `logs/`, `recordings/`, `backups/`)

---

## Phase 1 — Read-Only OBD II / UDS MVP & Auto-Discovery (Done)

- [x] Adapter, setup & USB/Registry diagnostics (`obd-mcp-setup` wizard, `uvx` packaging, `get_connection_status`, `obd-bench-check`, Linux sysfs `18e1:*` & `/dev/ttyACM*` probe, Windows `PassThruSupport.04.04` Registry discovery, automatic connection retry)
- [x] ECU listing, live reachability probing, and identification (`list_ecus`, `read_ecu_info` incl. `0xF180` boot SW & `0xF18C` serial number, live supported OBD II PID discovery)
- [x] Fault memory reading (`read_dtcs` with OBD II `0x03`/`0x07`/`0x0A` + UDS `0x19 0x02`, status mask `0x2F` filtering non-fault `0x40`/`0x50` entries, optional `deduplicate=True`)
- [x] Built-in SAE J2012 DTC fallback table and ISO 14229-1 Annex D Failure Type Byte (FTB) decoder (`src/obd_mcp/protocol/dtc_standard.py`)
- [x] Freeze frames & UDS DTC details (`read_freeze_frame` Mode `0x02`, `read_uds_dtc_details` UDS `0x19 0x04` snapshots & `0x19 0x06` extended data with structured `parsed` output)
- [x] OBD II readiness monitors, MIL status & clear counters (`read_obd_readiness`, PIDs `0x01`, `0x21`, `0x30`, `0x31`, `0x45`, `0x46`, `0x4C`, plus `ignition_type_bit_raw` & `ignition_type_note`)
- [x] Live snapshots & bus-safe time-series recording (`read_snapshot`, `record_signals` with hardcoded caps 10 Hz HS-CAN / 5 Hz MS-CAN, 120 s, 12 signals, token bucket, auto-backoff; `query_recording` time-window slicing with `clamped` & `max_points_applied`; `list_available_signals` defaulting to `include_unverified=False`)
- [x] Read-only UDS DID inspection & section discovery (`read_uds_did`, bus-safe `discover_uds_dids` max 256 DIDs/call, `ScalingSpec` up to 512-byte blocks)
- [x] Safe ECU auto-discovery (`discover_ecus` with J2534 hardware filter eviction, multi-`rx_offsets`, and optional 29-bit CAN support)
- [x] Live profile editing & hot-reload (`add_ecu_signal`, `add_ecu_signals_batch` up to 256 signals, `add_ecu_identification_did`, `add_platform_dtcs` directly in `platform.yaml`, `save_discovered_profile`, `switch_vehicle_profile`, `list_vehicle_profiles`)
- [x] Persistent lean vehicle context (`get_vehicle_context`, `update_vehicle_context`) and guided MCP start prompt (`start_diagnosis`)
- [x] Opt-in two-step DTC clearing (`prepare_clear_dtcs` -> `clear_dtcs`) with automatic DTC + freeze-frame backup (disabled by default)

---

## Phase 2 — Hardware & Boundary Verification (Core Verified)

Live hardware checks performed using `j2534_native` (`libmongoose_j2534.so`, MongoosePro JLR `18e1:0104`, HS-CAN 500 kbps & MS-CAN 125 kbps), `socketcan` (`mongoose-socketcan`), and Windows `j2534_dll_bridge` (`win32_stdio`):

- [x] `get_connection_status` (USB detection, `VBatt` readout, HS-CAN active, clean HS-CAN-only degradation when MS-CAN unsupported)
- [x] `discover_ecus(bus="hs_can")` (full 11-bit scan with J2534 hardware filter eviction)
- [x] `read_ecu_info` (UDS identification DIDs + supported OBD II PID discovery)
- [x] `read_dtcs` & `read_freeze_frame` (OBD II + UDS `0x19 0x02` with `0x2F` status mask)
- [x] `read_snapshot`, `record_signals` (65 s, 8 signals, 130 samples, automatic bus-budget clamping `5 Hz -> 2.01 Hz`, 0 backoff events), and `query_recording`
- [x] `save_discovered_profile` (platform-aware profile generation under `profiles/platforms/` and `profiles/vehicles/`)
- [x] `record_signals` hard limits on hardware (sustained 10 Hz polling, 120 s max duration, 12 signals max / 13 rejected)
- [ ] `record_signals` live `NRC 0x21` / latency auto-backoff verification
- [x] `read_uds_dtc_details` (`0x19 0x04` / `0x19 0x06`), `read_obd_readiness`, `read_uds_did` (`0x22`), and `read_dtcs(deduplicate=True)`
- [x] `discover_uds_dids` (bounded section scan with token bucket) and `switch_vehicle_profile`
- [x] `add_ecu_signal` live profile persistence & query verification (22 UDS signals added & verified via `read_snapshot` across 5 ECUs)
- [x] `add_ecu_signals_batch`, `add_ecu_identification_did`, and `add_platform_dtcs` live hardware verification
- [x] `discover_ecus` extended modes (29-bit CAN `extended_addressing=True` and alternative `rx_offsets`)
- [ ] `j2534_dll_bridge` (`mode: "win32_stdio"` on Windows + MS-CAN pins 3/11 at 125 kbps verified; `mode: "wine_stdio"` and `mode: "tcp"` via Windows VM pending)
- [x] `socketcan` (`can0` via `mongoose-socketcan`)
- [x] `prepare_clear_dtcs` / `clear_dtcs` (`safety.allow_clear_dtcs: true` opt-in flow with pre-clear DTC + freeze-frame backup)
- [x] `--transport http` (streamable HTTP mode) and `OBD_TRANSPORT_BACKEND` / `OBD_VEHICLE_PROFILE` env overrides

---

## Phase 3 — Tier-1 Active Diagnostic / Actuator Tests (In Progress)

- [x] Profile-whitelisted actuator & routine definitions (`0x2F InputOutputControlByIdentifier`, `0x31 RoutineControl`) requiring `verified: true`
- [x] `ActiveTestRegistry` tracking two-phase activate/deactivate sessions (max 1 active test per ECU)
- [x] Mandatory live precondition checks before execution (RPM, vehicle speed = 0, minimum `VBatt`)
- [x] Server-side hardware watchdog timeout enforcing automatic `ReturnControlToECU` / `StopRoutine` + return to Default Session (`0x10 0x01`)
- [x] `list_diagnostic_actions`, `prepare_diagnostic_action`, `execute_diagnostic_action`, `stop_diagnostic_action`, and `emergency_stop_all` MCP tools
- [ ] `list_diagnostic_actions` & `prepare_diagnostic_action` on hardware (live precondition checks rejecting engine-running state and unverified actions)
- [ ] `execute_diagnostic_action` + `stop_diagnostic_action` on hardware with a verified `0x2F` / `0x31` profile entry (verifying `ReturnControlToECU` / `StopRoutine` + return to Default Session `0x10 0x01`)
- [ ] Hardware watchdog auto-stop & `emergency_stop_all` verification on live ECU (confirming automatic cleanup on timeout and immediate abort)

---

## Phase 4 — Upstream Driver & MS-CAN Verification (Awaiting Upstream Merge)

- [x] Upstream PR to `dgcarr/Mongoose-USB-2-OBDII-Linux-Driver` adding J2534-2 pin switching (`CAN_PS`/`ISO15765_PS` + `J1962_PINS` + `mongoose-socketcan --pins`) for native Linux MS-CAN support *(opened, awaiting merge — implemented & tested on `DaveeeDev/Mongoose-USB-2-OBDII-Linux-Driver` `feat/ms-can-pin-switching`)*
- [x] Verify MS-CAN modules once native or bridged MS-CAN is active (verified on 2007 Volvo V70 P3 across all 9 MS-CAN ECUs via `j2534_native`, `j2534_dll_bridge` `win32_stdio`, and `dim`/`ccm` via `socketcan` `mongoose-socketcan --pins 3,11`)

---

## Phase 6 — Rust Port Roadmap (In Progress)

Developed on a dedicated branch (`feat/rust-port`) while keeping the Python `main` branch stable until live-vehicle verification passes:

- [x] **Stage 1 (Offline Core):** Cargo workspace (`obd-types`, `obd-safety`, `obd-protocol`, `obd-core`), `serde` YAML profile/config parity, ported `SafetyFirewall` + negative security tests, DTC/FTB/scaling decoders, and `MockVehicleTransport`
- [x] **Stage 2 (Server, Recorder & CLI):** `rmcp` 3.15 (`tokio` + `axum`) MCP server (`stdio` & Streamable HTTP) matching existing tool schemas and `ToolAnnotations`, `SignalRecorder` + `ActiveTestRegistry` watchdog, single `obd-mcp` binary (`serve`, `bench-check`, `setup`), and end-to-end integration test suites
- [ ] **Stage 3 (Hardware Transports & Cutover):**
  - [x] Rich `AdapterCapabilities` capability map & thread-safe `SwappableTransport` hot-swap seam (`obd-types`, `obd-core`)
  - [x] `obd-transport-socketcan` crate (Linux `AF_CAN` raw sockets, software ISO-TP SF/MF/FC, 29-bit CAN, ISO-TP `N_TA`/`N_SA` extended addressing, UDS NRC `0x78` pending, raw CAN)
  - [x] `obd-transport-j2534` crate (native `.so`/`.dll` via `libloading`, MS-CAN J2534-2 pin switching 3/11, Linux USB sysfs & Windows Registry `PassThruSupport.04.04` probing, plus `win32_stdio`/`wine_stdio`/`tcp` DLL bridge compatibility)
  - [x] Wired all hardware backends into `obd-mcp` CLI (`serve`, `bench-check`, `setup`)
  - [ ] Live-vehicle verification on Linux (`j2534_native` + `socketcan`) and Windows (`j2534_native` 32-bit / `j2534_dll_bridge`), then cut over `main` and installers (DoIP follows in Phase 7; ELM327/STN in Lookout)

---

## Phase 7 — Desktop UI & Extended Protocols (Planned — Post-Rust)

- [ ] **Windows Setup Wizard & Tray App (`.exe`):** Lightweight native Rust GUI (`egui`/`eframe` + `tray-icon` or `tauri`) for server start/stop, adapter & `VBatt` status, driver/profile selection, `allow_clear_dtcs` toggle, one-click MCP config copy, and a visible Emergency Stop button *(Linux remains CLI-only via `obd-mcp setup` + `install.sh`)*
- [ ] ISO 15765-2 extended addressing (`N_TA` byte) for gateway-routed ECUs (e.g. BMW F30 / F31 behind FEM / ZGW)
- [ ] DoIP (ISO 13400 / ENET) transport backend for Ethernet-connected vehicles
- [ ] Raw-CAN OEM protocol support (e.g. Volvo P2 29-bit D2 protocol) gated behind dedicated read-only `SafetyFirewall` rules

---

## Lookout / Future Ideas (Unscheduled)

Non-binding ideas parked outside the active roadmap:

- [ ] Optional OBDb importer (pending maintainer contact / license confirmation) to fetch & convert verified vehicle signals into `profiles/`
- [ ] Community-contributed vehicle and platform profiles under `profiles/platforms/` and `profiles/vehicles/`
- [ ] `elm327` / STN11xx / STN21xx transport backend (USB serial, Bluetooth, Wi-Fi TCP) with capability probing and graceful fallback on basic ELM clones
- [ ] **Android App:** Native Kotlin UI backed by the shared Rust core via `uniffi` for on-device BLE/Wi-Fi/USB-OTG diagnostics *(with optional future iOS SwiftUI target via `uniffi` + BLE/ENET-Wi-Fi)*
