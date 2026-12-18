//! Hardware adapter discovery: Linux USB sysfs / `/dev/ttyACM*` and Windows J2534 Registry.

#![allow(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

pub const DREW_TECH_VID: &str = "18e1";

/// Metadata for a J2534 `PassThru` driver registered in the Windows Registry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowsJ2534Driver {
    pub name: String,
    pub vendor: String,
    pub function_library: String,
    pub arch: String,
    pub iso15765_supported: bool,
    pub can_supported: bool,
    pub exists_on_disk: bool,
}

/// Result of inspecting Linux USB sysfs + `/dev/ttyACM*` or Windows J2534 Registry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsbProbeResult {
    pub detected: bool,
    pub vid_pid: Option<String>,
    pub description: Option<String>,
    pub serial_number: Option<String>,
    pub serial_device: Option<String>,
    pub serial_readable: bool,
    pub permission_hint: Option<String>,
    pub available_tty_acm: Vec<String>,
}

fn known_mongoose_pid(pid: &str) -> &'static str {
    match pid {
        "0104" => "Drew Technologies MongoosePro (JLR / ISO/CAN CDC-ACM)",
        "0102" | "0103" | "0105" => "Drew Technologies MongoosePro",
        _ => "Mongoose J2534",
    }
}

fn read_sysfs_text(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(unix)]
fn check_rw_access(path: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `libc::access` inspects permissions without opening the serial device (avoiding DTR reset).
    unsafe { libc::access(c_path.as_ptr(), libc::R_OK | libc::W_OK) == 0 }
}

#[cfg(not(unix))]
fn check_rw_access(path: &Path) -> bool {
    path.exists()
}

