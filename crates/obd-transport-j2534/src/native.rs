//! Native SAE J2534-1/2 FFI transport loading `.so` (Linux) or `.dll` (Windows) via `libloading`.
//!
//! Designed for native Linux drivers such as `libmongoose_j2534.so` as well as native Windows
//! J2534 DLLs matching the host process architecture (e.g. 32-bit Windows builds with `monpj432.dll`
//! or 64-bit J2534 DLLs).

#![allow(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{CStr, CString, c_char, c_long, c_void};
use std::path::Path;
use std::ptr;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use libloading::Library;
use obd_types::{
    AdapterCapabilities, AdapterStatus, ConnectionState, IsoTpRequest, IsoTpResponse,
    J2534NativeConfig, ObdError, Result, TransportAdapter,
};

use crate::defs::{
    CAN_29BIT_ID, CLEAR_RX_BUFFER, CLEAR_TX_BUFFER, ERR_BUFFER_EMPTY, ERR_DEVICE_NOT_CONNECTED,
    ERR_FAILED, ERR_TIMEOUT, FLOW_CONTROL_FILTER, ISO15765_ADDR_TYPE, ISO15765_FRAME_PAD,
    J1962_PINS, MS_CAN_PINS_3_11, PASSTHRU_DATA_LEN, PROTOCOL_ISO15765, PROTOCOL_ISO15765_PS,
    PassThruMsg, READ_VBATT, RX_STATUS_START_OF_MESSAGE, RX_STATUS_TX_MSG_TYPE, SConfig,
    SConfigList, SET_CONFIG, STATUS_NOERROR, describe_j2534_error,
};
use crate::probe::{find_default_windows_j2534_dll, probe_mongoose_usb};

const MAX_ACTIVE_FILTERS_PER_CHANNEL: usize = 8;

type FnPassThruOpen = unsafe extern "system" fn(*const c_void, *mut u32) -> c_long;
type FnPassThruClose = unsafe extern "system" fn(u32) -> c_long;
type FnPassThruConnect = unsafe extern "system" fn(u32, u32, u32, u32, *mut u32) -> c_long;
type FnPassThruDisconnect = unsafe extern "system" fn(u32) -> c_long;
type FnPassThruReadMsgs = unsafe extern "system" fn(u32, *mut PassThruMsg, *mut u32, u32) -> c_long;
type FnPassThruWriteMsgs =
    unsafe extern "system" fn(u32, *mut PassThruMsg, *mut u32, u32) -> c_long;
type FnPassThruStartMsgFilter = unsafe extern "system" fn(
    u32,
    u32,
    *const PassThruMsg,
    *const PassThruMsg,
    *const PassThruMsg,
    *mut u32,
) -> c_long;
type FnPassThruStopMsgFilter = unsafe extern "system" fn(u32, u32) -> c_long;
type FnPassThruIoctl = unsafe extern "system" fn(u32, u32, *mut c_void, *mut c_void) -> c_long;
type FnPassThruReadVersion =
    unsafe extern "system" fn(u32, *mut c_char, *mut c_char, *mut c_char) -> c_long;

struct J2534Api {
    open: FnPassThruOpen,
    close: FnPassThruClose,
    connect: FnPassThruConnect,
    disconnect: FnPassThruDisconnect,
    read_msgs: FnPassThruReadMsgs,
    write_msgs: FnPassThruWriteMsgs,
    start_msg_filter: FnPassThruStartMsgFilter,
    stop_msg_filter: FnPassThruStopMsgFilter,
    ioctl: FnPassThruIoctl,
    read_version: FnPassThruReadVersion,
    // Kept alive for as long as the function pointers above are used.
    _library: Library,
}

impl J2534Api {
    fn load(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Err(ObdError::AdapterDisconnected(format!(
                "Native J2534 driver library not found: {}. Check `transport.j2534_native.library_path` \
                 in `config/server.yaml` or switch to `socketcan` / `j2534_dll_bridge` / `mock`.",
                path.display()
            )));
        }

