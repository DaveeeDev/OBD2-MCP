//! Shared domain models, errors, configuration, vehicle profile schemas, scaling,
//! and transport traits for OBD2-MCP.

pub mod config;
pub mod error;
pub mod profile;
pub mod scaling;
pub mod transport;

pub use config::{
    DllBridgeMode, J2534DllBridgeConfig, J2534NativeConfig, MockScenarioName, MockTransportConfig,
    SafetyPolicyConfig, ServerConfig, SocketCanConfig, StorageConfig, TransportBackendName,
    TransportConfig, VehicleConfig, absolutize_project_path, clean_path, default_user_config_dir,
    default_user_data_dir, find_project_root, load_server_config, resolve_project_path,
};
pub use error::{ObdError, Result};
pub use profile::{
    BaseSignalsFile, BusDefinition, DiagnosticActionDefinition, DiagnosticActionRisk,
    DiagnosticActionService, DtcOverridesFile, EcuDefinition, Endianness, EngineStateRequirement,
    J2534ProtocolKind, PlatformFile, PreconditionSpec, ScalingKind, ScalingSpec, SignalDefinition,
    SignalProtocol, VehicleFile, VehicleProfile,
};
pub use scaling::{SignalValue, decode_signal};
pub use transport::{
    AdapterCapabilities, AdapterStatus, ConnectionState, IsoTpRequest, IsoTpResponse, RawCanFrame,
    SwappableTransport, TransportAdapter,
};
