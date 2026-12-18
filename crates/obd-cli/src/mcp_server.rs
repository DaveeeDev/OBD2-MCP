//! Official `rmcp` MCP server exposing the OBD2-MCP diagnostic tools and prompts
//! over both `stdio` and Streamable HTTP transports.

use std::net::IpAddr;
use std::sync::Arc;

use axum::Router;
use obd_core::{DiagnosticService, ReadDtcsOptions, VehicleContext};
use obd_types::{EcuDefinition, ObdError, Result as ObdResult};
use rmcp::handler::server::router::prompt::PromptRouter;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, GetPromptResult, Implementation, PromptMessage, Role,
    ServerCapabilities, ServerConfig as McpServerConfig,
};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{
    ServerHandler, ServiceExt, prompt, prompt_handler, prompt_router, tool, tool_handler,
    tool_router,
};
use serde_json::{Value, json};

use crate::mcp_params::{
    AddEcuIdentificationDidParams, AddEcuSignalParams, AddEcuSignalsBatchParams,
    AddPlatformDtcsParams, ClearDtcsParams, DiscoverEcusParams, DiscoverUdsDidsParams,
    EcuRequiredParams, ExecuteDiagnosticActionParams, ListDiagnosticActionsParams,
    ListSignalsParams, PrepareClearDtcsParams, PrepareDiagnosticActionParams, QueryRecordingParams,
    ReadDtcsParams, ReadFreezeFrameParams, ReadObdReadinessParams, ReadSnapshotParams,
    ReadUdsDidParams, ReadUdsDtcDetailsParams, RecordSignalsParams, SaveDiscoveredProfileParams,
    StartDiagnosisPromptParams, StopDiagnosticActionParams, SwitchProfileParams,
    UpdateVehicleContextParams,
};

const SERVER_INSTRUCTIONS: &str = "\
Vehicle OBD II & UDS Diagnostic MCP Server (read-only by default).
Coding, ECU writing, flashing, and SecurityAccess are permanently blocked.
Start every diagnosis with `get_connection_status`, `list_ecus`, and `read_dtcs`.
Never assume unverified signals or undocumented UDS DIDs.
For Tier-1 active tests (`prepare_diagnostic_action` -> `execute_diagnostic_action`), \
always obtain explicit human confirmation after presenting the safety warning.";

#[derive(Clone)]
pub struct ObdMcpServer {
    service: Arc<DiagnosticService>,
    tool_router: ToolRouter<Self>,
    prompt_router: PromptRouter<Self>,
}

impl ObdMcpServer {
    pub fn new(service: Arc<DiagnosticService>) -> Self {
        let mut tool_router = Self::tool_router();
        if !service.allow_clear_dtcs() {
            tool_router.remove_route("prepare_clear_dtcs");
            tool_router.remove_route("clear_dtcs");
        }
        let prompt_router = Self::prompt_router();
        Self {
            service,
            tool_router,
            prompt_router,
        }
    }

    #[cfg(test)]
    pub fn registered_tool_names(&self) -> Vec<String> {
        self.tool_router
            .list_all()
            .into_iter()
            .map(|t| t.name.into_owned())
            .collect()
    }
}

fn ok_json(val: &Value) -> CallToolResult {
    let text = serde_json::to_string_pretty(val).unwrap_or_else(|_| "{}".into());
    CallToolResult::success(vec![ContentBlock::text(text)])
}

fn to_tool_result(res: ObdResult<Value>) -> CallToolResult {
    match res {
        Ok(v) => ok_json(&v),
        Err(err) => {
            let payload = json!({
                "error": true,
                "code": err.code(),
                "message": err.to_string(),
            });
            let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| err.to_string());
            CallToolResult::error(vec![ContentBlock::text(text)])
        }
    }
}

async fn run_blocking<F>(f: F) -> CallToolResult
where
    F: FnOnce() -> ObdResult<Value> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(res) => to_tool_result(res),
        Err(join_err) => to_tool_result(Err(ObdError::Internal(format!(
            "Diagnostic worker task terminated unexpectedly: {join_err}"
        )))),
    }
}

