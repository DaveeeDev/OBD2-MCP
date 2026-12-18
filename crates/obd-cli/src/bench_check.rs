//! `obd-mcp bench-check` command for adapter verification and smoke checks.

use std::path::Path;

use obd_transport_j2534::probe_mongoose_usb;
use obd_types::{Result, ServerConfig, TransportBackendName};
use serde_json::json;

use crate::transport_factory::build_cli_runtime;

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
    let preferred_serial = config.transport.j2534_native.serial_device.clone();
    let usb_probe = probe_mongoose_usb(preferred_serial.as_deref());

    let service = build_cli_runtime(config, project_root)?;
    let status = service.get_connection_status();

    let adapter_connected = status
        .get("connected")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);

    let ecu_probes = if probe_ecus {
        let mut results = Vec::new();
        for ecu_id in service.active_profile().ecus.keys() {
            if !adapter_connected {
                results.push(json!({
                    "ecu_id": ecu_id,
                    "ok": false,
                    "error": "Adapter disconnected",
                }));
                continue;
            }
            match service.read_ecu_info(ecu_id) {
                Ok(info) => {
                    let responded = info
                        .get("reachable")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if responded {
                        results.push(json!({ "ecu_id": ecu_id, "ok": true, "info": info }));
                    } else {
                        results.push(json!({
                            "ecu_id": ecu_id,
                            "ok": false,
                            "error": "No response from ECU",
                            "info": info,
                        }));
                    }
                }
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
        let state = status
            .get("state")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("UNKNOWN");
        let backend = status
            .get("backend")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        let adapter = status.get("adapter");
        let adapter_name = adapter
            .and_then(|a| a.get("adapter_name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Unknown Adapter");
        let vbatt = adapter
            .and_then(|a| a.get("vbatt_v"))
            .and_then(serde_json::Value::as_f64)
            .map_or_else(|| "n/a".into(), |v| format!("{v:.2} V"));
        let responding = status
            .get("vehicle_responding")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let profile_name = status
            .get("vehicle_profile")
            .and_then(|p| p.get("name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        let caps = adapter.and_then(|a| a.get("capabilities"));
        let active_buses = caps
            .and_then(|c| c.get("active_buses"))
            .and_then(serde_json::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "none".into());
        let degraded = caps
            .and_then(|c| c.get("degraded_reason"))
            .and_then(serde_json::Value::as_str);

        println!("OBD2-MCP Bench Check");
        println!("  State      : {state}");
        println!("  Backend    : {backend} ({adapter_name})");
        println!("  Buses      : {active_buses}");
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
        if let Some(desc) = &usb_probe.description {
            println!("  USB/Driver : {desc}");
        }
        if let Some(reason) = degraded {
            println!("  Note       : {reason}");
        }
        if let Some(probes) = ecu_probes {
            let ok_count = probes
                .iter()
                .filter(|p| {
                    p.get("ok")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                })
                .count();
            println!("  ECU Probes : {ok_count}/{} responded", probes.len());
        }
    } else {
        let payload = json!({
            "usb_probe": usb_probe,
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
