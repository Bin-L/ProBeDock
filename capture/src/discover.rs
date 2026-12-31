use serde::Serialize;
#[cfg(windows)]
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize)]
pub struct ToolCandidate {
    pub path: String,
    pub source: String,
    pub version: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct JLinkDiscovery {
    pub found: bool,
    pub dir: Option<String>,
    pub dll_path: Option<String>,
    pub exe_path: Option<String>,
    pub version: Option<String>,
    pub source: Option<String>,
    pub candidates: Vec<ToolCandidate>,
}

#[derive(Clone, Debug, Serialize)]
pub struct KeilDiscovery {
    pub found: bool,
    pub uv4_path: Option<String>,
    pub root_dir: Option<String>,
    pub version: Option<String>,
    pub source: Option<String>,
    pub candidates: Vec<ToolCandidate>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SerialPortInfo {
    pub port: String,
    pub friendly_name: String,
    pub description: Option<String>,
    pub hardware_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ToolingDiscovery {
    pub cmake_path: Option<String>,
    pub ninja_path: Option<String>,
    pub arm_gcc_path: Option<String>,
    pub iarbuild_path: Option<String>,
    pub cargo_path: Option<String>,
    pub cbuild_path: Option<String>,
    pub probe_rs_path: Option<String>,
    pub cube_clt_dir: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UsbProbeDiagnostic {
    pub kind: String,
    pub vid: String,
    pub pid: Option<String>,
    pub name: String,
    pub driver_service: Option<String>,
    pub health: String,
    pub hint: String,
    pub hardware_id: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct EnvironmentSummary {
    pub jlink: JLinkDiscovery,
    pub keil: KeilDiscovery,
    pub serial_ports: Vec<SerialPortInfo>,
    pub tooling: ToolingDiscovery,
    pub usb_probes: Vec<UsbProbeDiagnostic>,
}

pub fn discover_environment(
    custom_jlink_dir: Option<&str>,
    custom_uv4_path: Option<&str>,
) -> EnvironmentSummary {
    EnvironmentSummary {
        jlink: discover_jlink(custom_jlink_dir),
        keil: discover_keil(custom_uv4_path),
        serial_ports: list_serial_ports(),
        tooling: discover_tooling(),
        usb_probes: list_usb_probes(),
    }
}

pub fn extract_quoted_exe(command_line: &str) -> Option<PathBuf> {
    let trimmed = command_line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let candidate = rest[..end].trim();
        if !candidate.is_empty() {
            return Some(PathBuf::from(candidate));
        }
        return None;
    }
    let first = trimmed.split_whitespace().next()?;
    if first.to_ascii_lowercase().ends_with(".exe") {
        return Some(PathBuf::from(first));
    }
    if let Some(pos) = trimmed.to_ascii_lowercase().find(".exe") {
        return Some(PathBuf::from(trimmed[..pos + 4].trim()));
    }
    None
}

fn normalize_jlink_dir(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let p = PathBuf::from(trimmed);
    if p.is_file() {
        return p.parent().map(Path::to_path_buf);
    }
    Some(p)
}

fn validate_jlink_dir(dir: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let dll = dir.join("JLink_x64.dll");
    if !dll.is_file() {
        return None;
    }
    let exe = dir.join("JLink.exe");
    Some((dll, exe.is_file().then_some(exe)))
}

fn push_unique_candidate(
    list: &mut Vec<ToolCandidate>,
    path: PathBuf,
    source: &str,
    version: Option<String>,
) {
    let norm = path.display().to_string();
    if !list
        .iter()
        .any(|c| c.path.eq_ignore_ascii_case(&norm))
    {
        list.push(ToolCandidate {
            path: norm,
            source: source.into(),
            version,
        });
    }
}

pub fn discover_jlink(custom_dir: Option<&str>) -> JLinkDiscovery {
    let mut candidates: Vec<ToolCandidate> = Vec::new();
    let mut best: Option<(PathBuf, PathBuf, Option<PathBuf>, Option<String>, String)> = None;

    let mut try_dir = |dir: PathBuf, source: &str, version: Option<String>| {
        if let Some((dll, exe)) = validate_jlink_dir(&dir) {
            push_unique_candidate(&mut candidates, dir.clone(), source, version.clone());
            if best.is_none() {
                best = Some((dir, dll, exe, version, source.into()));
            }
        }
    };

    if let Some(custom) = custom_dir.and_then(normalize_jlink_dir) {
        try_dir(custom, "user_config", None);
    }
    if let Ok(env_dir) = std::env::var("SEGGER_JLINK_DIR") {
        if let Some(dir) = normalize_jlink_dir(&env_dir) {
            try_dir(dir, "env:SEGGER_JLINK_DIR", None);
        }
    }

    #[cfg(windows)]
    {
        for (hive, subkey, wow64, src) in [
            (
                win_reg::HKCU,
                r"Software\SEGGER\J-Link",
                win_reg::WOW64_64,
                "registry:HKCU",
            ),
            (
                win_reg::HKLM,
                r"SOFTWARE\SEGGER\J-Link",
                win_reg::WOW64_64,
                "registry:HKLM_64",
            ),
            (
                win_reg::HKLM,
                r"SOFTWARE\WOW6432Node\SEGGER\J-Link",
                win_reg::WOW64_32,
                "registry:HKLM_WOW64",
            ),
        ] {
            if let Some(install_path) = win_reg::read_string(hive, subkey, "InstallPath", wow64) {
                let ver = win_reg::read_dword(hive, subkey, "CurrentVersion", wow64)
                    .map(format_segger_version);
                if let Some(dir) = normalize_jlink_dir(&install_path) {
                    try_dir(dir, src, ver);
                }
            }
        }
    }

    // Scan common SEGGER directories sorted newest first.
    let mut scanned = Vec::new();
    for root in [
        r"C:\Program Files\SEGGER",
        r"C:\Program Files (x86)\SEGGER",
        r"D:\Program Files\SEGGER",
        r"D:\SEGGER",
        r"C:\SEGGER",
    ] {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    scanned.push(path);
                }
            }
        }
    }
    scanned.sort_by(|a, b| {
        let ka = jlink_dir_sort_key(a);
        let kb = jlink_dir_sort_key(b);
        kb.cmp(&ka)
    });
    for dir in scanned {
        let name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .map(ToOwned::to_owned);
        try_dir(dir, "standard_scan", name);
    }

