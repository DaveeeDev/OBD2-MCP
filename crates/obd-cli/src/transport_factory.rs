//! Transport backend factory composing `obd-core` with concrete hardware transport crates.

use std::path::Path;
use std::sync::Arc;

use obd_core::{DiagnosticService, MockVehicleTransport, build_runtime_with_transport};
use obd_transport_j2534::{J2534DllBridgeTransport, J2534NativeTransport};
use obd_transport_socketcan::SocketCanTransport;
use obd_types::{Result, ServerConfig, TransportAdapter, TransportBackendName};

/// Construct the configured `TransportAdapter` implementation.
pub fn build_transport(config: &ServerConfig, project_root: &Path) -> Arc<dyn TransportAdapter> {
    match config.transport.backend {
        TransportBackendName::Mock => {
            let mock = MockVehicleTransport::new(
                config.transport.mock.scenario,
                config.transport.mock.vbatt_v,
            );
            let _ = mock.open();
            Arc::new(mock)
        }
        TransportBackendName::J2534Native => Arc::new(J2534NativeTransport::new(
            config.transport.j2534_native.clone(),
        )),
        TransportBackendName::J2534DllBridge => Arc::new(J2534DllBridgeTransport::new(
            config.transport.j2534_dll_bridge.clone(),
            project_root.to_path_buf(),
        )),
        TransportBackendName::Socketcan => {
            Arc::new(SocketCanTransport::new(config.transport.socketcan.clone()))
        }
    }
}

/// Build a full `DiagnosticService` wired to the configured transport backend.
///
/// Hardware adapters open lazily on `get_connection_status()` or the first diagnostic query so
/// the MCP server starts cleanly even if the adapter cable is plugged in afterward.
pub fn build_cli_runtime(
    config: ServerConfig,
    project_root: &Path,
) -> Result<Arc<DiagnosticService>> {
    let transport = build_transport(&config, project_root);
    build_runtime_with_transport(config, project_root, transport)
}
