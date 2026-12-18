//! Linux `AF_CAN` (`SOCK_RAW`, `CAN_RAW`) socket implementation via `libc`.

#![cfg(target_os = "linux")]
#![allow(unsafe_code)]

use std::ffi::CString;
use std::io;
use std::mem;
use std::os::fd::RawFd;
use std::time::{Duration, Instant};

use obd_types::{ObdError, Result};

use crate::isotp::{CanBusIo, CanFrame};

const CAN_EFF_FLAG: u32 = 0x8000_0000;
const CAN_RTR_FLAG: u32 = 0x4000_0000;
const CAN_ERR_FLAG: u32 = 0x2000_0000;
const CAN_ID_MASK: u32 = 0x1FFF_FFFF;

/// RAII wrapper around a non-blocking Linux `AF_CAN` raw socket.
pub struct LinuxCanSocket {
    fd: RawFd,
    iface: String,
}

impl LinuxCanSocket {
    pub fn open(iface: &str) -> Result<Self> {
        let c_iface = CString::new(iface).map_err(|_| {
            ObdError::AdapterDisconnected(format!(
                "Invalid SocketCAN interface name '{iface}' (contains NUL byte)."
            ))
        })?;

        // SAFETY: `if_nametoindex` reads a valid NUL-terminated C string.
        let ifindex = unsafe { libc::if_nametoindex(c_iface.as_ptr()) };
        if ifindex == 0 {
            let err = io::Error::last_os_error();
            return Err(ObdError::AdapterDisconnected(format!(
                "SocketCAN interface '{iface}' not found: {err}"
            )));
        }

        // SAFETY: Standard Linux `PF_CAN` / `SOCK_RAW` / `CAN_RAW` socket creation.
        let fd = unsafe {
            libc::socket(
                libc::PF_CAN,
                libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                libc::CAN_RAW,
            )
        };
        if fd < 0 {
            let err = io::Error::last_os_error();
            return Err(ObdError::AdapterDisconnected(format!(
                "Failed to create AF_CAN socket for '{iface}': {err}"
            )));
        }

        // SAFETY: Zero-initialized `sockaddr_can` with valid `AF_CAN` family and `ifindex`.
        let mut addr: libc::sockaddr_can = unsafe { mem::zeroed() };
        addr.can_family = libc::AF_CAN as libc::sa_family_t;
        addr.can_ifindex = ifindex.cast_signed();

        // SAFETY: `fd` is open and `addr` matches `sizeof(sockaddr_can)`.
        let bind_rc = unsafe {
            libc::bind(
                fd,
                (&raw const addr).cast::<libc::sockaddr>(),
                mem::size_of::<libc::sockaddr_can>() as libc::socklen_t,
            )
        };
        if bind_rc < 0 {
            let err = io::Error::last_os_error();
            // SAFETY: `fd` is owned and valid.
            unsafe {
                libc::close(fd);
            }
            return Err(ObdError::AdapterDisconnected(format!(
                "Failed to bind SocketCAN interface '{iface}': {err}"
            )));
        }

        Ok(Self {
            fd,
            iface: iface.to_string(),
        })
    }
}

impl Drop for LinuxCanSocket {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: `self.fd` is exclusively owned by `LinuxCanSocket`.
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

impl CanBusIo for LinuxCanSocket {
    fn drain_rx(&mut self) {
        let mut raw: libc::can_frame = unsafe { mem::zeroed() };
        loop {
            // SAFETY: Non-blocking recv into stack-allocated `libc::can_frame`.
            let n = unsafe {
                libc::recv(
                    self.fd,
                    (&raw mut raw).cast::<libc::c_void>(),
                    mem::size_of::<libc::can_frame>(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n <= 0 {
                break;
            }
        }
    }

    fn send_frame(&mut self, frame: &CanFrame) -> Result<()> {
        // SAFETY: Zero-initialize POD kernel `can_frame`.
        let mut raw: libc::can_frame = unsafe { mem::zeroed() };
        raw.can_id = if frame.extended {
            (frame.can_id & CAN_ID_MASK) | CAN_EFF_FLAG
        } else {
            frame.can_id & 0x7FF
        };
        raw.can_dlc = frame.len.min(8);
        raw.data = frame.data;

        let expected_len = mem::size_of::<libc::can_frame>();
        let send_deadline = Instant::now() + Duration::from_millis(200);

        loop {
            // SAFETY: `self.fd` is open and `raw` is a valid `libc::can_frame`.
            let written = unsafe {
                libc::send(
                    self.fd,
                    (&raw const raw).cast::<libc::c_void>(),
                    expected_len,
                    0,
                )
            };
            if written >= 0 {
                if (written as usize) != expected_len {
                    return Err(ObdError::AdapterDisconnected(format!(
                        "SocketCAN short write on '{}': wrote {written} of {expected_len} bytes",
                        self.iface
                    )));
                }
                return Ok(());
            }

            let err = io::Error::last_os_error();
            let raw_os = err.raw_os_error();
            let transient = err.kind() == io::ErrorKind::Interrupted
                || err.kind() == io::ErrorKind::WouldBlock
                || raw_os == Some(libc::ENOBUFS)
                || raw_os == Some(libc::EAGAIN);

            if !transient || Instant::now() >= send_deadline {
                return Err(ObdError::AdapterDisconnected(format!(
                    "SocketCAN send failed on '{}': {err}",
                    self.iface
                )));
            }

            let rem_ms = send_deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 25) as libc::c_int;
            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: Valid `pollfd` slice of length 1.
            let _ = unsafe { libc::poll(&raw mut pfd, 1, rem_ms) };
        }
    }

    fn recv_frame(&mut self, deadline: Instant) -> Result<Option<CanFrame>> {
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let rem_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .clamp(1, i32::MAX as u128) as libc::c_int;

            let mut pfd = libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            };

            // SAFETY: Valid `pollfd` slice of length 1.
            let poll_rc = unsafe { libc::poll(&raw mut pfd, 1, rem_ms) };
            if poll_rc == 0 {
                return Ok(None);
            }
            if poll_rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(ObdError::AdapterDisconnected(format!(
                    "SocketCAN poll failed on '{}': {err}",
                    self.iface
                )));
            }

            // SAFETY: Zero-initialize POD `can_frame`.
            let mut raw: libc::can_frame = unsafe { mem::zeroed() };
            let n = unsafe {
                libc::recv(
                    self.fd,
                    (&raw mut raw).cast::<libc::c_void>(),
                    mem::size_of::<libc::can_frame>(),
                    0,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::Interrupted
                {
                    continue;
                }
                return Err(ObdError::AdapterDisconnected(format!(
                    "SocketCAN recv failed on '{}': {err}",
                    self.iface
                )));
            }
            if (n as usize) != mem::size_of::<libc::can_frame>() {
                continue;
            }
            // Ignore remote-transmission-request (RTR) and CAN error frames.
            if (raw.can_id & (CAN_RTR_FLAG | CAN_ERR_FLAG)) != 0 {
                continue;
            }

            let extended = (raw.can_id & CAN_EFF_FLAG) != 0;
            let can_id = raw.can_id & CAN_ID_MASK;
            return Ok(Some(CanFrame {
                can_id,
                extended,
                len: raw.can_dlc.min(8),
                data: raw.data,
            }));
        }
    }
}