    // Check PATH only if adjacent JLink_x64.dll exists (avoids OpenJDK's jlink.exe).
    if let Ok(path_var) = std::env::var("PATH") {
        for segment in std::env::split_paths(&path_var) {
            if segment.join("JLink_x64.dll").is_file() {
                try_dir(segment, "env:PATH", None);
            }
        }
    }

    match best {
        Some((dir, dll, exe, version, source)) => JLinkDiscovery {
            found: true,
            dir: Some(dir.display().to_string()),
            dll_path: Some(dll.display().to_string()),
            exe_path: exe.map(|p| p.display().to_string()),
            version,
            source: Some(source),
            candidates,
        },
        None => JLinkDiscovery {
            found: false,
            dir: None,
            dll_path: None,
            exe_path: None,
            version: None,
            source: None,
            candidates,
        },
    }
}

fn jlink_dir_sort_key(dir: &Path) -> (u32, u32, String) {
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_uppercase();
    // Parse "JLink_V926" -> (9, 26), "JLink_V1000" -> (10, 0), "JLink_V926a" -> (926, 'A').
    if let Some(rest) = name.strip_prefix("JLINK_V") {
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        let num = digits.parse::<u32>().unwrap_or(0);
        let suffix = rest[digits.len()..]
            .chars()
            .next()
            .map(|c| c as u32)
            .unwrap_or(0);
        return (num, suffix, name);
    }
    (0, 0, name)
}

pub fn decode_windows_text(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    let (decoded, _, _) = encoding_rs::GBK.decode(bytes);
    decoded.into_owned()
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn format_segger_version(raw: u32) -> String {
    let major = raw / 10000;
    let minor = (raw / 100) % 100;
    let patch = raw % 100;
    if patch == 0 {
        format!("V{major}.{minor:02}")
    } else {
        let ch = char::from_u32(('a' as u32) + patch - 1).unwrap_or('?');
        format!("V{major}.{minor:02}{ch}")
    }
}

pub fn discover_keil(custom_uv4: Option<&str>) -> KeilDiscovery {
    let mut candidates: Vec<ToolCandidate> = Vec::new();
    let mut best: Option<(PathBuf, Option<String>, String)> = None;

    let mut try_uv4 = |path: PathBuf, source: &str, version: Option<String>| {
        if path.is_file() {
            push_unique_candidate(&mut candidates, path.clone(), source, version.clone());
            if best.is_none() {
                best = Some((path, version, source.into()));
            }
        }
    };

    if let Some(custom) = custom_uv4.map(|s| s.trim().trim_matches('"')).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(custom);
        if p.is_dir() {
            try_uv4(p.join("UV4").join("UV4.exe"), "user_config", None);
            try_uv4(p.join("UV4.exe"), "user_config", None);
        } else {
            try_uv4(p, "user_config", None);
        }
    }

    if let Ok(env_uv4) = std::env::var("KEIL_UV4_PATH") {
        let p = PathBuf::from(env_uv4.trim().trim_matches('"'));
        try_uv4(p, "env:KEIL_UV4_PATH", None);
    }

    #[cfg(windows)]
    {
        for (subkey, src) in [
            (r"SOFTWARE\Classes\UVPROJXFILE\shell\open\command", "registry:uvprojx_assoc"),
            (r"SOFTWARE\Classes\UVPROJFILE\shell\open\command", "registry:uvproj_assoc"),
        ] {
            if let Some(cmd) = win_reg::read_string(win_reg::HKLM, subkey, "", win_reg::WOW64_64) {
                if let Some(exe) = extract_quoted_exe(&cmd) {
                    try_uv4(exe, src, None);
                }
            }
        }

        for wow64 in [win_reg::WOW64_32, win_reg::WOW64_64] {
            if let Some(arm_dir) = win_reg::read_string(
                win_reg::HKLM,
                r"SOFTWARE\Keil\Products\MDK",
                "Path",
                wow64,
            ) {
                let ver = win_reg::read_string(
                    win_reg::HKLM,
                    r"SOFTWARE\Keil\Products\MDK",
                    "Version",
                    wow64,
                );
                let arm_path = PathBuf::from(arm_dir.trim());
                if let Some(root) = arm_path.parent() {
                    try_uv4(root.join("UV4").join("UV4.exe"), "registry:MDK", ver);
                }
            }
        }
    }

    for drive in ["C:", "D:", "E:"] {
        for rel in [
            r"Keil_v5\UV4\UV4.exe",
            r"Keil\UV4\UV4.exe",
            r"Program Files\Keil_v5\UV4\UV4.exe",
            r"Program Files (x86)\Keil_v5\UV4\UV4.exe",
            r"software\Keil_v5\UV4\UV4.exe",
        ] {
            let candidate = PathBuf::from(format!(r"{drive}\{rel}"));
            try_uv4(candidate, "standard_scan", None);
        }
    }

    match best {
        Some((uv4, version, source)) => {
            let root = uv4
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.display().to_string());
            KeilDiscovery {
                found: true,
                uv4_path: Some(uv4.display().to_string()),
                root_dir: root,
                version,
                source: Some(source),
                candidates,
            }
        }
        None => KeilDiscovery {
            found: false,
            uv4_path: None,
            root_dir: None,
            version: None,
            source: None,
            candidates,
        },
    }
}

