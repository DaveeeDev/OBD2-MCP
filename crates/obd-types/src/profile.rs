//! Strict declarative YAML schemas for vehicle, platform, and ECU profiles.
//!
//! 100% compatible with existing `profiles/` YAML files while adding optional
//! Phase 5 addressing metadata (`isotp_target_address`, `isotp_source_address`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{ObdError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScalingKind {
    #[default]
    Linear,
    SignedLinear,
    Bitmask,
    Enum,
    Ascii,
    RawHex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalProtocol {
    Obd2,
    Uds,
}

impl SignalProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Obd2 => "obd2",
            Self::Uds => "uds",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Endianness {
    #[default]
    Big,
    Little,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticActionService {
    #[serde(rename = "io_control_0x2f")]
    IoControl0x2f,
    #[serde(rename = "routine_0x31")]
    Routine0x31,
}

impl DiagnosticActionService {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::IoControl0x2f => "io_control_0x2f",
            Self::Routine0x31 => "routine_0x31",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticActionRisk {
    Caution,
    #[default]
    ActiveTest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EngineStateRequirement {
    #[default]
    Off,
    Running,
    Any,
}

impl EngineStateRequirement {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Running => "running",
            Self::Any => "any",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum J2534ProtocolKind {
    #[default]
    #[serde(rename = "ISO15765")]
    Iso15765,
    #[serde(rename = "ISO15765_PS")]
    Iso15765Ps,
}

/// Declarative, code-free signal decoding specification (never uses `eval`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScalingSpec {
    #[serde(default)]
    pub kind: ScalingKind,
    #[serde(default)]
    pub byte_offset: usize,
    #[serde(default = "default_one_usize")]
    pub byte_length: usize,
    #[serde(default)]
    pub endian: Endianness,
    #[serde(default = "default_one_f64")]
    pub scale: f64,
    #[serde(default)]
    pub offset: f64,
    #[serde(default)]
    pub bit_mask: Option<u64>,
    #[serde(default)]
    pub bit_shift: u32,
    #[serde(default)]
    pub enum_values: Option<BTreeMap<i64, String>>,
    #[serde(default = "default_decimals")]
    pub decimals: u32,
}

fn default_one_usize() -> usize {
    1
}
fn default_one_f64() -> f64 {
    1.0
}
fn default_decimals() -> u32 {
    2
}

impl Default for ScalingSpec {
    fn default() -> Self {
        Self {
            kind: ScalingKind::Linear,
            byte_offset: 0,
            byte_length: 1,
            endian: Endianness::Big,
            scale: 1.0,
            offset: 0.0,
            bit_mask: None,
            bit_shift: 0,
            enum_values: None,
            decimals: 2,
        }
    }
}

impl ScalingSpec {
    pub fn validate(&self) -> Result<()> {
        if self.byte_offset > 512 {
            return Err(ObdError::ProfileValidation(format!(
                "scaling.byte_offset {} exceeds maximum 512",
                self.byte_offset
            )));
        }
        if self.byte_length == 0 || self.byte_length > 512 {
            return Err(ObdError::ProfileValidation(format!(
                "scaling.byte_length {} must be in 1..=512",
                self.byte_length
            )));
        }
        if self.bit_shift > 63 {
            return Err(ObdError::ProfileValidation(format!(
                "scaling.bit_shift {} must be <= 63",
                self.bit_shift
            )));
        }
        if self.decimals > 6 {
            return Err(ObdError::ProfileValidation(format!(
                "scaling.decimals {} must be <= 6",
                self.decimals
            )));
        }
        if !self.scale.is_finite() || !self.offset.is_finite() {
            return Err(ObdError::ProfileValidation(
                "scaling.scale and scaling.offset must be finite numbers".into(),
            ));
        }
        if matches!(
            self.kind,
            ScalingKind::Linear
                | ScalingKind::SignedLinear
                | ScalingKind::Bitmask
                | ScalingKind::Enum
        ) && self.byte_length > 8
        {
            return Err(ObdError::ProfileValidation(format!(
                "scaling.byte_length {} exceeds 8 bytes for numeric scaling",
                self.byte_length
            )));
        }
        if self.kind == ScalingKind::Bitmask {
            match self.bit_mask {
                None | Some(0) => {
                    return Err(ObdError::ProfileValidation(
                        "non-zero bit_mask is required when scaling.kind == 'bitmask'".into(),
                    ));
                }
                Some(_) => {}
            }
        }
        if self.kind == ScalingKind::Enum
            && self.enum_values.as_ref().is_none_or(BTreeMap::is_empty)
        {
            return Err(ObdError::ProfileValidation(
                "enum_values is required when scaling.kind == 'enum'".into(),
            ));
        }
        Ok(())
    }
}

fn is_valid_snake_id(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Single readable OBD II PID or UDS DID signal.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalDefinition {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub protocol: Option<SignalProtocol>,
    #[serde(default)]
    pub pid: Option<u8>,
    #[serde(default)]
    pub did: Option<u16>,
    #[serde(default)]
    pub unit: String,
    #[serde(default = "default_category")]
    pub category: String,
    #[serde(default)]
    pub scaling: ScalingSpec,
    #[serde(default)]
    pub verified: bool,
    #[serde(default = "default_source")]
    pub source: String,
}

fn default_category() -> String {
    "general".to_string()
}
fn default_source() -> String {
    "unspecified".to_string()
}

impl SignalDefinition {
    /// Validate identifier rules and auto-infer `protocol` from `did`/`pid`.
    pub fn normalize_and_validate(&mut self) -> Result<()> {
        if !is_valid_snake_id(&self.id) {
            return Err(ObdError::ProfileValidation(format!(
                "Signal id '{}' must match ^[a-z0-9_]+$",
                self.id
            )));
        }
        if self.name.trim().is_empty() {
            return Err(ObdError::ProfileValidation(format!(
                "Signal '{}' name cannot be empty",
                self.id
            )));
        }
        if self.pid.is_some() && self.did.is_some() {
            return Err(ObdError::ProfileValidation(format!(
                "Signal '{}' cannot set both 'pid' and 'did'",
                self.id
            )));
        }
        if self.protocol.is_none() {
            if self.did.is_some() {
                self.protocol = Some(SignalProtocol::Uds);
            } else if self.pid.is_some() {
                self.protocol = Some(SignalProtocol::Obd2);
            } else {
                return Err(ObdError::ProfileValidation(format!(
                    "Signal '{}' must define either 'did' (UDS) or 'pid' (OBD II)",
                    self.id
                )));
            }
        }
        match self.protocol {
            Some(SignalProtocol::Obd2) if self.pid.is_none() => {
                return Err(ObdError::ProfileValidation(format!(
                    "Signal '{}' (obd2) requires 'pid'",
                    self.id
                )));
            }
            Some(SignalProtocol::Uds) if self.did.is_none() => {
                return Err(ObdError::ProfileValidation(format!(
                    "Signal '{}' (uds) requires 'did'",
                    self.id
                )));
            }
            _ => {}
        }
        self.scaling.validate()
    }

    pub fn resolved_protocol(&self) -> SignalProtocol {
        self.protocol.unwrap_or_else(|| {
            if self.did.is_some() {
                SignalProtocol::Uds
            } else {
                SignalProtocol::Obd2
            }
        })
    }
}

/// Physical CAN bus definition within a platform profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusDefinition {
    pub id: String,
    pub name: String,
    pub baudrate: u32,
    pub obd_pins: Vec<u8>,
    #[serde(default)]
    pub j2534_protocol: J2534ProtocolKind,
    #[serde(default = "default_max_rps")]
    pub max_requests_per_sec: f64,
    #[serde(default)]
    pub notes: String,
}

fn default_max_rps() -> f64 {
    20.0
}

impl BusDefinition {
    pub fn validate(&self) -> Result<()> {
        if !is_valid_snake_id(&self.id) {
            return Err(ObdError::ProfileValidation(format!(
                "Bus id '{}' must match ^[a-z0-9_]+$",
                self.id
            )));
        }
        if !(10_000..=1_000_000).contains(&self.baudrate) {
            return Err(ObdError::ProfileValidation(format!(
                "Bus '{}' baudrate {} out of range 10000..=1000000",
                self.id, self.baudrate
            )));
        }
        if self.obd_pins.len() != 2 {
            return Err(ObdError::ProfileValidation(format!(
                "Bus '{}' obd_pins must contain exactly 2 pins",
                self.id
            )));
        }
        if !(self.max_requests_per_sec > 0.0 && self.max_requests_per_sec <= 50.0) {
            return Err(ObdError::ProfileValidation(format!(
                "Bus '{}' max_requests_per_sec must be in (0.0, 50.0]",
                self.id
            )));
        }
        Ok(())
    }
}

/// Live vehicle preconditions enforced before executing a Tier-1 active test.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreconditionSpec {
    #[serde(default)]
    pub engine_state: EngineStateRequirement,
    #[serde(default)]
    pub max_vehicle_speed_kmh: f64,
    #[serde(default = "default_min_vbatt")]
    pub min_vbatt_v: f64,
}

fn default_min_vbatt() -> f64 {
    11.8
}

impl Default for PreconditionSpec {
    fn default() -> Self {
        Self {
            engine_state: EngineStateRequirement::Off,
            max_vehicle_speed_kmh: 0.0,
            min_vbatt_v: default_min_vbatt(),
        }
    }
}

impl PreconditionSpec {
    pub fn validate(&self) -> Result<()> {
        if !(0.0..=5.0).contains(&self.max_vehicle_speed_kmh) {
            return Err(ObdError::ProfileValidation(
                "preconditions.max_vehicle_speed_kmh must be in 0.0..=5.0".into(),
            ));
        }
        if !(10.0..=15.0).contains(&self.min_vbatt_v) {
            return Err(ObdError::ProfileValidation(
                "preconditions.min_vbatt_v must be in 10.0..=15.0".into(),
            ));
        }
        Ok(())
    }
}

/// Profile-whitelisted Tier-1 ECU actuator test (`0x2F`) or diagnostic routine (`0x31`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticActionDefinition {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub service: DiagnosticActionService,
    pub identifier: u16,
    #[serde(default)]
    pub default_params_hex: String,
    #[serde(default)]
    pub allowed_param_min: Option<u8>,
    #[serde(default)]
    pub allowed_param_max: Option<u8>,
    #[serde(default)]
    pub risk_level: DiagnosticActionRisk,
    #[serde(default = "default_true_bool")]
    pub is_two_phase: bool,
    #[serde(default = "default_action_duration")]
    pub max_duration_sec: u64,
    #[serde(default = "default_true_bool")]
    pub requires_extended_session: bool,
    #[serde(default)]
    pub preconditions: PreconditionSpec,
    pub user_warning: String,
    #[serde(default)]
    pub verified: bool,
    #[serde(default = "default_source")]
    pub source: String,
}

fn default_true_bool() -> bool {
    true
}
fn default_action_duration() -> u64 {
    15
}

impl DiagnosticActionDefinition {
    pub fn validate(&self) -> Result<()> {
        if !is_valid_snake_id(&self.id) {
            return Err(ObdError::ProfileValidation(format!(
                "Action id '{}' must match ^[a-z0-9_]+$",
                self.id
            )));
        }
        if self.user_warning.len() < 10 {
            return Err(ObdError::ProfileValidation(format!(
                "Action '{}' user_warning must be at least 10 characters",
                self.id
            )));
        }
        if !(1..=60).contains(&self.max_duration_sec) {
            return Err(ObdError::ProfileValidation(format!(
                "Action '{}' max_duration_sec must be in 1..=60",
                self.id
            )));
        }
        if !self.default_params_hex.is_empty() && hex::decode(&self.default_params_hex).is_err() {
            return Err(ObdError::ProfileValidation(format!(
                "Action '{}': invalid default_params_hex '{}'",
                self.id, self.default_params_hex
            )));
        }
        if let (Some(lo), Some(hi)) = (self.allowed_param_min, self.allowed_param_max)
            && lo > hi
        {
            return Err(ObdError::ProfileValidation(format!(
                "Action '{}': allowed_param_min ({lo}) must be <= allowed_param_max ({hi})",
                self.id
            )));
        }
        self.preconditions.validate()
    }
}

/// Declarative ECU definition (addresses, capabilities, signals, diagnostic actions).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EcuDefinition {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub role: String,
    pub bus: String,
    pub tx_id: u32,
    pub rx_id: u32,
    #[serde(default)]
    pub extended_addressing: bool,
    /// Optional Phase 5 ISO 15765-2 extended target address byte (`N_TA`, e.g. gateway routing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isotp_target_address: Option<u8>,
    /// Optional Phase 5 ISO 15765-2 extended source address byte (`N_SA`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isotp_source_address: Option<u8>,
    #[serde(default)]
    pub supports_obd2: bool,
    #[serde(default = "default_true_bool")]
    pub supports_uds: bool,
    #[serde(default)]
    pub supports_multi_did: bool,
    #[serde(default = "default_one_usize")]
    pub max_dids_per_request: usize,
    #[serde(default)]
    pub inherit_obd2_base: bool,
    #[serde(default = "default_identification_dids")]
    pub identification_dids: Vec<u16>,
    #[serde(default)]
    pub verified: bool,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub signals: Vec<SignalDefinition>,
    #[serde(default)]
    pub diagnostic_actions: Vec<DiagnosticActionDefinition>,
}

