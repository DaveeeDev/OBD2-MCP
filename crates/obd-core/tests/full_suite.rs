#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

//! Single-file end-to-end integration suite for the Rust diagnostic core (`obd-core`).
//!
//! Exercises every offline layer in one place (similar to the driver's single-file test runner):
//! - `obd-types`: config loading, scaling, strict YAML profile schemas
//! - `obd-safety`: default-deny firewall (OBD II, UDS, Tier-1), single-use confirmation tokens
//! - `obd-protocol`: DTC 2-byte/3-byte codec, FTB/NRC decoding, OBD II & UDS clients
//! - `obd-core`: real repo profiles, mock scenarios, DTCs, freeze frames, readiness, snapshots,
//!   bus-safe recorder + query caps, ECU/DID discovery, safe profile editing (in isolated tempdir),
//!   vehicle context persistence, opt-in DTC clear with backup, and Tier-1 active tests + watchdog.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use obd_core::{
    DiagnosticService, MockVehicleTransport, ReadDtcsOptions, VehicleContext, build_runtime,
    compute_sampling_plan, load_vehicle_profile,
};
use obd_protocol::{decode_dtc_2bytes, decode_ftb, decode_nrc, encode_dtc_3bytes};
use obd_safety::{ConfirmationGate, SafetyFirewall};
use obd_types::{
    DiagnosticActionDefinition, DiagnosticActionRisk, DiagnosticActionService, EcuDefinition,
    EngineStateRequirement, MockScenarioName, PreconditionSpec, ScalingKind, ScalingSpec,
    ServerConfig, SignalDefinition, SignalProtocol, SignalValue, TransportAdapter,
    TransportBackendName, decode_signal,
};
use serde_json::json;
use uuid::Uuid;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("{prefix}_{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("mkdir dst");
    for entry in fs::read_dir(src).expect("read_dir src") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target);
        } else {
            fs::copy(&path, &target).expect("copy file");
        }
    }
}

fn make_config(tmp: &Path, profile_rel: &str, allow_clear: bool) -> ServerConfig {
    let mut cfg = ServerConfig::default();
    cfg.transport.backend = TransportBackendName::Mock;
    cfg.transport.mock.scenario = MockScenarioName::NormalIdle;
    cfg.safety.allow_clear_dtcs = allow_clear;
    cfg.vehicle.profile = profile_rel.into();
    cfg.storage.logs_dir = tmp.join("logs").display().to_string();
    cfg.storage.recordings_dir = tmp.join("recordings").display().to_string();
    cfg.storage.backups_dir = tmp.join("backups").display().to_string();
    cfg
}

