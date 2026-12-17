//! `obd-mcp setup` guided configuration wizard (generates `config/server.yaml` + MCP JSON snippet).

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use obd_types::{
    ObdError, Result, ServerConfig, TransportBackendName, absolutize_project_path, clean_path,
};
use serde_json::json;

pub fn run_setup(project_root: &Path, non_interactive: bool) -> Result<()> {
    let abs_root = fs::canonicalize(project_root)
        .map_or_else(|_| clean_path(project_root), |p| clean_path(&p));
    let config_path = abs_root.join("config").join("server.yaml");
    let mut cfg = ServerConfig::default();

    println!("OBD2-MCP Setup Wizard (Rust CLI)");
    println!("Config target: {}", config_path.display());

    if !non_interactive {
        let backend_choice = prompt_with_default(
            "Select transport backend [mock / j2534_native / socketcan / j2534_dll_bridge]",
            "mock",
        )?;
        cfg.transport.backend = match backend_choice.to_ascii_lowercase().as_str() {
            "j2534_native" => TransportBackendName::J2534Native,
            "socketcan" => TransportBackendName::Socketcan,
            "j2534_dll_bridge" => TransportBackendName::J2534DllBridge,
            _ => TransportBackendName::Mock,
        };

        let profile_choice = prompt_with_default("Vehicle profile path", &cfg.vehicle.profile)?;
        cfg.vehicle.profile = profile_choice;
    }

    // Store absolute paths in `config/server.yaml` so MCP clients launching from arbitrary
    // working directories (especially on Windows) always resolve profiles and storage cleanly.
    cfg.vehicle.profile = absolutize_project_path(&cfg.vehicle.profile, &abs_root);
    cfg.storage.logs_dir = absolutize_project_path(&cfg.storage.logs_dir, &abs_root);
    cfg.storage.recordings_dir = absolutize_project_path(&cfg.storage.recordings_dir, &abs_root);
    cfg.storage.backups_dir = absolutize_project_path(&cfg.storage.backups_dir, &abs_root);
    if !cfg.transport.j2534_dll_bridge.bridge_script.is_empty() {
        cfg.transport.j2534_dll_bridge.bridge_script =
            absolutize_project_path(&cfg.transport.j2534_dll_bridge.bridge_script, &abs_root);
    }

    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| ObdError::Internal(format!("Failed to create config dir: {e}")))?;
    }
    let yaml = serde_yaml_ng::to_string(&cfg)
        .map_err(|e| ObdError::Internal(format!("Failed to serialize server.yaml: {e}")))?;
    fs::write(&config_path, yaml)
        .map_err(|e| ObdError::Internal(format!("Failed to write server.yaml: {e}")))?;

    let exe_cmd = std::env::current_exe().map_or_else(
        |_| "obd-mcp".to_string(),
        |p| clean_path(&p).display().to_string(),
    );

    println!("\nSaved configuration to: {}", config_path.display());
    println!("\nPaste this into `.vscode/mcp.json` (or under `mcpServers` in Claude Desktop):");
    let snippet = json!({
        "servers": {
            "obd2": {
                "command": exe_cmd,
                "args": [
                    "serve",
                    "--config",
                    config_path.display().to_string(),
                ]
            }
        }
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&snippet).unwrap_or_default()
    );
    println!("\nNext step: run `obd-mcp bench-check --short` to verify your setup.");
    Ok(())
}

fn prompt_with_default(label: &str, default: &str) -> Result<String> {
    print!("{label} (Enter for {default}): ");
    io::stdout()
        .flush()
        .map_err(|e| ObdError::Internal(format!("stdout flush failed: {e}")))?;
    let mut input = String::new();
    io::stdin()
        .read_line(&mut input)
        .map_err(|e| ObdError::Internal(format!("stdin read failed: {e}")))?;
    let trimmed = input.trim();
    if trimmed.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(trimmed.to_string())
    }
}
