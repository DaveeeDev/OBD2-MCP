//! `obd-mcp setup` unified init & configuration wizard.
//!
//! 1. Unpacks embedded default `profiles/` and `config/*.example.yaml` into the target
//!    directory (only creating missing files, never overwriting user-edited profiles).
//! 2. Guides through adapter/driver selection and vehicle profile preset selection.
//! 3. Writes `config/server.yaml` (backing up any existing file first) with absolute paths
//!    and prints the ready-to-paste MCP client JSON snippet.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use obd_transport_j2534::{
    discover_windows_j2534_drivers, find_win32_python_executable, probe_mongoose_usb,
};
use obd_types::{
    DllBridgeMode, ObdError, Result, ServerConfig, TransportBackendName, absolutize_project_path,
    clean_path,
};
use serde_json::json;

mod embedded {
    include!(concat!(env!("OUT_DIR"), "/embedded_assets.rs"));
}

/// Unpack embedded profiles and example configs into `target_root`, preserving any existing files.
pub fn extract_embedded_assets(target_root: &Path) -> Result<(usize, usize)> {
    let mut extracted = 0usize;
    let mut skipped = 0usize;

    for &(rel_path, content) in embedded::EMBEDDED_ASSETS {
        let dest = target_root.join(rel_path);
        if dest.exists() {
            skipped += 1;
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                ObdError::Internal(format!(
                    "Failed to create directory '{}': {e}",
                    parent.display()
                ))
            })?;
        }
        fs::write(&dest, content).map_err(|e| {
            ObdError::Internal(format!("Failed to extract '{}': {e}", dest.display()))
        })?;
        extracted += 1;
    }

    Ok((extracted, skipped))
}

pub fn run_setup(config_root: &Path, storage_root: &Path, non_interactive: bool) -> Result<()> {
    fs::create_dir_all(config_root).map_err(|e| {
        ObdError::Internal(format!(
            "Failed to create config root '{}': {e}",
            config_root.display()
        ))
    })?;
    fs::create_dir_all(storage_root).map_err(|e| {
        ObdError::Internal(format!(
            "Failed to create data root '{}': {e}",
            storage_root.display()
        ))
    })?;

    let abs_config_root =
        fs::canonicalize(config_root).map_or_else(|_| clean_path(config_root), |p| clean_path(&p));
    let abs_storage_root = fs::canonicalize(storage_root)
        .map_or_else(|_| clean_path(storage_root), |p| clean_path(&p));
    let config_path = abs_config_root.join("config").join("server.yaml");

    println!(
        "OBD2-MCP Setup Wizard (Rust CLI — {})",
        std::env::consts::OS
    );
    println!("Config & profiles dir : {}", abs_config_root.display());
    if abs_storage_root != abs_config_root {
        println!("Logs & recordings dir : {}", abs_storage_root.display());
    }

    // Step 1: Extract embedded default profiles & example configs (non-destructive)
    let (extracted, existing) = extract_embedded_assets(&abs_config_root)?;
    if extracted > 0 {
        println!(
            "Initialized {extracted} default profile/config file(s) ({existing} existing kept untouched)."
        );
    } else {
        println!("Profiles already present ({existing} file(s) kept untouched).");
    }

    // Step 2: Interactive (or default) adapter & profile configuration
    let mut cfg = ServerConfig::default();
    if !non_interactive {
        configure_interactive(&mut cfg, &abs_config_root)?;
    }

    // Store absolute paths in `config/server.yaml` so MCP clients launching from arbitrary
    // working directories (especially on Windows) always resolve profiles and storage cleanly.
    cfg.vehicle.profile = absolutize_project_path(&cfg.vehicle.profile, &abs_config_root);
    cfg.vehicle.context_file = absolutize_project_path(&cfg.vehicle.context_file, &abs_config_root);
    cfg.storage.logs_dir = absolutize_project_path(&cfg.storage.logs_dir, &abs_storage_root);
    cfg.storage.recordings_dir =
        absolutize_project_path(&cfg.storage.recordings_dir, &abs_storage_root);
    cfg.storage.backups_dir = absolutize_project_path(&cfg.storage.backups_dir, &abs_storage_root);
    if !cfg.transport.j2534_dll_bridge.bridge_script.is_empty() {
        cfg.transport.j2534_dll_bridge.bridge_script = absolutize_project_path(
            &cfg.transport.j2534_dll_bridge.bridge_script,
            &abs_config_root,
        );
    }

    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| ObdError::Internal(format!("Failed to create config dir: {e}")))?;
    }
    if config_path.is_file() {
        let backup = config_path.with_extension("yaml.bak");
        let _ = fs::copy(&config_path, &backup);
        println!("Backed up existing config to: {}", backup.display());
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

fn list_vehicle_presets(config_root: &Path) -> Vec<PathBuf> {
    let dir = config_root.join("profiles").join("vehicles");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut presets: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("yaml"))
        .collect();
    presets.sort();
    presets
}

