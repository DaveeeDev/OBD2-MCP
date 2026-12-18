//! Compatibility-layer transport for 32-bit Windows J2534 DLLs (`win32_stdio`, `wine_stdio`, `tcp`).
//!
//! Speaks newline-delimited JSON-RPC (`open`, `close`, `read_vbatt`, `transact`) to
//! `scripts/j2534_win32_bridge.py` / `win32_bridge_worker.py` (or a future 32-bit Rust helper),
//! enabling 64-bit Windows hosts and Linux Wine sessions to talk to 32-bit J2534 DLLs.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_STDERR_RING_BYTES: usize = 8192;

fn spawn_stderr_drainer(stderr: Option<ChildStderr>) -> Arc<Mutex<Vec<u8>>> {
    let buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
    if let Some(mut se) = stderr {
        let target = Arc::clone(&buf);
        let _ = thread::Builder::new()
            .name("obd-bridge-stderr".into())
            .spawn(move || {
                let mut chunk = [0u8; 512];
                while let Ok(n) = se.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    if let Some(slice) = chunk.get(..n) {
                        let mut guard = target
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.extend_from_slice(slice);
                        if guard.len() > MAX_STDERR_RING_BYTES {
                            let excess = guard.len().saturating_sub(MAX_STDERR_RING_BYTES);
                            guard.drain(..excess);
                        }
                    }
                }
            });
    }
    buf
}

use obd_types::{
    AdapterCapabilities, AdapterStatus, ConnectionState, DllBridgeMode, IsoTpRequest,
    IsoTpResponse, J2534DllBridgeConfig, ObdError, Result, TransportAdapter,
};
use serde_json::{Value, json};

use crate::probe::{
    find_default_windows_j2534_dll, find_win32_python_executable, probe_mongoose_usb,
};

enum BridgeChannel {
    Subprocess {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
        stderr_buf: Arc<Mutex<Vec<u8>>>,
    },
    Tcp {
        reader: BufReader<TcpStream>,
        writer: TcpStream,
    },
}

struct BridgeState {
    channel: Option<BridgeChannel>,
    req_id: u64,
    opened: bool,
    active_buses: Vec<String>,
    degraded_reason: Option<String>,
    driver_version: Option<String>,
    firmware_version: Option<String>,
    api_version: Option<String>,
}