#[cfg(windows)]
pub fn list_serial_ports() -> Vec<SerialPortInfo> {
    let mut by_port: BTreeMap<String, SerialPortInfo> = BTreeMap::new();

    // Seed from SERIALCOMM registry so all active COM ports (including ACPI/virtual) appear.
    for port in win_reg::list_serialcomm_ports() {
        let norm = port.trim().to_ascii_uppercase();
        if norm.starts_with("COM") {
            by_port.entry(norm.clone()).or_insert_with(|| SerialPortInfo {
                friendly_name: norm.clone(),
                port: norm,
                description: None,
                hardware_id: None,
            });
        }
    }

    // Enrich with SetupAPI friendly names & hardware IDs.
    for info in setupapi_ports() {
        by_port.insert(info.port.clone(), info);
    }

    let mut items: Vec<_> = by_port.into_values().collect();
    items.sort_by_key(|p| {
        p.port
            .strip_prefix("COM")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(u32::MAX)
    });
    items
}

#[cfg(not(windows))]
pub fn list_serial_ports() -> Vec<SerialPortInfo> {
    Vec::new()
}

#[cfg(windows)]
fn extract_com_from_friendly(friendly: &str) -> Option<String> {
    let upper = friendly.to_ascii_uppercase();
    let start = upper.rfind("(COM")?;
    let after = &upper[start + 1..];
    let end = after.find(')')?;
    let port = &after[..end];
    let num = port.strip_prefix("COM")?.parse::<u16>().ok()?;
    (num > 0).then(|| format!("COM{num}"))
}