/// Enumerate installed J2534 PassThru drivers from the Windows Registry (empty on non-Windows).
#[cfg(windows)]
pub fn discover_windows_j2534_drivers() -> Vec<WindowsJ2534Driver> {
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_EXPAND_SZ, REG_SZ, RegCloseKey,
        RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
    };

    fn to_wide(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn read_reg_str(hkey: HKEY, name: &str) -> Option<String> {
        let wide_name = to_wide(name);
        let mut reg_type: u32 = 0;
        let mut buf_bytes: u32 = 0;
        // SAFETY: Valid HKEY and NUL-terminated UTF-16 value name.
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &raw mut reg_type,
                std::ptr::null_mut(),
                &raw mut buf_bytes,
            )
        };
        if rc != ERROR_SUCCESS
            || buf_bytes == 0
            || (reg_type != REG_SZ && reg_type != REG_EXPAND_SZ)
        {
            return None;
        }
        let mut wide_buf = vec![0u16; (buf_bytes as usize).div_ceil(2)];
        // SAFETY: `wide_buf` has at least `buf_bytes` capacity.
        let rc2 = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &raw mut reg_type,
                wide_buf.as_mut_ptr().cast::<u8>(),
                &raw mut buf_bytes,
            )
        };
        if rc2 != ERROR_SUCCESS {
            return None;
        }
        let end = wide_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(wide_buf.len());
        let text = wide_buf
            .get(..end)
            .map(|slice| {
                OsString::from_wide(slice)
                    .to_string_lossy()
                    .trim()
                    .to_string()
            })
            .unwrap_or_default();
        (!text.is_empty()).then_some(text)
    }

    fn read_reg_u32(hkey: HKEY, name: &str) -> u32 {
        let wide_name = to_wide(name);
        let mut reg_type: u32 = 0;
        let mut val: u32 = 0;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        // SAFETY: Valid HKEY and 4-byte output buffer.
        let rc = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &raw mut reg_type,
                (&raw mut val).cast::<u8>(),
                &raw mut size,
            )
        };
        if rc == ERROR_SUCCESS && reg_type == REG_DWORD {
            val
        } else {
            0
        }
    }

    let roots = [
        (r"SOFTWARE\WOW6432Node\PassThruSupport.04.04", "32bit"),
        (r"SOFTWARE\PassThruSupport.04.04", "64bit"),
    ];
    let mut seen_paths = HashSet::new();
    let mut drivers = Vec::new();

    for (subkey_path, arch) in roots {
        let wide_root = to_wide(subkey_path);
        let mut root_key: HKEY = std::ptr::null_mut();
        // SAFETY: Standard HKLM read-only registry open.
        let rc = unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                wide_root.as_ptr(),
                0,
                KEY_READ,
                &raw mut root_key,
            )
        };
        if rc != ERROR_SUCCESS {
            continue;
        }

        let mut idx: u32 = 0;
        loop {
            let mut name_buf = [0u16; 256];
            let mut name_len: u32 = name_buf.len() as u32;
            // SAFETY: Valid open `root_key` and 256-u16 buffer.
            let enum_rc = unsafe {
                RegEnumKeyExW(
                    root_key,
                    idx,
                    name_buf.as_mut_ptr(),
                    &raw mut name_len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if enum_rc != ERROR_SUCCESS {
                break;
            }
            idx += 1;

            let valid_len = (name_len as usize).min(name_buf.len());
            let driver_key_name = name_buf
                .get(..valid_len)
                .map(|slice| OsString::from_wide(slice).to_string_lossy().to_string())
                .unwrap_or_default();
            let wide_drv = to_wide(&driver_key_name);
            let mut drv_key: HKEY = std::ptr::null_mut();
            // SAFETY: Valid subkey name under open `root_key`.
            if unsafe { RegOpenKeyExW(root_key, wide_drv.as_ptr(), 0, KEY_READ, &raw mut drv_key) }
                != ERROR_SUCCESS
            {
                continue;
            }

            let name = read_reg_str(drv_key, "Name").unwrap_or_else(|| driver_key_name.clone());
            let vendor = read_reg_str(drv_key, "Vendor").unwrap_or_else(|| "Unknown".into());
            let dll_path = read_reg_str(drv_key, "FunctionLibrary").unwrap_or_default();
            let iso15765 = read_reg_u32(drv_key, "ISO15765") == 1;
            let can = read_reg_u32(drv_key, "CAN") == 1;
            // SAFETY: Closing key opened above.
            unsafe {
                RegCloseKey(drv_key);
            }

            if dll_path.is_empty() {
                continue;
            }
            let norm = dll_path.to_ascii_lowercase();
            if !seen_paths.insert(norm) {
                continue;
            }
            drivers.push(WindowsJ2534Driver {
                name,
                vendor,
                exists_on_disk: Path::new(&dll_path).is_file(),
                function_library: dll_path,
                arch: arch.to_string(),
                iso15765_supported: iso15765,
                can_supported: can,
            });
        }

        // SAFETY: Closing root key opened above.
        unsafe {
            RegCloseKey(root_key);
        }
    }

    drivers.sort_by(|a, b| {
        (!a.exists_on_disk)
            .cmp(&(!b.exists_on_disk))
            .then((!a.iso15765_supported).cmp(&(!b.iso15765_supported)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    drivers
}

#[cfg(not(windows))]
pub fn discover_windows_j2534_drivers() -> Vec<WindowsJ2534Driver> {
    Vec::new()
}

/// Return the first existing J2534 `FunctionLibrary` DLL path from the Windows Registry.
pub fn find_default_windows_j2534_dll() -> Option<String> {
    discover_windows_j2534_drivers()
        .into_iter()
        .find(|d| d.exists_on_disk)
        .map(|d| d.function_library)
}

fn probe_python_32bit(cmd: &[&str]) -> Option<String> {
    let (program, args) = cmd.split_first()?;
    let output = Command::new(program)
        .args(args)
        .args([
            "-c",
            "import struct, sys; print(struct.calcsize('P') * 8); print(sys.executable)",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if let [bits, exe, ..] = lines.as_slice()
        && *bits == "32"
        && Path::new(exe).is_file()
    {
        return Some((*exe).to_string());
    }
    None
}

/// Locate a verified 32-bit Windows Python executable for loading 32-bit J2534 DLLs via `win32_stdio`.
pub fn find_win32_python_executable(configured: Option<&str>) -> Option<String> {
    if let Some(cfg) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let p = Path::new(cfg);
        let lower_name = p
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if lower_name != "py"
            && lower_name != "py.exe"
            && p.is_file()
            && let Some(verified) = probe_python_32bit(&[cfg])
        {
            return Some(verified);
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let py_base = PathBuf::from(local_app).join("Programs").join("Python");
        if let Ok(entries) = fs::read_dir(py_base) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("Python") && name.ends_with("-32") {
                    candidates.push(entry.path().join("python.exe"));
                }
            }
        }
    }
    candidates.sort();
    candidates.reverse();
    for cand in candidates {
        if cand.is_file()
            && let Some(s) = cand.to_str()
            && let Some(verified) = probe_python_32bit(&[s])
        {
            return Some(verified);
        }
    }

    if let Some(verified) = probe_python_32bit(&["py", "-3-32"]) {
        return Some(verified);
    }

    for spec in ["3.12-x86", "3.11-x86", "3.13-x86"] {
        if let Ok(out) = Command::new("uv").args(["python", "find", spec]).output()
            && out.status.success()
        {
            let first = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .map_or("", str::trim)
                .to_string();
            if !first.is_empty() && Path::new(&first).is_file() {
                return Some(first);
            }
        }
    }

    None
}

/// Inspect Linux USB sysfs + `/dev/ttyACM*` (or Windows J2534 Registry) for a diagnostic adapter.
pub fn probe_mongoose_usb(preferred_serial: Option<&str>) -> UsbProbeResult {
    if cfg!(windows) {
        let drivers = discover_windows_j2534_drivers();
        if let Some(primary) = drivers.into_iter().find(|d| d.exists_on_disk) {
            return UsbProbeResult {
                detected: true,
                vid_pid: None,
                description: Some(format!(
                    "{} — {} ({} J2534 DLL)",
                    primary.vendor, primary.name, primary.arch
                )),
                serial_number: None,
                serial_device: Some(primary.function_library),
                serial_readable: true,
                permission_hint: None,
                available_tty_acm: Vec::new(),
            };
        }
        return UsbProbeResult {
            detected: false,
            permission_hint: Some(
                "No installed Windows J2534 PassThru driver found in Registry \
                 (HKLM\\SOFTWARE\\WOW6432Node\\PassThruSupport.04.04). \
                 Install your J2534 adapter driver and run `obd-mcp setup`."
                    .into(),
            ),
            ..UsbProbeResult::default()
        };
    }

    let mut detected_vid_pid = None;
    let mut description = None;
    let mut serial_number = None;
    let mut discovered_tty = None;

    let usb_root = Path::new("/sys/bus/usb/devices");
    if let Ok(entries) = fs::read_dir(usb_root) {
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        dirs.sort();
        for dev_dir in dirs {
            let Some(vid) = read_sysfs_text(&dev_dir.join("idVendor")) else {
                continue;
            };
            let Some(pid) = read_sysfs_text(&dev_dir.join("idProduct")) else {
                continue;
            };
            if vid.eq_ignore_ascii_case(DREW_TECH_VID) {
                let vid_l = vid.to_ascii_lowercase();
                let pid_l = pid.to_ascii_lowercase();
                let vp = format!("{vid_l}:{pid_l}");
                let manufacturer = read_sysfs_text(&dev_dir.join("manufacturer"))
                    .unwrap_or_else(|| "Drew Technologies".into());
                let product = read_sysfs_text(&dev_dir.join("product"))
                    .unwrap_or_else(|| known_mongoose_pid(&pid_l).into());
                serial_number = read_sysfs_text(&dev_dir.join("serial"));
                description = Some(format!("{manufacturer} — {product} ({vp})"));
                detected_vid_pid = Some(vp);

                if let Ok(children) = fs::read_dir(&dev_dir) {
                    for child in children.flatten() {
                        let tty_dir = child.path().join("tty");
                        if let Ok(ttys) = fs::read_dir(tty_dir) {
                            for tty in ttys.flatten() {
                                let name = tty.file_name().to_string_lossy().to_string();
                                if name.starts_with("ttyACM") {
                                    discovered_tty = Some(format!("/dev/{name}"));
                                    break;
                                }
                            }
                        }
                        if discovered_tty.is_some() {
                            break;
                        }
                    }
                }
                break;
            }
        }
    }

    let mut available_tty_acm = Vec::new();
    if let Ok(entries) = fs::read_dir("/dev") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("ttyACM") {
                available_tty_acm.push(format!("/dev/{name}"));
            }
        }
        available_tty_acm.sort();
    }

    let serial_device = discovered_tty.or_else(|| {
        preferred_serial
            .filter(|p| Path::new(p).exists())
            .map(ToString::to_string)
    });

    let mut serial_readable = false;
    let mut permission_hint = None;
    if let Some(ref dev) = serial_device {
        let p = Path::new(dev);
        if p.exists() {
            serial_readable = check_rw_access(p);
            if !serial_readable {
                permission_hint = Some(format!(
                    "No read/write permission on {dev}. Add your Linux user to `dialout` \
                     (or `uucp` on Arch): `sudo usermod -aG dialout $USER` and re-login."
                ));
            }
        }
    }

    UsbProbeResult {
        detected: detected_vid_pid.is_some(),
        vid_pid: detected_vid_pid,
        description,
        serial_number,
        serial_device,
        serial_readable,
        permission_hint,
        available_tty_acm,
    }
}