        // SAFETY: Dynamic loading of a user-configured J2534 driver shared library.
        let lib = unsafe { Library::new(path) }.map_err(|err| {
            ObdError::AdapterDisconnected(format!(
                "Failed to load native J2534 driver ({}): {err}",
                path.display()
            ))
        })?;

        let resolve_err = |sym: &str, err: libloading::Error| {
            ObdError::AdapterDisconnected(format!(
                "J2534 library '{}' is missing required symbol '{sym}': {err}",
                path.display()
            ))
        };

        // SAFETY: Extracting standard SAE J2534-1 entry points whose signatures are fixed by spec;
        // `_library` is stored inside `Self` so the pointers remain valid for the struct lifetime.
        unsafe {
            let open = *lib
                .get::<FnPassThruOpen>(b"PassThruOpen\0")
                .map_err(|e| resolve_err("PassThruOpen", e))?;
            let close = *lib
                .get::<FnPassThruClose>(b"PassThruClose\0")
                .map_err(|e| resolve_err("PassThruClose", e))?;
            let connect = *lib
                .get::<FnPassThruConnect>(b"PassThruConnect\0")
                .map_err(|e| resolve_err("PassThruConnect", e))?;
            let disconnect = *lib
                .get::<FnPassThruDisconnect>(b"PassThruDisconnect\0")
                .map_err(|e| resolve_err("PassThruDisconnect", e))?;
            let read_msgs = *lib
                .get::<FnPassThruReadMsgs>(b"PassThruReadMsgs\0")
                .map_err(|e| resolve_err("PassThruReadMsgs", e))?;
            let write_msgs = *lib
                .get::<FnPassThruWriteMsgs>(b"PassThruWriteMsgs\0")
                .map_err(|e| resolve_err("PassThruWriteMsgs", e))?;
            let start_msg_filter = *lib
                .get::<FnPassThruStartMsgFilter>(b"PassThruStartMsgFilter\0")
                .map_err(|e| resolve_err("PassThruStartMsgFilter", e))?;
            let stop_msg_filter = *lib
                .get::<FnPassThruStopMsgFilter>(b"PassThruStopMsgFilter\0")
                .map_err(|e| resolve_err("PassThruStopMsgFilter", e))?;
            let ioctl = *lib
                .get::<FnPassThruIoctl>(b"PassThruIoctl\0")
                .map_err(|e| resolve_err("PassThruIoctl", e))?;
            let read_version = *lib
                .get::<FnPassThruReadVersion>(b"PassThruReadVersion\0")
                .map_err(|e| resolve_err("PassThruReadVersion", e))?;

            Ok(Self {
                open,
                close,
                connect,
                disconnect,
                read_msgs,
                write_msgs,
                start_msg_filter,
                stop_msg_filter,
                ioctl,
                read_version,
                _library: lib,
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FilterKey {
    bus: String,
    tx_id: u32,
    rx_id: u32,
    extended: bool,
    target_address: Option<u8>,
    source_address: Option<u8>,
}

struct NativeState {
    api: Option<J2534Api>,
    resolved_library_path: Option<String>,
    device_id: Option<u32>,
    channels: BTreeMap<String, u32>,
    channel_protocols: BTreeMap<String, u32>,
    filters: VecDeque<(FilterKey, u32)>,
    firmware_version: Option<String>,
    dll_version: Option<String>,
    api_version: Option<String>,
    degraded_reason: Option<String>,
    last_error: Option<String>,
}

impl NativeState {
    fn close_device(&mut self) {
        if let Some(api) = &self.api {
            for &ch_id in self.channels.values() {
                // SAFETY: Valid channel ID previously returned by `PassThruConnect`.
                unsafe {
                    (api.disconnect)(ch_id);
                }
            }
            if let Some(dev_id) = self.device_id {
                // SAFETY: Valid device ID previously returned by `PassThruOpen`.
                unsafe {
                    (api.close)(dev_id);
                }
            }
        }
        self.channels.clear();
        self.channel_protocols.clear();
        self.filters.clear();
        self.device_id = None;
        self.firmware_version = None;
        self.dll_version = None;
        self.api_version = None;
        self.degraded_reason = None;
        self.last_error = None;
    }
}

impl Drop for NativeState {
    fn drop(&mut self) {
        self.close_device();
    }
}

/// Native SAE J2534 transport loading `.so` / `.dll` drivers directly in-process.
pub struct J2534NativeTransport {
    config: J2534NativeConfig,
    state: Mutex<NativeState>,
}

impl J2534NativeTransport {
    pub fn new(config: J2534NativeConfig) -> Self {
        Self {
            config,
            state: Mutex::new(NativeState {
                api: None,
                resolved_library_path: None,
                device_id: None,
                channels: BTreeMap::new(),
                channel_protocols: BTreeMap::new(),
                filters: VecDeque::new(),
                firmware_version: None,
                dll_version: None,
                api_version: None,
                degraded_reason: None,
                last_error: None,
            }),
        }
    }

    fn resolve_library_path(&self) -> Result<String> {
        let raw = self.config.library_path.trim();
        if raw.eq_ignore_ascii_case("auto") || raw.is_empty() {
            if let Some(dll) = find_default_windows_j2534_dll() {
                return Ok(dll);
            }
            return Err(ObdError::AdapterDisconnected(
                "No J2534 library path configured and no Windows Registry driver found.".into(),
            ));
        }
        Ok(raw.to_string())
    }

    fn open_locked(&self, st: &mut NativeState) -> Result<()> {
        if st.device_id.is_some() && !st.channels.is_empty() {
            return Ok(());
        }

        if st.api.is_none() {
            let lib_path = self.resolve_library_path()?;
            let api = J2534Api::load(Path::new(&lib_path))?;
            st.resolved_library_path = Some(lib_path);
            st.api = Some(api);
        }

        let api = st.api.as_ref().ok_or_else(|| {
            ObdError::AdapterDisconnected("J2534 driver library failed to initialize.".into())
        })?;

        let device_id = if let Some(existing_dev) = st.device_id {
            // Previously opened in desk mode (0 V) with no CAN channels; retry channel connect now.
            existing_dev
        } else {
            let name_cstr = self
                .config
                .device_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(CString::new)
                .transpose()
                .map_err(|_| {
                    ObdError::Configuration("`device_name` contains an interior NUL byte.".into())
                })?;
            let name_ptr = name_cstr
                .as_ref()
                .map_or(ptr::null(), |s| s.as_ptr().cast::<c_void>());

            let usb_present = probe_mongoose_usb(self.config.serial_device.as_deref()).detected;
            let max_attempts = if usb_present { 3 } else { 1 };
            let mut dev_id: u32 = 0;
            let mut rc: u32 = STATUS_NOERROR;

            for attempt in 0..max_attempts {
                // SAFETY: `name_ptr` is NULL or points to a NUL-terminated ASCII string; `dev_id` is valid.
                rc = unsafe { (api.open)(name_ptr, &raw mut dev_id) } as u32;
                if rc == STATUS_NOERROR {
                    break;
                }
                if (rc != ERR_FAILED && rc != ERR_DEVICE_NOT_CONNECTED)
                    || attempt + 1 >= max_attempts
                {
                    break;
                }
                thread::sleep(Duration::from_millis(400));
            }

            if rc != STATUS_NOERROR {
                let desc = describe_j2534_error(rc);
                st.last_error = Some(desc.to_string());
                return Err(ObdError::AdapterDisconnected(format!(
                    "PassThruOpen failed (0x{rc:02X}): {desc}"
                )));
            }

            st.device_id = Some(dev_id);
            st.last_error = None;

            // Read firmware/DLL/API version strings (best-effort)
            let mut fw_buf = [0 as c_char; 256];
            let mut dll_buf = [0 as c_char; 256];
            let mut api_buf = [0 as c_char; 256];
            // SAFETY: Valid 256-byte buffers per SAE J2534-1 spec (minimum 80 bytes).
            let rc_ver = unsafe {
                (api.read_version)(
                    dev_id,
                    fw_buf.as_mut_ptr(),
                    dll_buf.as_mut_ptr(),
                    api_buf.as_mut_ptr(),
                )
            } as u32;
            if rc_ver == STATUS_NOERROR {
                st.firmware_version = c_buf_to_opt_string(&fw_buf);
                st.dll_version = c_buf_to_opt_string(&dll_buf);
                st.api_version = c_buf_to_opt_string(&api_buf);
            }
            dev_id
        };

        // Open primary HS-CAN (500 kbps, ISO 15765)
        let mut hs_ch: u32 = 0;
        // SAFETY: Valid `device_id` and output pointer.
        let rc_hs =
            unsafe { (api.connect)(device_id, PROTOCOL_ISO15765, 0, 500_000, &raw mut hs_ch) }
                as u32;
        if rc_hs == STATUS_NOERROR {
            st.channels.insert("hs_can".to_string(), hs_ch);
            st.channel_protocols
                .insert("hs_can".to_string(), PROTOCOL_ISO15765);
        } else {
            // Some Mongoose firmwares refuse channel open when VBatt == 0 V (desk mode).
            // Keep device open so `get_status()` can report ADAPTER_READY_NO_VEHICLE cleanly.
            st.last_error = Some(format!("HS-CAN Connect: {}", describe_j2534_error(rc_hs)));
        }

        // Optionally attempt MS-CAN (125 kbps, J2534-2 Pin-Switched Pins 3/11)
        if self.config.enable_ms_can {
            Self::try_connect_ms_can(st, device_id);
        }

        Ok(())
    }

    fn try_connect_ms_can(st: &mut NativeState, device_id: u32) {
        let Some(api) = st.api.as_ref() else {
            return;
        };
        let mut ms_ch: u32 = 0;
        // SAFETY: Valid `device_id` and output pointer.
        let rc_ms =
            unsafe { (api.connect)(device_id, PROTOCOL_ISO15765_PS, 0, 125_000, &raw mut ms_ch) }
                as u32;
        if rc_ms != STATUS_NOERROR {
            st.degraded_reason = Some(format!(
                "MS-CAN (pins 3/11, 125 kbps) unavailable ({}) — cleanly degraded to HS-CAN-only.",
                describe_j2534_error(rc_ms)
            ));
            return;
        }

        let mut cfg_item = SConfig {
            parameter: J1962_PINS,
            value: MS_CAN_PINS_3_11,
        };
        let mut cfg_list = SConfigList {
            num_of_params: 1,
            config_ptr: &raw mut cfg_item,
        };
        // SAFETY: `cfg_list` points to stack-allocated `cfg_item` for the duration of the IOCTL call.
        let rc_pins = unsafe {
            (api.ioctl)(
                ms_ch,
                SET_CONFIG,
                (&raw mut cfg_list).cast::<c_void>(),
                ptr::null_mut(),
            )
        } as u32;
        if rc_pins != STATUS_NOERROR {
            // SAFETY: Valid channel opened above.
            unsafe {
                (api.disconnect)(ms_ch);
            }
            st.degraded_reason = Some(format!(
                "MS-CAN pin switching (3/11) failed ({}) — cleanly degraded to HS-CAN-only.",
                describe_j2534_error(rc_pins)
            ));
            return;
        }

        st.channels.insert("ms_can".to_string(), ms_ch);
        st.channel_protocols
            .insert("ms_can".to_string(), PROTOCOL_ISO15765_PS);
        st.degraded_reason = None;
    }

    fn read_vbatt_locked(st: &NativeState) -> Option<f64> {
        let api = st.api.as_ref()?;
        let dev_id = st.device_id?;
        let mut mv: u32 = 0;
        // SAFETY: SAE J2534 `READ_VBATT` writes millivolts into a `u32` output pointer.
        let rc = unsafe {
            (api.ioctl)(
                dev_id,
                READ_VBATT,
                ptr::null_mut(),
                (&raw mut mv).cast::<c_void>(),
            )
        } as u32;
        if rc != STATUS_NOERROR {
            return None;
        }
        Some((f64::from(mv) / 1000.0 * 100.0).round() / 100.0)
    }

    fn build_capabilities(
        st: &NativeState,
        vbatt_available: bool,
        enable_ms_can: bool,
    ) -> AdapterCapabilities {
        let active_buses: Vec<String> = st.channels.keys().cloned().collect();
        let mut supported_buses = vec!["hs_can".to_string()];
        if enable_ms_can {
            supported_buses.push("ms_can".to_string());
        }
        AdapterCapabilities {
            supports_hs_can: st.channels.contains_key("hs_can"),
            supports_ms_can: st.channels.contains_key("ms_can"),
            supports_vbatt: vbatt_available,
            supports_pin_switching: st.channels.contains_key("ms_can"),
            supports_29bit_can: true,
            supports_isotp_extended_addr: true,
            supports_multiframe_isotp: true,
            supports_raw_can: false,
            max_payload_bytes: 4095,
            max_recommended_rps: 50,
            supports_active_tests: true,
            supported_buses,
            active_buses,
            degraded_reason: st.degraded_reason.clone(),
        }
    }

    fn ensure_flow_control_filter(st: &mut NativeState, request: &IsoTpRequest) -> Result<()> {
        let key = FilterKey {
            bus: request.bus.clone(),
            tx_id: request.tx_id,
            rx_id: request.rx_id,
            extended: request.extended_addressing,
            target_address: request.target_address,
            source_address: request.source_address,
        };

        if let Some(pos) = st.filters.iter().position(|(k, _)| k == &key) {
            if let Some(entry) = st.filters.remove(pos) {
                st.filters.push_back(entry);
            }
            return Ok(());
        }

        let ch_id = *st.channels.get(&request.bus).ok_or_else(|| {
            ObdError::AdapterDisconnected(format!("CAN channel '{}' is not open.", request.bus))
        })?;
        let proto = *st.channel_protocols.get(&request.bus).ok_or_else(|| {
            ObdError::AdapterDisconnected(format!("CAN channel '{}' has no protocol.", request.bus))
        })?;
        let api = st
            .api
            .as_ref()
            .ok_or_else(|| ObdError::AdapterDisconnected("J2534 library not loaded.".into()))?;

        // Evict oldest filter on this bus to stay within J2534 hardware filter limits (often 8-10).
        while st
            .filters
            .iter()
            .filter(|(k, _)| k.bus == request.bus)
            .count()
            >= MAX_ACTIVE_FILTERS_PER_CHANNEL
        {
            if let Some(pos) = st.filters.iter().position(|(k, _)| k.bus == request.bus)
                && let Some((_, old_fid)) = st.filters.remove(pos)
            {
                // SAFETY: Valid channel and filter ID.
                unsafe {
                    (api.stop_msg_filter)(ch_id, old_fid);
                }
            }
        }

        let use_ext_addr = request.target_address.is_some() || request.source_address.is_some();
        let flags = ISO15765_FRAME_PAD
            | if request.extended_addressing {
                CAN_29BIT_ID
            } else {
                0
            }
            | if use_ext_addr { ISO15765_ADDR_TYPE } else { 0 };

        let addr_len: u32 = if use_ext_addr { 5 } else { 4 };
        let mask_val: u32 = if request.extended_addressing {
            0x1FFF_FFFF
        } else {
            0x0000_07FF
        };

        let mut mask_msg = PassThruMsg {
            protocol_id: proto,
            tx_flags: flags,
            data_size: addr_len,
            ..PassThruMsg::default()
        };
        let mut pattern_msg = PassThruMsg {
            protocol_id: proto,
            tx_flags: flags,
            data_size: addr_len,
            ..PassThruMsg::default()
        };
        let mut fc_msg = PassThruMsg {
            protocol_id: proto,
            tx_flags: flags,
            data_size: addr_len,
            ..PassThruMsg::default()
        };

        if let Some(dst) = mask_msg.data.get_mut(..4) {
            dst.copy_from_slice(&mask_val.to_be_bytes());
        }
        if let Some(dst) = pattern_msg.data.get_mut(..4) {
            dst.copy_from_slice(&request.rx_id.to_be_bytes());
        }
        if let Some(dst) = fc_msg.data.get_mut(..4) {
            dst.copy_from_slice(&request.tx_id.to_be_bytes());
        }

        if let Some(ta) = request.target_address {
            if let Some(b) = mask_msg.data.get_mut(4) {
                *b = 0xFF;
            }
            if let Some(b) = pattern_msg.data.get_mut(4) {
                *b = request.source_address.unwrap_or(0xF1);
            }
            if let Some(b) = fc_msg.data.get_mut(4) {
                *b = ta;
            }
        }

        let mut filter_id: u32 = 0;
        // SAFETY: Valid channel ID and initialized `PassThruMsg` structs.
        let rc = unsafe {
            (api.start_msg_filter)(
                ch_id,
                FLOW_CONTROL_FILTER,
                &raw const mask_msg,
                &raw const pattern_msg,
                &raw const fc_msg,
                &raw mut filter_id,
            )
        } as u32;
        if rc != STATUS_NOERROR {
            return Err(ObdError::AdapterDisconnected(format!(
                "ISO 15765 flow-control filter for 0x{:X}/0x{:X} failed: {}",
                request.tx_id,
                request.rx_id,
                describe_j2534_error(rc)
            )));
        }

        st.filters.push_back((key, filter_id));
        Ok(())
    }
}

impl TransportAdapter for J2534NativeTransport {
    fn backend_name(&self) -> &'static str {
        "j2534_native"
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
        st.close_device();
    }

    fn is_bus_available(&self, bus: &str) -> bool {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.device_id.is_none() {
            let _ = self.open_locked(&mut st);
        }
        st.channels.contains_key(bus)
    }

    fn read_vbatt(&self) -> Option<f64> {
        let st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::read_vbatt_locked(&st)
    }

    fn capabilities(&self) -> AdapterCapabilities {
        let st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::build_capabilities(&st, st.device_id.is_some(), self.config.enable_ms_can)
    }

    fn get_status(&self) -> AdapterStatus {
        let usb = probe_mongoose_usb(self.config.serial_device.as_deref());
        let mut notes = Vec::new();
        if let Some(hint) = &usb.permission_hint {
            notes.push(hint.clone());
        }

        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.device_id.is_none()
            && let Err(err) = self.open_locked(&mut st)
        {
            let msg = err.to_string();
            notes.push(msg.clone());
            return AdapterStatus {
                backend: self.backend_name().into(),
                state: ConnectionState::AdapterDisconnected,
                connected: false,
                adapter_name: format!("J2534 Native ({})", self.config.library_path),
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
                    supports_isotp_extended_addr: true,
                    supports_multiframe_isotp: true,
                    supports_raw_can: false,
                    max_payload_bytes: 4095,
                    max_recommended_rps: 50,
                    supports_active_tests: true,
                    supported_buses: vec!["hs_can".into()],
                    active_buses: Vec::new(),
                    degraded_reason: Some(msg),
                },
                notes,
            };
        }

        let vbatt = Self::read_vbatt_locked(&st);
        if let Some(err) = &st.last_error {
            notes.push(err.clone());
        }
        if let Some(reason) = &st.degraded_reason {
            notes.push(reason.clone());
        }

        let has_vehicle_power = vbatt.is_some_and(|v| v >= 6.0);
        let state = if has_vehicle_power && !st.channels.is_empty() {
            ConnectionState::VehicleConnected
        } else {
            notes.push(
                "Adapter is open, but no vehicle battery voltage (VBatt < 6 V) or active CAN channel detected."
                    .into(),
            );
            ConnectionState::AdapterReadyNoVehicle
        };

        let lib_display = st
            .resolved_library_path
            .as_deref()
            .unwrap_or(&self.config.library_path);
        let lib_file = Path::new(lib_display)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(lib_display);

        AdapterStatus {
            backend: self.backend_name().into(),
            state,
            connected: true,
            adapter_name: format!("J2534 Native ({lib_file})"),
            driver_version: st.dll_version.clone(),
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
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.device_id.is_none() {
            self.open_locked(&mut st)?;
        }
        if !st.channels.contains_key(&request.bus) {
            return Err(ObdError::AdapterDisconnected(format!(
                "Bus '{}' is not open on native J2534 driver (active buses: {:?}).",
                request.bus,
                st.channels.keys().collect::<Vec<_>>()
            )));
        }

        Self::ensure_flow_control_filter(&mut st, request)?;

        let ch_id = *st.channels.get(&request.bus).ok_or_else(|| {
            ObdError::AdapterDisconnected(format!("Bus '{}' channel handle missing.", request.bus))
        })?;
        let proto = *st.channel_protocols.get(&request.bus).ok_or_else(|| {
            ObdError::AdapterDisconnected(format!("Bus '{}' protocol handle missing.", request.bus))
        })?;
        let api = st
            .api
            .as_ref()
            .ok_or_else(|| ObdError::AdapterDisconnected("J2534 library not loaded.".into()))?;

        let use_ext_addr = request.target_address.is_some() || request.source_address.is_some();
        let addr_len: usize = if use_ext_addr { 5 } else { 4 };
        let total_tx_len = addr_len.saturating_add(request.payload.len());
        if total_tx_len > PASSTHRU_DATA_LEN {
            return Err(ObdError::InvalidArgument(format!(
                "ISO-TP payload ({} bytes) exceeds J2534 PASSTHRU_MSG buffer.",
                request.payload.len()
            )));
        }

        let flags = ISO15765_FRAME_PAD
            | if request.extended_addressing {
                CAN_29BIT_ID
            } else {
                0
            }
            | if use_ext_addr { ISO15765_ADDR_TYPE } else { 0 };

        // Clear stale RX/TX messages before transaction
        // SAFETY: Valid channel handle, NULL pointers per SAE J2534-1 spec.
        unsafe {
            (api.ioctl)(ch_id, CLEAR_RX_BUFFER, ptr::null_mut(), ptr::null_mut());
            (api.ioctl)(ch_id, CLEAR_TX_BUFFER, ptr::null_mut(), ptr::null_mut());
        }

        let mut tx_msg = PassThruMsg {
            protocol_id: proto,
            tx_flags: flags,
            data_size: total_tx_len as u32,
            ..PassThruMsg::default()
        };
        if let Some(dst) = tx_msg.data.get_mut(..4) {
            dst.copy_from_slice(&request.tx_id.to_be_bytes());
        }
        if let Some(ta) = request.target_address
            && let Some(b) = tx_msg.data.get_mut(4)
        {
            *b = ta;
        }
        if let Some(dst) = tx_msg.data.get_mut(addr_len..total_tx_len) {
            dst.copy_from_slice(&request.payload);
        }

        let mut num_tx: u32 = 1;
        let write_timeout_ms = request.timeout_ms.max(100);
        let start = Instant::now();
        // SAFETY: Valid channel ID and initialized `tx_msg` buffer.
        let rc_tx =
            unsafe { (api.write_msgs)(ch_id, &raw mut tx_msg, &raw mut num_tx, write_timeout_ms) }
                as u32;
        if rc_tx != STATUS_NOERROR {
            let desc = describe_j2534_error(rc_tx);
            if rc_tx == ERR_DEVICE_NOT_CONNECTED {
                st.close_device();
                return Err(ObdError::AdapterDisconnected(format!(
                    "PassThruWriteMsgs failed (0x{rc_tx:02X}): {desc}"
                )));
            }
            return Err(ObdError::ProtocolTimeout(format!(
                "PassThruWriteMsgs failed (0x{rc_tx:02X}): {desc}"
            )));
        }

        let base_timeout = Duration::from_millis(u64::from(request.timeout_ms.max(10)));
        let mut deadline = start + base_timeout;
        let max_deadline = start + base_timeout.max(Duration::from_secs(10));
        let req_sid = request.payload.first().copied().unwrap_or(0);

        while Instant::now() < deadline {
            let remaining_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(10, u128::from(u32::MAX)) as u32;
            let mut rx_msg = PassThruMsg::default();
            let mut num_rx: u32 = 1;
            // SAFETY: Valid channel ID and writable `rx_msg` buffer.
            let rc_rx =
                unsafe { (api.read_msgs)(ch_id, &raw mut rx_msg, &raw mut num_rx, remaining_ms) }
                    as u32;

            if rc_rx == ERR_TIMEOUT {
                break;
            }
            if rc_rx == ERR_BUFFER_EMPTY {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            if rc_rx != STATUS_NOERROR {
                if rc_rx == ERR_DEVICE_NOT_CONNECTED {
                    st.close_device();
                }
                return Err(ObdError::AdapterDisconnected(format!(
                    "PassThruReadMsgs failed (0x{rc_rx:02X}): {}",
                    describe_j2534_error(rc_rx)
                )));
            }
            let data_size = (rx_msg.data_size as usize).min(PASSTHRU_DATA_LEN);
            if num_rx == 0 || data_size <= addr_len {
                continue;
            }
            // Ignore TX loopback echoes and ISO 15765 first-frame indications
            if (rx_msg.rx_status & (RX_STATUS_TX_MSG_TYPE | RX_STATUS_START_OF_MESSAGE)) != 0 {
                continue;
            }

            let Some(rx_slice) = rx_msg.data.get(..data_size) else {
                continue;
            };
            let [b0, b1, b2, b3, ..] = rx_slice else {
                continue;
            };
            let rx_can_id = u32::from_be_bytes([*b0, *b1, *b2, *b3]);
            if rx_can_id != request.rx_id {
                continue;
            }
            if let Some(sa) = request.source_address
                && rx_slice.get(4).copied() != Some(sa)
            {
                continue;
            }

            let Some(resp_slice) = rx_slice.get(addr_len..) else {
                continue;
            };
            let resp_payload = resp_slice.to_vec();

            // Wait for follow-up response on UDS NRC 0x78 (ResponsePending), capped at `max_deadline`
            if let [0x7F, rej_sid, 0x78, ..] = resp_payload.as_slice()
                && *rej_sid == req_sid
            {
                let extended_deadline = (Instant::now() + Duration::from_secs(2)).min(max_deadline);
                if extended_deadline > deadline {
                    deadline = extended_deadline;
                }
                continue;
            }

            // Ignore stale responses from a previous request (mismatched SID / DID)
            let Some(&resp_sid) = resp_payload.first() else {
                continue;
            };
            if resp_sid == 0x7F {
                if resp_payload.get(1).copied() != Some(req_sid) {
                    continue;
                }
            } else if resp_sid != req_sid.wrapping_add(0x40) {
                continue;
            }
            if req_sid == 0x22
                && let [0x22, req_hi, req_lo] = request.payload.as_slice()
                && let [0x62, resp_hi, resp_lo, ..] = resp_payload.as_slice()
                && (*resp_hi != *req_hi || *resp_lo != *req_lo)
            {
                continue;
            }

            let latency_ms = (start.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0;
            return Ok(IsoTpResponse {
                rx_id: rx_can_id,
                payload: resp_payload,
                latency_ms,
            });
        }

        Err(ObdError::NoVehicleResponse(format!(
            "No ISO-TP response from 0x{:X} on bus '{}' within {} ms.",
            request.rx_id, request.bus, request.timeout_ms
        )))
    }
}

fn c_buf_to_opt_string(buf: &[c_char]) -> Option<String> {
    let nul_pos = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if nul_pos == 0 {
        return None;
    }
    // SAFETY: `nul_pos < buf.len()` guarantees a NUL byte; fallback creates a copied buffer.
    let s = if nul_pos < buf.len() {
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .trim()
            .to_string()
    } else {
        buf.iter()
            .map(|&c| c as u8 as char)
            .collect::<String>()
            .trim()
            .to_string()
    };
    (!s.is_empty()).then_some(s)
}
