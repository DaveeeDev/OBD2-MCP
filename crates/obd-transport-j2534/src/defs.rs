//! SAE J2534-1 / J2534-2 constants, C ABI structures, and readable error translations.

// --- SAE J2534 Protocol IDs ---
pub const PROTOCOL_CAN: u32 = 0x05;
pub const PROTOCOL_ISO15765: u32 = 0x06;
pub const PROTOCOL_CAN_PS: u32 = 0x8004;
/// J2534-2 Pin-Switched ISO 15765 (e.g. MS-CAN on OBD pins 3/11).
pub const PROTOCOL_ISO15765_PS: u32 = 0x8005;

// --- J2534 Flags & RxStatus Bits ---
pub const ISO15765_FRAME_PAD: u32 = 0x0000_0040;
pub const ISO15765_ADDR_TYPE: u32 = 0x0000_0080;
pub const CAN_29BIT_ID: u32 = 0x0000_0100;
pub const RX_STATUS_TX_MSG_TYPE: u32 = 0x0000_0001;
pub const RX_STATUS_START_OF_MESSAGE: u32 = 0x0000_0002;

// --- J2534 Filter Types ---
pub const PASS_FILTER: u32 = 0x01;
pub const BLOCK_FILTER: u32 = 0x02;
pub const FLOW_CONTROL_FILTER: u32 = 0x03;

// --- J2534 IOCTL IDs ---
pub const GET_CONFIG: u32 = 0x01;
pub const SET_CONFIG: u32 = 0x02;
pub const READ_VBATT: u32 = 0x03;
pub const CLEAR_TX_BUFFER: u32 = 0x07;
pub const CLEAR_RX_BUFFER: u32 = 0x08;

// --- J2534-2 SCONFIG Parameters ---
pub const DATA_RATE: u32 = 0x01;
pub const LOOPBACK: u32 = 0x03;
pub const ISO15765_BS: u32 = 0x1E;
pub const ISO15765_STMIN: u32 = 0x1F;
pub const J1962_PINS: u32 = 0x8001;
/// High byte = Pin 3 (CAN-H), Low byte = Pin 11 (CAN-L).
pub const MS_CAN_PINS_3_11: u32 = 0x030B;

// --- J2534 Status / Error Codes ---
pub const STATUS_NOERROR: u32 = 0x00;
pub const ERR_FAILED: u32 = 0x07;
pub const ERR_DEVICE_NOT_CONNECTED: u32 = 0x08;
pub const ERR_TIMEOUT: u32 = 0x09;
pub const ERR_BUFFER_EMPTY: u32 = 0x10;

/// Maximum payload buffer length inside SAE J2534 `PASSTHRU_MSG`.
pub const PASSTHRU_DATA_LEN: usize = 4128;

/// SAE J2534 `PASSTHRU_MSG` C structure.
///
/// Uses `u32` fields to match both Win32 `unsigned long` and native Linux J2534 drivers
/// such as `libmongoose_j2534.so` (`uint32_t`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PassThruMsg {
    pub protocol_id: u32,
    pub rx_status: u32,
    pub tx_flags: u32,
    pub timestamp: u32,
    pub data_size: u32,
    pub extra_data_index: u32,
    pub data: [u8; PASSTHRU_DATA_LEN],
}

impl Default for PassThruMsg {
    fn default() -> Self {
        Self {
            protocol_id: 0,
            rx_status: 0,
            tx_flags: 0,
            timestamp: 0,
            data_size: 0,
            extra_data_index: 0,
            data: [0u8; PASSTHRU_DATA_LEN],
        }
    }
}

/// SAE J2534 `SCONFIG` key/value structure.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SConfig {
    pub parameter: u32,
    pub value: u32,
}

/// SAE J2534 `SCONFIG_LIST` wrapper.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SConfigList {
    pub num_of_params: u32,
    pub config_ptr: *mut SConfig,
}

/// Translate a numeric J2534 return code into readable English.
pub fn describe_j2534_error(code: u32) -> &'static str {
    match code {
        0x00 => "STATUS_NOERROR — Success",
        0x01 => {
            "ERR_NOT_SUPPORTED — Function or channel (e.g. MS-CAN pin switching) is not supported by the driver"
        }
        0x02 => "ERR_INVALID_CHANNEL_ID — Invalid channel ID",
        0x03 => "ERR_INVALID_PROTOCOL_ID — Protocol ID is not supported by the adapter/driver",
        0x04 => "ERR_NULL_PARAMETER — Invalid null pointer parameter",
        0x05 => "ERR_INVALID_IOCTL_VALUE — Invalid IOCTL parameter value",
        0x06 => "ERR_INVALID_FLAGS — Invalid flags",
        0x07 => "ERR_FAILED — General adapter or driver failure",
        0x08 => "ERR_DEVICE_NOT_CONNECTED — J2534 adapter is not connected or not responding",
        0x09 => "ERR_TIMEOUT — Timed out waiting for a vehicle response",
        0x0A => "ERR_INVALID_MSG — Invalid message structure",
        0x0B => "ERR_INVALID_TIME_INTERVAL — Invalid time interval",
        0x0C => "ERR_EXCEEDED_LIMIT — Adapter filter or channel limit exceeded",
        0x0D => "ERR_INVALID_MSG_ID — Invalid message ID",
        0x0E => "ERR_DEVICE_IN_USE — Adapter is already in use by another process",
        0x0F => "ERR_INVALID_IOCTL_ID — IOCTL ID is not supported",
        0x10 => "ERR_BUFFER_EMPTY — Receive buffer is empty (no message received)",
        0x11 => "ERR_BUFFER_FULL — Transmit or receive buffer is full",
        0x12 => "ERR_BUFFER_OVERFLOW — Buffer overflow",
        0x13 => "ERR_PIN_INVALID — Invalid OBD pin assignment",
        0x14 => "ERR_CHANNEL_IN_USE — CAN channel is already in use",
        0x15 => "ERR_MSG_PROTOCOL_ID — Message protocol ID does not match channel",
        0x16 => "ERR_INVALID_FILTER_ID — Invalid filter ID",
        0x17 => "ERR_NO_FLOW_CONTROL — No ISO 15765 flow-control filter configured for this ECU",
        0x18 => "ERR_NOT_UNIQUE — Filter combination is not unique",
        0x19 => "ERR_INVALID_BAUDRATE — Baud rate is not supported",
        0x1A => "ERR_INVALID_DEVICE_ID — Invalid device ID",
        _ => "UNKNOWN_J2534_CODE",
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{align_of, size_of};

    use super::*;

    #[test]
    fn passthru_msg_abi_layout_matches_j2534_spec() {
        assert_eq!(size_of::<PassThruMsg>(), 6 * 4 + PASSTHRU_DATA_LEN);
        assert_eq!(align_of::<PassThruMsg>(), 4);
        assert_eq!(size_of::<SConfig>(), 8);
    }

    #[test]
    fn error_descriptions_are_human_readable() {
        assert!(describe_j2534_error(STATUS_NOERROR).contains("STATUS_NOERROR"));
        assert!(describe_j2534_error(ERR_DEVICE_NOT_CONNECTED).contains("not connected"));
        assert!(describe_j2534_error(0xFF).contains("UNKNOWN_J2534_CODE"));
    }
}