async fn run_blocking_val<F>(f: F) -> CallToolResult
where
    F: FnOnce() -> Value + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(val) => ok_json(&val),
        Err(join_err) => to_tool_result(Err(ObdError::Internal(format!(
            "Diagnostic worker task terminated unexpectedly: {join_err}"
        )))),
    }
}

#[tool_router]
impl ObdMcpServer {
    // --- Connection & Vehicle Discovery (read-only) ---

    #[tool(
        description = "Check USB/CAN adapter status, battery voltage, vehicle responsiveness, active profile, and safety policy.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_connection_status(&self) -> CallToolResult {
        let svc = Arc::clone(&self.service);
        run_blocking_val(move || svc.get_connection_status()).await
    }

    #[tool(
        description = "List all ECUs configured in the active vehicle profile with CAN bus, TX/RX IDs, and signal counts.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn list_ecus(&self) -> CallToolResult {
        ok_json(&self.service.list_ecus())
    }

    #[tool(
        description = "List readable OBD II PIDs and UDS DIDs in the active vehicle profile (defaults to verified signals only).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn list_available_signals(
        &self,
        Parameters(p): Parameters<ListSignalsParams>,
    ) -> CallToolResult {
        to_tool_result(self.service.list_available_signals(
            p.ecu_id.as_deref(),
            p.category.as_deref(),
            p.include_unverified,
        ))
    }

    #[tool(
        description = "Read ECU identification DIDs (VIN, boot/SW/HW/serial numbers) and live supported OBD II PIDs.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn read_ecu_info(&self, Parameters(p): Parameters<EcuRequiredParams>) -> CallToolResult {
        to_tool_result(self.service.read_ecu_info(&p.ecu_id))
    }

    #[tool(
        description = "Read-only CAN bus ECU discovery via UDS TesterPresent (0x3E 0x00) supporting 11-bit (0x700..=0x7F7) and bounded 29-bit ranges.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn discover_ecus(&self, Parameters(p): Parameters<DiscoverEcusParams>) -> CallToolResult {
        let svc = Arc::clone(&self.service);
        run_blocking(move || {
            svc.discover_ecus(
                &p.bus,
                p.start_id,
                p.end_id,
                &p.rx_offsets,
                p.extended_addressing,
                p.timeout_ms,
            )
        })
        .await
    }

    #[tool(
        description = "Read a single UDS 0x22 Data Identifier from an ECU with optional declarative scaling.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn read_uds_did(&self, Parameters(p): Parameters<ReadUdsDidParams>) -> CallToolResult {
        let spec = match p.scaling {
            Some(s) => match s.into_spec() {
                Ok(v) => Some(v),
                Err(err) => return to_tool_result(Err(err)),
            },
            None => None,
        };
        let svc = Arc::clone(&self.service);
        run_blocking(move || svc.read_uds_did(&p.ecu_id, p.did, spec.as_ref())).await
    }

    #[tool(
        description = "Bounded read-only UDS 0x22 DID range discovery (max 256 DIDs per call, rate-limited).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn discover_uds_dids(
        &self,
        Parameters(p): Parameters<DiscoverUdsDidsParams>,
    ) -> CallToolResult {
        let svc = Arc::clone(&self.service);
        run_blocking(move || svc.discover_uds_dids(&p.ecu_id, p.start_did, p.end_did, p.timeout_ms))
            .await
    }

    // --- DTCs, Freeze Frame, Snapshots & Readiness (read-only) ---

    #[tool(
        description = "Read confirmed/pending/permanent OBD II DTCs and UDS 0x19 0x02 DTCs with status bits and Failure Type Byte decoding.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn read_dtcs(&self, Parameters(p): Parameters<ReadDtcsParams>) -> CallToolResult {
        let svc = Arc::clone(&self.service);
        run_blocking(move || {
            svc.read_dtcs(
                p.ecu_id.as_deref(),
                ReadDtcsOptions {
                    include_pending: p.include_pending,
                    include_permanent: p.include_permanent,
                    include_inactive: p.include_inactive,
                    deduplicate: p.deduplicate,
                },
            )
        })
        .await
    }

    #[tool(
        description = "Read OBD II Mode 0x02 freeze frame captured at the moment a fault code was stored.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn read_freeze_frame(
        &self,
        Parameters(p): Parameters<ReadFreezeFrameParams>,
    ) -> CallToolResult {
        to_tool_result(self.service.read_freeze_frame(&p.ecu_id, p.frame_number))
    }

    #[tool(
        description = "Read UDS 0x19 0x04 snapshot record and 0x19 0x06 extended data for a specific DTC.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn read_uds_dtc_details(
        &self,
        Parameters(p): Parameters<ReadUdsDtcDetailsParams>,
    ) -> CallToolResult {
        to_tool_result(self.service.read_uds_dtc_details(
            &p.ecu_id,
            &p.dtc_code,
            p.failure_type_byte,
            p.record_number,
        ))
    }

    #[tool(
        description = "Read OBD II Mode 0x01 PID 0x01 MIL status, confirmed DTC count, and emission readiness monitors.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn read_obd_readiness(
        &self,
        Parameters(p): Parameters<ReadObdReadinessParams>,
    ) -> CallToolResult {
        to_tool_result(self.service.read_obd_readiness(&p.ecu_id))
    }

    // --- Live Snapshots & Bus-Safe Recording (read-only) ---

    #[tool(
        description = "Read an instantaneous live snapshot of selected signals from an ECU.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn read_snapshot(&self, Parameters(p): Parameters<ReadSnapshotParams>) -> CallToolResult {
        to_tool_result(self.service.read_snapshot(&p.ecu_id, &p.signal_ids))
    }

    #[tool(
        description = "Record up to 12 live signals to CSV + metadata JSON under hard bus-load caps (HS-CAN <= 10 Hz, MS-CAN <= 5 Hz, max 120s).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn record_signals(
        &self,
        Parameters(p): Parameters<RecordSignalsParams>,
    ) -> CallToolResult {
        let svc = Arc::clone(&self.service);
        run_blocking(move || {
            svc.record_signals(&p.ecu_id, &p.signal_ids, p.duration_sec, p.sample_rate_hz)
        })
        .await
    }

    #[tool(
        description = "Query a bounded time window (max 500 downsampled points) from a saved recording.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn query_recording(&self, Parameters(p): Parameters<QueryRecordingParams>) -> CallToolResult {
        to_tool_result(self.service.query_recording(
            &p.recording_id,
            p.start_sec,
            p.end_sec,
            p.signals.as_deref(),
            p.max_points,
        ))
    }

    // --- Profile Management & Vehicle Context ---

    #[tool(
        description = "List all available vehicle YAML profiles under profiles/vehicles/.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn list_vehicle_profiles(&self) -> CallToolResult {
        to_tool_result(self.service.list_vehicle_profiles())
    }

    #[tool(
        description = "Hot-switch the active vehicle profile to another YAML file under profiles/vehicles/.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn switch_vehicle_profile(
        &self,
        Parameters(p): Parameters<SwitchProfileParams>,
    ) -> CallToolResult {
        to_tool_result(self.service.switch_vehicle_profile(&p.profile_path))
    }

    #[tool(
        description = "Save a newly discovered vehicle and ECU YAML profile bundle and activate it.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn save_discovered_profile(
        &self,
        Parameters(p): Parameters<SaveDiscoveredProfileParams>,
    ) -> CallToolResult {
        let ecus: Vec<EcuDefinition> = p.ecus.into_iter().map(Into::into).collect();
        to_tool_result(self.service.save_discovered_profile(
            &p.profile_id,
            &p.name,
            &p.make,
            &p.model,
            p.year,
            &p.engine_code,
            &p.platform_path,
            ecus,
            p.overwrite,
        ))
    }

    #[tool(
        description = "Add or update one UDS/OBD II signal definition in an ECU YAML file (never modifies profiles/base/).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn add_ecu_signal(&self, Parameters(p): Parameters<AddEcuSignalParams>) -> CallToolResult {
        let def = match p.signal.into_signal_def() {
            Ok(d) => d,
            Err(err) => return to_tool_result(Err(err)),
        };
        to_tool_result(
            self.service
                .add_ecu_signals(&p.ecu_id, vec![def], p.overwrite),
        )
    }

    #[tool(
        description = "Add or update up to 256 signals in an ECU YAML file in one atomic write and reload.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn add_ecu_signals_batch(
        &self,
        Parameters(p): Parameters<AddEcuSignalsBatchParams>,
    ) -> CallToolResult {
        let defs: ObdResult<Vec<_>> = p
            .signals
            .into_iter()
            .map(crate::mcp_params::AddSignalInput::into_signal_def)
            .collect();
        match defs {
            Ok(list) => to_tool_result(self.service.add_ecu_signals(&p.ecu_id, list, p.overwrite)),
            Err(err) => to_tool_result(Err(err)),
        }
    }

    #[tool(
        description = "Register a new identification DID (e.g. 0xF180, 0xF18C) on an ECU profile.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn add_ecu_identification_did(
        &self,
        Parameters(p): Parameters<AddEcuIdentificationDidParams>,
    ) -> CallToolResult {
        to_tool_result(self.service.add_ecu_identification_did(&p.ecu_id, p.did))
    }

    #[tool(
        description = "Add or update manufacturer DTC descriptions in the active platform YAML file.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn add_platform_dtcs(
        &self,
        Parameters(p): Parameters<AddPlatformDtcsParams>,
    ) -> CallToolResult {
        to_tool_result(self.service.add_platform_dtcs(&p.dtcs, p.overwrite))
    }

    #[tool(
        description = "Read persisted local vehicle context (mileage, service history, known issues, notes).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn get_vehicle_context(&self) -> CallToolResult {
        ok_json(&self.service.get_vehicle_context())
    }

    #[tool(
        description = "Update local vehicle context notes (stored locally under logs/vehicle_context.yaml).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn update_vehicle_context(
        &self,
        Parameters(p): Parameters<UpdateVehicleContextParams>,
    ) -> CallToolResult {
        let patch = VehicleContext {
            make: p.make,
            model: p.model,
            model_year: p.model_year,
            platform: p.platform,
            engine_code: p.engine_code,
            fuel_type: p.fuel_type,
            transmission: p.transmission,
            known_symptoms: p.known_symptoms.unwrap_or_default(),
            notes: p.notes.unwrap_or_default(),
            signal_notes: p.signal_notes.unwrap_or_default(),
            updated_at: None,
        };
        to_tool_result(self.service.update_vehicle_context(patch))
    }

    // --- Tier-1 Active Diagnostic & Actuator Tests (Profile-Whitelisted + Watchdog) ---

    #[tool(
        description = "List profile-whitelisted Tier-1 ECU actuator tests (0x2F) and routines (0x31) with preconditions.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn list_diagnostic_actions(
        &self,
        Parameters(p): Parameters<ListDiagnosticActionsParams>,
    ) -> CallToolResult {
        to_tool_result(
            self.service
                .list_diagnostic_actions(p.ecu_id.as_deref(), p.include_unverified),
        )
    }

    #[tool(
        description = "Phase 1 of a Tier-1 active test: check live safety preconditions and issue a single-use confirmation token.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn prepare_diagnostic_action(
        &self,
        Parameters(p): Parameters<PrepareDiagnosticActionParams>,
    ) -> CallToolResult {
        to_tool_result(self.service.prepare_diagnostic_action(
            &p.ecu_id,
            &p.action_id,
            p.params_hex.as_deref(),
        ))
    }

    #[tool(
        description = "Phase 2 of a Tier-1 active test: execute a verified profile-whitelisted actuator test or routine with server-side watchdog auto-stop.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    fn execute_diagnostic_action(
        &self,
        Parameters(p): Parameters<ExecuteDiagnosticActionParams>,
    ) -> CallToolResult {
        to_tool_result(self.service.execute_diagnostic_action(
            &p.confirmation_token,
            &p.ecu_id,
            &p.action_id,
        ))
    }

    #[tool(
        description = "Stop an active Tier-1 diagnostic session and immediately return control to the ECU (idempotent).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn stop_diagnostic_action(
        &self,
        Parameters(p): Parameters<StopDiagnosticActionParams>,
    ) -> CallToolResult {
        ok_json(&self.service.stop_diagnostic_action(&p.session_id))
    }

    #[tool(
        description = "Emergency stop: immediately terminate ALL active Tier-1 diagnostic sessions across all ECUs.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    fn emergency_stop_all(&self) -> CallToolResult {
        ok_json(&self.service.emergency_stop_all())
    }

    #[tool(
        description = "List all currently running Tier-1 diagnostic sessions and their remaining watchdog countdown.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn get_active_diagnostic_sessions(&self) -> CallToolResult {
        ok_json(&self.service.get_active_diagnostic_sessions())
    }

    // --- Policy-Gated DTC Clearing (registered ONLY when `safety.allow_clear_dtcs == true`) ---

    #[tool(
        description = "Phase 1 of clearing DTCs (requires safety.allow_clear_dtcs=true): issue a single-use confirmation token.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            open_world_hint = false
        )
    )]
    fn prepare_clear_dtcs(
        &self,
        Parameters(p): Parameters<PrepareClearDtcsParams>,
    ) -> CallToolResult {
        to_tool_result(
            self.service
                .prepare_clear_dtcs(p.ecu_id.as_deref(), &p.reason),
        )
    }

    #[tool(
        description = "Phase 2 of clearing DTCs: consume token, save mandatory pre-clear DTC backup JSON, and clear DTCs.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            open_world_hint = false
        )
    )]
    fn clear_dtcs(&self, Parameters(p): Parameters<ClearDtcsParams>) -> CallToolResult {
        to_tool_result(
            self.service
                .clear_dtcs(&p.confirmation_token, p.ecu_id.as_deref()),
        )
    }
}