#[test]
fn suite_01_safety_firewall_and_confirmation_gate() {
    let readonly_fw = SafetyFirewall::new(false);

    // Allowed Tier-0 OBD II & UDS
    assert!(
        readonly_fw
            .inspect_obd2(&[0x01, 0x0C], "ecm", false)
            .is_ok()
    );
    assert!(readonly_fw.inspect_obd2(&[0x03], "ecm", false).is_ok());
    assert!(
        readonly_fw
            .inspect_uds(&[0x10, 0x01], "ecm", false, false)
            .is_ok()
    );
    assert!(
        readonly_fw
            .inspect_uds(&[0x10, 0x03], "ecm", false, false)
            .is_ok()
    );
    assert!(
        readonly_fw
            .inspect_uds(&[0x19, 0x02, 0x2F], "ecm", false, false)
            .is_ok()
    );
    assert!(
        readonly_fw
            .inspect_uds(&[0x22, 0xF1, 0x90], "ecm", false, false)
            .is_ok()
    );
    assert!(
        readonly_fw
            .inspect_uds(&[0x3E, 0x00], "ecm", false, false)
            .is_ok()
    );

    // Permanently blocked coding, writing, flashing, security access, reset, programming session
    for blocked in [
        vec![0x10, 0x02],
        vec![0x11, 0x01],
        vec![0x23, 0x14, 0x00],
        vec![0x27, 0x01],
        vec![0x28, 0x03, 0x01],
        vec![0x2E, 0xF1, 0x90, 0x41],
        vec![0x34, 0x00, 0x44],
        vec![0x36, 0x01, 0xFF],
        vec![0x37],
        vec![0x3D, 0x14, 0x00],
        vec![0x85, 0x02],
        vec![0x99, 0x00],
    ] {
        assert!(
            readonly_fw
                .inspect_uds(&blocked, "ecm", true, true)
                .is_err(),
            "SID {blocked:02X?} must remain permanently blocked"
        );
    }

    // DTC clear requires BOTH allow_clear_dtcs=true AND clear_authorized=true
    assert!(readonly_fw.inspect_obd2(&[0x04], "ecm", true).is_err());
    assert!(
        readonly_fw
            .inspect_uds(&[0x14, 0xFF, 0xFF, 0xFF], "ecm", true, false)
            .is_err()
    );

    let clear_enabled_fw = SafetyFirewall::new(true);
    assert!(
        clear_enabled_fw
            .inspect_obd2(&[0x04], "ecm", false)
            .is_err()
    );
    assert!(clear_enabled_fw.inspect_obd2(&[0x04], "ecm", true).is_ok());
    assert!(
        clear_enabled_fw
            .inspect_uds(&[0x14, 0xFF, 0xFF, 0xFF], "ecm", true, false)
            .is_ok()
    );

    // Tier-1 cleanup (ReturnControlToECU / StopRoutine) always allowed; activation requires gate
    assert!(
        readonly_fw
            .inspect_uds(&[0x2F, 0xF0, 0x10, 0x00], "ecm", false, false)
            .is_ok()
    );
    assert!(
        readonly_fw
            .inspect_uds(&[0x2F, 0xF0, 0x10, 0x03, 0x32], "ecm", false, false)
            .is_err()
    );
    assert!(
        readonly_fw
            .inspect_uds(&[0x2F, 0xF0, 0x10, 0x03, 0x32], "ecm", false, true)
            .is_ok()
    );
    assert!(
        readonly_fw
            .inspect_uds(&[0x31, 0x02, 0x02, 0x03], "ecm", false, false)
            .is_ok()
    );
    assert!(
        readonly_fw
            .inspect_uds(&[0x31, 0x01, 0x02, 0x03], "ecm", false, false)
            .is_err()
    );
    assert!(
        readonly_fw
            .inspect_uds(&[0x31, 0x01, 0x02, 0x03], "ecm", false, true)
            .is_ok()
    );

    // Single-use confirmation gate
    let gate = ConfirmationGate::new(60);
    let issued = gate.issue("clear_dtcs", "ecm", json!({ "reason": "repaired" }));
    assert!(
        gate.verify_and_consume(&issued.token, "clear_dtcs", "all")
            .is_err()
    );
    let issued2 = gate.issue("clear_dtcs", "ecm", json!({ "reason": "repaired" }));
    assert!(
        gate.verify_and_consume(&issued2.token, "clear_dtcs", "ecm")
            .is_ok()
    );
    assert!(
        gate.verify_and_consume(&issued2.token, "clear_dtcs", "ecm")
            .is_err()
    );
}

#[test]
fn suite_02_protocol_codecs_and_scaling() {
    assert_eq!(decode_dtc_2bytes(0x06, 0x71).as_deref(), Some("P0671"));
    assert_eq!(decode_dtc_2bytes(0xC2, 0x52).as_deref(), Some("U0252"));
    assert_eq!(
        encode_dtc_3bytes("P0101", 0x16).unwrap(),
        [0x01, 0x01, 0x16]
    );
    assert_ne!(decode_ftb(0x16), "");
    assert_eq!(decode_nrc(0x31).name, "requestOutOfRange");

    let spec = ScalingSpec {
        kind: ScalingKind::Linear,
        byte_offset: 0,
        byte_length: 2,
        scale: 0.25,
        offset: 0.0,
        decimals: 1,
        ..ScalingSpec::default()
    };
    assert_eq!(
        decode_signal(&[0x0C, 0x80], &spec).unwrap(),
        SignalValue::Float(800.0)
    );
}