fn prompt_vehicle_profile(cfg: &mut ServerConfig, config_root: &Path) -> Result<()> {
    let presets = list_vehicle_presets(config_root);
    if presets.is_empty() {
        cfg.vehicle.profile = prompt_with_default("Vehicle profile path", &cfg.vehicle.profile)?;
        return Ok(());
    }

    println!("\nAvailable vehicle profile presets:");
    let mut default_idx = 1usize;
    for (idx, path) in presets.iter().enumerate() {
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        if name == "generic_obd2" {
            default_idx = idx + 1;
        }
        println!("  {}. {name}", idx + 1);
    }
    let default_str = default_idx.to_string();
    let choice = prompt_with_default(
        "Select vehicle preset number (or custom path)",
        &default_str,
    )?;
    if let Ok(num) = choice.parse::<usize>()
        && let Some(selected) = num.checked_sub(1).and_then(|i| presets.get(i))
    {
        cfg.vehicle.profile = selected.display().to_string();
    } else {
        cfg.vehicle.profile = choice;
    }
    Ok(())
}

fn configure_interactive(cfg: &mut ServerConfig, config_root: &Path) -> Result<()> {
    if cfg!(windows) {
        let drivers = discover_windows_j2534_drivers();
        let existing: Vec<_> = drivers.into_iter().filter(|d| d.exists_on_disk).collect();
        if !existing.is_empty() {
            println!("\nDetected Windows J2534 PassThru drivers:");
            for (idx, drv) in existing.iter().enumerate() {
                println!(
                    "  {}. {} ({}, {}) -> {}",
                    idx + 1,
                    drv.name,
                    drv.vendor,
                    drv.arch,
                    drv.function_library
                );
            }
            let choice = prompt_with_default("Select driver number (or 'mock')", "1")?;
            if choice.eq_ignore_ascii_case("mock") {
                cfg.transport.backend = TransportBackendName::Mock;
            } else {
                let selected_idx = choice
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .filter(|&i| i < existing.len())
                    .unwrap_or(0);
                if let Some(drv) = existing.get(selected_idx) {
                    let host_is_32bit = cfg!(target_pointer_width = "32");
                    let arch_matches = (host_is_32bit && drv.arch == "32bit")
                        || (!host_is_32bit && drv.arch == "64bit");
                    if arch_matches {
                        cfg.transport.backend = TransportBackendName::J2534Native;
                        cfg.transport
                            .j2534_native
                            .library_path
                            .clone_from(&drv.function_library);
                    } else {
                        cfg.transport.backend = TransportBackendName::J2534DllBridge;
                        cfg.transport.j2534_dll_bridge.mode = DllBridgeMode::Win32Stdio;
                        cfg.transport
                            .j2534_dll_bridge
                            .dll_path
                            .clone_from(&drv.function_library);
                        if let Some(py32) = find_win32_python_executable(None) {
                            cfg.transport.j2534_dll_bridge.win32_python = py32;
                        }
                        let py_choice = prompt_with_default(
                            "32-bit Windows Python executable",
                            &cfg.transport.j2534_dll_bridge.win32_python,
                        )?;
                        cfg.transport.j2534_dll_bridge.win32_python = py_choice;
                    }
                }
            }
            return prompt_vehicle_profile(cfg, config_root);
        }
    }

    let usb = probe_mongoose_usb(cfg.transport.j2534_native.serial_device.as_deref());
    let default_backend = if Path::new(&cfg.transport.j2534_native.library_path).is_file() {
        "j2534_native"
    } else if usb.detected {
        "socketcan"
    } else {
        "mock"
    };
    if let Some(desc) = &usb.description {
        println!("Detected USB adapter: {desc}");
    }

    let backend_choice = prompt_with_default(
        "Select transport backend [mock / j2534_native / socketcan / j2534_dll_bridge]",
        default_backend,
    )?;
    cfg.transport.backend = match backend_choice.to_ascii_lowercase().as_str() {
        "j2534_native" | "j2534-native" => TransportBackendName::J2534Native,
        "socketcan" => TransportBackendName::Socketcan,
        "j2534_dll_bridge" | "j2534-dll-bridge" => TransportBackendName::J2534DllBridge,
        "mock" => TransportBackendName::Mock,
        other => {
            return Err(ObdError::InvalidArgument(format!(
                "Unknown transport backend '{other}'. Expected mock, j2534_native, socketcan, or j2534_dll_bridge."
            )));
        }
    };

    if cfg.transport.backend == TransportBackendName::Socketcan {
        cfg.transport.socketcan.hs_can_interface = prompt_with_default(
            "SocketCAN HS-CAN interface",
            &cfg.transport.socketcan.hs_can_interface,
        )?;
    } else if cfg.transport.backend == TransportBackendName::J2534Native {
        cfg.transport.j2534_native.library_path = prompt_with_default(
            "Native J2534 driver path",
            &cfg.transport.j2534_native.library_path,
        )?;
    }

    prompt_vehicle_profile(cfg, config_root)
}

fn prompt_with_default(label: &str, default: &str) -> Result<String> {
    print!("{label} (Enter for {default}): ");
    io::stdout()
        .flush()
        .map_err(|e| ObdError::Internal(format!("stdout flush failed: {e}")))?;
    let mut input = String::new();
    let bytes_read = io::stdin()
        .read_line(&mut input)
        .map_err(|e| ObdError::Internal(format!("stdin read failed: {e}")))?;
    if bytes_read == 0 {
        return Err(ObdError::InvalidArgument(
            "Interactive setup aborted on EOF (use `--non-interactive` to accept defaults).".into(),
        ));
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        Ok(default.to_string())
    } else {
        Ok(trimmed.to_string())
    }
}