#[prompt_router]
impl ObdMcpServer {
    #[prompt(
        name = "start_diagnosis",
        description = "Structured vehicle diagnostic workflow starting with connection status, ECU inventory, DTCs, and live measurements."
    )]
    #[allow(clippy::unused_self)]
    fn start_diagnosis(
        &self,
        Parameters(p): Parameters<StartDiagnosisPromptParams>,
    ) -> GetPromptResult {
        let symptom = p
            .symptom
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "General diagnostic health check".into());
        let text = format!(
            "Perform a structured, evidence-based vehicle diagnosis for symptom: \"{symptom}\".\n\
             1. Call `get_connection_status` and `get_vehicle_context` first.\n\
             2. Call `list_ecus` and `read_dtcs` across all profile ECUs.\n\
             3. For any stored DTC, inspect `read_freeze_frame` and/or `read_uds_dtc_details`.\n\
             4. Check `read_obd_readiness` and targeted live signals via `read_snapshot` or `record_signals`.\n\
             5. Present ranked root-cause hypotheses backed by measured values and next verification checks."
        );
        GetPromptResult::new(vec![PromptMessage::new_text(Role::User, text)])
            .with_description("Guided evidence-based OBD II & UDS diagnostic workflow")
    }
}

#[allow(clippy::unused_async_trait_impl)]
#[tool_handler(router = self.tool_router)]
#[prompt_handler(router = self.prompt_router)]
impl ServerHandler for ObdMcpServer {
    fn get_info(&self) -> McpServerConfig {
        let caps = ServerCapabilities::builder()
            .enable_tools()
            .enable_prompts()
            .build();
        McpServerConfig::new(caps)
            .with_server_info(Implementation::new("obd2-mcp", env!("CARGO_PKG_VERSION")))
            .with_instructions(SERVER_INSTRUCTIONS)
    }
}

