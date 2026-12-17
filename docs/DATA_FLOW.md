# OBD2-MCP Data & Control Flow

This document provides an abstracted, block-level overview of what enters the system, how each layer transforms or guards it, and what comes out — covering both the Rust workspace (`crates/`) and the shared YAML profile/config structure.

---

## 1. Startup & Initialization Flow

When `obd-mcp serve` (or `bench-check`) starts, configuration files and declarative YAML profiles are validated once and assembled into the `DiagnosticService` runtime.

```mermaid
flowchart LR
    subgraph Inputs ["Local Files & Environment"]
        CFG["config/server.yaml<br/>+ ENV overrides"]
        VEH["profiles/vehicles/*.yaml"]
        BASE["profiles/base/obd2_generic.yaml"]
        PLAT["profiles/platforms/*.yaml"]
        ECUS["profiles/ecus/**/*.yaml"]
    end

    subgraph Loader ["Configuration & Profile Engine (obd-types + obd-core)"]
        CFGLOAD["load_server_config()"]
        PROFLOAD["load_vehicle_profile()<br/>(strict schema validation)"]
        BUILD["build_runtime()"]
    end

    subgraph Runtime ["Assembled Runtime"]
        FW["SafetyFirewall<br/>(hardcoded default-deny)"]
        TR["TransportAdapter<br/>(Mock / J2534 / SocketCAN / ELM327)"]
        SVC["DiagnosticService<br/>(single core facade)"]
        MCP["ObdMcpServer (rmcp)<br/>stdio or Streamable HTTP"]
    end

    CFG --> CFGLOAD --> BUILD
    VEH --> PROFLOAD
    BASE --> PROFLOAD
    PLAT --> PROFLOAD
    ECUS --> PROFLOAD
    PROFLOAD --> BUILD

    BUILD --> FW --> SVC
    BUILD --> TR --> SVC
    SVC --> MCP
```

---

## 2. Read-Only Request & Control Flow (Tier 0)

Every read request from an AI assistant follows a strict top-down pipeline. **No layer can bypass `SafetyFirewall`.**

```mermaid
flowchart TD
    LLM["MCP Client / LLM<br/>(VS Code, Claude Desktop, HTTP)"]
    CLI["obd-cli (rmcp)<br/>JSON-RPC -> Typed Parameters"]
    SVC["DiagnosticService<br/>(obd-core facade)"]

    subgraph CoreModules ["Specialized Core Modules"]
        DTC["dtc_service<br/>DTCs, Freeze Frame, Readiness"]
        REC["recorder<br/>Snapshots, TokenBucket, CSV"]
        DISC["discovery<br/>ECU & DID Range Scans"]
    end

    PROTO["obd-protocol<br/>Obd2Client / UdsClient<br/>(builds raw SAE J1979 / ISO 14229 frames)"]
    FW{"SafetyFirewall<br/>(obd-safety)<br/>Hardcoded Allowlist?"}
    BLOCK["Reject: ObdError::SafetyBlocked<br/>+ Audit Entry"]
    TR["TransportAdapter<br/>IsoTpRequest -> CAN / Mock -> IsoTpResponse"]
    DEC["Decoders & Envelopes<br/>NRC Check + ScalingSpec + SafetyEnvelope"]
    AUDIT["logs/audit.jsonl"]

    LLM -->|"MCP tool call"| CLI
    CLI --> SVC
    SVC --> DTC & REC & DISC
    DTC & REC & DISC --> PROTO
    PROTO --> FW
    FW -->|"Blocked (Coding / Flash / Unknown SID)"| BLOCK --> CLI
    FW -->|"Allowed (Tier 0)"| TR
    TR -->|"Raw bytes + latency"| DEC
    DEC --> AUDIT
    DEC -->|"Structured JSON + safety envelope"| CLI
    CLI -->|"JSON-RPC response"| LLM
```

---

## 3. Two-Phase Safety Flow (Tier-1 Active Tests & Opt-In DTC Clear)

State-changing operations (`0x2F` actuator tests, `0x31` routines, and opt-in `0x04`/`0x14` DTC clearing) require a **two-step handshake** with live safety checks and server-side automatic cleanup.

```mermaid
flowchart TD
    LLM["MCP Client / LLM"]
    P1["Phase 1: prepare_*<br/>- Check verified: true / config opt-in<br/>- Read live RPM, Speed, VBatt"]
    GATE["ConfirmationGate<br/>Issues single-use TTL token"]
    USER["Human User<br/>Reads safety.user_warning & confirms"]
    P2["Phase 2: execute_diagnostic_action / clear_dtcs<br/>- Re-check live preconditions<br/>- Consume single-use token"]

    subgraph SideEffects ["Protected Execution"]
        BKP["DTC Clear Path:<br/>Write mandatory backups/*.json<br/>then send 0x14 / 0x04"]
        ACT["Tier-1 Path:<br/>0x10 0x03 Extended Session<br/>-> 0x2F / 0x31 Activation"]
        WD["ActiveTestRegistry Watchdog<br/>Auto-stop timer thread"]
    end

    STOP["Cleanup (manual stop, emergency_stop_all, or timeout)<br/>ReturnControlToECU (0x2F 0x00) / StopRoutine (0x31 0x02)<br/>+ Default Session (0x10 0x01)"]

    LLM --> P1 --> GATE
    GATE -->|"token + safety warning"| LLM
    LLM --> USER -->|"Explicit confirmation"| LLM
    LLM -->|"execute with token"| P2
    P2 --> BKP
    P2 --> ACT --> WD --> STOP
```

---

## 4. Abstract Input / Output Matrix

| Block | Inputs | Outputs | Side Effects / Files |
| :--- | :--- | :--- | :--- |
| **`obd-types`** | `config/server.yaml`, ENV vars, `profiles/**/*.yaml`, raw byte slices | Validated `ServerConfig`, `VehicleProfile`, `SignalValue`, `ObdError` | None (pure in-memory) |
| **`obd-safety`** | Outbound OBD II / UDS byte payloads, confirmation tokens | Allow/Block decision, `IssuedToken`, `SafetyEnvelope` | None (pure in-memory) |
| **`obd-protocol`** | `EcuAddress`, PID/DID/DTC requests, `TransportAdapter` | `ObdPidResponse`, `UdsDidResponse`, `RawUdsDtcRecord`, parsed headers | Bus traffic via `TransportAdapter` (only after `SafetyFirewall`) |
| **`obd-core`** | High-level diagnostic requests (`read_dtcs`, `record_signals`, `add_ecu_signals`, Tier-1 actions) | Structured JSON payloads with decoded values, stats, and `safety` envelopes | `recordings/*.csv` + `.meta.json`, `backups/*.json`, `logs/audit.jsonl`, `logs/vehicle_context.yaml`, edited `profiles/ecus/` & `profiles/platforms/` (never `profiles/base/`) |
| **`obd-cli`** | CLI args (`serve`, `bench-check`, `setup`), MCP JSON-RPC (`stdin` / HTTP `/mcp`) | Terminal summaries, generated `config/server.yaml`, MCP JSON-RPC responses (`stdout` / HTTP) | `config/server.yaml` (in `setup` only); diagnostic logs strictly to `stderr` |
