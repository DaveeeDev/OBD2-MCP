//! Core diagnostic engine: profile loading & editing, bus-safe signal recording,
//! DTC/readiness/snapshot diagnostics, ECU/DID discovery, Tier-1 active tests,
//! audit logging, and deterministic offline mock transport.

pub mod active_tests;
pub mod audit;
pub mod discovery;
pub mod dtc_service;
pub mod mock_transport;
pub mod profile_loader;
pub mod profile_manager;
pub mod recorder;
pub mod service;
pub mod vehicle_context;

pub use active_tests::{ActiveSessionSummary, ActiveTestRegistry};
pub use audit::AuditLogger;
pub use dtc_service::ReadDtcsOptions;
pub use mock_transport::MockVehicleTransport;
pub use profile_loader::load_vehicle_profile;
pub use recorder::{
    HARD_MAX_DURATION_SEC, HARD_MAX_HZ_HS_CAN, HARD_MAX_HZ_MS_CAN, HARD_MAX_REQ_PER_SEC_HS_CAN,
    HARD_MAX_REQ_PER_SEC_MS_CAN, HARD_MAX_SIGNALS, MAX_QUERY_POINTS, SamplingPlan, SignalRecorder,
    TokenBucket, compute_sampling_plan,
};
pub use service::{DiagnosticService, build_runtime, build_runtime_with_transport};
pub use vehicle_context::{VehicleContext, VehicleContextStore};
