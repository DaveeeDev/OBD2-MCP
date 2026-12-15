"""SAE J2534-1 / J2534-2 constants, ctypes structs, and plaintext error translations."""

from __future__ import annotations

import ctypes
from typing import Final

# --- SAE J2534 Protocol IDs ---
PROTOCOL_CAN: Final[int] = 0x05
PROTOCOL_ISO15765: Final[int] = 0x06
PROTOCOL_CAN_PS: Final[int] = 0x8004
PROTOCOL_ISO15765_PS: Final[int] = 0x8005  # J2534-2 Pin-Switched ISO 15765 (e.g. MS-CAN Pin 3/11)

# --- J2534 Flags & RxStatus Bits ---
ISO15765_FRAME_PAD: Final[int] = 0x00000040
CAN_29BIT_ID: Final[int] = 0x00000100
RX_STATUS_TX_MSG_TYPE: Final[int] = 0x00000001
RX_STATUS_START_OF_MESSAGE: Final[int] = 0x00000002

# --- J2534 Filter Types ---
PASS_FILTER: Final[int] = 0x01
BLOCK_FILTER: Final[int] = 0x02
FLOW_CONTROL_FILTER: Final[int] = 0x03

# --- J2534 IOCTL IDs ---
GET_CONFIG: Final[int] = 0x01
SET_CONFIG: Final[int] = 0x02
READ_VBATT: Final[int] = 0x03
CLEAR_TX_BUFFER: Final[int] = 0x07
CLEAR_RX_BUFFER: Final[int] = 0x08

# --- J2534-2 SCONFIG Parameters ---
DATA_RATE: Final[int] = 0x01
LOOPBACK: Final[int] = 0x03
ISO15765_BS: Final[int] = 0x1E
ISO15765_STMIN: Final[int] = 0x1F
J1962_PINS: Final[int] = 0x8001
MS_CAN_PINS_3_11: Final[int] = 0x030B  # High byte = Pin 3 (CAN-H), Low byte = Pin 11 (CAN-L)

# --- J2534 Status / Error Codes ---
STATUS_NOERROR: Final[int] = 0x00
ERR_BUFFER_EMPTY: Final[int] = 0x10
ERR_TIMEOUT: Final[int] = 0x09

J2534_ERROR_TEXT: Final[dict[int, str]] = {
    0x00: "STATUS_NOERROR — Success",
    0x01: "ERR_NOT_SUPPORTED — Function or channel (e.g. MS-CAN pin switching) is not supported by the driver",
    0x02: "ERR_INVALID_CHANNEL_ID — Invalid channel ID",
    0x03: "ERR_INVALID_PROTOCOL_ID — Protocol ID is not supported by the adapter/driver",
    0x04: "ERR_NULL_PARAMETER — Invalid null pointer parameter",
    0x05: "ERR_INVALID_IOCTL_VALUE — Invalid IOCTL parameter value",
    0x06: "ERR_INVALID_FLAGS — Invalid flags",
    0x07: "ERR_FAILED — General adapter or driver failure",
    0x08: "ERR_DEVICE_NOT_CONNECTED — J2534 adapter is not connected or not responding",
    0x09: "ERR_TIMEOUT — Timed out waiting for a vehicle response",
    0x0A: "ERR_INVALID_MSG — Invalid message structure",
    0x0B: "ERR_INVALID_TIME_INTERVAL — Invalid time interval",
    0x0C: "ERR_EXCEEDED_LIMIT — Adapter filter or channel limit exceeded",
    0x0D: "ERR_INVALID_MSG_ID — Invalid message ID",
    0x0E: "ERR_DEVICE_IN_USE — Adapter is already in use by another process",
    0x0F: "ERR_INVALID_IOCTL_ID — IOCTL ID is not supported",
    0x10: "ERR_BUFFER_EMPTY — Receive buffer is empty (no message received)",
    0x11: "ERR_BUFFER_FULL — Transmit or receive buffer is full",
    0x12: "ERR_BUFFER_OVERFLOW — Buffer overflow",
    0x13: "ERR_PIN_INVALID — Invalid OBD pin assignment",
    0x14: "ERR_CHANNEL_IN_USE — CAN channel is already in use",
    0x15: "ERR_MSG_PROTOCOL_ID — Message protocol ID does not match channel",
    0x16: "ERR_INVALID_FILTER_ID — Invalid filter ID",
    0x17: "ERR_NO_FLOW_CONTROL — No ISO 15765 flow-control filter configured for this ECU",
    0x18: "ERR_NOT_UNIQUE — Filter combination is not unique",
    0x19: "ERR_INVALID_BAUDRATE — Baud rate is not supported",
    0x1A: "ERR_INVALID_DEVICE_ID — Invalid device ID",
}


def describe_j2534_error(code: int) -> str:
    """Translate a numeric J2534 return code into readable English."""
    return J2534_ERROR_TEXT.get(code, f"UNKNOWN_J2534_CODE (0x{code:02X})")


# --- SAE J2534 C Structures (matching 32-bit/64-bit unsigned long on Linux/Win32) ---
# Note: Native Linux J2534 ports (e.g. libj2534_mongoose) typically use uint32_t for
# J2534 unsigned long fields to stay ABI-compatible with the J2534 spec.

class PassThruMsg(ctypes.Structure):
    """SAE J2534 PASSTHRU_MSG structure."""

    _fields_ = [
        ("ProtocolID", ctypes.c_uint32),
        ("RxStatus", ctypes.c_uint32),
        ("TxFlags", ctypes.c_uint32),
        ("Timestamp", ctypes.c_uint32),
        ("DataSize", ctypes.c_uint32),
        ("ExtraDataIndex", ctypes.c_uint32),
        ("Data", ctypes.c_ubyte * 4128),
    ]


class SConfig(ctypes.Structure):
    """SAE J2534 SCONFIG key/value structure."""

    _fields_ = [
        ("Parameter", ctypes.c_uint32),
        ("Value", ctypes.c_uint32),
    ]


class SConfigList(ctypes.Structure):
    """SAE J2534 SCONFIG_LIST wrapper."""

    _fields_ = [
        ("NumOfParams", ctypes.c_uint32),
        ("ConfigPtr", ctypes.POINTER(SConfig)),
    ]