fn default_identification_dids() -> Vec<u16> {
    vec![0xF190, 0xF187, 0xF188, 0xF191]
}

impl EcuDefinition {
    pub fn normalize_and_validate(&mut self) -> Result<()> {
        if !is_valid_snake_id(&self.id) {
            return Err(ObdError::ProfileValidation(format!(
                "ECU id '{}' must match ^[a-z0-9_]+$",
                self.id
            )));
        }
        if self.tx_id > 0x1FFF_FFFF || self.rx_id > 0x1FFF_FFFF {
            return Err(ObdError::ProfileValidation(format!(
                "ECU '{}' CAN IDs out of 29-bit range",
                self.id
            )));
        }
        if !self.supports_multi_did && self.max_dids_per_request > 1 {
            return Err(ObdError::ProfileValidation(format!(
                "ECU '{}': max_dids_per_request > 1 requires supports_multi_did=true",
                self.id
            )));
        }
        if self.max_dids_per_request == 0 || self.max_dids_per_request > 12 {
            return Err(ObdError::ProfileValidation(format!(
                "ECU '{}': max_dids_per_request must be in 1..=12",
                self.id
            )));
        }
        for sig in &mut self.signals {
            sig.normalize_and_validate()?;
        }
        for act in &self.diagnostic_actions {
            act.validate()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseSignalsFile {
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub signals: Vec<SignalDefinition>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformFile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub gateway_ecu: Option<String>,
    pub buses: Vec<BusDefinition>,
    #[serde(default)]
    pub dtcs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DtcOverridesFile {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub dtcs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VehicleFile {
    pub id: String,
    pub name: String,
    pub make: String,
    pub model: String,
    pub year: u16,
    #[serde(default)]
    pub engine_code: String,
    #[serde(default)]
    pub notes: String,
    pub base_obd2: String,
    pub platform: String,
    pub ecus: Vec<String>,
    #[serde(default)]
    pub dtc_overrides: Vec<String>,
}

/// Fully resolved and validated in-memory vehicle profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VehicleProfile {
    pub id: String,
    pub name: String,
    pub make: String,
    pub model: String,
    pub year: u16,
    pub engine_code: String,
    pub notes: String,
    pub platform_id: String,
    pub platform_name: String,
    pub gateway_ecu: Option<String>,
    pub buses: BTreeMap<String, BusDefinition>,
    pub ecus: BTreeMap<String, EcuDefinition>,
    pub dtc_descriptions: BTreeMap<String, String>,
    pub source_path: String,
    pub platform_source_path: String,
    pub ecu_source_paths: BTreeMap<String, String>,
}

impl VehicleProfile {
    pub fn get_ecu(&self, ecu_id: &str) -> Result<&EcuDefinition> {
        let key = ecu_id.to_lowercase();
        self.ecus.get(&key).ok_or_else(|| {
            let available: Vec<&str> = self.ecus.keys().map(String::as_str).collect();
            ObdError::NotFound(format!(
                "Unknown ECU '{ecu_id}'. Available in profile: {}",
                available.join(", ")
            ))
        })
    }

    pub fn get_bus(&self, bus_id: &str) -> Result<&BusDefinition> {
        self.buses
            .get(bus_id)
            .ok_or_else(|| ObdError::NotFound(format!("Unknown bus '{bus_id}'.")))
    }

    pub fn get_signal(&self, ecu_id: &str, signal_id: &str) -> Result<&SignalDefinition> {
        let ecu = self.get_ecu(ecu_id)?;
        ecu.signals
            .iter()
            .find(|s| s.id == signal_id)
            .ok_or_else(|| {
                ObdError::NotFound(format!(
                    "Unknown signal '{signal_id}' for ECU '{}'.",
                    ecu.id
                ))
            })
    }

    pub fn get_diagnostic_action(
        &self,
        ecu_id: &str,
        action_id: &str,
    ) -> Result<&DiagnosticActionDefinition> {
        let ecu = self.get_ecu(ecu_id)?;
        ecu.diagnostic_actions
            .iter()
            .find(|a| a.id == action_id)
            .ok_or_else(|| {
                ObdError::NotFound(format!(
                    "Unknown diagnostic action '{action_id}' for ECU '{}'.",
                    ecu.id
                ))
            })
    }
}
