//! JSON-Schema typed parameter structs for all OBD2-MCP tools.

use std::collections::BTreeMap;

use obd_types::{
    EcuDefinition, Endianness, ScalingKind, ScalingSpec, SignalDefinition, SignalProtocol,
};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EcuRequiredParams {
    /// Target ECU ID from `list_ecus` (e.g. `ecm`, `cem`, `dim`).
    pub ecu_id: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ListSignalsParams {
    /// Optional ECU ID filter.
    pub ecu_id: Option<String>,
    /// Optional category filter (e.g. `engine`, `fuel`, `boost`, `emissions`).
    pub category: Option<String>,
    /// Include signals whose scaling is not yet verified on live hardware (default: false).
    #[serde(default)]
    pub include_unverified: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ReadDtcsParams {
    /// Optional ECU ID filter (omit to scan all profile ECUs).
    pub ecu_id: Option<String>,
    /// Include OBD II Mode 0x07 pending DTCs (default: true).
    #[serde(default = "default_true")]
    pub include_pending: bool,
    /// Include OBD II Mode 0x0A permanent DTCs (default: true).
    #[serde(default = "default_true")]
    pub include_permanent: bool,
    /// Include historical / inactive UDS DTCs using status mask 0xFF instead of 0x2F (default: false).
    #[serde(default)]
    pub include_inactive: bool,
    /// Deduplicate OBD II DTCs already returned with richer UDS 0x19 0x02 status/FTB metadata (default: true).
    #[serde(default = "default_true")]
    pub deduplicate: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFreezeFrameParams {
    /// Target OBD II ECU ID (default: `ecm`).
    #[serde(default = "default_ecm")]
    pub ecu_id: String,
    /// Freeze frame index (default: 0).
    #[serde(default)]
    pub frame_number: u8,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadUdsDtcDetailsParams {
    /// Target ECU ID (e.g. `ecm`, `cem`).
    pub ecu_id: String,
    /// 5-character SAE J2012 DTC code (e.g. `P0101`, `U0252`).
    pub dtc_code: String,
    /// Failure Type Byte (0..=255, default: 0).
    #[serde(default)]
    pub failure_type_byte: u8,
    /// Snapshot/extended record number (default: 0xFF = all records).
    #[serde(default = "default_0xff")]
    pub record_number: u8,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadObdReadinessParams {
    /// Target OBD II ECU ID (default: `ecm`).
    #[serde(default = "default_ecm")]
    pub ecu_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadSnapshotParams {
    /// Target ECU ID (e.g. `ecm`).
    pub ecu_id: String,
    /// Signal IDs from `list_available_signals`.
    pub signal_ids: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecordSignalsParams {
    /// Target ECU ID (e.g. `ecm`).
    pub ecu_id: String,
    /// Up to 12 signal IDs to record.
    pub signal_ids: Vec<String>,
    /// Recording duration in seconds (hard max 120s).
    #[serde(default = "default_duration_sec")]
    pub duration_sec: f64,
    /// Target sampling rate in Hz (clamped to bus budget: HS-CAN <= 10 Hz, MS-CAN <= 5 Hz).
    #[serde(default = "default_sample_hz")]
    pub sample_rate_hz: f64,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueryRecordingParams {
    /// Recording ID returned by `record_signals`.
    pub recording_id: String,
    /// Optional window start in relative seconds (`t_rel_s`).
    pub start_sec: Option<f64>,
    /// Optional window end in relative seconds (`t_rel_s`).
    pub end_sec: Option<f64>,
    /// Optional subset of signal columns to return.
    pub signals: Option<Vec<String>>,
    /// Maximum returned data points (hard max 500, default: 200).
    #[serde(default = "default_max_points")]
    pub max_points: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DiscoverEcusParams {
    /// Bus ID from the active platform profile (default: `hs_can`).
    #[serde(default = "default_hs_can")]
    pub bus: String,
    /// First CAN TX ID to probe (default: 0x700 = 1792).
    #[serde(default = "default_scan_start")]
    pub start_id: u32,
    /// Last CAN TX ID to probe (default: 0x7F7 = 2039).
    #[serde(default = "default_scan_end")]
    pub end_id: u32,
    /// RX ID offsets to probe relative to TX ID (max 4, default: `[8]`).
    #[serde(default = "default_rx_offsets")]
    pub rx_offsets: Vec<i32>,
    /// Scan 29-bit extended CAN IDs (capped at 256 IDs per call; default: false).
    #[serde(default)]
    pub extended_addressing: bool,
    /// Per-probe timeout in ms (40..=1000, default: 120).
    #[serde(default = "default_probe_timeout")]
    pub timeout_ms: u32,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScalingInput {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub byte_offset: usize,
    #[serde(default = "default_one_usize")]
    pub byte_length: usize,
    #[serde(default = "default_endian")]
    pub endian: String,
    #[serde(default = "default_one_f64")]
    pub scale: f64,
    #[serde(default)]
    pub offset: f64,
    pub bit_mask: Option<u64>,
    #[serde(default)]
    pub bit_shift: u32,
    pub enum_values: Option<BTreeMap<i64, String>>,
    #[serde(default = "default_decimals")]
    pub decimals: u32,
}

impl ScalingInput {
    pub fn into_spec(self) -> obd_types::Result<ScalingSpec> {
        let kind = match self.kind.trim().to_ascii_lowercase().as_str() {
            "" | "linear" => ScalingKind::Linear,
            "signed_linear" => ScalingKind::SignedLinear,
            "bitmask" => ScalingKind::Bitmask,
            "enum" => ScalingKind::Enum,
            "ascii" => ScalingKind::Ascii,
            "raw_hex" => ScalingKind::RawHex,
            other => {
                return Err(obd_types::ObdError::InvalidArgument(format!(
                    "Unknown scaling.kind '{other}'. Expected linear, signed_linear, bitmask, enum, ascii, or raw_hex."
                )));
            }
        };
        let endian = match self.endian.trim().to_ascii_lowercase().as_str() {
            "" | "big" => Endianness::Big,
            "little" => Endianness::Little,
            other => {
                return Err(obd_types::ObdError::InvalidArgument(format!(
                    "Unknown scaling.endian '{other}'. Expected 'big' or 'little'."
                )));
            }
        };
        let spec = ScalingSpec {
            kind,
            byte_offset: self.byte_offset,
            byte_length: self.byte_length,
            endian,
            scale: self.scale,
            offset: self.offset,
            bit_mask: self.bit_mask,
            bit_shift: self.bit_shift,
            enum_values: self.enum_values,
            decimals: self.decimals,
        };
        spec.validate()?;
        Ok(spec)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadUdsDidParams {
    /// Target ECU ID (e.g. `ecm`, `cem`).
    pub ecu_id: String,
    /// 16-bit UDS Data Identifier (integer, e.g. 61840 for 0xF190).
    pub did: u16,
    /// Optional declarative scaling spec to decode the payload bytes.
    pub scaling: Option<ScalingInput>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DiscoverUdsDidsParams {
    /// Target ECU ID.
    pub ecu_id: String,
    /// Start DID (0..=65535).
    pub start_did: u16,
    /// End DID (inclusive, max 256 DIDs per call).
    pub end_did: u16,
    /// Per-DID timeout in ms (default: 150).
    #[serde(default = "default_did_timeout")]
    pub timeout_ms: u32,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SwitchProfileParams {
    /// Relative profile filename or path under `profiles/vehicles/` (e.g. `generic_obd2.yaml`).
    pub profile_path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DiscoveredEcuInput {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub role: String,
    pub bus: String,
    pub tx_id: u32,
    pub rx_id: u32,
    #[serde(default)]
    pub extended_addressing: bool,
    pub isotp_target_address: Option<u8>,
    pub isotp_source_address: Option<u8>,
    #[serde(default)]
    pub supports_obd2: bool,
    #[serde(default = "default_true")]
    pub supports_uds: bool,
    #[serde(default)]
    pub inherit_obd2_base: bool,
    #[serde(default)]
    pub notes: String,
}

impl From<DiscoveredEcuInput> for EcuDefinition {
    fn from(v: DiscoveredEcuInput) -> Self {
        Self {
            id: v.id,
            name: v.name,
            role: v.role,
            bus: v.bus,
            tx_id: v.tx_id,
            rx_id: v.rx_id,
            extended_addressing: v.extended_addressing,
            isotp_target_address: v.isotp_target_address,
            isotp_source_address: v.isotp_source_address,
            supports_obd2: v.supports_obd2,
            supports_uds: v.supports_uds,
            supports_multi_did: false,
            max_dids_per_request: 1,
            inherit_obd2_base: v.inherit_obd2_base,
            identification_dids: vec![0xF190, 0xF187, 0xF188, 0xF191],
            verified: false,
            source: "discovered".into(),
            notes: v.notes,
            signals: Vec::new(),
            diagnostic_actions: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SaveDiscoveredProfileParams {
    pub profile_id: String,
    pub name: String,
    pub make: String,
    pub model: String,
    pub year: u16,
    #[serde(default)]
    pub engine_code: String,
    #[serde(default = "default_generic_platform")]
    pub platform_path: String,
    pub ecus: Vec<DiscoveredEcuInput>,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddSignalInput {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub did: Option<u16>,
    pub pid: Option<u8>,
    #[serde(default)]
    pub unit: String,
    #[serde(default = "default_category")]
    pub category: String,
    pub scaling: Option<ScalingInput>,
    #[serde(default)]
    pub verified: bool,
    #[serde(default = "default_source")]
    pub source: String,
}

impl AddSignalInput {
    pub fn into_signal_def(self) -> obd_types::Result<SignalDefinition> {
        let protocol = if self.did.is_some() {
            Some(SignalProtocol::Uds)
        } else if self.pid.is_some() {
            Some(SignalProtocol::Obd2)
        } else {
            None
        };
        let scaling = match self.scaling {
            Some(s) => s.into_spec()?,
            None => ScalingSpec::default(),
        };
        Ok(SignalDefinition {
            id: self.id,
            name: self.name,
            description: self.description,
            protocol,
            pid: self.pid,
            did: self.did,
            unit: self.unit,
            category: self.category,
            scaling,
            verified: self.verified,
            source: self.source,
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddEcuSignalParams {
    pub ecu_id: String,
    pub signal: AddSignalInput,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddEcuSignalsBatchParams {
    pub ecu_id: String,
    pub signals: Vec<AddSignalInput>,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddEcuIdentificationDidParams {
    pub ecu_id: String,
    pub did: u16,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AddPlatformDtcsParams {
    /// Map of 5-character DTC code (e.g. `P0671`) to English description.
    pub dtcs: BTreeMap<String, String>,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct UpdateVehicleContextParams {
    pub make: Option<String>,
    pub model: Option<String>,
    pub model_year: Option<u16>,
    pub platform: Option<String>,
    pub engine_code: Option<String>,
    pub fuel_type: Option<String>,
    pub transmission: Option<String>,
    pub known_symptoms: Option<Vec<String>>,
    pub notes: Option<Vec<String>>,
    pub signal_notes: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PrepareClearDtcsParams {
    /// Optional ECU ID (omit to clear all profile ECUs).
    pub ecu_id: Option<String>,
    /// Brief diagnostic reason for clearing DTCs.
    pub reason: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClearDtcsParams {
    /// Single-use confirmation token from `prepare_clear_dtcs`.
    pub confirmation_token: String,
    /// Optional ECU ID (must match the scope used in `prepare_clear_dtcs`).
    pub ecu_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ListDiagnosticActionsParams {
    pub ecu_id: Option<String>,
    #[serde(default)]
    pub include_unverified: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PrepareDiagnosticActionParams {
    pub ecu_id: String,
    pub action_id: String,
    /// Optional hex control/routine parameter payload (uses action default if omitted).
    pub params_hex: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExecuteDiagnosticActionParams {
    /// Single-use confirmation token from `prepare_diagnostic_action`.
    pub confirmation_token: String,
    pub ecu_id: String,
    pub action_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct StopDiagnosticActionParams {
    /// Active session ID returned by `execute_diagnostic_action`.
    pub session_id: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct StartDiagnosisPromptParams {
    /// Short symptom description reported by the driver or technician.
    pub symptom: Option<String>,
}

fn default_true() -> bool {
    true
}
fn default_ecm() -> String {
    "ecm".into()
}
fn default_0xff() -> u8 {
    0xFF
}
fn default_duration_sec() -> f64 {
    15.0
}
fn default_sample_hz() -> f64 {
    5.0
}
fn default_max_points() -> usize {
    200
}
fn default_hs_can() -> String {
    "hs_can".into()
}
fn default_scan_start() -> u32 {
    0x700
}
fn default_scan_end() -> u32 {
    0x7F7
}
fn default_rx_offsets() -> Vec<i32> {
    vec![8]
}
fn default_probe_timeout() -> u32 {
    120
}
fn default_did_timeout() -> u32 {
    150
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
fn default_endian() -> String {
    "big".into()
}
fn default_generic_platform() -> String {
    "base/generic_platform.yaml".into()
}
fn default_category() -> String {
    "general".into()
}
fn default_source() -> String {
    "discovered".into()
}