#[cfg(windows)]
fn setupapi_ports() -> Vec<SerialPortInfo> {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    // GUID_DEVINTERFACE_COMPORT: {86E0D1E0-8089-11D0-9CE4-08003E301F73}
    const GUID_COMPORT: windows_sys::core::GUID = windows_sys::core::GUID {
        data1: 0x86E0_D1E0,
        data2: 0x8089,
        data3: 0x11D0,
        data4: [0x9C, 0xE4, 0x08, 0x00, 0x3E, 0x30, 0x1F, 0x73],
    };

    let mut out = Vec::new();
    unsafe {
        let dev_info = SetupDiGetClassDevsW(
            &GUID_COMPORT,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if dev_info == INVALID_HANDLE_VALUE as isize || dev_info == 0 {
            return out;
        }
        let mut idx = 0u32;
        loop {
            let mut dev_data: SP_DEVINFO_DATA = std::mem::zeroed();
            dev_data.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiEnumDeviceInfo(dev_info, idx, &mut dev_data) == 0 {
                break;
            }
            idx += 1;

            let friendly = read_dev_prop_string(dev_info, &mut dev_data, SPDRP_FRIENDLYNAME);
            let desc = read_dev_prop_string(dev_info, &mut dev_data, SPDRP_DEVICEDESC);
            let hwid = read_dev_prop_string(dev_info, &mut dev_data, SPDRP_HARDWAREID);

            let port = friendly
                .as_deref()
                .and_then(extract_com_from_friendly)
                .or_else(|| read_port_name_from_devreg(dev_info, &mut dev_data));
            if let Some(port) = port {
                let display = friendly.unwrap_or_else(|| port.clone());
                out.push(SerialPortInfo {
                    port,
                    friendly_name: display,
                    description: desc,
                    hardware_id: hwid,
                });
            }
        }
        SetupDiDestroyDeviceInfoList(dev_info);
    }
    out
}

#[cfg(windows)]
unsafe fn read_dev_prop_string(
    dev_info: windows_sys::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO,
    dev_data: *mut windows_sys::Win32::Devices::DeviceAndDriverInstallation::SP_DEVINFO_DATA,
    prop: u32,
) -> Option<String> {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::SetupDiGetDeviceRegistryPropertyW;
    let mut buf = [0u16; 512];
    let mut req = 0u32;
    let ok = SetupDiGetDeviceRegistryPropertyW(
        dev_info,
        dev_data,
        prop,
        std::ptr::null_mut(),
        buf.as_mut_ptr() as *mut u8,
        (buf.len() * 2) as u32,
        &mut req,
    );
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let s = String::from_utf16_lossy(&buf[..end]).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

#[cfg(windows)]
unsafe fn read_port_name_from_devreg(
    dev_info: windows_sys::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO,
    dev_data: *mut windows_sys::Win32::Devices::DeviceAndDriverInstallation::SP_DEVINFO_DATA,
) -> Option<String> {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        SetupDiOpenDevRegKey, DICS_FLAG_GLOBAL, DIREG_DEV,
    };
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegQueryValueExW, KEY_READ};

    let hkey = SetupDiOpenDevRegKey(dev_info, dev_data, DICS_FLAG_GLOBAL, 0, DIREG_DEV, KEY_READ);
    if hkey == INVALID_HANDLE_VALUE || hkey.is_null() {
        return None;
    }
    let name: Vec<u16> = "PortName\0".encode_utf16().collect();
    let mut buf = [0u16; 64];
    let mut bytes = (buf.len() * 2) as u32;
    let mut kind = 0u32;
    let status = RegQueryValueExW(
        hkey,
        name.as_ptr(),
        std::ptr::null_mut(),
        &mut kind,
        buf.as_mut_ptr() as *mut u8,
        &mut bytes,
    );
    RegCloseKey(hkey);
    if status != 0 {
        return None;
    }
    let len = (bytes as usize / 2).min(buf.len());
    let end = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
    let s = String::from_utf16_lossy(&buf[..end]).trim().to_ascii_uppercase();
    s.starts_with("COM").then_some(s)
}

fn find_in_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_cube_clt_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for env_key in ["STM32CUBECLT_PATH", "CUBECLT_DIR"] {
        if let Some(val) = std::env::var_os(env_key) {
            let p = PathBuf::from(val);
            if p.is_dir() {
                dirs.push(p);
            }
        }
    }
    for root in [
        r"C:\ST",
        r"D:\ST",
        r"D:\software",
        r"C:\software",
        r"C:\Program Files\STMicroelectronics",
        r"D:\Program Files\STMicroelectronics",
    ] {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let name = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if name.contains("cubeclt") {
                        dirs.push(p);
                    }
                }
            }
        }
    }
    // Deduplicate while preferring newest lexicographically for same prefix.
    dirs.sort();
    dirs.reverse();
    dirs.dedup();
    dirs
}

fn find_first_existing(candidates: &[PathBuf]) -> Option<String> {
    candidates
        .iter()
        .find(|p| p.is_file())
        .map(|p| p.display().to_string())
}

