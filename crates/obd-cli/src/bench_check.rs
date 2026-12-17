//! `obd-mcp bench-check` command for adapter verification and smoke checks.

use std::path::Path;

use obd_core::build_runtime;
use obd_types::{Result, ServerConfig, TransportBackendName};
use serde_json::json;

pub fn run_bench_check(
    mut config: ServerConfig,
    project_root: &Path,
    backend_override: Option<TransportBackendName>,
    probe_ecus: bool,
    short: bool,
) -> Result<()> {
    if let Some(b) = backend_override {
        config.transport.backend = b;
    }
    let service = build_runtime(config, project_root)?;
    let status = service.get_connection_status();

    let ecu_probes = if probe_ecus {
        let mut results = Vec::new();
        for ecu_id in service.active_profile().ecus.keys() {
            match service.read_ecu_info(ecu_id) {
                Ok(info) => results.push(json!({ "ecu_id": ecu_id, "ok": true, "info": info })),
                Err(err) => {
                    results
                        .push(json!({ "ecu_id": ecu_id, "ok": false, "error": err.to_string() }));
                }
            }
        }
        Some(results)
    } else {
        None
    };

    if short {
        let state = status["state"].as_str().unwrap_or("UNKNOWN");
        let backend = status["backend"].as_str().unwrap_or("unknown");
        let adapter_name = status["adapter"]["adapter_name"]
            .as_str()
            .unwrap_or("Unknown Adapter");
        let vbatt = status["adapter"]["vbatt_v"]
            .as_f64()
            .map_or_else(|| "n/a".into(), |v| format!("{v:.2} V"));
        let responding = status["vehicle_responding"].as_bool().unwrap_or(false);
        let profile_name = status["vehicle_profile"]["name"]
            .as_str()
            .unwrap_or("unknown");

        println!("OBD2-MCP Bench Check");
        println!("  State      : {state}");
        println!("  Backend    : {backend} ({adapter_name})");
        println!("  VBatt      : {vbatt}");
        println!(
            "  Vehicle    : {}",
            if responding {
                "responding"
            } else {
                "no response"
            }
        );
        println!("  Profile    : {profile_name}");
        if let Some(probes) = ecu_probes {
            let ok_count = probes
                .iter()
                .filter(|p| p["ok"].as_bool().unwrap_or(false))
                .count();
            println!("  ECU Probes : {ok_count}/{} responded", probes.len());
        }
    } else {
        let payload = json!({
            "connection_status": status,
            "ecu_probes": ecu_probes,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into())
        );
    }

    service.shutdown();
    Ok(())
}
