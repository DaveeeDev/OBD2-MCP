#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

//! End-to-end binary & MCP stdio JSON-RPC integration tests for `obd-mcp`.

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::Value;

#[test]
fn cli_bench_check_short_and_mcp_stdio_roundtrip() {
    let bin = env!("CARGO_BIN_EXE_obd-mcp");

    // 1. `obd-mcp bench-check --backend mock --short --probe-ecus`
    let bench = Command::new(bin)
        .args([
            "bench-check",
            "--backend",
            "mock",
            "--short",
            "--probe-ecus",
        ])
        .output()
        .expect("run obd-mcp bench-check");
    assert!(
        bench.status.success(),
        "bench-check failed: {}",
        String::from_utf8_lossy(&bench.stderr)
    );
    let bench_out = String::from_utf8_lossy(&bench.stdout);
    assert!(bench_out.contains("VEHICLE_CONNECTED"));
    assert!(bench_out.contains("ECU Probes"));

    // 2. Full MCP stdio session: initialize -> initialized -> tools/list -> tools/call
    let mut child = Command::new(bin)
        .args(["serve", "--backend", "mock"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn obd-mcp serve");

    let messages = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"full-suite","version":"1.0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_connection_status","arguments":{}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"read_dtcs","arguments":{}}}"#,
        "\n",
    );

    {
        let stdin = child.stdin.as_mut().expect("stdin");
        stdin.write_all(messages.as_bytes()).expect("write stdin");
    }

    let output = child.wait_with_output().expect("wait obd-mcp serve");
    assert!(
        output.status.success(),
        "obd-mcp serve exited with error: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let responses: Vec<Value> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("valid JSON-RPC line"))
        .collect();

    assert_eq!(responses.len(), 4, "expected 4 JSON-RPC responses");
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "obd2-mcp");

    let tools = responses[1]["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(tools.len(), 29);

    let status_text = responses[2]["result"]["content"][0]["text"]
        .as_str()
        .expect("connection status JSON text");
    let status_json: Value = serde_json::from_str(status_text).expect("parse status");
    assert_eq!(status_json["state"], "VEHICLE_CONNECTED");

    let dtcs_text = responses[3]["result"]["content"][0]["text"]
        .as_str()
        .expect("read_dtcs JSON text");
    let dtcs_json: Value = serde_json::from_str(dtcs_text).expect("parse dtcs");
    assert!(dtcs_json["total_dtcs"].as_u64().unwrap() >= 1);

    // 3. `obd-mcp setup --non-interactive` writes absolute paths to config/server.yaml
    let tmp_root = std::env::temp_dir().join(format!("obd_setup_abs_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_root);
    std::fs::create_dir_all(&tmp_root).expect("create tmp setup root");
    let setup = Command::new(bin)
        .args([
            "setup",
            "--project-root",
            &tmp_root.display().to_string(),
            "--non-interactive",
        ])
        .output()
        .expect("run obd-mcp setup");
    assert!(
        setup.status.success(),
        "setup failed: {}",
        String::from_utf8_lossy(&setup.stderr)
    );
    let generated_yaml = std::fs::read_to_string(tmp_root.join("config/server.yaml"))
        .expect("read generated server.yaml");
    let parsed_cfg: obd_types::ServerConfig =
        serde_yaml_ng::from_str(&generated_yaml).expect("parse generated server.yaml");
    assert!(std::path::Path::new(&parsed_cfg.vehicle.profile).is_absolute());
    assert!(std::path::Path::new(&parsed_cfg.storage.logs_dir).is_absolute());
    assert!(std::path::Path::new(&parsed_cfg.storage.recordings_dir).is_absolute());
    assert!(std::path::Path::new(&parsed_cfg.storage.backups_dir).is_absolute());
    // Embedded profiles & example configs were unpacked into the empty root
    assert!(
        tmp_root
            .join("profiles/vehicles/generic_obd2.yaml")
            .is_file()
    );
    assert!(tmp_root.join("profiles/base/obd2_generic.yaml").is_file());
    assert!(tmp_root.join("config/server.example.yaml").is_file());
    // Standalone bench-check using the unpacked config & profiles works without repo files!
    let standalone_bench = Command::new(bin)
        .args([
            "bench-check",
            "--config",
            &tmp_root.join("config/server.yaml").display().to_string(),
            "--short",
        ])
        .output()
        .expect("run standalone bench-check");
    assert!(
        standalone_bench.status.success(),
        "standalone bench-check failed: {}",
        String::from_utf8_lossy(&standalone_bench.stderr)
    );
    assert!(String::from_utf8_lossy(&standalone_bench.stdout).contains("VEHICLE_CONNECTED"));

    // 4. Verify hardware backends instantiate cleanly via CLI, degrade gracefully when
    //    disconnected, and report 0/N ECU probes responded (never false-positive 1/1).
    for backend in ["socketcan", "j2534-native", "j2534-dll-bridge"] {
        let hw_bench = Command::new(bin)
            .args([
                "bench-check",
                "--backend",
                backend,
                "--short",
                "--probe-ecus",
            ])
            .output()
            .expect("run obd-mcp bench-check hardware backend");
        assert!(
            hw_bench.status.success(),
            "bench-check --backend {backend} crashed: {}",
            String::from_utf8_lossy(&hw_bench.stderr)
        );
        let out = String::from_utf8_lossy(&hw_bench.stdout);
        assert!(
            out.contains("OBD2-MCP Bench Check"),
            "unexpected output for {backend}: {out}"
        );
        if out.contains("ADAPTER_DISCONNECTED") {
            assert!(
                out.contains("ECU Probes : 0/"),
                "disconnected {backend} must report 0 responded ECU probes, got:\n{out}"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&tmp_root);
}