impl BridgeState {
    fn shutdown_channel(&mut self) {
        self.opened = false;
        self.active_buses.clear();
        if let Some(BridgeChannel::Subprocess { mut child, .. }) = self.channel.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for BridgeState {
    fn drop(&mut self) {
        self.shutdown_channel();
    }
}

/// Transport talking to a 32-bit Windows J2534 DLL via `win32_stdio`, `wine_stdio`, or `tcp`.
pub struct J2534DllBridgeTransport {
    config: J2534DllBridgeConfig,
    project_root: PathBuf,
    state: Mutex<BridgeState>,
}

impl J2534DllBridgeTransport {
    pub fn new(config: J2534DllBridgeConfig, project_root: PathBuf) -> Self {
        Self {
            config,
            project_root,
            state: Mutex::new(BridgeState {
                channel: None,
                req_id: 0,
                opened: false,
                active_buses: Vec::new(),
                degraded_reason: None,
                driver_version: None,
                firmware_version: None,
                api_version: None,
            }),
        }
    }

    fn resolve_dll_path(&self) -> Result<String> {
        let raw = self.config.dll_path.trim();
        if !raw.is_empty() && !raw.eq_ignore_ascii_case("auto") {
            return Ok(raw.to_string());
        }
        if let Some(discovered) = find_default_windows_j2534_dll() {
            return Ok(discovered);
        }
        Err(ObdError::AdapterDisconnected(
            "No Windows J2534 DLL configured and none found in Windows Registry \
             (PassThruSupport.04.04). Set `transport.j2534_dll_bridge.dll_path` or run `obd-mcp setup`."
                .into(),
        ))
    }

    fn resolve_bridge_script(&self) -> Result<PathBuf> {
        let configured = PathBuf::from(&self.config.bridge_script);
        let abs = if configured.is_absolute() {
            configured
        } else {
            self.project_root.join(configured)
        };
        if abs.is_file() {
            return Ok(abs);
        }
        let fallback = self
            .project_root
            .join("src")
            .join("obd_mcp")
            .join("transport")
            .join("win32_bridge_worker.py");
        if fallback.is_file() {
            return Ok(fallback);
        }
        Err(ObdError::AdapterDisconnected(format!(
            "J2534 bridge script not found: {}",
            abs.display()
        )))
    }

    fn start_connection(&self, st: &mut BridgeState) -> Result<()> {
        if st.channel.is_some() {
            return Ok(());
        }

        match self.config.mode {
            DllBridgeMode::Win32Stdio => {
                let py_exe = find_win32_python_executable(Some(&self.config.win32_python))
                    .ok_or_else(|| {
                        ObdError::AdapterDisconnected(
                            "No 32-bit Windows Python executable found for `win32_stdio` J2534 bridge. \
                             Install 32-bit Python 3.11+ or build/use the 32-bit `obd-mcp` binary with `j2534_native`."
                                .into(),
                        )
                    })?;
                let script = self.resolve_bridge_script()?;
                let dll = self.resolve_dll_path()?;
                let is_py_launcher = Path::new(&py_exe)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| {
                        n.eq_ignore_ascii_case("py") || n.eq_ignore_ascii_case("py.exe")
                    });

                let mut cmd = Command::new(&py_exe);
                if is_py_launcher {
                    cmd.arg("-3-32");
                }
                cmd.arg(&script)
                    .arg("--dll")
                    .arg(&dll)
                    .arg("--stdio")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());

                let mut child = cmd.spawn().map_err(|e| {
                    ObdError::AdapterDisconnected(format!(
                        "Failed to start local Windows 32-bit J2534 bridge: {e}"
                    ))
                })?;
                let stdin = child.stdin.take().ok_or_else(|| {
                    ObdError::AdapterDisconnected("Bridge child stdin unavailable.".into())
                })?;
                let stdout = child.stdout.take().ok_or_else(|| {
                    ObdError::AdapterDisconnected("Bridge child stdout unavailable.".into())
                })?;
                let stderr_buf = spawn_stderr_drainer(child.stderr.take());
                st.channel = Some(BridgeChannel::Subprocess {
                    child,
                    stdin,
                    stdout: BufReader::new(stdout),
                    stderr_buf,
                });
            }
            DllBridgeMode::WineStdio => {
                let script = self.resolve_bridge_script()?;
                let dll = self.resolve_dll_path()?;
                let mut cmd = Command::new(&self.config.wine_binary);
                if let Some(prefix) = &self.config.wine_prefix {
                    cmd.env("WINEPREFIX", prefix);
                }
                if std::env::var_os("WINEDEBUG").is_none() {
                    cmd.env("WINEDEBUG", "-all");
                }
                cmd.arg(&self.config.win32_python)
                    .arg(&script)
                    .arg("--dll")
                    .arg(&dll)
                    .arg("--stdio")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());

                let mut child = cmd.spawn().map_err(|e| {
                    ObdError::AdapterDisconnected(format!(
                        "Failed to start Wine J2534 bridge ('{}'): {e}",
                        self.config.wine_binary
                    ))
                })?;
                let stdin = child.stdin.take().ok_or_else(|| {
                    ObdError::AdapterDisconnected("Wine bridge stdin unavailable.".into())
                })?;
                let stdout = child.stdout.take().ok_or_else(|| {
                    ObdError::AdapterDisconnected("Wine bridge stdout unavailable.".into())
                })?;
                let stderr_buf = spawn_stderr_drainer(child.stderr.take());
                st.channel = Some(BridgeChannel::Subprocess {
                    child,
                    stdin,
                    stdout: BufReader::new(stdout),
                    stderr_buf,
                });
            }
            DllBridgeMode::Tcp => {
                let addr = format!("{}:{}", self.config.tcp_host, self.config.tcp_port);
                let timeout = Duration::try_from_secs_f64(self.config.rpc_timeout_sec.max(1.0))
                    .unwrap_or(Duration::from_secs(10));
                let sock_addr = addr
                    .to_socket_addrs()
                    .map_err(|e| {
                        ObdError::AdapterDisconnected(format!(
                            "Failed to resolve Windows J2534 bridge address ({addr}): {e}"
                        ))
                    })?
                    .next()
                    .ok_or_else(|| {
                        ObdError::AdapterDisconnected(format!(
                            "No socket address resolved for Windows J2534 bridge ({addr})."
                        ))
                    })?;
                let stream = TcpStream::connect_timeout(&sock_addr, timeout).map_err(|e| {
                    ObdError::AdapterDisconnected(format!(
                        "TCP connection to Windows J2534 bridge ({addr}) failed: {e}"
                    ))
                })?;
                let _ = stream.set_read_timeout(Some(timeout));
                let _ = stream.set_write_timeout(Some(timeout));
                let reader_stream = stream.try_clone().map_err(|e| {
                    ObdError::AdapterDisconnected(format!("Failed to clone bridge TCP socket: {e}"))
                })?;
                st.channel = Some(BridgeChannel::Tcp {
                    reader: BufReader::new(reader_stream),
                    writer: stream,
                });
            }
        }
        Ok(())
    }

    fn rpc(&self, st: &mut BridgeState, method: &str, params: &Value) -> Result<Value> {
        self.start_connection(st)?;
        st.req_id += 1;
        let expected_id = st.req_id;
        let payload = format!(
            "{}\n",
            json!({
                "id": expected_id,
                "method": method,
                "params": params,
            })
        );

        let mut raw_resp = String::new();
        let io_result = match st.channel.as_mut() {
            Some(BridgeChannel::Subprocess {
                stdin,
                stdout,
                stderr_buf,
                ..
            }) => {
                if let Err(e) = stdin
                    .write_all(payload.as_bytes())
                    .and_then(|()| stdin.flush())
                {
                    st.shutdown_channel();
                    return Err(ObdError::AdapterDisconnected(format!(
                        "J2534 DLL bridge write failed: {e}"
                    )));
                }
                match stdout.read_line(&mut raw_resp) {
                    Ok(0) => {
                        let stderr_bytes = stderr_buf
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        let stderr_msg = String::from_utf8_lossy(&stderr_bytes);
                        st.shutdown_channel();
                        let details = stderr_msg.trim();
                        return Err(ObdError::AdapterDisconnected(format!(
                            "J2534 DLL bridge exited unexpectedly. Details: {}",
                            if details.is_empty() {
                                "no output"
                            } else {
                                details
                            }
                        )));
                    }
                    Ok(_) => Ok(()),
                    Err(e) => Err(e),
                }
            }
            Some(BridgeChannel::Tcp { reader, writer }) => {
                if let Err(e) = writer
                    .write_all(payload.as_bytes())
                    .and_then(|()| writer.flush())
                {
                    st.shutdown_channel();
                    return Err(ObdError::AdapterDisconnected(format!(
                        "TCP J2534 bridge write failed: {e}"
                    )));
                }
                match reader.read_line(&mut raw_resp) {
                    Ok(0) => {
                        st.shutdown_channel();
                        return Err(ObdError::AdapterDisconnected(
                            "TCP connection to Windows J2534 bridge was closed.".into(),
                        ));
                    }
                    Ok(_) => Ok(()),
                    Err(e) => Err(e),
                }
            }
            None => {
                return Err(ObdError::AdapterDisconnected(
                    "J2534 DLL bridge channel not initialized.".into(),
                ));
            }
        };

        if let Err(e) = io_result {
            // Shut down channel even on timeout so a late response can never desync future RPCs.
            st.shutdown_channel();
            if e.kind() == std::io::ErrorKind::TimedOut
                || e.kind() == std::io::ErrorKind::WouldBlock
            {
                return Err(ObdError::ProtocolTimeout(format!(
                    "J2534 DLL bridge timeout on '{method}' after {}s.",
                    self.config.rpc_timeout_sec
                )));
            }
            return Err(ObdError::AdapterDisconnected(format!(
                "J2534 DLL bridge I/O error: {e}"
            )));
        }

        let parsed: Value = serde_json::from_str(&raw_resp).map_err(|e| {
            st.shutdown_channel();
            ObdError::AdapterDisconnected(format!(
                "Invalid JSON response from J2534 DLL bridge ({e}): {}",
                raw_resp.trim()
            ))
        })?;

        if let Some(resp_id) = parsed.get("id").and_then(Value::as_u64)
            && resp_id != expected_id
        {
            st.shutdown_channel();
            return Err(ObdError::AdapterDisconnected(format!(
                "J2534 DLL bridge RPC ID mismatch (expected {expected_id}, got {resp_id})."
            )));
        }

        if !parsed.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            let err_kind = parsed
                .get("error_kind")
                .and_then(Value::as_str)
                .unwrap_or("adapter");
            let err_msg = parsed
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Unknown bridge error")
                .to_string();
            return match err_kind {
                "no_vehicle" => Err(ObdError::NoVehicleResponse(err_msg)),
                "timeout" => Err(ObdError::ProtocolTimeout(err_msg)),
                _ => Err(ObdError::AdapterDisconnected(err_msg)),
            };
        }

        Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
    }

    fn open_locked(&self, st: &mut BridgeState) -> Result<()> {
        if st.opened {
            return Ok(());
        }
        let mut last_err = None;
        for attempt in 0..2 {
            let resolved_dll = match self.config.mode {
                DllBridgeMode::Win32Stdio | DllBridgeMode::WineStdio => self.resolve_dll_path()?,
                DllBridgeMode::Tcp => self.config.dll_path.clone(),
            };
            match self.rpc(
                st,
                "open",
                &json!({
                    "dll_path": resolved_dll,
                    "enable_ms_can": self.config.enable_ms_can,
                }),
            ) {
                Ok(res) => {
                    st.opened = true;
                    st.active_buses = res
                        .get("active_buses")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(ToString::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    st.degraded_reason = res
                        .get("degraded_reason")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    st.driver_version = res
                        .get("dll_version")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    st.firmware_version = res
                        .get("firmware_version")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    st.api_version = res
                        .get("api_version")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    return Ok(());
                }
                Err(err) => {
                    last_err = Some(err);
                    if attempt == 0 {
                        thread::sleep(Duration::from_millis(400));
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            ObdError::AdapterDisconnected("Failed to open J2534 DLL bridge.".into())
        }))
    }

    fn build_capabilities(
        st: &BridgeState,
        vbatt_available: bool,
        enable_ms_can: bool,
    ) -> AdapterCapabilities {
        let mut supported_buses = vec!["hs_can".to_string()];
        if enable_ms_can {
            supported_buses.push("ms_can".to_string());
        }
        AdapterCapabilities {
            supports_hs_can: st.active_buses.iter().any(|b| b == "hs_can"),
            supports_ms_can: st.active_buses.iter().any(|b| b == "ms_can"),
            supports_vbatt: vbatt_available,
            supports_pin_switching: st.active_buses.iter().any(|b| b == "ms_can"),
            supports_29bit_can: true,
            supports_isotp_extended_addr: false,
            supports_multiframe_isotp: true,
            supports_raw_can: false,
            max_payload_bytes: 4095,
            max_recommended_rps: 40,
            supports_active_tests: true,
            supported_buses,
            active_buses: st.active_buses.clone(),
            degraded_reason: st.degraded_reason.clone(),
        }
    }
}

impl TransportAdapter for J2534DllBridgeTransport {
    fn backend_name(&self) -> &'static str {
        "j2534_dll_bridge"
    }

    fn open(&self) -> Result<()> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.open_locked(&mut st)
    }

    fn close(&self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.opened {
            let _ = self.rpc(&mut st, "close", &json!({}));
        }
        st.shutdown_channel();
    }

    fn is_bus_available(&self, bus: &str) -> bool {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !st.opened {
            let _ = self.open_locked(&mut st);
        }
        st.active_buses.iter().any(|b| b == bus)
    }

    fn read_vbatt(&self) -> Option<f64> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !st.opened {
            return None;
        }
        self.rpc(&mut st, "read_vbatt", &json!({}))
            .ok()
            .and_then(|v| v.get("vbatt_v").and_then(Value::as_f64))
    }

    fn capabilities(&self) -> AdapterCapabilities {
        let st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::build_capabilities(&st, st.opened, self.config.enable_ms_can)
    }

    fn get_status(&self) -> AdapterStatus {
        let usb = probe_mongoose_usb(None);
        let mut notes = vec![format!(
            "DLL compatibility layer active (mode: {}).",
            self.config.mode.as_str()
        )];
        if let Some(hint) = &usb.permission_hint {
            notes.push(hint.clone());
        }

        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !st.opened
            && let Err(err) = self.open_locked(&mut st)
        {
            let msg = err.to_string();
            notes.push(msg.clone());
            return AdapterStatus {
                backend: self.backend_name().into(),
                state: ConnectionState::AdapterDisconnected,
                connected: false,
                adapter_name: format!("J2534 DLL Bridge ({})", self.config.mode.as_str()),
                driver_version: None,
                firmware_version: None,
                api_version: None,
                vbatt_v: None,
                usb_device_detected: usb.detected,
                usb_description: usb.description,
                serial_device: usb.serial_device,
                serial_readable: usb.serial_readable,
                available_tty_acm: usb.available_tty_acm,
                capabilities: AdapterCapabilities {
                    supports_hs_can: false,
                    supports_ms_can: false,
                    supports_vbatt: false,
                    supports_pin_switching: false,
                    supports_29bit_can: true,
                    supports_isotp_extended_addr: false,
                    supports_multiframe_isotp: true,
                    supports_raw_can: false,
                    max_payload_bytes: 4095,
                    max_recommended_rps: 40,
                    supports_active_tests: true,
                    supported_buses: vec!["hs_can".into()],
                    active_buses: Vec::new(),
                    degraded_reason: Some(msg),
                },
                notes,
            };
        }

        let vbatt = self
            .rpc(&mut st, "read_vbatt", &json!({}))
            .ok()
            .and_then(|v| v.get("vbatt_v").and_then(Value::as_f64));
        if let Some(reason) = &st.degraded_reason {
            notes.push(reason.clone());
        }
        let has_power = vbatt.is_some_and(|v| v >= 6.0);
        let state = if has_power && !st.active_buses.is_empty() {
            ConnectionState::VehicleConnected
        } else {
            ConnectionState::AdapterReadyNoVehicle
        };

        AdapterStatus {
            backend: self.backend_name().into(),
            state,
            connected: true,
            adapter_name: format!("J2534 DLL Bridge ({})", self.config.mode.as_str()),
            driver_version: st.driver_version.clone(),
            firmware_version: st.firmware_version.clone(),
            api_version: st.api_version.clone(),
            vbatt_v: vbatt,
            usb_device_detected: usb.detected,
            usb_description: usb.description,
            serial_device: usb.serial_device,
            serial_readable: usb.serial_readable,
            available_tty_acm: usb.available_tty_acm,
            capabilities: Self::build_capabilities(&st, vbatt.is_some(), self.config.enable_ms_can),
            notes,
        }
    }

    fn transact(&self, request: &IsoTpRequest) -> Result<IsoTpResponse> {
        if request.target_address.is_some() || request.source_address.is_some() {
            return Err(ObdError::InvalidArgument(
                "ISO-TP extended addressing (target_address/source_address) is not supported by `j2534_dll_bridge`."
                    .into(),
            ));
        }
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !st.opened {
            self.open_locked(&mut st)?;
        }
        let start = Instant::now();
        let res = self.rpc(
            &mut st,
            "transact",
            &json!({
                "bus": request.bus,
                "tx_id": request.tx_id,
                "rx_id": request.rx_id,
                "payload_hex": hex::encode(&request.payload),
                "timeout_ms": request.timeout_ms,
                "extended_addressing": request.extended_addressing,
            }),
        )?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let payload_hex = res.get("payload_hex").and_then(Value::as_str).unwrap_or("");
        let payload = hex::decode(payload_hex).map_err(|e| {
            ObdError::AdapterDisconnected(format!("Invalid hex payload from J2534 bridge: {e}"))
        })?;
        let rx_id = res
            .get("rx_id")
            .and_then(Value::as_u64)
            .map_or(request.rx_id, |v| v as u32);
        let latency_ms = (res
            .get("latency_ms")
            .and_then(Value::as_f64)
            .unwrap_or(elapsed_ms)
            * 100.0)
            .round()
            / 100.0;

        Ok(IsoTpResponse {
            rx_id,
            payload,
            latency_ms,
        })
    }
}