async fn wait_shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Run the MCP server over `stdio`.
pub async fn serve_stdio(service: Arc<DiagnosticService>) -> ObdResult<()> {
    let server = ObdMcpServer::new(Arc::clone(&service));
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| ObdError::Internal(format!("Failed to start MCP stdio server: {e}")))?;
    let cancel_token = running.cancellation_token();
    tokio::select! {
        _ = running.waiting() => {}
        () = wait_shutdown_signal() => {
            tracing::info!("Shutdown signal received; stopping MCP stdio server.");
            cancel_token.cancel();
        }
    }
    service.shutdown();
    Ok(())
}

/// Run the MCP server over Streamable HTTP (`http://<host>:<port>/mcp`).
pub async fn serve_http(service: Arc<DiagnosticService>, host: &str, port: u16) -> ObdResult<()> {
    let is_loopback = host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !is_loopback {
        tracing::warn!(
            "Binding Streamable HTTP MCP server to non-loopback host '{host}:{port}' without TLS/auth! \
             Only do this on a trusted isolated network."
        );
    }

    let listener = tokio::net::TcpListener::bind((host, port))
        .await
        .map_err(|e| {
            ObdError::Internal(format!(
                "Failed to bind HTTP listener on {host}:{port}: {e}"
            ))
        })?;
    let bound_addr = listener
        .local_addr()
        .map_or_else(|_| format!("{host}:{port}"), |a| a.to_string());

    let http_cfg = StreamableHttpServerConfig::default();
    let cancel_token = http_cfg.cancellation_token.clone();

    let svc_for_factory = Arc::clone(&service);
    let http_service = StreamableHttpService::new(
        move || Ok(ObdMcpServer::new(Arc::clone(&svc_for_factory))),
        Arc::new(LocalSessionManager::default()),
        http_cfg,
    );

    let router = Router::new().nest_service("/mcp", http_service);
    tracing::info!("OBD2-MCP Streamable HTTP server listening on http://{bound_addr}/mcp");
    let serve_res = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            wait_shutdown_signal().await;
            tracing::info!("Shutdown signal received; stopping MCP HTTP server.");
            cancel_token.cancel();
        })
        .await;

    service.shutdown();
    serve_res.map_err(|e| ObdError::Internal(format!("HTTP server error: {e}")))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use obd_core::build_runtime;
    use obd_types::{ServerConfig, TransportBackendName};
    use std::path::Path;

    fn make_server(allow_clear: bool) -> ObdMcpServer {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap();
        let mut cfg = ServerConfig::default();
        cfg.transport.backend = TransportBackendName::Mock;
        cfg.safety.allow_clear_dtcs = allow_clear;
        let svc = build_runtime(cfg, root).unwrap();
        ObdMcpServer::new(svc)
    }

    #[test]
    fn hides_clear_dtc_tools_by_default_and_exposes_when_enabled() {
        let readonly_server = make_server(false);
        let readonly_tools = readonly_server.registered_tool_names();
        assert_eq!(readonly_tools.len(), 29);
        assert!(!readonly_tools.iter().any(|n| n == "prepare_clear_dtcs"));
        assert!(!readonly_tools.iter().any(|n| n == "clear_dtcs"));

        let clear_enabled_server = make_server(true);
        let clear_enabled_tools = clear_enabled_server.registered_tool_names();
        assert_eq!(clear_enabled_tools.len(), 31);
        assert!(
            clear_enabled_tools
                .iter()
                .any(|n| n == "prepare_clear_dtcs")
        );
        assert!(clear_enabled_tools.iter().any(|n| n == "clear_dtcs"));
    }
}