pub fn discover_tooling() -> ToolingDiscovery {
    let cube_dirs = find_cube_clt_dirs();
    let cube_clt_dir = cube_dirs.first().map(|p| p.display().to_string());

    let mut cmake_cands = Vec::new();
    if let Some(p) = find_in_path("cmake.exe") {
        cmake_cands.push(p);
    }
    for c in &cube_dirs {
        cmake_cands.push(c.join("CMake").join("bin").join("cmake.exe"));
    }
    cmake_cands.push(PathBuf::from(r"C:\Program Files\CMake\bin\cmake.exe"));
    cmake_cands.push(PathBuf::from(r"D:\Program Files\CMake\bin\cmake.exe"));

    let mut ninja_cands = Vec::new();
    if let Some(p) = find_in_path("ninja.exe") {
        ninja_cands.push(p);
    }
    for c in &cube_dirs {
        ninja_cands.push(c.join("Ninja").join("bin").join("ninja.exe"));
    }

    let mut gcc_cands = Vec::new();
    if let Some(p) = find_in_path("arm-none-eabi-gcc.exe") {
        gcc_cands.push(p);
    }
    for c in &cube_dirs {
        gcc_cands.push(
            c.join("GNU-tools-for-STM32")
                .join("bin")
                .join("arm-none-eabi-gcc.exe"),
        );
    }
    for base in [
        r"C:\Program Files (x86)\Arm GNU Toolchain arm-none-eabi",
        r"C:\Program Files\Arm GNU Toolchain arm-none-eabi",
        r"C:\Program Files (x86)\GNU Arm Embedded Toolchain",
    ] {
        if let Ok(entries) = fs::read_dir(base) {
            for e in entries.flatten() {
                gcc_cands.push(e.path().join("bin").join("arm-none-eabi-gcc.exe"));
            }
        }
    }

    let mut iar_cands = Vec::new();
    if let Some(p) = find_in_path("iarbuild.exe") {
        iar_cands.push(p);
    }
    for base in [
        r"C:\Program Files\IAR Systems",
        r"C:\Program Files (x86)\IAR Systems",
        r"D:\IAR Systems",
    ] {
        if let Ok(entries) = fs::read_dir(base) {
            for e in entries.flatten() {
                iar_cands.push(e.path().join("common").join("bin").join("iarbuild.exe"));
            }
        }
    }

    let user_cargo_bin = std::env::var_os("USERPROFILE")
        .map(|h| PathBuf::from(h).join(".cargo").join("bin"));
    let mut cargo_cands = Vec::new();
    if let Some(p) = find_in_path("cargo.exe") {
        cargo_cands.push(p);
    }
    if let Some(ref b) = user_cargo_bin {
        cargo_cands.push(b.join("cargo.exe"));
    }

    let mut cbuild_cands = Vec::new();
    if let Some(p) = find_in_path("cbuild.exe") {
        cbuild_cands.push(p);
    }
    cbuild_cands.push(PathBuf::from(r"C:\Keil_v5\ARM\cmsis-toolbox\bin\cbuild.exe"));
    cbuild_cands.push(PathBuf::from(r"D:\Keil_v5\ARM\cmsis-toolbox\bin\cbuild.exe"));
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        cbuild_cands.push(
            PathBuf::from(local)
                .join("Programs")
                .join("cmsis-toolbox")
                .join("bin")
                .join("cbuild.exe"),
        );
    }

    let mut probe_rs_cands = Vec::new();
    if let Some(p) = find_in_path("probe-rs.exe") {
        probe_rs_cands.push(p);
    }
    if let Some(ref b) = user_cargo_bin {
        probe_rs_cands.push(b.join("probe-rs.exe"));
    }

    ToolingDiscovery {
        cmake_path: find_first_existing(&cmake_cands),
        ninja_path: find_first_existing(&ninja_cands),
        arm_gcc_path: find_first_existing(&gcc_cands),
        iarbuild_path: find_first_existing(&iar_cands),
        cargo_path: find_first_existing(&cargo_cands),
        cbuild_path: find_first_existing(&cbuild_cands),
        probe_rs_path: find_first_existing(&probe_rs_cands),
        cube_clt_dir,
    }
}

fn parse_vid_pid(hardware_id: &str) -> (Option<String>, Option<String>) {
    let upper = hardware_id.to_ascii_uppercase();
    let extract_hex4 = |tag: &str| -> Option<String> {
        let pos = upper.find(tag)?;
        let rest = &upper[pos + tag.len()..];
        let hex: String = rest
            .chars()
            .take(4)
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        (hex.len() == 4).then_some(hex)
    };
    (extract_hex4("VID_"), extract_hex4("PID_"))
}

