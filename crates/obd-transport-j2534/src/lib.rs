//! SAE J2534-1/2 hardware transports (`j2534_native`, `j2534_dll_bridge`) and USB/Registry probing.
//!
//! Isolates all shared-library FFI (`libloading`) and OS registry/sysfs probing behind the
//! `obd_types::TransportAdapter` trait so `obd-core`, `obd-safety`, and `obd-cli` keep
//! `unsafe_code = "forbid"`.

pub mod defs;
pub mod dll_bridge;
pub mod native;
pub mod probe;

pub use defs::{PassThruMsg, SConfig, SConfigList, describe_j2534_error};
pub use dll_bridge::J2534DllBridgeTransport;
pub use native::J2534NativeTransport;
pub use probe::{
    UsbProbeResult, WindowsJ2534Driver, discover_windows_j2534_drivers,
    find_default_windows_j2534_dll, find_win32_python_executable, probe_mongoose_usb,
};
