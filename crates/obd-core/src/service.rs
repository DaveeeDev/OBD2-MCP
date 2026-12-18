//! Transport- and UI-agnostic diagnostic service facade (`DiagnosticService`).
//!
//! Coordinates `SafetyFirewall`, `ConfirmationGate`, `Obd2Client`, `UdsClient`,
//! `SignalRecorder`, `ActiveTestRegistry`, `VehicleContextStore`, and profile management.
//! Designed so CLI, MCP (`rmcp`), Windows Tray (`egui`), and Android (`uniffi`) share one core.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use obd_protocol::{EcuAddress, Obd2Client, UdsClient};
use obd_safety::{ConfirmationGate, SafetyFirewall, active_test_envelope, read_only_envelope};
use obd_types::{
    AdapterCapabilities, ConnectionState, DiagnosticActionService, EcuDefinition,
    EngineStateRequirement, ObdError, Result, ScalingSpec, ServerConfig, SignalDefinition,
    SwappableTransport, TransportAdapter, TransportBackendName, VehicleProfile,
};
use serde_json::{Map, Value, json};

use crate::active_tests::ActiveTestRegistry;
use crate::audit::AuditLogger;
use crate::discovery;
use crate::dtc_service::{self, ReadDtcsOptions};
use crate::mock_transport::MockVehicleTransport;
use crate::profile_loader::load_vehicle_profile;
use crate::profile_manager;
use crate::recorder::SignalRecorder;
use crate::vehicle_context::{VehicleContext, VehicleContextStore};

/// Central diagnostic service holding all runtime state behind thread-safe handles.
pub struct DiagnosticService {
    config: ServerConfig,
    project_root: PathBuf,
    profile: RwLock<VehicleProfile>,
    transport: Arc<SwappableTransport>,
    obd2: Obd2Client,
    uds: UdsClient,
    confirmation: ConfirmationGate,
    audit: Arc<AuditLogger>,
    recorder: SignalRecorder,
    active_tests: ActiveTestRegistry,
    vehicle_context: VehicleContextStore,
    backups_dir: PathBuf,
}