pub fn classify_usb_probe(
    hardware_id: &str,
    friendly: Option<&str>,
    desc: Option<&str>,
    service: Option<&str>,
) -> Option<UsbProbeDiagnostic> {
    let (vid_opt, pid) = parse_vid_pid(hardware_id);
    let vid = vid_opt?;
    let label = friendly
        .or(desc)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("USB Debug Probe")
        .to_owned();
    let svc_clean = service.map(str::trim).filter(|s| !s.is_empty());
    let svc_lower = svc_clean.map(str::to_ascii_lowercase).unwrap_or_default();
    let text_lower = format!(
        "{} {}",
        friendly.unwrap_or(""),
        desc.unwrap_or("")
    )
    .to_ascii_lowercase();

    match vid.as_str() {
        "1366" => {
            let (health, hint) = if svc_lower.contains("jlink") {
                (
                    "ok",
                    "SEGGER 原生驱动已加载，JLink_x64.dll 直连可用".to_owned(),
                )
            } else if svc_lower.contains("winusb") || svc_lower.contains("libusb") {
                (
                    "warn",
                    format!(
                        "当前绑定驱动服务 {}：JLink_x64.dll 直连可能失败；若保留 WinUSB 可切换为 probe-rs 后端，或用设备管理器恢复 SEGGER J-Link 驱动",
                        svc_clean.unwrap_or("WinUSB")
                    ),
                )
            } else if let Some(s) = svc_clean {
                ("ok", format!("已识别 J-Link 驱动服务：{s}"))
            } else {
                (
                    "error",
                    "未绑定驱动服务（设备管理器可能呈黄色感叹号），请安装或修复 SEGGER J-Link 驱动".to_owned(),
                )
            };
            Some(UsbProbeDiagnostic {
                kind: "jlink".to_owned(),
                vid,
                pid,
                name: label,
                driver_service: svc_clean.map(ToOwned::to_owned),
                health: health.to_owned(),
                hint,
                hardware_id: hardware_id.to_owned(),
            })
        }
        "0483" => {
            let is_stlink_pid = pid.as_deref().is_some_and(|p| {
                matches!(
                    p,
                    "3748" | "374B" | "374D" | "374E" | "374F" | "3752" | "3753" | "3754" | "3755" | "3757"
                )
            });
            if !is_stlink_pid && !text_lower.contains("st-link") && !text_lower.contains("stlink") {
                return None;
            }
            // Skip virtual COM / USB mass storage sub-interfaces when enumerating probe health.
            if svc_lower.contains("usbser") || svc_lower.contains("usbstor") {
                return None;
            }
            let (health, hint) = if svc_lower.contains("winusb") || svc_lower.contains("sttub") {
                (
                    "ok",
                    format!(
                        "ST-Link 驱动已就绪 ({})，可选择 probe-rs 后端直连",
                        svc_clean.unwrap_or("WinUSB")
                    ),
                )
            } else if svc_lower == "usbccgp" {
                (
                    "warn",
                    "ST-Link 复合父设备正常；若调试接口未识别请安装 STSW-LINK009 驱动".to_owned(),
                )
            } else {
                (
                    "error",
                    "未检测到 ST-Link WinUSB/STTub 驱动，请安装 STSW-LINK009".to_owned(),
                )
            };
            Some(UsbProbeDiagnostic {
                kind: "stlink".to_owned(),
                vid,
                pid,
                name: label,
                driver_service: svc_clean.map(ToOwned::to_owned),
                health: health.to_owned(),
                hint,
                hardware_id: hardware_id.to_owned(),
            })
        }
        "2E8A" | "0D28" | "1FC9" | "03EB" | "C251" => {
            let is_dap = vid == "2E8A"
                || vid == "0D28"
                || text_lower.contains("cmsis-dap")
                || text_lower.contains("daplink")
                || text_lower.contains("mcu-link")
                || text_lower.contains("picoprobe")
                || text_lower.contains("debug probe");
            if !is_dap || svc_lower.contains("usbser") {
                return None;
            }
            let (health, hint) = if svc_clean.is_some() {
                (
                    "ok",
                    format!(
                        "CMSIS-DAP 驱动就绪 ({})，可通过 probe-rs 后端接入",
                        svc_clean.unwrap_or("HID/WinUSB")
                    ),
                )
            } else {
                (
                    "warn",
                    "CMSIS-DAP 接口缺少驱动绑定，请检查 HID/WinUSB 描述符".to_owned(),
                )
            };
            Some(UsbProbeDiagnostic {
                kind: "cmsis_dap".to_owned(),
                vid,
                pid,
                name: label,
                driver_service: svc_clean.map(ToOwned::to_owned),
                health: health.to_owned(),
                hint,
                hardware_id: hardware_id.to_owned(),
            })
        }
        "303A" => {
            let is_esp_jtag = pid.as_deref() == Some("1001") || text_lower.contains("jtag");
            if !is_esp_jtag || svc_lower.contains("usbser") {
                return None;
            }
            let (health, hint) = if svc_clean.is_some() {
                (
                    "ok",
                    format!("Espressif USB-JTAG 接口就绪 ({})", svc_clean.unwrap_or("WinUSB")),
                )
            } else {
                (
                    "warn",
                    "Espressif JTAG 接口缺少驱动，请使用 Espressif IDF 驱动工具或 Zadig 安装 WinUSB".to_owned(),
                )
            };
            Some(UsbProbeDiagnostic {
                kind: "esp_jtag".to_owned(),
                vid,
                pid,
                name: label,
                driver_service: svc_clean.map(ToOwned::to_owned),
                health: health.to_owned(),
                hint,
                hardware_id: hardware_id.to_owned(),
            })
        }
        _ => None,
    }
}

