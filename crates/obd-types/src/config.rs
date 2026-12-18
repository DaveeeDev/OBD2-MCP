//! Strongly-typed server configuration loaded from YAML and safe environment overrides.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{ObdError, Result};

/// Hardware or simulator transport backend selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TransportBackendName {
    #[default]
    Mock,
    J2534Native,
    J2534DllBridge,
    Socketcan,
}

impl TransportBackendName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mock => "mock",
            Self::J2534Native => "j2534_native",
            Self::J2534DllBridge => "j2534_dll_bridge",
            Self::Socketcan => "socketcan",
        }
    }

    pub fn parse_env(raw: &str) -> Result<Self> {
        match raw.trim() {
            "mock" => Ok(Self::Mock),
            "j2534_native" => Ok(Self::J2534Native),
            "j2534_dll_bridge" => Ok(Self::J2534DllBridge),
            "socketcan" => Ok(Self::Socketcan),
            other => Err(ObdError::Configuration(format!(
                "Invalid OBD_TRANSPORT_BACKEND='{other}'"
            ))),
        }
    }
}

/// Deterministic offline mock scenarios for desk testing and CI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MockScenarioName {
    NormalIdle,
    #[default]
    BrakingStallD5,
    NoVehicle,
}

impl MockScenarioName {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NormalIdle => "normal_idle",
            Self::BrakingStallD5 => "braking_stall_d5",
            Self::NoVehicle => "no_vehicle",
        }
    }

    pub fn parse_env(raw: &str) -> Result<Self> {
        match raw.trim() {
            "normal_idle" => Ok(Self::NormalIdle),
            "braking_stall_d5" => Ok(Self::BrakingStallD5),
            "no_vehicle" => Ok(Self::NoVehicle),
            other => Err(ObdError::Configuration(format!(
                "Invalid OBD_MOCK_SCENARIO='{other}'"
            ))),
        }
    }
}

/// Bridge execution mode for Windows 32-bit J2534 DLLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DllBridgeMode {
    #[default]
    WineStdio,
    Win32Stdio,
    Tcp,
}

impl DllBridgeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WineStdio => "wine_stdio",
            Self::Win32Stdio => "win32_stdio",
            Self::Tcp => "tcp",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VehicleConfig {
    #[serde(default = "default_vehicle_profile")]
    pub profile: String,
    #[serde(default = "default_context_file")]
    pub context_file: String,
}

fn default_vehicle_profile() -> String {
    "profiles/vehicles/generic_obd2.yaml".to_string()
}

fn default_context_file() -> String {
    "config/vehicle_context.yaml".to_string()
}