impl DiagnosticService {
    pub fn new(
        config: ServerConfig,
        project_root: PathBuf,
        profile: VehicleProfile,
        transport: Arc<dyn TransportAdapter>,
    ) -> Self {
        let swappable = Arc::new(SwappableTransport::new(transport));
        let shared_transport: Arc<dyn TransportAdapter> = swappable.clone();
        let firewall = SafetyFirewall::new(config.safety.allow_clear_dtcs);
        let obd2 = Obd2Client::new(Arc::clone(&shared_transport), firewall.clone());
        let uds = UdsClient::new(shared_transport, firewall);

        let logs_dir = resolve_storage_dir(&project_root, &config.storage.logs_dir);
        let recordings_dir = resolve_storage_dir(&project_root, &config.storage.recordings_dir);
        let backups_dir = resolve_storage_dir(&project_root, &config.storage.backups_dir);

        let audit = Arc::new(AuditLogger::new(&logs_dir));
        let confirmation = ConfirmationGate::new(config.safety.confirmation_token_ttl_sec);
        let recorder = SignalRecorder::new(obd2.clone(), uds.clone(), recordings_dir);
        let active_tests = ActiveTestRegistry::new(uds.clone(), Arc::clone(&audit));
        let vehicle_context = VehicleContextStore::new(logs_dir.join("vehicle_context.yaml"));

        Self {
            config,
            project_root,
            profile: RwLock::new(profile),
            transport: swappable,
            obd2,
            uds,
            confirmation,
            audit,
            recorder,
            active_tests,
            vehicle_context,
            backups_dir,
        }
    }

    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    pub fn allow_clear_dtcs(&self) -> bool {
        self.config.safety.allow_clear_dtcs
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn active_profile(&self) -> VehicleProfile {
        self.profile
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Snapshot the active adapter's capabilities without re-probing the vehicle.
    pub fn capabilities(&self) -> AdapterCapabilities {
        self.transport.capabilities()
    }

    /// Safely hot-swap the active transport adapter at runtime.
    ///
    /// Stops any active diagnostic tests first, closes the previous adapter, swaps in the new
    /// transport atomically, opens it (best-effort; disconnected hardware stays degraded), and
    /// returns the updated connection status snapshot.
    pub fn swap_transport(&self, next: Arc<dyn TransportAdapter>) -> Result<Value> {
        let _ = self.active_tests.emergency_stop_all();
        let next_backend = next.backend_name();
        let previous = self.transport.swap(next);
        previous.close();
        let open_err = self.transport.open().err();
        self.audit.log(
            "swap_transport",
            json!({
                "previous_backend": previous.backend_name(),
                "new_backend": next_backend,
                "open_error": open_err.as_ref().map(ToString::to_string),
            }),
        );
        Ok(self.get_connection_status())
    }

    /// Gracefully stop any active diagnostic sessions and close the transport.
    pub fn shutdown(&self) {
        let _ = self.active_tests.emergency_stop_all();
        self.transport.close();
    }

    // -------------------------------------------------------------------------
    // Connection & Vehicle Discovery
    // -------------------------------------------------------------------------

    pub fn get_connection_status(&self) -> Value {
        let profile = self.active_profile();
        let adapter = self.transport.get_status();

        // Live vehicle responsiveness probe via read-only OBD II PID 0x00 or UDS TesterPresent
        let mut vehicle_responding = false;
        let mut probe_latency_ms = None;
        if adapter.connected
            && let Some(ecu) = profile
                .ecus
                .get("ecm")
                .or_else(|| profile.ecus.values().next())
        {
            let addr = EcuAddress::from(ecu);
            if ecu.supports_obd2
                && let Ok(resp) = self.obd2.read_pid(&addr, 0x00, 600)
            {
                vehicle_responding = true;
                probe_latency_ms = Some((resp.latency_ms * 100.0).round() / 100.0);
            } else if ecu.supports_uds
                && let Ok(lat) = self.uds.tester_present(&addr, 600)
            {
                vehicle_responding = true;
                probe_latency_ms = Some((lat * 100.0).round() / 100.0);
            }
        }

        let effective_state = if !adapter.connected {
            ConnectionState::AdapterDisconnected
        } else if vehicle_responding {
            ConnectionState::VehicleConnected
        } else {
            ConnectionState::AdapterReadyNoVehicle
        };

        let mut hints = Vec::new();
        if effective_state == ConnectionState::AdapterReadyNoVehicle {
            hints.push("Check that ignition is switched ON (position II) and OBD connector is seated firmly.");
        } else if effective_state == ConnectionState::AdapterDisconnected {
            hints.push(
                "Verify USB adapter connection and configured backend in config/server.yaml.",
            );
        }

        json!({
            "state": effective_state,
            "connected": adapter.connected,
            "vehicle_responding": vehicle_responding,
            "probe_latency_ms": probe_latency_ms,
            "backend": adapter.backend,
            "adapter": adapter,
            "troubleshooting_hints": hints,
            "vehicle_profile": {
                "id": profile.id,
                "name": profile.name,
                "platform": profile.platform_name,
                "ecu_count": profile.ecus.len(),
            },
            "safety_policy": {
                "read_only_default": true,
                "coding_and_flashing": "PERMANENTLY_BLOCKED",
                "allow_clear_dtcs": self.config.safety.allow_clear_dtcs,
            },
            "active_sessions": self.active_tests.list_active(),
            "safety": read_only_envelope(),
        })
    }

    pub fn list_ecus(&self) -> Value {
        let profile = self.active_profile();
        let ecus: Vec<Value> = profile
            .ecus
            .values()
            .map(|ecu| {
                let verified_signals = ecu.signals.iter().filter(|s| s.verified).count();
                let verified_actions = ecu.diagnostic_actions.iter().filter(|a| a.verified).count();
                json!({
                    "id": ecu.id,
                    "name": ecu.name,
                    "role": ecu.role,
                    "bus": ecu.bus,
                    "bus_available": self.transport.is_bus_available(&ecu.bus),
                    "tx_id": format!("0x{:03X}", ecu.tx_id),
                    "rx_id": format!("0x{:03X}", ecu.rx_id),
                    "supports_obd2": ecu.supports_obd2,
                    "supports_uds": ecu.supports_uds,
                    "signal_count": ecu.signals.len(),
                    "verified_signal_count": verified_signals,
                    "diagnostic_action_count": ecu.diagnostic_actions.len(),
                    "verified_action_count": verified_actions,
                    "verified": ecu.verified,
                    "notes": ecu.notes,
                })
            })
            .collect();

        json!({
            "vehicle_profile": profile.id,
            "platform": profile.platform_name,
            "ecu_count": ecus.len(),
            "ecus": ecus,
            "safety": read_only_envelope(),
        })
    }

    pub fn list_available_signals(
        &self,
        ecu_id: Option<&str>,
        category: Option<&str>,
        include_unverified: bool,
    ) -> Result<Value> {
        let profile = self.active_profile();
        let ecus: Vec<&EcuDefinition> = if let Some(eid) = ecu_id {
            vec![profile.get_ecu(eid)?]
        } else {
            profile.ecus.values().collect()
        };

        let mut out_signals = Vec::new();
        let mut omitted_unverified: BTreeMap<String, usize> = BTreeMap::new();

        for ecu in ecus {
            for sig in &ecu.signals {
                if let Some(cat) = category
                    && !sig.category.eq_ignore_ascii_case(cat)
                {
                    continue;
                }
                if !include_unverified && !sig.verified {
                    *omitted_unverified.entry(ecu.id.clone()).or_insert(0) += 1;
                    continue;
                }
                out_signals.push(json!({
                    "ecu_id": ecu.id,
                    "id": sig.id,
                    "name": sig.name,
                    "unit": sig.unit,
                    "category": sig.category,
                    "protocol": sig.resolved_protocol().as_str(),
                    "pid": sig.pid.map(|p| format!("0x{p:02X}")),
                    "did": sig.did.map(|d| format!("0x{d:04X}")),
                    "verified": sig.verified,
                    "source": sig.source,
                }));
            }
        }

        Ok(json!({
            "vehicle_profile": profile.id,
            "count": out_signals.len(),
            "include_unverified": include_unverified,
            "omitted_unverified_by_ecu": omitted_unverified,
            "signals": out_signals,
            "safety": read_only_envelope(),
        }))
    }

    pub fn read_ecu_info(&self, ecu_id: &str) -> Result<Value> {
        let profile = self.active_profile();
        discovery::read_ecu_info(&profile, &self.obd2, &self.uds, ecu_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn discover_ecus(
        &self,
        bus: &str,
        start_id: u32,
        end_id: u32,
        rx_offsets: &[i32],
        extended_addressing: bool,
        timeout_ms: u32,
    ) -> Result<Value> {
        let profile = self.active_profile();
        discovery::discover_ecus(
            &profile,
            &self.uds,
            &self.audit,
            bus,
            start_id,
            end_id,
            rx_offsets,
            extended_addressing,
            timeout_ms,
        )
    }

    pub fn read_uds_did(
        &self,
        ecu_id: &str,
        did: u16,
        scaling: Option<&ScalingSpec>,
    ) -> Result<Value> {
        let profile = self.active_profile();
        discovery::read_uds_did(&profile, &self.uds, ecu_id, did, scaling)
    }

    pub fn discover_uds_dids(
        &self,
        ecu_id: &str,
        start_did: u16,
        end_did: u16,
        timeout_ms: u32,
    ) -> Result<Value> {
        let profile = self.active_profile();
        discovery::discover_uds_dids(
            &profile,
            &self.uds,
            &self.audit,
            ecu_id,
            start_did,
            end_did,
            timeout_ms,
        )
    }

    // -------------------------------------------------------------------------
    // DTCs, Readiness, Freeze Frame & Snapshots
    // -------------------------------------------------------------------------

    pub fn read_dtcs(&self, ecu_id: Option<&str>, options: ReadDtcsOptions) -> Result<Value> {
        let profile = self.active_profile();
        dtc_service::read_dtcs(
            &profile,
            &self.obd2,
            &self.uds,
            &self.audit,
            ecu_id,
            options,
        )
    }

    pub fn read_freeze_frame(&self, ecu_id: &str, frame_number: u8) -> Result<Value> {
        let profile = self.active_profile();
        dtc_service::read_freeze_frame(&profile, &self.obd2, ecu_id, frame_number)
    }

    pub fn read_uds_dtc_details(
        &self,
        ecu_id: &str,
        dtc_code: &str,
        failure_type_byte: u8,
        record_number: u8,
    ) -> Result<Value> {
        let profile = self.active_profile();
        dtc_service::read_uds_dtc_details(
            &profile,
            &self.uds,
            ecu_id,
            dtc_code,
            failure_type_byte,
            record_number,
        )
    }

    pub fn read_obd_readiness(&self, ecu_id: &str) -> Result<Value> {
        let profile = self.active_profile();
        dtc_service::read_obd_readiness(&profile, &self.obd2, ecu_id)
    }

    pub fn prepare_clear_dtcs(&self, ecu_id: Option<&str>, reason: &str) -> Result<Value> {
        let profile = self.active_profile();
        dtc_service::prepare_clear_dtcs(
            &profile,
            &self.confirmation,
            &self.audit,
            self.config.safety.allow_clear_dtcs,
            ecu_id,
            reason,
        )
    }

    pub fn clear_dtcs(&self, confirmation_token: &str, ecu_id: Option<&str>) -> Result<Value> {
        let profile = self.active_profile();
        dtc_service::clear_dtcs(
            &profile,
            &self.obd2,
            &self.uds,
            &self.confirmation,
            &self.audit,
            &self.backups_dir,
            self.config.safety.allow_clear_dtcs,
            confirmation_token,
            ecu_id,
        )
    }

    // -------------------------------------------------------------------------
    // Live Signal Snapshots & Bus-Safe Recording
    // -------------------------------------------------------------------------

    pub fn read_snapshot(&self, ecu_id: &str, signal_ids: &[String]) -> Result<Value> {
        if signal_ids.is_empty() {
            return Err(ObdError::InvalidArgument(
                "At least one signal_id is required.".into(),
            ));
        }
        let profile = self.active_profile();
        let ecu = profile.get_ecu(ecu_id)?;
        let addr = EcuAddress::from(ecu);

        let mut samples = Vec::with_capacity(signal_ids.len());
        for sid in signal_ids {
            let sig = profile.get_signal(&ecu.id, sid)?;
            samples.push(self.recorder.read_single_signal(&addr, sig));
        }

        Ok(json!({
            "ecu_id": ecu.id,
            "vbatt_v": self.transport.read_vbatt(),
            "samples": samples,
            "safety": read_only_envelope(),
        }))
    }

    pub fn record_signals(
        &self,
        ecu_id: &str,
        signal_ids: &[String],
        duration_sec: f64,
        sample_rate_hz: f64,
    ) -> Result<Value> {
        let profile = self.active_profile();
        let mut res =
            self.recorder
                .record(&profile, ecu_id, signal_ids, duration_sec, sample_rate_hz)?;
        if let Some(obj) = res.as_object_mut() {
            obj.insert("safety".into(), json!(read_only_envelope()));
        }
        self.audit.log(
            "record_signals",
            json!({
                "ecu_id": ecu_id,
                "signal_count": signal_ids.len(),
                "recording_id": res.get("recording_id"),
            }),
        );
        Ok(res)
    }

    pub fn query_recording(
        &self,
        recording_id: &str,
        start_sec: Option<f64>,
        end_sec: Option<f64>,
        signals: Option<&[String]>,
        max_points: usize,
    ) -> Result<Value> {
        let mut res = self
            .recorder
            .query(recording_id, start_sec, end_sec, signals, max_points)?;
        if let Some(obj) = res.as_object_mut() {
            obj.insert("safety".into(), json!(read_only_envelope()));
        }
        Ok(res)
    }

    // -------------------------------------------------------------------------
    // Profile Management & Vehicle Context
    // -------------------------------------------------------------------------

    pub fn list_vehicle_profiles(&self) -> Result<Value> {
        let active_id = self.active_profile().id;
        profile_manager::list_vehicle_profiles(&self.project_root, &active_id)
    }

    pub fn switch_vehicle_profile(&self, profile_path: &str) -> Result<Value> {
        let loaded =
            profile_manager::resolve_and_load_vehicle_profile(&self.project_root, profile_path)?;
        let summary = json!({
            "status": "switched",
            "profile_id": loaded.id,
            "name": loaded.name,
            "platform": loaded.platform_name,
            "ecu_count": loaded.ecus.len(),
            "safety": read_only_envelope(),
        });
        *self
            .profile
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = loaded;
        self.audit
            .log("switch_vehicle_profile", json!({ "path": profile_path }));
        Ok(summary)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn save_discovered_profile(
        &self,
        profile_id: &str,
        name: &str,
        make: &str,
        model: &str,
        year: u16,
        engine_code: &str,
        platform_path: &str,
        ecus: Vec<EcuDefinition>,
        overwrite: bool,
    ) -> Result<Value> {
        let (loaded, summary) = profile_manager::save_discovered_profile(
            &self.project_root,
            &self.audit,
            profile_id,
            name,
            make,
            model,
            year,
            engine_code,
            platform_path,
            ecus,
            overwrite,
        )?;
        *self
            .profile
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = loaded;
        Ok(summary)
    }

    pub fn add_ecu_signals(
        &self,
        ecu_id: &str,
        signals: Vec<SignalDefinition>,
        overwrite: bool,
    ) -> Result<Value> {
        let current = self.active_profile();
        let (reloaded, summary) = profile_manager::upsert_ecu_signals(
            &self.project_root,
            &current,
            &self.audit,
            ecu_id,
            signals,
            overwrite,
        )?;
        *self
            .profile
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = reloaded;
        Ok(summary)
    }

    pub fn add_ecu_identification_did(&self, ecu_id: &str, did: u16) -> Result<Value> {
        let current = self.active_profile();
        let (reloaded, summary) = profile_manager::add_ecu_identification_did(
            &self.project_root,
            &current,
            &self.audit,
            ecu_id,
            did,
        )?;
        *self
            .profile
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = reloaded;
        Ok(summary)
    }

    pub fn add_platform_dtcs(
        &self,
        dtcs: &BTreeMap<String, String>,
        overwrite: bool,
    ) -> Result<Value> {
        let current = self.active_profile();
        let (reloaded, summary) = profile_manager::add_platform_dtcs(
            &self.project_root,
            &current,
            &self.audit,
            dtcs,
            overwrite,
        )?;
        *self
            .profile
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = reloaded;
        Ok(summary)
    }

    pub fn get_vehicle_context(&self) -> Value {
        let ctx = self.vehicle_context.load();
        json!({
            "context": ctx,
            "safety": read_only_envelope(),
        })
    }

    pub fn update_vehicle_context(&self, patch: VehicleContext) -> Result<Value> {
        let updated = self.vehicle_context.merge_update(patch)?;
        self.audit
            .log("update_vehicle_context", json!({ "updated": true }));
        Ok(json!({
            "context": updated,
            "safety": read_only_envelope(),
        }))
    }

    // -------------------------------------------------------------------------
    // Tier-1 Active Diagnostic & Actuator Tests (Profile-Whitelisted + Watchdog)
    // -------------------------------------------------------------------------

    pub fn list_diagnostic_actions(
        &self,
        ecu_id: Option<&str>,
        include_unverified: bool,
    ) -> Result<Value> {
        let profile = self.active_profile();
        let ecus: Vec<&EcuDefinition> = if let Some(eid) = ecu_id {
            vec![profile.get_ecu(eid)?]
        } else {
            profile.ecus.values().collect()
        };

        let mut actions = Vec::new();
        for ecu in ecus {
            for act in &ecu.diagnostic_actions {
                if !include_unverified && !act.verified {
                    continue;
                }
                actions.push(json!({
                    "ecu_id": ecu.id,
                    "id": act.id,
                    "name": act.name,
                    "description": act.description,
                    "service": act.service.as_str(),
                    "identifier": format!("0x{:04X}", act.identifier),
                    "default_params_hex": act.default_params_hex,
                    "max_duration_sec": act.max_duration_sec,
                    "requires_extended_session": act.requires_extended_session,
                    "preconditions": act.preconditions,
                    "user_warning": act.user_warning,
                    "verified": act.verified,
                    "source": act.source,
                }));
            }
        }

        Ok(json!({
            "vehicle_profile": profile.id,
            "count": actions.len(),
            "active_sessions": self.active_tests.list_active(),
            "actions": actions,
            "safety": read_only_envelope(),
        }))
    }

    pub fn prepare_diagnostic_action(
        &self,
        ecu_id: &str,
        action_id: &str,
        params_hex: Option<&str>,
    ) -> Result<Value> {
        let profile = self.active_profile();
        let ecu = profile.get_ecu(ecu_id)?;
        let action = profile.get_diagnostic_action(&ecu.id, action_id)?;

        let caps = self.transport.capabilities();
        if !caps.supports_active_tests {
            return Err(ObdError::SafetyBlocked {
                message: format!(
                    "Active diagnostic tests are not supported by the current adapter backend '{}'.",
                    self.transport.backend_name()
                ),
                reason: "adapter_lacks_active_test_support".into(),
            });
        }

        if !action.verified {
            return Err(ObdError::SafetyBlocked {
                message: format!(
                    "Diagnostic action '{}.{}' is not marked `verified: true` in the vehicle profile and cannot be executed.",
                    ecu.id, action.id
                ),
                reason: "unverified_diagnostic_action".into(),
            });
        }

        let resolved_hex = params_hex
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&action.default_params_hex)
            .to_ascii_uppercase();
        validate_action_params(&resolved_hex, action)?;

        let precond = self.check_live_preconditions(&profile, &action.preconditions);
        let scope = format!("{}:{}", ecu.id, action.id);
        let pending = self.confirmation.issue(
            "diagnostic_action",
            &scope,
            json!({
                "ecu_id": ecu.id,
                "action_id": action.id,
                "params_hex": resolved_hex,
            }),
        );

        let active_ids: Vec<String> = self
            .active_tests
            .list_active()
            .into_iter()
            .map(|s| s.session_id)
            .collect();

        self.audit.log(
            "prepare_diagnostic_action",
            json!({
                "ecu_id": ecu.id,
                "action_id": action.id,
                "preconditions_ok": precond.get("ok").cloned().unwrap_or(Value::Null),
            }),
        );

        Ok(json!({
            "status": "confirmation_required",
            "confirmation_token": pending.token,
            "expires_in_sec": pending.expires_in_sec,
            "ecu_id": ecu.id,
            "action_id": action.id,
            "action_name": action.name,
            "service": action.service.as_str(),
            "identifier": format!("0x{:04X}", action.identifier),
            "params_hex": resolved_hex,
            "max_duration_sec": action.max_duration_sec,
            "preconditions_check": precond,
            "safety": active_test_envelope(
                "prepare",
                &action.user_warning,
                action.is_two_phase,
                active_ids,
                Some(action.max_duration_sec),
            ),
        }))
    }

    pub fn execute_diagnostic_action(
        &self,
        confirmation_token: &str,
        ecu_id: &str,
        action_id: &str,
    ) -> Result<Value> {
        let profile = self.active_profile();
        let ecu = profile.get_ecu(ecu_id)?;
        let action = profile.get_diagnostic_action(&ecu.id, action_id)?;

        let caps = self.transport.capabilities();
        if !caps.supports_active_tests {
            return Err(ObdError::SafetyBlocked {
                message: format!(
                    "Active diagnostic tests are not supported by the current adapter backend '{}'.",
                    self.transport.backend_name()
                ),
                reason: "adapter_lacks_active_test_support".into(),
            });
        }

        if !action.verified {
            return Err(ObdError::SafetyBlocked {
                message: format!(
                    "Diagnostic action '{}.{}' is not verified.",
                    ecu.id, action.id
                ),
                reason: "unverified_diagnostic_action".into(),
            });
        }

        // Atomically reserve this ECU slot before preconditions, token consume, or bus frames.
        let _ecu_guard = self.active_tests.reserve_ecu(&ecu.id)?;

        // Re-check live vehicle preconditions right before actuating
        let precond = self.check_live_preconditions(&profile, &action.preconditions);
        if precond.get("ok") != Some(&Value::Bool(true)) {
            let failures = precond
                .get("failures")
                .cloned()
                .unwrap_or_else(|| json!([]));
            return Err(ObdError::PreconditionFailed(format!(
                "Live safety preconditions failed for '{}.{}': {failures}",
                ecu.id, action.id
            )));
        }

        let scope = format!("{}:{}", ecu.id, action.id);
        let details = self.confirmation.verify_and_consume(
            confirmation_token,
            "diagnostic_action",
            &scope,
        )?;

        let params_hex = details
            .get("params_hex")
            .and_then(Value::as_str)
            .unwrap_or("");
        let params_bytes = hex::decode(params_hex)
            .map_err(|e| ObdError::InvalidArgument(format!("Invalid params_hex: {e}")))?;

        let addr = EcuAddress::from(ecu);
        if action.requires_extended_session {
            self.uds.diagnostic_session_control(&addr, 0x03)?;
        }

        let raw_response = match action.service {
            DiagnosticActionService::IoControl0x2f => {
                // 0x2F ShortTermAdjustment (0x03)
                self.uds
                    .io_control(&addr, action.identifier, 0x03, &params_bytes, true)
            }
            DiagnosticActionService::Routine0x31 => {
                // 0x31 StartRoutine (0x01)
                self.uds
                    .routine_control(&addr, 0x01, action.identifier, &params_bytes, true)
            }
        };
        let raw_response = match raw_response {
            Ok(resp) => resp,
            Err(err) => {
                if action.requires_extended_session {
                    let _ = self.uds.diagnostic_session_control(&addr, 0x01);
                }
                return Err(err);
            }
        };

        let session = match self.active_tests.register_session(
            addr.clone(),
            action.id.clone(),
            action.name.clone(),
            action.service,
            action.identifier,
            action.requires_extended_session,
            action.max_duration_sec,
        ) {
            Ok(s) => s,
            Err(err) => {
                // Roll back actuator / routine and return ECU to Default Session on registration failure
                match action.service {
                    DiagnosticActionService::IoControl0x2f => {
                        let _ = self
                            .uds
                            .io_control(&addr, action.identifier, 0x00, &[], false);
                    }
                    DiagnosticActionService::Routine0x31 => {
                        let _ =
                            self.uds
                                .routine_control(&addr, 0x02, action.identifier, &[], false);
                    }
                }
                if action.requires_extended_session {
                    let _ = self.uds.diagnostic_session_control(&addr, 0x01);
                }
                return Err(err);
            }
        };

        self.audit.log(
            "execute_diagnostic_action",
            json!({
                "session_id": session.session_id,
                "ecu_id": ecu.id,
                "action_id": action.id,
                "raw_response_hex": raw_response,
            }),
        );

        let active_ids: Vec<String> = self
            .active_tests
            .list_active()
            .into_iter()
            .map(|s| s.session_id)
            .collect();

        Ok(json!({
            "status": "active",
            "session": session,
            "raw_response_hex": raw_response,
            "preconditions_check": precond,
            "safety": active_test_envelope(
                "execute",
                &action.user_warning,
                action.is_two_phase,
                active_ids,
                Some(action.max_duration_sec),
            ),
        }))
    }

    pub fn stop_diagnostic_action(&self, session_id: &str) -> Value {
        let mut res = self.active_tests.stop_session(session_id);
        if let Some(obj) = res.as_object_mut() {
            obj.insert("safety".into(), json!(read_only_envelope()));
        }
        res
    }

    pub fn emergency_stop_all(&self) -> Value {
        let mut res = self.active_tests.emergency_stop_all();
        if let Some(obj) = res.as_object_mut() {
            obj.insert("safety".into(), json!(read_only_envelope()));
        }
        res
    }

    pub fn get_active_diagnostic_sessions(&self) -> Value {
        let sessions = self.active_tests.list_active();
        json!({
            "active_count": sessions.len(),
            "sessions": sessions,
            "safety": read_only_envelope(),
        })
    }

    fn check_live_preconditions(
        &self,
        profile: &VehicleProfile,
        spec: &obd_types::PreconditionSpec,
    ) -> Value {
        let mut failures = Vec::new();
        let mut readings = Map::new();

        // 1. Battery voltage check (fail-closed; falls back to OBD II PID 0x42 if adapter lacks VBatt)
        let mut vbatt = self.transport.read_vbatt();
        if vbatt.is_none()
            && let Some(ecm) = profile.ecus.get("ecm")
            && ecm.supports_obd2
            && let Ok(v_resp) = self.obd2.read_pid(&EcuAddress::from(ecm), 0x42, 600)
            && let [hi, lo, ..] = v_resp.data.as_slice()
        {
            vbatt = Some(f64::from(u16::from_be_bytes([*hi, *lo])) / 1000.0);
        }
        readings.insert("vbatt_v".into(), json!(vbatt));
        if spec.min_vbatt_v > 0.0 {
            match vbatt {
                Some(v) if v.is_finite() => {
                    if v < spec.min_vbatt_v {
                        failures.push(format!(
                            "Battery voltage {v:.2} V is below required minimum {:.2} V.",
                            spec.min_vbatt_v
                        ));
                    }
                }
                _ => failures.push(format!(
                    "Unable to verify battery voltage (required minimum {:.2} V).",
                    spec.min_vbatt_v
                )),
            }
        }

        // 2. Live speed & RPM from ECM via OBD II Mode 0x01 (fail-closed)
        if let Some(ecm) = profile.ecus.get("ecm")
            && ecm.supports_obd2
        {
            let addr = EcuAddress::from(ecm);
            match self.obd2.read_pid(&addr, 0x0D, 600) {
                Ok(speed_resp) => {
                    if let Some(&kmh_u8) = speed_resp.data.first() {
                        let kmh = f64::from(kmh_u8);
                        readings.insert("vehicle_speed_kmh".into(), json!(kmh));
                        if kmh > spec.max_vehicle_speed_kmh {
                            failures.push(format!(
                                "Vehicle speed {kmh:.1} km/h exceeds max allowed {:.1} km/h (vehicle must be stationary).",
                                spec.max_vehicle_speed_kmh
                            ));
                        }
                    } else {
                        failures.push(
                            "Unable to verify vehicle speed (empty PID 0x0D response).".into(),
                        );
                    }
                }
                Err(err) => failures.push(format!(
                    "Unable to verify vehicle speed (PID 0x0D failed: {err})."
                )),
            }

            if spec.engine_state != EngineStateRequirement::Any {
                match self.obd2.read_pid(&addr, 0x0C, 600) {
                    Ok(rpm_resp) => {
                        if let [hi, lo, ..] = rpm_resp.data.as_slice() {
                            let rpm = f64::from(u16::from_be_bytes([*hi, *lo])) / 4.0;
                            readings.insert("engine_rpm".into(), json!(rpm));
                            match spec.engine_state {
                                EngineStateRequirement::Off if rpm > 50.0 => {
                                    failures.push(format!(
                                        "Engine must be OFF (ignition ON), but measured {rpm:.0} RPM."
                                    ));
                                }
                                EngineStateRequirement::Running if rpm < 300.0 => {
                                    failures.push(format!(
                                        "Engine must be RUNNING, but measured {rpm:.0} RPM."
                                    ));
                                }
                                _ => {}
                            }
                        } else {
                            failures.push(
                                "Unable to verify engine RPM (short PID 0x0C response).".into(),
                            );
                        }
                    }
                    Err(err) => failures.push(format!(
                        "Unable to verify engine RPM (PID 0x0C failed: {err})."
                    )),
                }
            }
        } else {
            failures.push(
                "Unable to verify live vehicle speed/RPM: no OBD II-capable 'ecm' defined in active profile."
                    .into(),
            );
        }

        json!({
            "ok": failures.is_empty(),
            "required_engine_state": spec.engine_state.as_str(),
            "max_vehicle_speed_kmh": spec.max_vehicle_speed_kmh,
            "min_vbatt_v": spec.min_vbatt_v,
            "readings": readings,
            "failures": failures,
        })
    }
}

impl Drop for DiagnosticService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn validate_action_params(
    params_hex: &str,
    action: &obd_types::DiagnosticActionDefinition,
) -> Result<()> {
    let bytes = hex::decode(params_hex).map_err(|_| {
        ObdError::InvalidArgument(format!("Invalid hexadecimal params_hex '{params_hex}'."))
    })?;
    if bytes.len() > 16 {
        return Err(ObdError::InvalidArgument(
            "Action parameter payload cannot exceed 16 bytes.".into(),
        ));
    }
    if let (Some(first), Some(lo)) = (bytes.first().copied(), action.allowed_param_min)
        && first < lo
    {
        return Err(ObdError::InvalidArgument(format!(
            "Parameter value {first} is below allowed_param_min ({lo}) for '{}'.",
            action.id
        )));
    }
    if let (Some(first), Some(hi)) = (bytes.first().copied(), action.allowed_param_max)
        && first > hi
    {
        return Err(ObdError::InvalidArgument(format!(
            "Parameter value {first} exceeds allowed_param_max ({hi}) for '{}'.",
            action.id
        )));
    }
    Ok(())
}

fn resolve_storage_dir(project_root: &Path, configured: &str) -> PathBuf {
    let p = Path::new(configured);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        project_root.join(p)
    }
}

/// Build a `DiagnosticService` using an externally constructed `TransportAdapter`.
///
/// Used by `obd-cli` (and future desktop/mobile frontends) to inject hardware backends
/// (`obd-transport-j2534`, `obd-transport-socketcan`, future `obd-transport-elm327`)
/// while keeping `obd-core` completely free of FFI or OS-specific dependencies.
pub fn build_runtime_with_transport(
    config: ServerConfig,
    project_root: &Path,
    transport: Arc<dyn TransportAdapter>,
) -> Result<Arc<DiagnosticService>> {
    let profile_path = Path::new(&config.vehicle.profile);
    let abs_profile = if profile_path.is_absolute() {
        profile_path.to_path_buf()
    } else {
        project_root.join(profile_path)
    };
    let profile = load_vehicle_profile(&abs_profile)?;

    Ok(Arc::new(DiagnosticService::new(
        config,
        project_root.to_path_buf(),
        profile,
        transport,
    )))
}

/// Build a ready-to-use offline `DiagnosticService` for `TransportBackendName::Mock`.
///
/// For hardware backends (`j2534_native`, `socketcan`, `j2534_dll_bridge`), construct the
/// transport via `obd-transport-*` and pass it to `build_runtime_with_transport`.
pub fn build_runtime(config: ServerConfig, project_root: &Path) -> Result<Arc<DiagnosticService>> {
    match config.transport.backend {
        TransportBackendName::Mock => {
            let mock = MockVehicleTransport::new(
                config.transport.mock.scenario,
                config.transport.mock.vbatt_v,
            );
            mock.open()?;
            build_runtime_with_transport(config, project_root, Arc::new(mock))
        }
        other => Err(ObdError::Configuration(format!(
            "Backend '{other:?}' must be constructed via a hardware transport crate and passed to `build_runtime_with_transport`."
        ))),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use obd_types::{
        DiagnosticActionDefinition, DiagnosticActionRisk, MockScenarioName, PreconditionSpec,
        ScalingKind,
    };

    fn test_service(allow_clear: bool) -> (Arc<DiagnosticService>, PathBuf) {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let tmp =
            std::env::temp_dir().join(format!("obd_svc_test_{}", uuid::Uuid::new_v4().simple()));
        let mut cfg = ServerConfig::default();
        cfg.transport.backend = TransportBackendName::Mock;
        cfg.transport.mock.scenario = MockScenarioName::NormalIdle;
        cfg.safety.allow_clear_dtcs = allow_clear;
        cfg.storage.logs_dir = tmp.join("logs").display().to_string();
        cfg.storage.recordings_dir = tmp.join("recordings").display().to_string();
        cfg.storage.backups_dir = tmp.join("backups").display().to_string();
        cfg.vehicle.profile = "profiles/vehicles/2007_volvo_v70_p3_d5244t4.yaml".into();

        let svc = build_runtime(cfg, &root).unwrap();
        (svc, tmp)
    }

    #[test]
    fn end_to_end_read_dtcs_snapshot_readiness_and_clear_policy() {
        let (svc, tmp) = test_service(false);

        let status = svc.get_connection_status();
        assert_eq!(status["state"], "VEHICLE_CONNECTED");
        assert_eq!(status["vehicle_responding"], true);

        let dtcs = svc.read_dtcs(None, ReadDtcsOptions::default()).unwrap();
        assert!(dtcs["total_dtcs"].as_u64().unwrap() >= 3);

        let details = svc
            .read_uds_dtc_details("cem", "U0252", 0x00, 0xFF)
            .unwrap();
        assert_eq!(details["snapshot"]["available"], true);
        assert_eq!(details["extended_data"]["available"], true);

        let readiness = svc.read_obd_readiness("ecm").unwrap();
        assert!(readiness["ignition_type_note"].is_string());

        let snap = svc
            .read_snapshot("ecm", &["engine_rpm".into(), "coolant_temp_c".into()])
            .unwrap();
        assert_eq!(snap["samples"].as_array().unwrap().len(), 2);

        // Clear DTCs must be blocked when allow_clear_dtcs=false
        assert!(svc.prepare_clear_dtcs(None, "after repair").is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn two_phase_clear_creates_backup_and_clears_mock_dtcs() {
        let (svc, tmp) = test_service(true);

        let prep = svc
            .prepare_clear_dtcs(Some("ecm"), "glow plug replaced")
            .unwrap();
        let token = prep["confirmation_token"].as_str().unwrap();

        let cleared = svc.clear_dtcs(token, Some("ecm")).unwrap();
        assert_eq!(cleared["status"], "cleared");
        let backup = cleared["backup_path"].as_str().unwrap();
        assert!(Path::new(backup).is_file());

        // Token cannot be reused
        assert!(svc.clear_dtcs(token, Some("ecm")).is_err());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tier1_active_test_enforces_preconditions_and_stops_cleanly() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let tmp =
            std::env::temp_dir().join(format!("obd_t1_test_{}", uuid::Uuid::new_v4().simple()));
        let mut cfg = ServerConfig::default();
        cfg.storage.logs_dir = tmp.join("logs").display().to_string();
        cfg.storage.recordings_dir = tmp.join("recordings").display().to_string();
        cfg.storage.backups_dir = tmp.join("backups").display().to_string();

        let mut profile =
            load_vehicle_profile(&root.join("profiles/vehicles/generic_obd2.yaml")).unwrap();
        profile
            .ecus
            .get_mut("ecm")
            .unwrap()
            .diagnostic_actions
            .push(DiagnosticActionDefinition {
                id: "cooling_fan_low".into(),
                name: "Cooling Fan Low Speed".into(),
                description: "Actuates cooling fan at low speed.".into(),
                service: DiagnosticActionService::IoControl0x2f,
                identifier: 0xF010,
                default_params_hex: "32".into(),
                allowed_param_min: Some(10),
                allowed_param_max: Some(80),
                risk_level: DiagnosticActionRisk::ActiveTest,
                is_two_phase: true,
                max_duration_sec: 10,
                requires_extended_session: true,
                preconditions: PreconditionSpec {
                    engine_state: EngineStateRequirement::Off,
                    max_vehicle_speed_kmh: 0.0,
                    min_vbatt_v: 11.8,
                },
                user_warning: "Keep hands clear of cooling fan blades.".into(),
                verified: true,
                source: "test".into(),
            });

        let mock = Arc::new(MockVehicleTransport::new(
            MockScenarioName::NormalIdle,
            12.6,
        ));
        let transport: Arc<dyn TransportAdapter> = mock.clone();
        let svc = DiagnosticService::new(cfg, root, profile, transport);

        // Engine is idling (820 RPM) -> precondition must fail on execute
        let prep = svc
            .prepare_diagnostic_action("ecm", "cooling_fan_low", None)
            .unwrap();
        assert_eq!(prep["preconditions_check"]["ok"], false);
        let tok1 = prep["confirmation_token"].as_str().unwrap();
        assert!(
            svc.execute_diagnostic_action(tok1, "ecm", "cooling_fan_low")
                .is_err()
        );

        // Turn engine OFF (0 RPM, 0 km/h, 12.6 V) -> execute succeeds
        mock.set_live_overrides(Some(0.0), Some(0.0), Some(12.6));
        let prep2 = svc
            .prepare_diagnostic_action("ecm", "cooling_fan_low", Some("40"))
            .unwrap();
        assert_eq!(prep2["preconditions_check"]["ok"], true);
        let tok2 = prep2["confirmation_token"].as_str().unwrap();
        let exec = svc
            .execute_diagnostic_action(tok2, "ecm", "cooling_fan_low")
            .unwrap();
        assert_eq!(exec["status"], "active");
        let sid = exec["session"]["session_id"].as_str().unwrap();
        assert_eq!(svc.get_active_diagnostic_sessions()["active_count"], 1);

        let stopped = svc.stop_diagnostic_action(sid);
        assert_eq!(stopped["status"], "stopped");
        assert_eq!(svc.get_active_diagnostic_sessions()["active_count"], 0);

        // Also smoke-test read_uds_did with ScalingSpec
        let did = svc
            .read_uds_did(
                "ecm",
                0xDD01,
                Some(&ScalingSpec {
                    kind: ScalingKind::Linear,
                    byte_offset: 0,
                    byte_length: 4,
                    ..ScalingSpec::default()
                }),
            )
            .unwrap();
        assert_eq!(did["decoded_value"], 408_078.0);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