#[cfg(windows)]
pub fn list_usb_probes() -> Vec<UsbProbeDiagnostic> {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;

    let usb_enum: Vec<u16> = "USB\0".encode_utf16().collect();
    let mut by_key: BTreeMap<(String, String, String), UsbProbeDiagnostic> = BTreeMap::new();
    unsafe {
        let dev_info = SetupDiGetClassDevsW(
            std::ptr::null(),
            usb_enum.as_ptr(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_ALLCLASSES,
        );
        if dev_info == INVALID_HANDLE_VALUE as isize || dev_info == 0 {
            return Vec::new();
        }
        let mut idx = 0u32;
        loop {
            let mut dev_data: SP_DEVINFO_DATA = std::mem::zeroed();
            dev_data.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiEnumDeviceInfo(dev_info, idx, &mut dev_data) == 0 {
                break;
            }
            idx += 1;

            let Some(hwid) = read_dev_prop_string(dev_info, &mut dev_data, SPDRP_HARDWAREID) else {
                continue;
            };
            let friendly = read_dev_prop_string(dev_info, &mut dev_data, SPDRP_FRIENDLYNAME);
            let desc = read_dev_prop_string(dev_info, &mut dev_data, SPDRP_DEVICEDESC);
            let service = read_dev_prop_string(dev_info, &mut dev_data, SPDRP_SERVICE);
            if let Some(diag) = classify_usb_probe(
                &hwid,
                friendly.as_deref(),
                desc.as_deref(),
                service.as_deref(),
            ) {
                let key = (
                    diag.kind.clone(),
                    diag.vid.clone(),
                    diag.pid.clone().unwrap_or_default(),
                );
                let rank = |d: &UsbProbeDiagnostic| -> u8 {
                    let s = d
                        .driver_service
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if s.is_empty() || s == "usbccgp" {
                        0
                    } else if d.health == "ok" {
                        3
                    } else if d.health == "warn" {
                        2
                    } else {
                        1
                    }
                };
                match by_key.get(&key) {
                    Some(prev) if rank(prev) >= rank(&diag) => {}
                    _ => {
                        by_key.insert(key, diag);
                    }
                }
            }
        }
        SetupDiDestroyDeviceInfoList(dev_info);
    }
    by_key.into_values().collect()
}

#[cfg(not(windows))]
pub fn list_usb_probes() -> Vec<UsbProbeDiagnostic> {
    Vec::new()
}

#[cfg(windows)]
mod win_reg {
    use windows_sys::Win32::System::Registry::*;

    pub const HKCU: HKEY = HKEY_CURRENT_USER;
    pub const HKLM: HKEY = HKEY_LOCAL_MACHINE;
    pub const WOW64_64: u32 = KEY_WOW64_64KEY;
    pub const WOW64_32: u32 = KEY_WOW64_32KEY;

    pub fn read_string(hive: HKEY, subkey: &str, value_name: &str, wow64: u32) -> Option<String> {
        let sub: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
        let val: Vec<u16> = value_name.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let mut hkey: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(hive, sub.as_ptr(), 0, KEY_READ | wow64, &mut hkey) != 0 {
                return None;
            }
            let mut kind = 0u32;
            let mut bytes = 0u32;
            let status = RegQueryValueExW(
                hkey,
                val.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                std::ptr::null_mut(),
                &mut bytes,
            );
            if status != 0 || (kind != REG_SZ && kind != REG_EXPAND_SZ) || bytes == 0 {
                RegCloseKey(hkey);
                return None;
            }
            let mut buf = vec![0u16; (bytes as usize + 1) / 2];
            let status2 = RegQueryValueExW(
                hkey,
                val.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                buf.as_mut_ptr() as *mut u8,
                &mut bytes,
            );
            RegCloseKey(hkey);
            if status2 != 0 {
                return None;
            }
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let s = String::from_utf16_lossy(&buf[..end]).trim().to_owned();
            (!s.is_empty()).then_some(s)
        }
    }

    pub fn read_dword(hive: HKEY, subkey: &str, value_name: &str, wow64: u32) -> Option<u32> {
        let sub: Vec<u16> = subkey.encode_utf16().chain(Some(0)).collect();
        let val: Vec<u16> = value_name.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let mut hkey: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(hive, sub.as_ptr(), 0, KEY_READ | wow64, &mut hkey) != 0 {
                return None;
            }
            let mut kind = 0u32;
            let mut out = 0u32;
            let mut bytes = std::mem::size_of::<u32>() as u32;
            let status = RegQueryValueExW(
                hkey,
                val.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                (&mut out as *mut u32) as *mut u8,
                &mut bytes,
            );
            RegCloseKey(hkey);
            (status == 0 && kind == REG_DWORD).then_some(out)
        }
    }

    pub fn list_serialcomm_ports() -> Vec<String> {
        let sub: Vec<u16> = r"HARDWARE\DEVICEMAP\SERIALCOMM"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut out = Vec::new();
        unsafe {
            let mut hkey: HKEY = std::ptr::null_mut();
            if RegOpenKeyExW(HKEY_LOCAL_MACHINE, sub.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
                return out;
            }
            let mut idx = 0u32;
            loop {
                let mut name_buf = [0u16; 256];
                let mut name_len = name_buf.len() as u32;
                let mut data_buf = [0u16; 128];
                let mut data_bytes = (data_buf.len() * 2) as u32;
                let mut kind = 0u32;
                let st = RegEnumValueW(
                    hkey,
                    idx,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null_mut(),
                    &mut kind,
                    data_buf.as_mut_ptr() as *mut u8,
                    &mut data_bytes,
                );
                if st != 0 {
                    break;
                }
                idx += 1;
                if kind == REG_SZ || kind == REG_EXPAND_SZ {
                    let count = (data_bytes as usize / 2).min(data_buf.len());
                    let end = data_buf[..count]
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(count);
                    let port = String::from_utf16_lossy(&data_buf[..end]).trim().to_owned();
                    if !port.is_empty() {
                        out.push(port);
                    }
                }
            }
            RegCloseKey(hkey);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_command_line() {
        assert_eq!(
            extract_quoted_exe(r#""D:\Keil_v5\UV4\UV4.exe" "%1""#),
            Some(PathBuf::from(r"D:\Keil_v5\UV4\UV4.exe"))
        );
        assert_eq!(
            extract_quoted_exe(r#"C:\Keil_v5\UV4\UV4.exe -b proj.uvprojx"#),
            Some(PathBuf::from(r"C:\Keil_v5\UV4\UV4.exe"))
        );
    }

    #[test]
    fn formats_segger_version_code() {
        assert_eq!(format_segger_version(92600), "V9.26");
        assert_eq!(format_segger_version(65403), "V6.54c");
    }

    #[test]
    fn sorts_jlink_v1000_above_v926() {
        let root = Path::new("SEGGER");
        let p926 = root.join("JLink_V926");
        let p1000 = root.join("JLink_V1000");
        assert!(jlink_dir_sort_key(&p1000) > jlink_dir_sort_key(&p926));
    }

    #[test]
    fn decodes_gbk_windows_output() {
        let gbk = encoding_rs::GBK.encode("编译成功").0;
        assert_eq!(decode_windows_text(&gbk), "编译成功");
    }

    #[test]
    fn classifies_usb_probe_drivers() {
        let jlink_ok = classify_usb_probe(
            r"USB\VID_1366&PID_0105&REV_0100",
            Some("J-Link driver"),
            None,
            Some("jlink"),
        )
        .unwrap();
        assert_eq!(jlink_ok.kind, "jlink");
        assert_eq!(jlink_ok.health, "ok");

        let jlink_winusb = classify_usb_probe(
            r"USB\VID_1366&PID_0105",
            None,
            Some("BULK interface"),
            Some("WinUSB"),
        )
        .unwrap();
        assert_eq!(jlink_winusb.kind, "jlink");
        assert_eq!(jlink_winusb.health, "warn");

        let stlink_ok = classify_usb_probe(
            r"USB\VID_0483&PID_374B&MI_00",
            None,
            Some("STMicroelectronics STLink dongle"),
            Some("WinUSB"),
        )
        .unwrap();
        assert_eq!(stlink_ok.kind, "stlink");
        assert_eq!(stlink_ok.health, "ok");

        // ST-Link virtual COM interface must be ignored in probe health list
        assert!(classify_usb_probe(
            r"USB\VID_0483&PID_374B&MI_02",
            Some("STMicroelectronics STLink Virtual COM Port (COM3)"),
            None,
            Some("usbser"),
        )
        .is_none());

        let picoprobe = classify_usb_probe(
            r"USB\VID_2E8A&PID_000C&MI_01",
            None,
            Some("CMSIS-DAP v2 Interface"),
            Some("WinUSB"),
        )
        .unwrap();
        assert_eq!(picoprobe.kind, "cmsis_dap");
        assert_eq!(picoprobe.health, "ok");
    }
}