#[test]
fn suite_03_diagnostics_discovery_recording_and_context() {
    let root = repo_root();
    let tmp = temp_dir("obd_full_diag");
    let cfg = make_config(
        &tmp,
        "profiles/vehicles/2007_volvo_v70_p3_d5244t4.yaml",
        false,
    );
    let svc = build_runtime(cfg, &root).expect("build_runtime");

    // Connection & ECU inventory
    let status = svc.get_connection_status();
    assert_eq!(status["state"], "VEHICLE_CONNECTED");
    assert_eq!(status["vehicle_responding"], true);
    let ecus = svc.list_ecus();
    assert!(ecus["ecu_count"].as_u64().unwrap() >= 3);

    // Signals listing (default hides unverified)
    let sigs_verified = svc
        .list_available_signals(Some("ecm"), None, false)
        .unwrap();
    let sigs_all = svc.list_available_signals(Some("ecm"), None, true).unwrap();
    assert!(sigs_all["count"].as_u64().unwrap() >= sigs_verified["count"].as_u64().unwrap());

    // ECU info, UDS DID read, bounded DID discovery, ECU discovery
    let info = svc.read_ecu_info("ecm").unwrap();
    assert_eq!(info["obd2_vin"], "SIMVIN00000000001");
    let did = svc.read_uds_did("ecm", 0xF190, None).unwrap();
    assert_eq!(did["interpretations"]["ascii"], "SIMVIN00000000001");

    let did_scan = svc.discover_uds_dids("ecm", 0xF18C, 0xF191, 80).unwrap();
    assert!(did_scan["found_count"].as_u64().unwrap() >= 2);
    // Reject > 256 DIDs per call
    assert!(svc.discover_uds_dids("ecm", 0x0000, 0x0200, 80).is_err());

    let ecu_scan = svc
        .discover_ecus("hs_can", 0x7E0, 0x7E2, &[8], false, 80)
        .unwrap();
    assert_eq!(ecu_scan["found_count"], 1);
    // Reject > 256 29-bit IDs
    assert!(
        svc.discover_ecus("hs_can", 0x18DA_0000, 0x18DA_0200, &[8], true, 80)
            .is_err()
    );

    // DTCs, freeze frame, UDS snapshot/ext data, readiness
    let dtcs = svc.read_dtcs(None, ReadDtcsOptions::default()).unwrap();
    assert!(dtcs["total_dtcs"].as_u64().unwrap() >= 3);
    let ff = svc.read_freeze_frame("ecm", 0).unwrap();
    assert_eq!(ff["trigger_dtc"]["code"], "P0671");
    let details = svc
        .read_uds_dtc_details("cem", "U0252", 0x00, 0xFF)
        .unwrap();
    assert_eq!(details["snapshot"]["available"], true);
    assert_eq!(details["extended_data"]["available"], true);
    let readiness = svc.read_obd_readiness("ecm").unwrap();
    assert!(readiness["ignition_type_note"].is_string());

    // Snapshot & recording + bounded query + traversal rejection
    let snap = svc
        .read_snapshot("ecm", &["engine_rpm".into(), "coolant_temp_c".into()])
        .unwrap();
    assert_eq!(snap["samples"].as_array().unwrap().len(), 2);

    let plan = compute_sampling_plan("ms_can", 20.0, 20.0, 500.0, 2);
    assert!(plan.effective_hz <= 4.01);
    assert!((plan.effective_duration_sec - 120.0).abs() < 0.01);

    let rec = svc
        .record_signals("ecm", &["engine_rpm".into()], 0.5, 5.0)
        .unwrap();
    let rec_id = rec["recording_id"].as_str().unwrap();
    let q = svc.query_recording(rec_id, None, None, None, 1000).unwrap();
    assert_eq!(q["clamped"], true);
    assert!(
        svc.query_recording("../secret", None, None, None, 10)
            .is_err()
    );

    // Vehicle context persistence
    let updated = svc
        .update_vehicle_context(VehicleContext {
            make: Some("Volvo".into()),
            model: Some("V70".into()),
            model_year: Some(2007),
            notes: vec!["Bench test note".into()],
            ..VehicleContext::default()
        })
        .unwrap();
    assert_eq!(updated["context"]["make"], "Volvo");
    let fetched = svc.get_vehicle_context();
    assert_eq!(fetched["context"]["model_year"], 2007);

    // Clear DTCs blocked when allow_clear_dtcs=false
    assert!(svc.prepare_clear_dtcs(None, "test clear").is_err());

    svc.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn suite_04_profile_management_in_isolated_workspace() {
    let tmp = temp_dir("obd_profile_mgr");
    copy_dir_recursive(&repo_root().join("profiles"), &tmp.join("profiles"));

    let cfg = make_config(&tmp, "profiles/vehicles/generic_obd2.yaml", false);
    let svc = build_runtime(cfg, &tmp).expect("build_runtime on isolated profiles");

    // List and switch profiles; reject path traversal
    let listed = svc.list_vehicle_profiles().unwrap();
    assert!(listed["count"].as_u64().unwrap() >= 2);
    assert!(svc.switch_vehicle_profile("../../etc/passwd").is_err());
    let switched = svc
        .switch_vehicle_profile("2007_volvo_v70_p3_d5244t4.yaml")
        .unwrap();
    assert_eq!(switched["status"], "switched");

    // Add single signal, batch signals, identification DID, and platform DTCs
    let sig = SignalDefinition {
        id: "test_custom_odometer".into(),
        name: "Test Custom Odometer".into(),
        description: "Test UDS DID".into(),
        protocol: Some(SignalProtocol::Uds),
        pid: None,
        did: Some(0xDD01),
        unit: "km".into(),
        category: "chassis".into(),
        scaling: ScalingSpec {
            kind: ScalingKind::Linear,
            byte_length: 4,
            ..ScalingSpec::default()
        },
        verified: true,
        source: "integration_test".into(),
    };
    let add_res = svc.add_ecu_signals("ecm", vec![sig], false).unwrap();
    assert_eq!(add_res["added"], json!(["test_custom_odometer"]));

    let id_res = svc.add_ecu_identification_did("ecm", 0xF195).unwrap();
    assert_eq!(id_res["status"], "added");

    let mut new_dtcs = BTreeMap::new();
    new_dtcs.insert("P1234".into(), "Synthetic test manufacturer fault".into());
    let dtc_res = svc.add_platform_dtcs(&new_dtcs, false).unwrap();
    assert_eq!(dtc_res["added"], json!(["P1234"]));

    // Save a brand new discovered profile and verify hot-load
    let new_ecu = EcuDefinition {
        id: "ecm".into(),
        name: "Discovered ECM".into(),
        role: "engine".into(),
        bus: "hs_can".into(),
        tx_id: 0x7E0,
        rx_id: 0x7E8,
        extended_addressing: false,
        isotp_target_address: None,
        isotp_source_address: None,
        supports_obd2: true,
        supports_uds: true,
        supports_multi_did: false,
        max_dids_per_request: 1,
        inherit_obd2_base: true,
        identification_dids: vec![0xF190],
        verified: false,
        source: "discovered".into(),
        notes: String::new(),
        signals: Vec::new(),
        diagnostic_actions: Vec::new(),
    };
    let saved = svc
        .save_discovered_profile(
            "test_discovered_car",
            "Test Discovered Car",
            "TestMake",
            "TestModel",
            2020,
            "T20",
            "base/generic_platform.yaml",
            vec![new_ecu],
            false,
        )
        .unwrap();
    assert_eq!(saved["status"], "saved_and_loaded");
    assert_eq!(svc.active_profile().id, "test_discovered_car");

    svc.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn suite_05_clear_dtcs_and_tier1_active_tests_with_watchdog() {
    let root = repo_root();
    let tmp = temp_dir("obd_tier1_clear");
    let cfg = make_config(&tmp, "profiles/vehicles/generic_obd2.yaml", true);

    let mut profile =
        load_vehicle_profile(&root.join("profiles/vehicles/generic_obd2.yaml")).unwrap();
    profile
        .ecus
        .get_mut("ecm")
        .unwrap()
        .diagnostic_actions
        .push(DiagnosticActionDefinition {
            id: "fan_actuator_test".into(),
            name: "Cooling Fan Actuator Test".into(),
            description: "Brief low-speed fan activation.".into(),
            service: DiagnosticActionService::IoControl0x2f,
            identifier: 0xF010,
            default_params_hex: "32".into(),
            allowed_param_min: Some(10),
            allowed_param_max: Some(80),
            risk_level: DiagnosticActionRisk::ActiveTest,
            is_two_phase: true,
            max_duration_sec: 1,
            requires_extended_session: true,
            preconditions: PreconditionSpec {
                engine_state: EngineStateRequirement::Off,
                max_vehicle_speed_kmh: 0.0,
                min_vbatt_v: 11.8,
            },
            user_warning: "Keep hands clear of cooling fan blades.".into(),
            verified: true,
            source: "integration_test".into(),
        });

    let mock = Arc::new(MockVehicleTransport::new(
        MockScenarioName::NormalIdle,
        12.6,
    ));
    let transport: Arc<dyn TransportAdapter> = mock.clone();
    let svc = DiagnosticService::new(cfg, root, profile, transport);

    // 1. Two-phase clear DTCs with mandatory backup
    let prep_clear = svc
        .prepare_clear_dtcs(Some("ecm"), "integration repair")
        .unwrap();
    let tok_clear = prep_clear["confirmation_token"].as_str().unwrap();
    let cleared = svc.clear_dtcs(tok_clear, Some("ecm")).unwrap();
    assert_eq!(cleared["status"], "cleared");
    assert!(Path::new(cleared["backup_path"].as_str().unwrap()).is_file());

    // 2. Tier-1 active test: blocked while engine is idling, succeeds when engine OFF, auto-stops via watchdog
    let prep_fail = svc
        .prepare_diagnostic_action("ecm", "fan_actuator_test", None)
        .unwrap();
    assert_eq!(prep_fail["preconditions_check"]["ok"], false);
    assert!(
        svc.execute_diagnostic_action(
            prep_fail["confirmation_token"].as_str().unwrap(),
            "ecm",
            "fan_actuator_test"
        )
        .is_err()
    );

    mock.set_live_overrides(Some(0.0), Some(0.0), Some(12.6));
    let prep_ok = svc
        .prepare_diagnostic_action("ecm", "fan_actuator_test", Some("40"))
        .unwrap();
    assert_eq!(prep_ok["preconditions_check"]["ok"], true);
    let exec = svc
        .execute_diagnostic_action(
            prep_ok["confirmation_token"].as_str().unwrap(),
            "ecm",
            "fan_actuator_test",
        )
        .unwrap();
    assert_eq!(exec["status"], "active");
    assert_eq!(svc.get_active_diagnostic_sessions()["active_count"], 1);

    // Wait for 1s server-side watchdog auto-stop
    thread::sleep(Duration::from_millis(1300));
    assert_eq!(svc.get_active_diagnostic_sessions()["active_count"], 0);

    // Also verify NoVehicle scenario surfaces clean state AND runtime adapter hot-swap works!
    let no_veh = Arc::new(MockVehicleTransport::new(MockScenarioName::NoVehicle, 0.0));
    assert_eq!(
        no_veh.get_status().state,
        obd_types::ConnectionState::AdapterReadyNoVehicle
    );

    let swapped = svc.swap_transport(no_veh).expect("hot-swap to NoVehicle");
    assert_eq!(swapped["state"], "ADAPTER_READY_NO_VEHICLE");
    assert_eq!(swapped["vehicle_responding"], false);

    let back_to_car = Arc::new(MockVehicleTransport::new(
        MockScenarioName::NormalIdle,
        12.8,
    ));
    let swapped_back = svc
        .swap_transport(back_to_car)
        .expect("hot-swap back to NormalIdle");
    assert_eq!(swapped_back["state"], "VEHICLE_CONNECTED");
    assert_eq!(swapped_back["vehicle_responding"], true);
    let caps = svc.capabilities();
    assert!(caps.supports_hs_can && caps.supports_ms_can && caps.supports_29bit_can);
    assert!(caps.supports_active_tests && caps.max_payload_bytes >= 4095);

    svc.shutdown();
    let _ = fs::remove_dir_all(&tmp);
}