impl Default for VehicleConfig {
    fn default() -> Self {
        Self {
            profile: default_vehicle_profile(),
            context_file: default_context_file(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MockTransportConfig {
    #[serde(default)]
    pub scenario: MockScenarioName,
    #[serde(default = "default_vbatt")]
    pub vbatt_v: f64,
}

fn default_vbatt() -> f64 {
    12.6
}

impl Default for MockTransportConfig {
    fn default() -> Self {
        Self {
            scenario: MockScenarioName::default(),
            vbatt_v: default_vbatt(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct J2534NativeConfig {
    #[serde(default = "default_native_lib")]
    pub library_path: String,
    #[serde(default = "default_serial_device")]
    pub serial_device: Option<String>,
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default = "default_true")]
    pub enable_ms_can: bool,
}

fn default_native_lib() -> String {
    "/usr/local/lib/libmongoose_j2534.so".to_string()
}

#[allow(clippy::unnecessary_wraps)]
fn default_serial_device() -> Option<String> {
    Some("/dev/ttyACM0".to_string())
}

fn default_true() -> bool {
    true
}

impl Default for J2534NativeConfig {
    fn default() -> Self {
        Self {
            library_path: default_native_lib(),
            serial_device: default_serial_device(),
            device_name: None,
            enable_ms_can: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct J2534DllBridgeConfig {
    #[serde(default)]
    pub mode: DllBridgeMode,
    #[serde(default = "default_dll_path")]
    pub dll_path: String,
    #[serde(default = "default_wine_binary")]
    pub wine_binary: String,
    #[serde(default)]
    pub wine_prefix: Option<String>,
    #[serde(default = "default_win32_python")]
    pub win32_python: String,
    #[serde(default = "default_bridge_script")]
    pub bridge_script: String,
    #[serde(default = "default_tcp_host")]
    pub tcp_host: String,
    #[serde(default = "default_tcp_port")]
    pub tcp_port: u16,
    #[serde(default = "default_rpc_timeout")]
    pub rpc_timeout_sec: f64,
    #[serde(default = "default_true")]
    pub enable_ms_can: bool,
}

fn default_dll_path() -> String {
    "auto".to_string()
}

fn default_wine_binary() -> String {
    "wine".to_string()
}

fn default_win32_python() -> String {
    r"C:\Python311-32\python.exe".to_string()
}

fn default_bridge_script() -> String {
    "scripts/j2534_win32_bridge.py".to_string()
}

fn default_tcp_host() -> String {
    "127.0.0.1".to_string()
}

fn default_tcp_port() -> u16 {
    25340
}

fn default_rpc_timeout() -> f64 {
    10.0
}

impl Default for J2534DllBridgeConfig {
    fn default() -> Self {
        Self {
            mode: DllBridgeMode::default(),
            dll_path: default_dll_path(),
            wine_binary: default_wine_binary(),
            wine_prefix: None,
            win32_python: default_win32_python(),
            bridge_script: default_bridge_script(),
            tcp_host: default_tcp_host(),
            tcp_port: default_tcp_port(),
            rpc_timeout_sec: default_rpc_timeout(),
            enable_ms_can: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SocketCanConfig {
    #[serde(default = "default_can_iface")]
    pub hs_can_interface: String,
    #[serde(default)]
    pub ms_can_interface: Option<String>,
}

fn default_can_iface() -> String {
    "can0".to_string()
}

impl Default for SocketCanConfig {
    fn default() -> Self {
        Self {
            hs_can_interface: default_can_iface(),
            ms_can_interface: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TransportConfig {
    #[serde(default)]
    pub backend: TransportBackendName,
    #[serde(default)]
    pub mock: MockTransportConfig,
    #[serde(default)]
    pub j2534_native: J2534NativeConfig,
    #[serde(default)]
    pub j2534_dll_bridge: J2534DllBridgeConfig,
    #[serde(default)]
    pub socketcan: SocketCanConfig,
}

/// User-controlled safety policy flags. Never modifiable via MCP tools.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SafetyPolicyConfig {
    #[serde(default)]
    pub allow_clear_dtcs: bool,
    #[serde(default = "default_token_ttl")]
    pub confirmation_token_ttl_sec: u64,
}

fn default_token_ttl() -> u64 {
    60
}

impl Default for SafetyPolicyConfig {
    fn default() -> Self {
        Self {
            allow_clear_dtcs: false,
            confirmation_token_ttl_sec: default_token_ttl(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    #[serde(default = "default_logs_dir")]
    pub logs_dir: String,
    #[serde(default = "default_recordings_dir")]
    pub recordings_dir: String,
    #[serde(default = "default_backups_dir")]
    pub backups_dir: String,
}

fn default_logs_dir() -> String {
    "logs".to_string()
}

fn default_recordings_dir() -> String {
    "recordings".to_string()
}

fn default_backups_dir() -> String {
    "backups".to_string()
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            logs_dir: default_logs_dir(),
            recordings_dir: default_recordings_dir(),
            backups_dir: default_backups_dir(),
        }
    }
}

/// Complete validated server configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    #[serde(default)]
    pub vehicle: VehicleConfig,
    #[serde(default)]
    pub transport: TransportConfig,
    #[serde(default)]
    pub safety: SafetyPolicyConfig,
    #[serde(default)]
    pub storage: StorageConfig,
}

impl ServerConfig {
    pub fn validate(&self) -> Result<()> {
        if self.vehicle.profile.trim().is_empty() {
            return Err(ObdError::Configuration(
                "vehicle.profile cannot be empty".into(),
            ));
        }
        if !(0.0..=18.0).contains(&self.transport.mock.vbatt_v) {
            return Err(ObdError::Configuration(
                "transport.mock.vbatt_v must be in 0.0..=18.0".into(),
            ));
        }
        if !(10..=300).contains(&self.safety.confirmation_token_ttl_sec) {
            return Err(ObdError::Configuration(
                "safety.confirmation_token_ttl_sec must be in 10..=300".into(),
            ));
        }
        if !(0.5..=60.0).contains(&self.transport.j2534_dll_bridge.rpc_timeout_sec) {
            return Err(ObdError::Configuration(
                "transport.j2534_dll_bridge.rpc_timeout_sec must be in 0.5..=60.0".into(),
            ));
        }
        Ok(())
    }
}

/// Locate the project root containing `profiles/` and either `Cargo.toml` or `pyproject.toml`.
pub fn find_project_root(start: Option<&Path>) -> PathBuf {
    let mut bases = Vec::new();
    if let Some(s) = start {
        bases.push(s.to_path_buf());
    } else {
        if let Ok(cwd) = std::env::current_dir() {
            bases.push(cwd);
        }
        if let Ok(exe) = std::env::current_exe()
            && let Some(parent) = exe.parent()
        {
            bases.push(parent.to_path_buf());
        }
    }

    for base in bases {
        let mut cur: Option<&Path> = Some(base.as_path());
        while let Some(dir) = cur {
            if dir.join("Cargo.toml").is_file() && dir.join("profiles").is_dir() {
                return dir.to_path_buf();
            }
            cur = dir.parent();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Default hidden per-user configuration directory (`~/.config/obd2-mcp` on Linux, `%APPDATA%\OBD2-MCP` on Windows).
pub fn default_user_config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(app_data) = std::env::var_os("APPDATA")
            && !app_data.is_empty()
        {
            return PathBuf::from(app_data).join("OBD2-MCP");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("obd2-mcp");
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home).join(".config").join("obd2-mcp");
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Default hidden per-user runtime data directory (`~/.local/share/obd2-mcp` on Linux, `%LOCALAPPDATA%\OBD2-MCP` on Windows).
pub fn default_user_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
            && !local_app_data.is_empty()
        {
            return PathBuf::from(local_app_data).join("OBD2-MCP");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("obd2-mcp");
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("obd2-mcp");
        }
    }
    default_user_config_dir()
}

/// Strip Windows verbatim `\\?\` prefix if `canonicalize` added one.
pub fn clean_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

/// Resolve a relative path against `project_root` unless already absolute, returning a clean path.
pub fn resolve_project_path(raw_path: &str, project_root: &Path) -> PathBuf {
    let p = Path::new(raw_path);
    let combined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        project_root.join(p)
    };
    clean_path(&combined)
}

/// Convert a potentially relative path into a clean absolute path string anchored at `project_root`.
pub fn absolutize_project_path(raw_path: &str, project_root: &Path) -> String {
    let abs_root = std::fs::canonicalize(project_root)
        .map_or_else(|_| clean_path(project_root), |p| clean_path(&p));
    resolve_project_path(raw_path, &abs_root)
        .display()
        .to_string()
}

/// Load `ServerConfig` from an explicit path, `config/server.yaml`, or `config/server.example.yaml`,
/// applying safe operational environment overrides (`OBD_TRANSPORT_BACKEND`, `OBD_VEHICLE_PROFILE`,
/// `OBD_MOCK_SCENARIO`).
pub fn load_server_config(config_path: Option<&Path>) -> Result<(ServerConfig, PathBuf)> {
    let start_hint = config_path.and_then(Path::parent);
    let root = find_project_root(start_hint);

    let chosen = if let Some(explicit) = config_path {
        let resolved = if explicit.is_absolute() {
            explicit.to_path_buf()
        } else {
            resolve_project_path(&explicit.to_string_lossy(), &root)
        };
        if !resolved.is_file() {
            return Err(ObdError::Configuration(format!(
                "Configuration file not found: {}",
                resolved.display()
            )));
        }
        Some(resolved)
    } else {
        let local = root.join("config/server.yaml");
        let user_cfg = default_user_config_dir().join("config/server.yaml");
        let example = root.join("config/server.example.yaml");
        if local.is_file() {
            Some(local)
        } else if user_cfg.is_file() {
            Some(user_cfg)
        } else if example.is_file() {
            Some(example)
        } else {
            None
        }
    };

    let mut config = if let Some(path) = chosen {
        let text = std::fs::read_to_string(&path).map_err(|e| {
            ObdError::Configuration(format!("Failed to read {}: {e}", path.display()))
        })?;
        if text.trim().is_empty() {
            ServerConfig::default()
        } else {
            serde_yaml_ng::from_str::<ServerConfig>(&text).map_err(|e| {
                ObdError::Configuration(format!(
                    "Invalid server configuration in {}: {e}",
                    path.display()
                ))
            })?
        }
    } else {
        ServerConfig::default()
    };

    if let Ok(env_backend) = std::env::var("OBD_TRANSPORT_BACKEND")
        && !env_backend.trim().is_empty()
    {
        config.transport.backend = TransportBackendName::parse_env(&env_backend)?;
    }
    if let Ok(env_profile) = std::env::var("OBD_VEHICLE_PROFILE")
        && !env_profile.trim().is_empty()
    {
        config.vehicle.profile = env_profile;
    }
    if let Ok(env_scenario) = std::env::var("OBD_MOCK_SCENARIO")
        && !env_scenario.trim().is_empty()
    {
        config.transport.mock.scenario = MockScenarioName::parse_env(&env_scenario)?;
    }

    config.validate()?;
    let final_root = if root.join("profiles").is_dir() {
        root
    } else {
        let profile_hint = Path::new(&config.vehicle.profile);
        if profile_hint.is_absolute() {
            find_project_root(profile_hint.parent())
        } else {
            root
        }
    };
    Ok((config, final_root))
}
