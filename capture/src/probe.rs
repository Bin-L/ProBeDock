use crate::discover::UsbProbeDiagnostic;
use crate::elf::ResolvedLocation;
use crate::esp_debug;
use crate::jlink::{
    BreakpointInfo, FlashParams, FlashResult, HaltWaitResult, JLinkConnectParams, JLinkEvent,
    JLinkProbeInfo, JLinkStatus, TargetDiagnosis, WatchpointInfo,
};
use serde::Serialize;
use std::sync::mpsc::Sender;

#[derive(Clone, Debug, Serialize)]
pub struct ProbeListEntry {
    pub backend: String,
    pub id: String,
    pub serial_number: Option<String>,
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub product: String,
    pub connection: String,
    pub driver_hint: Option<String>,
}

pub fn probe_rs_device_candidates(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let mut out = Vec::new();
    if trimmed.is_empty() {
        return out;
    }
    out.push(trimmed.to_owned());
    let up = trimmed.to_ascii_uppercase();
    if up.starts_with("STM32") && trimmed.len() >= 11 && trimmed.as_bytes()[trimmed.len() - 1].is_ascii_digit() {
        // Keil uses exact order codes like STM32F407ZGT6 while probe-rs targets often use STM32F407ZGTx or STM32F407ZG.
        let stem = &trimmed[..trimmed.len() - 1];
        let x_variant = format!("{stem}x");
        if !out.contains(&x_variant) {
            out.push(x_variant);
        }
        let short = &trimmed[..trimmed.len() - 2];
        if !out.iter().any(|c| c == short) {
            out.push(short.to_owned());
        }
    }
    out
}

/// 加载乐鑫芯片与其自带 USB 调试口的支持。列举探针、查找型号之前都要先调用。
#[cfg(feature = "probe-rs-backend")]
fn load_plugins() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(probe_rs_espressif::register_plugin);
}

/// probe-rs 的内置目标库是否收录该型号。未编译该后端时为 None。
#[cfg(feature = "probe-rs-backend")]
pub fn has_builtin_target(device: &str) -> Option<bool> {
    load_plugins();
    let registry = probe_rs::config::Registry::from_builtin_families();
    Some(probe_rs_device_candidates(device).iter().any(|c| registry.get_target_by_name(c).is_ok()))
}

/// 经 probe-rs（ST-Link / CMSIS-DAP）能否烧录该型号；不能时返回给用户看的原因。
/// 要在动芯片之前问：解除读保护会擦除整片，擦完才发现写不进去就晚了。
#[cfg(feature = "probe-rs-backend")]
pub fn flash_refusal(device: &str) -> Option<String> {
    load_plugins();
    let registry = probe_rs::config::Registry::from_builtin_families();
    let target = probe_rs_device_candidates(device)
        .iter()
        .find_map(|c| registry.get_target_by_name(c).ok());
    if target.is_some_and(|t| !t.flash_algorithms.is_empty()) {
        return None;
    }
    Some(format!(
        "{device} 不能用 ST-Link / CMSIS-DAP 烧录（内置烧录算法没有收录这个型号），芯片内容未改动。请换接 J-Link 烧录；\
         如果接的就是 J-Link，请把调试后端设为“SEGGER J-Link DLL 直连”（probe_backend=jlink_dll）。型号写错也会这样，请一并核对"
    ))
}

#[cfg(not(feature = "probe-rs-backend"))]
pub fn flash_refusal(_device: &str) -> Option<String> {
    None
}

/// 当前程序能否用调试器调试这个乐鑫型号（IDF 目标名）。
pub fn can_debug_esp(target: &str) -> bool {
    cfg!(feature = "probe-rs-backend") && esp_debug::DEBUGGABLE.contains(&target)
}

/// 没有指定探针时自动挑一个，返回下标。`probes` 为各探针的 (VID, PID)。
/// 主控和 STM32 在同一块板上时两种调试口会同时插着，挑错就会去操作另一颗芯片。
pub fn pick_probe(probes: &[(u16, u16)], esp: Option<&str>) -> Result<usize, String> {
    const SEGGER: u16 = 0x1366;
    const ST: u16 = 0x0483;
    let find = |f: &dyn Fn((u16, u16)) -> bool| probes.iter().position(|p| f(*p));
    let builtin = |p: (u16, u16)| p == esp_debug::BUILTIN_USB;
    let Some(target) = esp else {
        return find(&|p| !builtin(p) && p.0 != SEGGER)
            .or_else(|| find(&|p| !builtin(p)))
            .ok_or_else(|| {
                if probes.is_empty() {
                    "未检测到任何 USB 调试器（请检查 ST-Link / CMSIS-DAP / WinUSB 驱动）".to_owned()
                } else {
                    "只检测到 ESP32 自带的 USB 调试口，它只能调试 ESP32 自己；请给这颗芯片接上 ST-Link、J-Link 或 CMSIS-DAP".to_owned()
                }
            });
    };
    if !esp_debug::needs_external_jtag(target) {
        match probes.iter().filter(|p| builtin(**p)).count() {
            0 => {}
            1 => return Ok(find(&builtin).unwrap_or(0)),
            n => return Err(format!("检测到 {n} 个乐鑫 USB 调试口，请在探针列表中选定要连接的那一个")),
        }
    }
    // ST-Link 不能调试其他厂商的 JTAG 芯片。
    find(&|p| !builtin(p) && p.0 != ST && p.0 != SEGGER)
        .or_else(|| find(&|p| p.0 == SEGGER))
        .ok_or_else(|| {
            if esp_debug::needs_external_jtag(target) {
                format!("{target} 没有自带的 USB 调试口，需要外接 JTAG 调试器（如 ESP-Prog）并接好 TCK/TMS/TDI/TDO 四根线；ST-Link 不能用")
            } else {
                format!("没有找到 {target} 的调试口。请把数据线接到芯片自带的 USB 口（S3 是接 GPIO19/20 的那个，不是经 CH340、CP2102 转接的串口）；\
                         若已接好，在 Windows 上需要安装驱动：运行 `idf-env.exe driver install --espressif`，或在 ESP-IDF 安装器里勾选 WinUSB support for JTAG")
            }
        })
}

#[cfg(not(feature = "probe-rs-backend"))]
pub fn has_builtin_target(_device: &str) -> Option<bool> {
    None
}

/// 已打开的探针是否就是这次请求指定的那一个。选择器可能是 `VID:PID:SN`、`VID:PID` 或单独的序列号。
pub fn probe_selector_matches(active: Option<&str>, wanted: Option<&str>) -> bool {
    let clean = |s: &str| {
        let s = s.trim();
        let s = s.strip_prefix("probe-rs:").or_else(|| s.strip_prefix("prs:")).unwrap_or(s);
        s.to_ascii_uppercase()
    };
    let Some(wanted) = wanted.map(clean).filter(|s| !s.is_empty()) else {
        return true;
    };
    let Some(active) = active.map(clean).filter(|s| !s.is_empty()) else {
        return false;
    };
    let serial = |s: &str| match s.splitn(3, ':').collect::<Vec<_>>()[..] {
        [_, _, sn] => Some(sn.to_owned()),
        [_, _] => None,
        _ => Some(s.to_owned()),
    };
    match (serial(&active), serial(&wanted)) {
        (Some(a), Some(w)) => a == w,
        (_, None) => active.starts_with(&wanted),
        (None, Some(_)) => false,
    }
}

pub fn merge_probe_lists(
    dll_probes: &[JLinkProbeInfo],
    prs_probes: &[ProbeListEntry],
    usb_diags: &[UsbProbeDiagnostic],
) -> Vec<ProbeListEntry> {
    let mut out = Vec::new();
    let mut seen_jlink_serials = Vec::new();

    for p in dll_probes {
        let sn = p.serial_number.to_string();
        seen_jlink_serials.push(sn.clone());
        let diag = usb_diags.iter().find(|d| d.kind == "jlink");
        out.push(ProbeListEntry {
            backend: "jlink_dll".to_owned(),
            id: format!("jlink:{sn}"),
            serial_number: Some(sn),
            vendor_id: Some("1366".to_owned()),
            product_id: diag.and_then(|d| d.pid.clone()),
            product: if p.product.is_empty() {
                "SEGGER J-Link".to_owned()
            } else {
                p.product.clone()
            },
            connection: p.connection.clone(),
            driver_hint: diag.map(|d| d.hint.clone()),
        });
    }

    for p in prs_probes {
        let is_dup_jlink = p.vendor_id.as_deref() == Some("1366")
            && p.serial_number
                .as_deref()
                .is_some_and(|sn| seen_jlink_serials.iter().any(|s| s == sn));
        if !is_dup_jlink {
            out.push(p.clone());
        }
    }
    out
}

fn is_esp_builtin(p: &ProbeListEntry) -> bool {
    let is = |v: &Option<String>, want: u16| v.as_deref().and_then(|s| u16::from_str_radix(s, 16).ok()) == Some(want);
    is(&p.vendor_id, esp_debug::BUILTIN_USB.0) && is(&p.product_id, esp_debug::BUILTIN_USB.1)
}

pub fn choose_probe_backend(
    configured_backend: &str,
    probe_selector: Option<&str>,
    dll_found: bool,
    dll_probes: &[JLinkProbeInfo],
    prs_probes: &[ProbeListEntry],
    esp: bool,
) -> &'static str {
    let norm = configured_backend.trim().to_ascii_lowercase();
    if matches!(norm.as_str(), "jlink" | "jlink_dll" | "dll") {
        return "jlink_dll";
    }
    if esp {
        return "probe_rs";
    }
    if matches!(norm.as_str(), "probe_rs" | "probe-rs" | "probers") {
        return "probe_rs";
    }

    if let Some(sel) = probe_selector.map(str::trim).filter(|s| !s.is_empty()) {
        let low = sel.to_ascii_lowercase();
        if low.starts_with("probe-rs:") || low.starts_with("prs:") {
            return "probe_rs";
        }
        if low.starts_with("jlink:") {
            return "jlink_dll";
        }
        if let Some(m) = prs_probes.iter().find(|p| {
            p.id.eq_ignore_ascii_case(sel)
                || p.serial_number
                    .as_deref()
                    .is_some_and(|sn| sn.eq_ignore_ascii_case(sel))
                || p.vendor_id.as_deref() == Some("0483") && low.contains("0483")
        }) {
            if m.vendor_id.as_deref() != Some("1366") {
                return "probe_rs";
            }
        }
        if low.contains(':') && !low.starts_with("1366:") {
            return "probe_rs";
        }
    }

    if dll_found && !dll_probes.is_empty() {
        return "jlink_dll";
    }
    // ESP32 自带的调试口不能用来调试别的芯片，不算数。
    if prs_probes.iter().any(|p| !is_esp_builtin(p)) {
        return "probe_rs";
    }
    if dll_found {
        "jlink_dll"
    } else {
        "probe_rs"
    }
}

#[cfg(feature = "probe-rs-backend")]
pub fn list_probe_rs_probes(usb_diags: &[UsbProbeDiagnostic]) -> Vec<ProbeListEntry> {
    use probe_rs::probe::list::Lister;
    load_plugins();
    let lister = Lister::new();
    lister
        .list_all()
        .into_iter()
        .map(|info| {
            let vid = format!("{:04X}", info.vendor_id);
            let pid = format!("{:04X}", info.product_id);
            let sn = info.serial_number.clone();
            let id = match sn.as_deref().filter(|s| !s.is_empty()) {
                Some(s) => format!("{vid}:{pid}:{s}"),
                None => format!("{vid}:{pid}"),
            };
            let diag = usb_diags.iter().find(|d| d.vid.eq_ignore_ascii_case(&vid));
            ProbeListEntry {
                backend: "probe_rs".to_owned(),
                id,
                serial_number: sn,
                vendor_id: Some(vid),
                product_id: Some(pid),
                product: info.identifier,
                connection: if info.is_hid_interface {
                    "USB-HID".to_owned()
                } else {
                    "USB".to_owned()
                },
                driver_hint: diag.map(|d| d.hint.clone()),
            }
        })
        .collect()
}

#[cfg(not(feature = "probe-rs-backend"))]
pub fn list_probe_rs_probes(_usb_diags: &[UsbProbeDiagnostic]) -> Vec<ProbeListEntry> {
    Vec::new()
}

#[cfg(feature = "probe-rs-backend")]
mod imp {
    use super::*;
    use crate::elf::{resolve_rtt_address, ElfSymbolizer};
    use crate::jlink::{
        StackFrameLocation, analyze_cortex_m, can_skip_flash, compute_file_sha256, connection_mismatch,
        decode_rtt_mode, dwt_clear_watchpoint, dwt_set_watchpoint,
        is_cortex_m_cpuid, normalize_reset_mode, CoreSample, FlashIdentity, RttChannelInfo, DHCSR,
        DHCSR_S_RESET_ST, HOST_RESET_GRACE,
    };
    use crate::{firmware, progress, protection};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use probe_rs::Architecture;
    use probe_rs::config::Registry;
    use probe_rs::flashing::{
        download_file_with_options, BinLoader, BinOptions, DownloadOptions, ElfLoader, ElfOptions,
        FlashProgress, HexLoader, ProgressEvent, ProgressOperation,
    };
    use probe_rs::probe::list::Lister;
    use probe_rs::probe::{DebugProbeSelector, WireProtocol};
    use probe_rs::rtt::{Rtt, ScanRegion};
    use probe_rs::semihosting::SemihostingCommand;
    use probe_rs::{
        BreakpointCause, Core, CoreStatus, HaltReason, MemoryInterface, Permissions, RegisterId, Session,
    };
    use std::sync::mpsc::{self, Receiver};
    use std::thread;
    use std::time::{Duration, Instant};

    enum Cmd {
        Connect {
            params: JLinkConnectParams,
            selector: Option<String>,
            reply: Sender<Result<(), String>>,
        },
        Disconnect {
            reply: Sender<Result<(), String>>,
        },
        Flash {
            params: FlashParams,
            selector: Option<String>,
            reply: Sender<Result<FlashResult, String>>,
        },
        Reset {
            halt: bool,
            reply: Sender<Result<(), String>>,
        },
        Halt {
            reply: Sender<Result<(), String>>,
        },
        Run {
            reply: Sender<Result<(), String>>,
        },
        Step {
            reply: Sender<Result<HaltWaitResult, String>>,
        },
        WaitForHalt {
            timeout_ms: u64,
            reply: Sender<Result<HaltWaitResult, String>>,
        },
        SetBreakpoint {
            addr: u32,
            reply: Sender<Result<BreakpointInfo, String>>,
        },
        ClearBreakpoint {
            handle: Option<i32>,
            reply: Sender<Result<usize, String>>,
        },
        ListBreakpoints {
            reply: Sender<Result<Vec<BreakpointInfo>, String>>,
        },
        SetWatchpoint {
            addr: u32,
            access: String,
            size_bytes: u32,
            reply: Sender<Result<WatchpointInfo, String>>,
        },
        ClearWatchpoint {
            slot: Option<u32>,
            reply: Sender<Result<usize, String>>,
        },
        ListWatchpoints {
            reply: Sender<Result<Vec<WatchpointInfo>, String>>,
        },
        ReadMem {
            addr: u32,
            len: usize,
            width: u32,
            reply: Sender<Result<Vec<u8>, String>>,
        },
        WriteMem {
            addr: u32,
            data: Vec<u8>,
            width: u32,
            reply: Sender<Result<usize, String>>,
        },
        SamplePc {
            reply: Sender<Result<Option<ResolvedLocation>, String>>,
        },
        Diagnose {
            reply: Sender<Result<TargetDiagnosis, String>>,
        },
        WriteRtt {
            channel: u32,
            data: Vec<u8>,
            reply: Sender<Result<usize, String>>,
        },
        Shutdown,
    }

    struct PendingHaltWait {
        deadline: Instant,
        reply: Sender<Result<HaltWaitResult, String>>,
    }

    struct ActiveSession {
        session: Session,
        device: String,
        interface: String,
        speed_khz: u32,
        serial_str: Option<String>,
        rtt_block_addr: Option<u32>,
        rtt: Option<Rtt>,
        rtt_scan_attempts: u32,
        last_rtt_attempt: Instant,
        breakpoints: Vec<BreakpointInfo>,
        watchpoints: Vec<WatchpointInfo>,
        last_flash: Option<FlashIdentity>,
        /// 连接请求原文：用于核对后续烧录是否仍指向同一块板子，以及掉线后重连。
        params: JLinkConnectParams,
        selector: Option<String>,
        cortex_m: bool,
        last_poll: Instant,
        poll_failures: u32,
        last_host_reset: Instant,
        /// 乐鑫芯片的 IDF 目标名。
        esp: Option<String>,
        /// 型号未收录，按通用 Cortex-M 连接：能调试，不能烧录。
        generic: bool,
        /// 一起暂停、运行和设断点的核心数。Cortex-M 只操作核心 0。
        cores: usize,
        /// 当前查看的核心：哪个核停在断点上就看哪个。
        focus: usize,
        /// 固件崩溃时通过调试口告知的原因。
        panic_reason: Option<String>,
        /// 已提示过的非断点停机位置，避免重复提示。
        reported_stop: Option<u32>,
        /// 本次停机期间用户清除的断点，避免把停在那里误认为崩溃。
        cleared: Vec<u32>,
        /// 最近一次同步时乐鑫芯片是否停着。
        stopped: bool,
    }

    /// 探针或目标掉线后保留连接参数，定期重连直到用户主动断开。
    struct LostSession {
        params: JLinkConnectParams,
        selector: Option<String>,
        next_try: Instant,
    }

    /// 轮询间隔 500 ms，连续失败这么多次才判定掉线，避免目标短暂休眠造成误报。
    const POLL_INTERVAL: Duration = Duration::from_millis(500);
    const POLL_FAILURE_LIMIT: u32 = 4;
    const RECONNECT_INTERVAL: Duration = Duration::from_secs(3);
    const RAM_SCAN_LIMIT: u32 = 5;
    /// 特殊寄存器 PS 的编号。
    const XTENSA_PS: u16 = 0x100 | 230;

    pub struct ProbeRsManager {
        tx: Sender<Cmd>,
        status: Arc<Mutex<JLinkStatus>>,
        sym: Arc<Mutex<Option<ElfSymbolizer>>>,
    }

    impl ProbeRsManager {
        pub fn spawn(events: Sender<JLinkEvent>) -> Self {
            let (tx, rx) = mpsc::channel();
            let status = Arc::new(Mutex::new(JLinkStatus {
                connected: false,
                rtt_active: false,
                swo_active: false,
                dll_path: Some("probe-rs (builtin)".to_owned()),
                serial_number: None,
                device: None,
                interface: "SWD".to_owned(),
                speed_khz: 4000,
                rtt_address: None,
                up_channels: Vec::new(),
                down_channels: Vec::new(),
                last_error: None,
            }));
            let sym = Arc::new(Mutex::new(None));
            let shared_status = status.clone();
            let shared_sym = sym.clone();
            thread::spawn(move || actor_loop(rx, events, shared_status, shared_sym));
            Self { tx, status, sym }
        }

        pub fn set_elf_symbolizer(&self, symbolizer: Option<ElfSymbolizer>) {
            *self.sym.lock().unwrap() = symbolizer;
        }

        pub fn status(&self) -> JLinkStatus {
            self.status.lock().unwrap().clone()
        }

        fn rpc<T>(&self, build_cmd: impl FnOnce(Sender<Result<T, String>>) -> Cmd) -> Result<T, String> {
            let (tx, rx) = mpsc::channel();
            self.tx
                .send(build_cmd(tx))
                .map_err(|_| "probe-rs 后台线程已退出".to_owned())?;
            rx.recv().map_err(|_| "probe-rs 后台线程未返回结果".to_owned())?
        }

        pub fn connect(
            &self,
            params: JLinkConnectParams,
            selector: Option<String>,
        ) -> Result<(), String> {
            self.rpc(|reply| Cmd::Connect {
                params,
                selector,
                reply,
            })
        }

        pub fn disconnect(&self) -> Result<(), String> {
            self.rpc(|reply| Cmd::Disconnect { reply })
        }

        pub fn flash(
            &self,
            params: FlashParams,
            selector: Option<String>,
        ) -> Result<FlashResult, String> {
            self.rpc(|reply| Cmd::Flash {
                params,
                selector,
                reply,
            })
        }

        pub fn reset(&self, halt: bool, mode: Option<&str>) -> Result<(), String> {
            let m = normalize_reset_mode(mode)?;
            if m != "normal" {
                return Err(format!(
                    "probe-rs 后端不支持 {m} 复位方式（仅 normal / halt）；如需复位引脚请使用 J-Link 或串口 RTS 复位"
                ));
            }
            self.rpc(|reply| Cmd::Reset { halt, reply })
        }

        pub fn halt(&self) -> Result<(), String> {
            self.rpc(|reply| Cmd::Halt { reply })
        }

        pub fn run(&self) -> Result<(), String> {
            self.rpc(|reply| Cmd::Run { reply })
        }

        pub fn step(&self) -> Result<HaltWaitResult, String> {
            self.rpc(|reply| Cmd::Step { reply })
        }

        pub fn wait_for_halt(&self, timeout_ms: u64) -> Result<HaltWaitResult, String> {
            self.rpc(|reply| Cmd::WaitForHalt { timeout_ms, reply })
        }

        pub fn set_breakpoint(&self, addr: u32) -> Result<BreakpointInfo, String> {
            self.rpc(|reply| Cmd::SetBreakpoint { addr, reply })
        }

        pub fn clear_breakpoint(&self, handle: Option<i32>) -> Result<usize, String> {
            self.rpc(|reply| Cmd::ClearBreakpoint { handle, reply })
        }

        pub fn list_breakpoints(&self) -> Result<Vec<BreakpointInfo>, String> {
            self.rpc(|reply| Cmd::ListBreakpoints { reply })
        }

        pub fn set_watchpoint(&self, addr: u32, access: &str, size_bytes: u32) -> Result<WatchpointInfo, String> {
            let access = access.to_owned();
            self.rpc(|reply| Cmd::SetWatchpoint {
                addr,
                access,
                size_bytes,
                reply,
            })
        }

        pub fn clear_watchpoint(&self, slot: Option<u32>) -> Result<usize, String> {
            self.rpc(|reply| Cmd::ClearWatchpoint { slot, reply })
        }

        pub fn list_watchpoints(&self) -> Result<Vec<WatchpointInfo>, String> {
            self.rpc(|reply| Cmd::ListWatchpoints { reply })
        }

        pub fn read_mem(&self, addr: u32, len: usize, width: u32) -> Result<Vec<u8>, String> {
            self.rpc(|reply| Cmd::ReadMem {
                addr,
                len,
                width,
                reply,
            })
        }

        pub fn write_mem(&self, addr: u32, data: &[u8], width: u32) -> Result<usize, String> {
            let owned = data.to_vec();
            self.rpc(|reply| Cmd::WriteMem {
                addr,
                data: owned,
                width,
                reply,
            })
        }

        pub fn sample_pc(&self) -> Result<Option<ResolvedLocation>, String> {
            self.rpc(|reply| Cmd::SamplePc { reply })
        }

        pub fn diagnose(&self) -> Result<TargetDiagnosis, String> {
            self.rpc(|reply| Cmd::Diagnose { reply })
        }

        pub fn write_rtt(&self, channel: u32, data: Vec<u8>) -> Result<usize, String> {
            self.rpc(|reply| Cmd::WriteRtt {
                channel,
                data,
                reply,
            })
        }
    }

    impl Drop for ProbeRsManager {
        fn drop(&mut self) {
            let _ = self.tx.send(Cmd::Shutdown);
        }
    }

    fn open_probe_rs_probe(
        selector_raw: Option<&str>,
        serial_num: Option<u32>,
        esp: Option<&str>,
    ) -> Result<(probe_rs::probe::Probe, Option<String>), String> {
        load_plugins();
        let lister = Lister::new();
        let all = lister.list_all();
        let ids: Vec<(u16, u16)> = all.iter().map(|p| (p.vendor_id, p.product_id)).collect();
        if all.is_empty() {
            return Err(pick_probe(&ids, esp).err().unwrap_or_default());
        }

        if let Some(sel) = selector_raw.map(str::trim).filter(|s| !s.is_empty()) {
            let cleaned = sel
                .strip_prefix("probe-rs:")
                .or_else(|| sel.strip_prefix("prs:"))
                .unwrap_or(sel);
            if let Ok(parsed) = cleaned.parse::<DebugProbeSelector>() {
                let probe = lister
                    .open(parsed)
                    .map_err(|e| format!("打开指定调试器失败 ({cleaned}): {e}"))?;
                return Ok((probe, Some(cleaned.to_owned())));
            }
            if let Some(found) = all.iter().find(|p| {
                p.serial_number
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(cleaned))
                    || p.identifier.to_ascii_lowercase().contains(&cleaned.to_ascii_lowercase())
            }) {
                let sn = found.serial_number.clone();
                let probe = found
                    .open()
                    .map_err(|e| format!("打开调试器 {} 失败: {e}", found.identifier))?;
                return Ok((probe, sn));
            }
            // 指定了探针却找不到时不能退回第一个，否则会操作到另一块板子。
            return Err(format!(
                "未找到指定的调试器 `{cleaned}`，当前可用：{}",
                all.iter()
                    .map(|p| format!(
                        "{} ({})",
                        p.identifier,
                        p.serial_number.as_deref().unwrap_or("无序列号")
                    ))
                    .collect::<Vec<_>>()
                    .join(" / ")
            ));
        }

        if let Some(sn) = serial_num {
            let sn_str = sn.to_string();
            if let Some(found) = all
                .iter()
                .find(|p| p.serial_number.as_deref() == Some(sn_str.as_str()))
            {
                let probe = found
                    .open()
                    .map_err(|e| format!("打开调试器 S/N {sn} 失败: {e}"))?;
                return Ok((probe, Some(sn_str)));
            }
        }

        let first = &all[pick_probe(&ids, esp)?];
        let sn = first.serial_number.clone();
        let probe = first
            .open()
            .map_err(|e| format!("打开调试器 {} 失败: {e}", first.identifier))?;
        Ok((probe, sn))
    }

    fn connect_session(
        params: &JLinkConnectParams,
        selector: Option<&str>,
    ) -> Result<ActiveSession, String> {
        let esp = crate::espidf::idf_target_name(&params.device);
        let (mut probe, serial_str) = open_probe_rs_probe(selector, params.serial_number, esp.as_deref())?;
        // 乐鑫芯片只有 JTAG，不必让用户去改接口设置。
        let proto = if esp.is_some() || params.interface.eq_ignore_ascii_case("JTAG") {
            WireProtocol::Jtag
        } else {
            WireProtocol::Swd
        };
        probe
            .select_protocol(proto)
            .map_err(|e| format!("设置协议 {proto} 失败: {e}"))?;
        let speed = probe
            .set_speed(params.speed_khz.clamp(50, 50_000))
            .unwrap_or(params.speed_khz);

        // 先在内置目标库里核对名称，避免型号写法不同时白白消耗已打开的 probe。
        let registry = Registry::from_builtin_families();
        let (target, generic) = resolve_target(&registry, &params.device, esp.as_deref());
        let mut session = probe.attach(target.as_str(), Permissions::default()).map_err(|e| {
            let hint = if esp.is_some() {
                "\n请确认型号与实际芯片一致、没有其他程序（如 OpenOCD）占用调试口；芯片处于深度睡眠，或固件把自带 USB 口的引脚改作他用时也会连不上，可按住 BOOT 再复位后重试"
            } else {
                ""
            };
            format!("probe-rs 连接芯片 `{target}` 失败: {e}{hint}")
        })?;
        let cores = if esp.is_some() { session.list_cores().len() } else { 1 };
        let cortex_m = session.core(0).is_ok_and(|mut c| {
            c.architecture() == Architecture::Arm
                && c.read_word_32(0xE000_ED00).is_ok_and(is_cortex_m_cpuid)
        });
        // 断点、单步和暂停都可能超过看门狗周期，连接时先冻结；该设置在系统复位后仍保留。
        if cortex_m {
            if let Ok(core) = session.core(0) {
                let cell = std::cell::RefCell::new(core);
                crate::chip::freeze_watchdogs(
                    Some(&params.device),
                    &mut |a| cell.borrow_mut().read_word_32(a as u64).map_err(|e| e.to_string()),
                    &mut |a, v| cell.borrow_mut().write_word_32(a as u64, v).map_err(|e| e.to_string()),
                );
            }
        }
        let now = Instant::now();
        Ok(ActiveSession {
            session,
            // 通用目标只有内核名，仍保留用户填的型号，后面要靠它查复位原因和看门狗寄存器。
            device: if generic { params.device.clone() } else { target },
            interface: proto.to_string(),
            speed_khz: speed,
            serial_str,
            rtt_block_addr: params.rtt_address,
            rtt: None,
            rtt_scan_attempts: 0,
            last_rtt_attempt: now,
            breakpoints: Vec::new(),
            watchpoints: Vec::new(),
            last_flash: None,
            params: params.clone(),
            selector: selector.map(str::to_owned),
            cortex_m,
            last_poll: now,
            poll_failures: 0,
            last_host_reset: now,
            esp,
            generic,
            cores,
            focus: 0,
            panic_reason: None,
            reported_stop: None,
            cleared: Vec::new(),
            stopped: false,
        })
    }

    /// 型号 → probe-rs 目标名。未收录但已知内核的型号退回通用目标，第二项为 true。
    pub(super) fn resolve_target(registry: &Registry, device: &str, esp: Option<&str>) -> (String, bool) {
        if let Some(t) = esp {
            return (t.to_owned(), false);
        }
        let known = |n: &str| registry.get_target_by_name(n).is_ok();
        if let Some(t) = probe_rs_device_candidates(device).into_iter().find(|c| known(c)) {
            return (t, false);
        }
        match crate::chip::lookup(Some(device)).arch {
            crate::chip::Arch::CortexM(core) if known(core) => (core.to_owned(), true),
            _ => (device.to_owned(), false),
        }
    }

    /// 乐鑫芯片：同步各核状态，返回是否有核停下。
    ///
    /// - 固件借助调试口发来的请求（semihosting）在这里处理并放行，否则固件会一直停着；
    /// - 芯片自行复位、或第二个核刚启动时断点会丢失，在这里补上；
    /// - 一个核停下时把其余核也停住，现场才一致。
    fn sync_esp(a: &mut ActiveSession, events: &Sender<JLinkEvent>) -> Result<bool, probe_rs::Error> {
        let mut halted = Vec::new();
        let mut running = Vec::new();
        for i in 0..a.cores {
            match sync_core(a, i) {
                Ok(Some(reason)) => halted.push((i, reason)),
                Ok(None) => running.push(i),
                Err(e) if i == 0 => return Err(e),
                // 第二个核还没启动，或正在随芯片复位。
                Err(_) => {}
            }
        }
        a.stopped = !halted.is_empty();
        let Some(&(first, _)) = halted.first() else {
            a.reported_stop = None;
            return Ok(false);
        };
        if !halted.iter().any(|(i, _)| *i == a.focus) {
            a.focus = first;
        }
        for i in running {
            if let Ok(mut core) = a.session.core(i) {
                let _ = core.halt(Duration::from_millis(200));
            }
        }
        if let Some((i, pc)) = halted.iter().find_map(|(i, r)| Some((*i, crash_stop(a, *i, *r)?))) {
            a.focus = i;
            if a.reported_stop.replace(pc) != Some(pc) {
                let why = a.panic_reason.as_deref().map(|r| format!("：{r}")).unwrap_or_default();
                let _ = events.send(JLinkEvent::Sys {
                    text: format!(
                        "⚠ 固件崩溃，CPU{i} 已停在出错位置 0x{pc:08X}{why}。连着调试器时不会打印 Backtrace，也不会自动重启；请用「诊断」查看原因和调用栈"
                    ),
                });
            }
        }
        Ok(true)
    }

    /// 处理一个核的停机请求并补上丢失的断点；返回它停下的原因，运行中为 None。
    fn sync_core(a: &mut ActiveSession, index: usize) -> Result<Option<HaltReason>, probe_rs::Error> {
        let mut core = a.session.core(index)?;
        let mut stopped = None;
        // 固件可能接连发来几个请求；处理不完的留给下一轮。
        for _ in 0..4 {
            let CoreStatus::Halted(reason) = core.status()? else { break };
            match reason {
                HaltReason::Breakpoint(BreakpointCause::Semihosting(cmd)) => {
                    if let SemihostingCommand::WriteConsole(req) = cmd {
                        a.panic_reason = req.read(&mut core).ok().map(|t| t.trim().to_owned());
                    }
                }
                // RISC-V 固件请求代设断点：驱动已经办妥，只差放行。
                HaltReason::Breakpoint(BreakpointCause::Software) if at_semihosting_trap(&mut core) => {}
                _ => {
                    stopped = Some(reason);
                    break;
                }
            }
            core.run()?;
        }
        if !a.breakpoints.is_empty() && !core.inner_mut().hw_breakpoints_enabled() {
            for b in &a.breakpoints {
                let _ = core.set_hw_breakpoint(b.addr_u32 as u64);
            }
        }
        Ok(stopped)
    }

    /// 停在不是用户设的断点上：ESP-IDF 崩溃时会在出错指令处自己设一个断点。返回停下的地址。
    fn crash_stop(a: &mut ActiveSession, core: usize, reason: HaltReason) -> Option<u32> {
        if !matches!(reason, HaltReason::Breakpoint(_)) {
            return None;
        }
        let pc = read_core_pc_u32(&mut a.session.core(core).ok()?).ok()?;
        let users = a.breakpoints.iter().map(|b| b.addr_u32).chain(a.cleared.iter().copied());
        (!{ users }.any(|addr| addr == pc)).then_some(pc)
    }

    fn at_semihosting_trap(core: &mut Core<'_>) -> bool {
        // slli x0,x0,0x1f / ebreak / srai x0,x0,7
        const TRAP: [u32; 3] = [0x01F0_1013, 0x0010_0073, 0x4070_5013];
        if core.architecture() != Architecture::Riscv {
            return false;
        }
        let Ok(pc) = read_core_pc_u32(core) else { return false };
        let mut words = [0u32; 3];
        pc >= 4 && core.read_32(pc as u64 - 4, &mut words).is_ok() && words == TRAP
    }

    fn halt_target(a: &mut ActiveSession) -> Result<(), String> {
        for i in 0..a.cores {
            let res = a.session.core(i).and_then(|mut c| c.halt(Duration::from_millis(500)).map(|_| ()));
            if i == 0 {
                res.map_err(|e| format!("probe-rs 暂停失败: {e}"))?;
            }
        }
        Ok(())
    }

    fn run_target(a: &mut ActiveSession) -> Result<(), String> {
        let esp = a.esp.is_some();
        a.panic_reason = None;
        a.reported_stop = None;
        a.cleared.clear();
        a.stopped = false;
        for i in 0..a.cores {
            let res = a.session.core(i).and_then(|mut c| {
                if esp && !c.core_halted()? {
                    return Ok(());
                }
                c.run()
            });
            if i == 0 {
                res.map_err(|e| format!("probe-rs 继续运行失败: {e}"))?;
            }
        }
        Ok(())
    }

    fn set_breakpoint(a: &mut ActiveSession, addr: u32) -> Result<BreakpointInfo, String> {
        // Thumb 地址最低位是指令集标志；乐鑫芯片的指令可以从奇数地址开始，不能抹掉。
        let clean = if a.esp.is_some() { addr } else { addr & !1 };
        for i in 0..a.cores {
            let res = a.session.core(i).and_then(|mut c| c.set_hw_breakpoint(clean as u64));
            if i == 0 {
                res.map_err(|e| {
                    let hint = if a.esp.is_some() { "。这类芯片通常只有 2 个硬件断点，请先清除不用的" } else { "" };
                    format!("设置断点失败: {e}{hint}")
                })?;
            }
        }
        let bp = BreakpointInfo { handle: clean as i32, address: format!("0x{clean:08X}"), addr_u32: clean };
        if !a.breakpoints.iter().any(|b| b.addr_u32 == clean) {
            a.breakpoints.push(bp.clone());
        }
        Ok(bp)
    }

    fn step_target(a: &mut ActiveSession, sym: &Arc<Mutex<Option<ElfSymbolizer>>>) -> Result<HaltWaitResult, String> {
        let mut core = a.session.core(a.focus).map_err(|e| format!("获取核心句柄失败: {e}"))?;
        if a.esp.is_some() && !core.core_halted().unwrap_or(false) {
            return Err("芯片正在运行，请先暂停或等它停在断点上再单步".into());
        }
        let info = core.step().map_err(|e| format!("probe-rs 单步执行失败: {e}"))?;
        let pc = info.pc as u32;
        Ok(HaltWaitResult {
            halted: true,
            timed_out: false,
            pc: Some(format!("0x{pc:08X}")),
            pc_location: resolve_loc(sym, pc),
        })
    }

    fn diagnose_esp(
        a: &mut ActiveSession,
        sym: &Arc<Mutex<Option<ElfSymbolizer>>>,
        events: &Sender<JLinkEvent>,
    ) -> Result<TargetDiagnosis, String> {
        let was_halted = sync_esp(a, events).map_err(|e| format!("查询目标运行状态失败: {e}"))?;
        let target = a.esp.clone().unwrap_or_default();
        let xtensa = esp_debug::is_xtensa(&target);
        let focus = a.focus;
        if !was_halted {
            halt_target(a)?;
        }
        let diag = (|| {
            let status = a.session.core(focus).and_then(|mut c| c.status());
            let crashed = match status {
                Ok(CoreStatus::Halted(r)) if was_halted => crash_stop(a, focus, r).is_some(),
                _ => false,
            };
            let mut core = a.session.core(focus).map_err(|e| format!("获取核心失败: {e}"))?;
            let pc = read_core_pc_u32(&mut core)?;
            let mut registers = BTreeMap::new();
            for r in core.registers().core_registers() {
                if let Ok(v) = core.read_core_reg::<u64>(r.id()) {
                    registers.insert(r.name().to_owned(), format!("0x{:08X}", v as u32));
                }
            }
            let mut special = |id: u16| core.read_core_reg::<u64>(RegisterId(id)).ok().map(|v| v as u32);
            let (names, cause, value) = if xtensa {
                // 特殊寄存器编号：EXCCAUSE 232、EXCVADDR 238。
                (["EXCCAUSE", "EXCVADDR"], special(0x100 | 232), special(0x100 | 238))
            } else {
                (["MCAUSE", "MTVAL"], special(0x342), special(0x343))
            };
            let mut fault_registers = BTreeMap::new();
            for (n, v) in names.into_iter().zip([cause, value]) {
                if let Some(v) = v {
                    fault_registers.insert(n.to_owned(), format!("0x{v:08X}"));
                }
            }
            let sites = if xtensa {
                let _ = core.spill_registers();
                let mut reg = |id: u16| core.read_core_reg::<u64>(RegisterId(id)).map_or(0, |v| v as u32);
                let frame = esp_debug::XtensaFrame { pc, a: std::array::from_fn(|i| reg(i as u16)), ps: reg(XTENSA_PS) };
                esp_debug::xtensa_backtrace(&frame, &mut |addr| {
                    core.read_word_32(addr as u64).map_err(|e| e.to_string())
                })
            } else {
                let ra = core.read_core_reg::<u64>(core.return_address().id()).map_or(0, |v| v as u32);
                if ra == 0 { vec![pc] } else { vec![pc, ra.wrapping_sub(2)] }
            };
            drop(core);

            // 寄存器里会留着上一次异常的原因，只有确实停在崩溃处才采信。
            let fault = cause.filter(|_| crashed).and_then(|c| {
                if xtensa { esp_debug::xtensa_fault(c) } else { esp_debug::riscv_fault(c) }
            });
            let mut hints = Vec::new();
            if let Some(r) = a.panic_reason.as_ref().filter(|_| crashed) {
                hints.push(format!("固件报告的崩溃原因：{r}"));
            }
            if fault.is_some() && cause.is_some_and(|c| esp_debug::has_fault_address(xtensa, c)) {
                if let Some(v) = value {
                    hints.push(format!(
                        "出错时访问的地址：0x{v:08X}{}",
                        if v < 0x1000 { "（接近 0，多为空指针或空结构体指针的成员）" } else { "" }
                    ));
                }
            }
            hints.push(
                if crashed {
                    "芯片停在出错位置，可继续读变量和内存；排查完请复位重新运行"
                } else if was_halted {
                    "芯片处于暂停状态，没有发现崩溃"
                } else {
                    "芯片在正常运行，这是一次瞬时取样；停在 esp_cpu_wait_for_intr 或 prvIdleTask 表示当时空闲"
                }
                .into(),
            );
            if !xtensa {
                hints.push("RISC-V 型号只给出当前位置和上一级调用者，完整调用链请看断开调试器后串口打印的内容".into());
            }
            let mut backtrace: Vec<StackFrameLocation> = sites
                .iter()
                .enumerate()
                .filter_map(|(i, pc)| Some(StackFrameLocation { slot: format!("#{i}"), location: resolve_loc(sym, *pc)? }))
                .collect();
            let lr_location = backtrace.get(1).map(|f| f.location.clone());
            let pc_location = (!backtrace.is_empty()).then(|| backtrace.remove(0).location);
            let active_exception = match (fault, &a.panic_reason) {
                (Some(f), _) => Some(f.to_owned()),
                (None, Some(r)) if crashed => Some(r.clone()),
                (None, _) => crashed.then(|| "固件崩溃".to_owned()),
            };
            Ok(TargetDiagnosis {
                halted: was_halted,
                auto_halted_for_sample: !was_halted,
                kept_halted_on_fault: false,
                arch_family: format!(
                    "{target} {}{}",
                    if xtensa { "Xtensa" } else { "RISC-V" },
                    if a.cores > 1 { format!(" CPU{focus}") } else { String::new() }
                ),
                active_exception,
                reset_reason: None,
                registers,
                fault_registers,
                fault_hints: hints,
                pc_location,
                lr_location,
                exception_frame: None,
                exception_pc_location: None,
                exception_lr_location: None,
                stack_backtrace: backtrace,
            })
        })();
        if !was_halted {
            let _ = run_target(a);
        }
        diag
    }

    fn session_mismatch(
        a: &ActiveSession,
        want: &JLinkConnectParams,
        selector: Option<&str>,
    ) -> Option<String> {
        let active_id = a.serial_str.as_deref().or(a.selector.as_deref());
        if !probe_selector_matches(active_id, selector) {
            return Some(format!(
                "探针 {} → {}",
                active_id.unwrap_or("未知"),
                selector.unwrap_or_default()
            ));
        }
        // 探针身份已由选择器核对，这里只比较芯片、接口和速度。
        connection_mismatch(
            &a.params,
            &JLinkConnectParams {
                serial_number: None,
                ..want.clone()
            },
        )
    }

    /// 复位并停在复位向量，清掉上一轮残留的 RTT 控制块，切分 Epoch 后再放行，
    /// 这样启动日志不会混入上一轮，也不会附着到过期的缓冲区。
    fn reset_target(
        a: &mut ActiveSession,
        events: &Sender<JLinkEvent>,
        text: String,
        halt: bool,
    ) -> Result<(), String> {
        a.rtt = None;
        a.rtt_scan_attempts = 0;
        a.last_host_reset = Instant::now();
        (a.focus, a.panic_reason, a.reported_stop, a.stopped) = (0, None, None, false);
        a.cleared.clear();
        let block = a.rtt_block_addr;
        let rearm: Vec<u32> =
            if a.esp.is_some() { a.breakpoints.iter().map(|b| b.addr_u32).collect() } else { Vec::new() };
        let mut core = a.session.core(0).map_err(|e| format!("获取核心失败: {e}"))?;
        let res = match core.reset_and_halt(Duration::from_millis(1000)) {
            Ok(_) => {
                if let Some(addr) = block {
                    let mut magic = [0u8; 10];
                    if core.read_8(addr as u64, &mut magic).is_ok() && &magic == b"SEGGER RTT" {
                        let _ = core.write_8(addr as u64, &[0u8; 16]);
                    }
                }
                // 乐鑫芯片复位会清掉断点，趁还没运行先补上；另一个核启动后由 sync_esp 补。
                for addr in rearm {
                    let _ = core.set_hw_breakpoint(addr as u64);
                }
                let _ = events.send(JLinkEvent::Epoch { text });
                if halt {
                    Ok(())
                } else {
                    core.run().map_err(|e| format!("复位后运行失败: {e}"))
                }
            }
            Err(e) if halt => Err(format!("probe-rs 复位并暂停失败: {e}")),
            Err(_) => {
                // 部分芯片不支持复位后立即暂停，退回普通复位。
                let _ = events.send(JLinkEvent::Epoch { text });
                core.reset().map_err(|e| format!("probe-rs 复位失败: {e}"))
            }
        };
        drop(core);
        a.last_host_reset = Instant::now();
        a.last_rtt_attempt = Instant::now();
        res
    }

    fn report_flash_progress(ev: ProgressEvent, totals: &mut [u64; 4], done: &mut [u64; 4]) {
        let describe = |op: ProgressOperation| match op {
            ProgressOperation::Fill => (0, "读取保留区"),
            ProgressOperation::Erase => (1, "擦除"),
            ProgressOperation::Program => (2, "写入"),
            ProgressOperation::Verify => (3, "校验"),
        };
        match ev {
            ProgressEvent::AddProgressBar { operation, total } => {
                totals[describe(operation).0] += total.unwrap_or(0);
            }
            ProgressEvent::Started(op) => progress::update(describe(op).1, Some(0)),
            ProgressEvent::Progress { operation, size, .. } => {
                let (i, stage) = describe(operation);
                done[i] += size;
                let pct = (totals[i] > 0).then(|| (done[i] * 100 / totals[i]).min(100) as u8);
                progress::update(stage, pct);
            }
            _ => {}
        }
    }

    fn flash_target(
        a: &mut ActiveSession,
        params: &FlashParams,
        segments: &[firmware::Segment],
        started: Instant,
        events: &Sender<JLinkEvent>,
    ) -> Result<FlashResult, String> {
        if a.esp.is_some() {
            return Err("ESP32 请打开 ESP-IDF 工程后烧录（经串口写入引导程序、分区表和程序），不支持用调试器写单个固件".into());
        }
        let sha = compute_file_sha256(&params.firmware_path).ok();
        let identity = FlashIdentity::new(params, sha.as_ref());
        a.rtt = None;

        progress::update("校验芯片内容", None);
        let last = a.last_flash.clone();
        let skipped = {
            let mut core = a.session.core(0).map_err(|e| format!("获取核心失败: {e}"))?;
            can_skip_flash(
                params.force,
                last.as_ref(),
                identity.as_ref(),
                segments,
                |addr, len| read_mem_inner(&mut core, addr, len, 0),
            )
        };
        if !skipped {
            // 先作废记录：擦写中途失败时，芯片内容已不是上次那份固件。
            a.last_flash = None;
            progress::update("擦写 Flash", None);
            let ext = params
                .firmware_path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let (mut totals, mut done) = ([0u64; 4], [0u64; 4]);
            let mut opts = DownloadOptions::default();
            opts.verify = true;
            opts.progress =
                FlashProgress::new(move |ev| report_flash_progress(ev, &mut totals, &mut done));
            let path = &params.firmware_path;
            let res = match ext.as_str() {
                "hex" | "ihex" => download_file_with_options(&mut a.session, path, HexLoader, opts),
                "bin" => download_file_with_options(
                    &mut a.session,
                    path,
                    BinLoader(BinOptions {
                        base_address: Some(params.base_addr as u64),
                        skip: 0,
                    }),
                    opts,
                ),
                _ => download_file_with_options(
                    &mut a.session,
                    path,
                    ElfLoader(ElfOptions::default()),
                    opts,
                ),
            };
            res.map_err(|e| format!("probe-rs 烧录失败: {e}"))?;
            a.last_flash = identity;
        }

        let target_rtt = params.explicit_rtt_addr.or_else(|| {
            resolve_rtt_address(params.elf_path.as_deref(), params.map_path.as_deref())
        });
        a.rtt_block_addr = target_rtt;
        let mut result = FlashResult {
            firmware_path: params.firmware_path.display().to_string(),
            elf_path: params.elf_path.as_ref().map(|p| p.display().to_string()),
            rtt_address: target_rtt.map(|v| format!("0x{v:08X}")),
            bytes_written: if skipped {
                0
            } else {
                firmware::total_bytes(segments) as i32
            },
            skipped_identical: skipped,
            sha256: sha,
            rtt_attached: false,
            up_channels: Vec::new(),
            down_channels: Vec::new(),
            duration_ms: started.elapsed().as_millis() as u64,
            protection: None,
        };
        if params.lock_after {
            // 随后由调用方校验并加锁，此时不能让固件先跑起来。
            return Ok(result);
        }
        progress::update("复位运行", None);
        let name = params
            .firmware_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("firmware");
        let text = if skipped {
            format!("=== FLASH SKIPPED (IDENTICAL, VERIFIED BY READBACK) · RESET {} ===", a.device)
        } else {
            format!("=== FLASHED {name} ({}) ===", a.device)
        };
        reset_target(a, events, text, false)?;
        (result.up_channels, result.down_channels) = wait_rtt_ready(a, events);
        result.rtt_attached = a.rtt.is_some();
        result.duration_ms = started.elapsed().as_millis() as u64;
        Ok(result)
    }

    /// 读保护操作期间需要重建会话，因此持有会话槽而不是会话引用。
    struct ProtectionTarget<'a> {
        slot: &'a mut Option<ActiveSession>,
        params: JLinkConnectParams,
        selector: Option<String>,
    }

    impl ProtectionTarget<'_> {
        fn with_core<T>(
            &mut self,
            f: impl FnOnce(&mut Core<'_>) -> Result<T, String>,
        ) -> Result<T, String> {
            let a = self.slot.as_mut().ok_or("probe-rs 未连接")?;
            let mut core = a.session.core(0).map_err(|e| format!("获取核心失败: {e}"))?;
            f(&mut core)
        }
    }

    impl protection::Target for ProtectionTarget<'_> {
        fn read32(&mut self, addr: u32) -> Result<u32, String> {
            self.with_core(|c| {
                c.read_word_32(addr as u64)
                    .map_err(|e| format!("读取 0x{addr:08X} 失败: {e}"))
            })
        }
        fn write32(&mut self, addr: u32, value: u32) -> Result<(), String> {
            self.with_core(|c| {
                c.write_word_32(addr as u64, value)
                    .map_err(|e| format!("写入 0x{addr:08X} 失败: {e}"))
            })
        }
        fn write16(&mut self, addr: u32, value: u16) -> Result<(), String> {
            self.with_core(|c| write_mem_inner(c, addr, &value.to_le_bytes(), 2).map(|_| ()))
        }
        fn read_flash(&mut self, addr: u32, len: usize) -> Result<Vec<u8>, String> {
            self.with_core(|c| read_mem_inner(c, addr, len, 0))
        }
        fn reset_halt(&mut self) -> Result<(), String> {
            self.with_core(|c| {
                if c.reset_and_halt(Duration::from_millis(1000)).is_ok() {
                    return Ok(());
                }
                c.halt(Duration::from_millis(500))
                    .map(|_| ())
                    .map_err(|e| format!("复位并暂停芯片失败: {e}"))
            })
        }
        fn reopen(&mut self) -> Result<(), String> {
            // 探针是独占的，必须先释放旧会话。
            *self.slot = None;
            *self.slot = Some(connect_session(&self.params, self.selector.as_deref())?);
            Ok(())
        }
    }

    fn flash_with_protection(
        slot: &mut Option<ActiveSession>,
        params: &FlashParams,
        selector: Option<String>,
        events: &Sender<JLinkEvent>,
    ) -> Result<FlashResult, String> {
        let started = Instant::now();
        let segments = firmware::load_segments(&params.firmware_path, params.base_addr)?;
        if let Some(a) = slot.as_mut() {
            a.rtt = None;
        }
        // 重连时锁定同一只探针，避免插着多只时连到别的板子。
        let selector = slot.as_ref().and_then(|a| a.serial_str.clone()).or(selector);
        let mut target = ProtectionTarget {
            slot,
            params: params.connect.clone(),
            selector,
        };
        let prepared = protection::prepare(
            &params.connect.device,
            params.unlock_protection,
            params.lock_after,
            &mut target,
            &mut |text| {
                let _ = events.send(JLinkEvent::Sys { text });
            },
        )?;
        let a = target.slot.as_mut().ok_or("probe-rs 未连接")?;
        if prepared.unlocked {
            a.last_flash = None;
            a.last_host_reset = Instant::now();
        }
        let mut result = flash_target(a, params, &segments, started, events)?;
        result.protection = protection::unlocked_report(&prepared);
        if params.lock_after {
            result.protection =
                Some(protection::lock_after_flash(&prepared, &segments, &mut target)?);
            // 调试器保持连接时受保护的芯片无法运行，必须释放。
            *target.slot = None;
            result.duration_ms = started.elapsed().as_millis() as u64;
            let _ = events.send(JLinkEvent::Epoch {
                text: format!("=== FLASHED & READ-PROTECTED ({}) ===", params.connect.device),
            });
        }
        Ok(result)
    }

    /// 固件初始化 RTT 需要时间；地址已知时短暂等待，其余交给主循环继续重试。
    fn wait_rtt_ready(
        a: &mut ActiveSession,
        events: &Sender<JLinkEvent>,
    ) -> (Vec<RttChannelInfo>, Vec<RttChannelInfo>) {
        if a.rtt_block_addr.is_none() {
            return (Vec::new(), Vec::new());
        }
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            let channels = try_attach_rtt(a, events);
            if a.rtt.is_some() {
                return channels;
            }
            thread::sleep(Duration::from_millis(40));
        }
        (Vec::new(), Vec::new())
    }

    fn diagnose_target(
        a: &mut ActiveSession,
        sym: &Arc<Mutex<Option<ElfSymbolizer>>>,
        events: &Sender<JLinkEvent>,
    ) -> Result<TargetDiagnosis, String> {
        if a.esp.is_some() {
            return diagnose_esp(a, sym, events);
        }
        let device = a.device.clone();
        let cortex_m = a.cortex_m;
        let mut core = a.session.core(0).map_err(|e| format!("获取核心失败: {e}"))?;
        let was_halted = core
            .core_halted()
            .map_err(|e| format!("查询目标运行状态失败: {e}"))?;
        if !was_halted {
            core.halt(Duration::from_millis(200))
                .map_err(|e| format!("暂停目标失败: {e}"))?;
        }
        let mut registers = BTreeMap::new();
        let mut by_upper = BTreeMap::new();
        let defs = core.registers();
        for r in defs.core_registers() {
            if let Ok(v) = core.read_core_reg::<u64>(r.id()) {
                registers.insert(r.name().to_owned(), format!("0x{:08X}", v as u32));
                by_upper.insert(r.name().to_ascii_uppercase(), v as u32);
            }
        }
        let special = [
            ("PC", Some(core.program_counter())),
            ("LR", Some(core.return_address())),
            ("SP", Some(core.stack_pointer())),
            ("MSP", defs.msp()),
            ("PSP", defs.psp()),
            ("XPSR", defs.psr()),
        ];
        for (name, reg) in special {
            if let Some(v) = reg.and_then(|r| core.read_core_reg::<u64>(r.id()).ok()) {
                registers.insert(name.to_owned(), format!("0x{:08X}", v as u32));
                by_upper.insert(name.to_owned(), v as u32);
            }
        }
        let auto_halted = !was_halted;
        let diag = if by_upper.is_empty() {
            Err("读取核心寄存器失败".to_owned())
        } else if cortex_m {
            {
                let cell = std::cell::RefCell::new(&mut core);
                crate::chip::freeze_watchdogs(
                    Some(&device),
                    &mut |addr| {
                        cell.borrow_mut().read_word_32(addr as u64).map_err(|e| e.to_string())
                    },
                    &mut |addr, v| {
                        cell.borrow_mut().write_word_32(addr as u64, v).map_err(|e| e.to_string())
                    },
                );
            }
            let guard = sym.lock().unwrap();
            Ok(analyze_cortex_m(
                CoreSample {
                    registers,
                    by_upper,
                    symbolizer: guard.as_ref(),
                    device_hint: Some(&device),
                    was_halted,
                    auto_halted,
                },
                &mut |addr, len, width| read_mem_inner(&mut core, addr, len, width),
            ))
        } else {
            // RISC-V 等内核没有 Cortex-M 的故障寄存器，只给出现场位置。
            let loc = |name: &str| by_upper.get(name).and_then(|v| resolve_loc(sym, *v));
            Ok(TargetDiagnosis {
                halted: was_halted,
                auto_halted_for_sample: auto_halted,
                kept_halted_on_fault: false,
                arch_family: format!("{:?}", core.architecture()),
                active_exception: None,
                reset_reason: None,
                pc_location: loc("PC"),
                lr_location: loc("LR"),
                registers,
                fault_registers: BTreeMap::new(),
                fault_hints: vec!["该内核暂不支持 Fault 寄存器解码，仅提供寄存器与当前位置".into()],
                exception_frame: None,
                exception_pc_location: None,
                exception_lr_location: None,
                stack_backtrace: Vec::new(),
            })
        };
        // 只有确实停在异常里才保持暂停；出错时也必须恢复运行。
        if auto_halted && !diag.as_ref().is_ok_and(|d| d.kept_halted_on_fault) {
            let _ = core.run();
        }
        diag
    }

    fn set_watchpoint(
        a: &mut ActiveSession,
        addr: u32,
        access: &str,
        size_bytes: u32,
    ) -> Result<WatchpointInfo, String> {
        if !a.cortex_m {
            return Err("数据观察点只支持 Cortex-M 内核".into());
        }
        let used: Vec<u32> = a.watchpoints.iter().map(|w| w.slot).collect();
        let mut core = a.session.core(0).map_err(|e| format!("获取核心失败: {e}"))?;
        let cell = std::cell::RefCell::new(&mut core);
        let wp = dwt_set_watchpoint(
            &mut |r| cell.borrow_mut().read_word_32(r as u64).map_err(|e| e.to_string()),
            &mut |r, v| cell.borrow_mut().write_word_32(r as u64, v).map_err(|e| e.to_string()),
            &used,
            addr,
            access,
            size_bytes,
        )?;
        a.watchpoints.push(wp.clone());
        Ok(wp)
    }

    fn clear_watchpoint(a: &mut ActiveSession, slot: Option<u32>) -> Result<usize, String> {
        let slots: Vec<u32> = match slot {
            Some(s) => vec![s],
            None => a.watchpoints.iter().map(|w| w.slot).collect(),
        };
        let mut core = a.session.core(0).map_err(|e| format!("获取核心失败: {e}"))?;
        for s in &slots {
            dwt_clear_watchpoint(
                &mut |r, v| core.write_word_32(r as u64, v).map_err(|e| e.to_string()),
                *s,
            )?;
            a.watchpoints.retain(|w| w.slot != *s);
        }
        Ok(slots.len())
    }

    fn clear_breakpoint(a: &mut ActiveSession, handle: Option<i32>) -> Result<usize, String> {
        let addrs: Vec<u32> = match handle {
            Some(h) => {
                let bp = a.breakpoints.iter().find(|b| b.handle == h);
                vec![bp.ok_or_else(|| format!("没有句柄为 {h} 的断点"))?.addr_u32]
            }
            None => a.breakpoints.iter().map(|b| b.addr_u32).collect(),
        };
        for addr in &addrs {
            for i in 0..a.cores {
                let res = a.session.core(i).and_then(|mut c| c.clear_hw_breakpoint(*addr as u64));
                match res {
                    // 芯片复位后断点已不在硬件里，同样算清除成功。
                    Err(probe_rs::Error::BreakpointOperation(probe_rs::BreakpointError::NotFound(_)))
                        if a.esp.is_some() => {}
                    res if i == 0 => res.map_err(|e| format!("清除断点失败: {e}"))?,
                    _ => {}
                }
            }
            a.breakpoints.retain(|b| b.addr_u32 != *addr);
            a.cleared.push(*addr);
        }
        Ok(addrs.len())
    }

    /// 定期确认目标仍可访问，并识别芯片自行复位。返回 false 表示已判定掉线。
    fn poll_target(a: &mut ActiveSession, events: &Sender<JLinkEvent>) -> bool {
        a.last_poll = Instant::now();
        let cortex_m = a.cortex_m;
        let polled = if a.esp.is_some() { sync_esp(a, events).map(|_| false) } else { a.session.core(0).and_then(|mut c| {
            if cortex_m {
                // 必须先于 core.status() 读取：该标志读后即清。
                c.read_word_32(DHCSR as u64).map(|v| v & DHCSR_S_RESET_ST != 0)
            } else {
                c.status().map(|_| false)
            }
        }) };
        match polled {
            Ok(reset) => {
                a.poll_failures = 0;
                if reset && a.last_host_reset.elapsed() > HOST_RESET_GRACE {
                    let _ = events.send(JLinkEvent::CoreReset);
                }
                true
            }
            Err(_) => {
                a.poll_failures += 1;
                a.poll_failures < POLL_FAILURE_LIMIT
            }
        }
    }

    fn describe_rtt(rtt: &Rtt, core: &mut Core<'_>) -> (Vec<RttChannelInfo>, Vec<RttChannelInfo>) {
        let up = rtt
            .up_channels
            .iter()
            .map(|c| {
                let mode_val = c
                    .mode(core)
                    .map(|m| m as u32)
                    .unwrap_or(0);
                RttChannelInfo {
                    index: c.number() as u32,
                    direction: "up".to_owned(),
                    name: c
                        .name()
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| format!("ch{}", c.number())),
                    buffer_size: c.buffer_size() as u32,
                    flags: mode_val,
                    mode: decode_rtt_mode(mode_val).to_owned(),
                }
            })
            .collect();
        let down = rtt
            .down_channels
            .iter()
            .map(|c| RttChannelInfo {
                index: c.number() as u32,
                direction: "down".to_owned(),
                name: c
                    .name()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("ch{}", c.number())),
                buffer_size: c.buffer_size() as u32,
                flags: 0,
                mode: "UNKNOWN".to_owned(),
            })
            .collect();
        (up, down)
    }

    fn try_attach_rtt(active: &mut ActiveSession, events: &Sender<JLinkEvent>) -> (Vec<RttChannelInfo>, Vec<RttChannelInfo>) {
        let region = match active.rtt_block_addr {
            Some(addr) => ScanRegion::Exact(addr as u64),
            // 乐鑫芯片读内存要短暂停住 CPU，而且固件一般不带 RTT，不去全盘扫描。
            None if active.esp.is_some() => return (Vec::new(), Vec::new()),
            None => ScanRegion::Ram,
        };
        let attached = {
            let Ok(mut core) = active.session.core(0) else {
                return (Vec::new(), Vec::new());
            };
            let res = Rtt::attach_region(&mut core, &region);
            match res {
                Ok(rtt) => {
                    let channels = describe_rtt(&rtt, &mut core);
                    Some((rtt, channels))
                }
                Err(_) => None,
            }
        };
        if let Some((rtt, (up, down))) = attached {
            active.rtt = Some(rtt);
            let _ = events.send(JLinkEvent::ChannelsChanged {
                up: up.clone(),
                down: down.clone(),
            });
            let _ = events.send(JLinkEvent::Sys {
                text: format!(
                    "probe-rs RTT 已就绪 · 上行 {} / 下行 {}",
                    up.len(),
                    down.len()
                ),
            });
            (up, down)
        } else {
            (Vec::new(), Vec::new())
        }
    }

    fn sync_status(
        status: &Arc<Mutex<JLinkStatus>>,
        active: Option<&ActiveSession>,
        up: &[RttChannelInfo],
        down: &[RttChannelInfo],
        err: Option<&str>,
    ) {
        let mut s = status.lock().unwrap();
        if let Some(a) = active {
            s.connected = true;
            s.rtt_active = a.rtt.is_some();
            s.swo_active = false;
            s.dll_path = Some("probe-rs (builtin)".to_owned());
            s.serial_number = a.serial_str.as_deref().and_then(|x| x.parse::<u32>().ok());
            s.device = Some(a.device.clone());
            s.interface = a.interface.clone();
            s.speed_khz = a.speed_khz;
            s.rtt_address = a.rtt_block_addr.map(|v| format!("0x{v:08X}"));
            s.up_channels = up.to_vec();
            s.down_channels = down.to_vec();
            s.last_error = err.map(ToOwned::to_owned);
        } else {
            s.connected = false;
            s.rtt_active = false;
            s.swo_active = false;
            s.up_channels.clear();
            s.down_channels.clear();
            s.last_error = err.map(ToOwned::to_owned);
        }
    }

    fn resolve_loc(sym: &Arc<Mutex<Option<ElfSymbolizer>>>, addr: u32) -> Option<ResolvedLocation> {
        let guard = sym.lock().unwrap();
        Some(match guard.as_ref() {
            Some(s) => s.resolve(addr, false),
            None => ResolvedLocation {
                address: format!("0x{addr:08X}"),
                function: None,
                file: None,
                line: None,
                column: None,
            },
        })
    }

    fn read_core_pc_u32(core: &mut Core<'_>) -> Result<u32, String> {
        let pc_reg = core.program_counter();
        let val: u64 = core
            .read_core_reg(pc_reg.id())
            .map_err(|e| format!("读取 PC 失败: {e}"))?;
        Ok(val as u32)
    }

    fn read_mem_inner(
        core: &mut Core<'_>,
        addr: u32,
        len: usize,
        width: u32,
    ) -> Result<Vec<u8>, String> {
        let clamped = len.clamp(1, 64 * 1024);
        match width {
            4 if clamped % 4 == 0 => {
                let mut words = vec![0u32; clamped / 4];
                core.read_32(addr as u64, &mut words)
                    .map_err(|e| format!("读取内存 0x{addr:08X} 失败: {e}"))?;
                Ok(words.into_iter().flat_map(|w| w.to_le_bytes()).collect())
            }
            2 if clamped % 2 == 0 => {
                let mut half = vec![0u16; clamped / 2];
                core.read_16(addr as u64, &mut half)
                    .map_err(|e| format!("读取内存 0x{addr:08X} 失败: {e}"))?;
                Ok(half.into_iter().flat_map(|w| w.to_le_bytes()).collect())
            }
            1 => {
                let mut buf = vec![0u8; clamped];
                core.read_8(addr as u64, &mut buf)
                    .map_err(|e| format!("读取内存 0x{addr:08X} 失败: {e}"))?;
                Ok(buf)
            }
            _ => {
                let mut buf = vec![0u8; clamped];
                // 未指定宽度：由库选择最快的访问方式。
                core.read(addr as u64, &mut buf)
                    .map_err(|e| format!("读取内存 0x{addr:08X} 失败: {e}"))?;
                Ok(buf)
            }
        }
    }

    fn write_mem_inner(
        core: &mut Core<'_>,
        addr: u32,
        data: &[u8],
        width: u32,
    ) -> Result<usize, String> {
        if data.is_empty() {
            return Ok(0);
        }
        match width {
            4 if data.len() % 4 == 0 => {
                let words: Vec<u32> = data
                    .chunks_exact(4)
                    .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .collect();
                core.write_32(addr as u64, &words)
                    .map_err(|e| format!("写入内存 0x{addr:08X} 失败: {e}"))?;
                Ok(data.len())
            }
            2 if data.len() % 2 == 0 => {
                let half: Vec<u16> = data
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                core.write_16(addr as u64, &half)
                    .map_err(|e| format!("写入内存 0x{addr:08X} 失败: {e}"))?;
                Ok(data.len())
            }
            _ => {
                core.write_8(addr as u64, data)
                    .map_err(|e| format!("写入内存 0x{addr:08X} 失败: {e}"))?;
                Ok(data.len())
            }
        }
    }

    fn with_active<T>(
        active: &mut Option<ActiveSession>,
        f: impl FnOnce(&mut ActiveSession) -> Result<T, String>,
    ) -> Result<T, String> {
        active
            .as_mut()
            .ok_or_else(|| "probe-rs 未连接".to_owned())
            .and_then(f)
    }

    fn actor_loop(
        rx: Receiver<Cmd>,
        events: Sender<JLinkEvent>,
        status: Arc<Mutex<JLinkStatus>>,
        sym: Arc<Mutex<Option<ElfSymbolizer>>>,
    ) {
        let mut active: Option<ActiveSession> = None;
        let mut lost: Option<LostSession> = None;
        let mut up_channels: Vec<RttChannelInfo> = Vec::new();
        let mut down_channels: Vec<RttChannelInfo> = Vec::new();
        let mut pending_halts: Vec<PendingHaltWait> = Vec::new();
        let mut read_buf = [0u8; 4096];

        loop {
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    Cmd::Shutdown => return,
                    Cmd::Disconnect { reply } => {
                        let was_open = active.take().is_some() | lost.take().is_some();
                        up_channels.clear();
                        down_channels.clear();
                        sync_status(&status, None, &up_channels, &down_channels, None);
                        if was_open {
                            let _ = events.send(JLinkEvent::Sys {
                                text: "probe-rs 已断开连接".to_owned(),
                            });
                        }
                        let _ = reply.send(Ok(()));
                    }
                    Cmd::Connect {
                        params,
                        selector,
                        reply,
                    } => {
                        active = None;
                        lost = None;
                        match connect_session(&params, selector.as_deref()) {
                            Ok(mut sess) => {
                                let _ = events.send(JLinkEvent::Sys {
                                    text: format!(
                                        "probe-rs 已连接 {} ({} {}kHz)",
                                        sess.device, sess.interface, sess.speed_khz
                                    ),
                                });
                                if sess.generic {
                                    let _ = events.send(JLinkEvent::Sys {
                                        text: format!("{} 用当前调试器只能调试，不能烧录；烧录请换接 J-Link", sess.device),
                                    });
                                }
                                let (up, down) = try_attach_rtt(&mut sess, &events);
                                up_channels = up;
                                down_channels = down;
                                active = Some(sess);
                                sync_status(&status, active.as_ref(), &up_channels, &down_channels, None);
                                let _ = reply.send(Ok(()));
                            }
                            Err(e) => {
                                sync_status(&status, None, &[], &[], Some(&e));
                                let _ = reply.send(Err(e));
                            }
                        }
                    }
                    Cmd::Flash {
                        params,
                        selector,
                        reply,
                    } => {
                        let mismatch = active.as_ref().and_then(|a| {
                            session_mismatch(a, &params.connect, selector.as_deref())
                        });
                        if let Some(reason) = mismatch {
                            let _ = events.send(JLinkEvent::Sys {
                                text: format!("烧录目标与当前连接不同，正在切换：{reason}"),
                            });
                            active = None;
                        }
                        lost = None;
                        if active.is_none() {
                            progress::update("连接探针", None);
                            match connect_session(&params.connect, selector.as_deref()) {
                                Ok(sess) => active = Some(sess),
                                Err(e) => {
                                    up_channels.clear();
                                    down_channels.clear();
                                    sync_status(&status, None, &[], &[], Some(&e));
                                    let _ = reply.send(Err(e));
                                    continue;
                                }
                            }
                        }
                        let res = flash_with_protection(&mut active, &params, selector, &events);
                        up_channels = res.as_ref().map_or_else(|_| Vec::new(), |r| r.up_channels.clone());
                        down_channels = res.as_ref().map_or_else(|_| Vec::new(), |r| r.down_channels.clone());
                        if let Some(a) = active.as_mut() {
                            a.poll_failures = 0;
                            a.last_poll = Instant::now();
                        }
                        sync_status(
                            &status,
                            active.as_ref(),
                            &up_channels,
                            &down_channels,
                            res.as_ref().err().map(String::as_str),
                        );
                        let _ = reply.send(res);
                    }
                    Cmd::Reset { halt, reply } => {
                        let Some(a) = active.as_mut() else {
                            let _ = reply.send(Err("probe-rs 未连接".to_owned()));
                            continue;
                        };
                        let text = format!(
                            "=== TARGET RESET (normal) & {} ===",
                            if halt { "HALT" } else { "RUN" }
                        );
                        let res = reset_target(a, &events, text, halt);
                        up_channels.clear();
                        down_channels.clear();
                        sync_status(&status, Some(a), &up_channels, &down_channels, None);
                        let _ = reply.send(res);
                    }
                    Cmd::Halt { reply } => {
                        let _ = reply.send(with_active(&mut active, halt_target));
                    }
                    Cmd::Run { reply } => {
                        let _ = reply.send(with_active(&mut active, run_target));
                    }
                    Cmd::Step { reply } => {
                        let _ = reply.send(with_active(&mut active, |a| step_target(a, &sym)));
                    }
                    Cmd::WaitForHalt { timeout_ms, reply } => {
                        pending_halts.push(PendingHaltWait {
                            deadline: Instant::now() + Duration::from_millis(timeout_ms.clamp(50, 120_000)),
                            reply,
                        });
                    }
                    Cmd::SetBreakpoint { addr, reply } => {
                        let _ = reply.send(with_active(&mut active, |a| set_breakpoint(a, addr)));
                    }
                    Cmd::ClearBreakpoint { handle, reply } => {
                        let _ = reply.send(with_active(&mut active, |a| clear_breakpoint(a, handle)));
                    }
                    Cmd::ListBreakpoints { reply } => {
                        let _ = reply.send(with_active(&mut active, |a| Ok(a.breakpoints.clone())));
                    }
                    Cmd::SetWatchpoint {
                        addr,
                        access,
                        size_bytes,
                        reply,
                    } => {
                        let _ = reply.send(with_active(&mut active, |a| {
                            set_watchpoint(a, addr, &access, size_bytes)
                        }));
                    }
                    Cmd::ClearWatchpoint { slot, reply } => {
                        let _ = reply.send(with_active(&mut active, |a| clear_watchpoint(a, slot)));
                    }
                    Cmd::ListWatchpoints { reply } => {
                        let _ = reply.send(with_active(&mut active, |a| Ok(a.watchpoints.clone())));
                    }
                    Cmd::ReadMem {
                        addr,
                        len,
                        width,
                        reply,
                    } => {
                        let res = match active.as_mut() {
                            Some(a) => a
                                .session
                                .core(0)
                                .map_err(|e| format!("获取核心失败: {e}"))
                                .and_then(|mut c| read_mem_inner(&mut c, addr, len, width)),
                            None => Err("probe-rs 未连接".to_owned()),
                        };
                        let _ = reply.send(res);
                    }
                    Cmd::WriteMem {
                        addr,
                        data,
                        width,
                        reply,
                    } => {
                        let res = match active.as_mut() {
                            Some(a) => a
                                .session
                                .core(0)
                                .map_err(|e| format!("获取核心失败: {e}"))
                                .and_then(|mut c| write_mem_inner(&mut c, addr, &data, width)),
                            None => Err("probe-rs 未连接".to_owned()),
                        };
                        let _ = reply.send(res);
                    }
                    Cmd::SamplePc { reply } => {
                        let res = match active.as_mut() {
                            Some(a) => match a.session.core(a.focus) {
                                Ok(mut c) => {
                                    let was_halted = c.core_halted().unwrap_or(false);
                                    if !was_halted {
                                        let _ = c.halt(Duration::from_millis(80));
                                    }
                                    let pc = read_core_pc_u32(&mut c).ok();
                                    if !was_halted {
                                        let _ = c.run();
                                    }
                                    Ok(pc.and_then(|v| resolve_loc(&sym, v)))
                                }
                                Err(e) => Err(format!("采样 PC 失败: {e}")),
                            },
                            None => Err("probe-rs 未连接".to_owned()),
                        };
                        let _ = reply.send(res);
                    }
                    Cmd::Diagnose { reply } => {
                        let _ = reply.send(with_active(&mut active, |a| diagnose_target(a, &sym, &events)));
                    }
                    Cmd::WriteRtt {
                        channel,
                        data,
                        reply,
                    } => {
                        let res = match active.as_mut() {
                            Some(a) => match (a.session.core(0), a.rtt.as_mut()) {
                                (Ok(mut core), Some(rtt)) => {
                                    if let Some(down) = rtt.down_channel(channel as usize) {
                                        down.write(&mut core, &data)
                                            .map_err(|e| format!("probe-rs 写入 RTT 失败: {e}"))
                                    } else {
                                        Err(format!("RTT 下行通道 {channel} 不存在"))
                                    }
                                }
                                (Err(e), _) => Err(format!("获取核心失败: {e}")),
                                (_, None) => Err("probe-rs RTT 尚未就绪".to_owned()),
                            },
                            None => Err("probe-rs 未连接".to_owned()),
                        };
                        let _ = reply.send(res);
                    }
                }
            }

            // 等待断点命中期间每轮都会调用 core.status()，因此在它之前先取走复位标志。
            let mut dropped = false;
            if let Some(a) = active.as_mut() {
                if a.last_poll.elapsed() >= POLL_INTERVAL
                    || (!pending_halts.is_empty() && a.poll_failures == 0)
                {
                    dropped = !poll_target(a, &events);
                }
            }
            if dropped {
                if let Some(a) = active.take() {
                    let msg = "与目标的连接中断（探针拔出、目标掉电或线缆松动），正在自动重连…";
                    let lost_debug = !(a.breakpoints.is_empty() && a.watchpoints.is_empty());
                    let _ = events.send(JLinkEvent::Sys {
                        text: if lost_debug {
                            format!("⚠ {msg} 已设置的断点/观察点已失效")
                        } else {
                            format!("⚠ {msg}")
                        },
                    });
                    let mut params = a.params;
                    params.rtt_address = a.rtt_block_addr;
                    lost = Some(LostSession {
                        params,
                        selector: a.serial_str.or(a.selector),
                        next_try: Instant::now() + RECONNECT_INTERVAL,
                    });
                    up_channels.clear();
                    down_channels.clear();
                    sync_status(&status, None, &[], &[], Some(msg));
                }
            }
            if let Some(l) = lost.as_mut().filter(|l| Instant::now() >= l.next_try) {
                match connect_session(&l.params, l.selector.as_deref()) {
                    Ok(sess) => {
                        let _ = events.send(JLinkEvent::Sys {
                            text: format!("probe-rs 已自动重连 {}", sess.device),
                        });
                        active = Some(sess);
                        lost = None;
                        sync_status(&status, active.as_ref(), &[], &[], None);
                    }
                    Err(_) => l.next_try = Instant::now() + RECONNECT_INTERVAL,
                }
            }

            if !pending_halts.is_empty() {
                let now = Instant::now();
                let mut i = 0;
                while i < pending_halts.len() {
                    let mut resolved: Option<Result<HaltWaitResult, String>> = None;
                    if let Some(a) = active.as_mut() {
                        // 乐鑫芯片以 poll_target 的同步结果为准：固件借调试口发请求时的短暂停顿不算命中。
                        let idle = a.esp.is_some() && !a.stopped;
                        if let (false, Ok(mut core)) = (idle, a.session.core(a.focus)) {
                            if let Ok(CoreStatus::Halted(_)) = core.status() {
                                let pc = read_core_pc_u32(&mut core).ok();
                                resolved = Some(Ok(HaltWaitResult {
                                    halted: true,
                                    timed_out: false,
                                    pc: pc.map(|v| format!("0x{v:08X}")),
                                    pc_location: pc.and_then(|v| resolve_loc(&sym, v)),
                                }));
                            }
                        }
                    } else {
                        resolved = Some(Err("probe-rs 未连接".to_owned()));
                    }
                    if resolved.is_none() && now >= pending_halts[i].deadline {
                        resolved = Some(Ok(HaltWaitResult {
                            halted: false,
                            timed_out: true,
                            pc: None,
                            pc_location: None,
                        }));
                    }
                    if let Some(res) = resolved {
                        let item = pending_halts.swap_remove(i);
                        let _ = item.reply.send(res);
                    } else {
                        i += 1;
                    }
                }
            }

            let mut had_data = false;
            if let Some(a) = active.as_mut() {
                // 地址已知时持续等待固件初始化 RTT；全 RAM 扫描较慢，次数有限。
                if a.rtt.is_none()
                    && (a.rtt_block_addr.is_some() || a.rtt_scan_attempts < RAM_SCAN_LIMIT)
                    && a.last_rtt_attempt.elapsed() >= Duration::from_millis(1000)
                {
                    a.last_rtt_attempt = Instant::now();
                    a.rtt_scan_attempts += 1;
                    let (up, down) = try_attach_rtt(a, &events);
                    if !up.is_empty() || !down.is_empty() {
                        up_channels = up;
                        down_channels = down;
                        sync_status(&status, Some(a), &up_channels, &down_channels, None);
                    }
                }

                if let Some(rtt) = a.rtt.as_mut() {
                    if let Ok(mut core) = a.session.core(0) {
                        for ch_idx in 0..rtt.up_channels.len() {
                            if let Some(up_ch) = rtt.up_channel(ch_idx) {
                                let ch_num = up_ch.number() as u32;
                                let ch_name = up_ch
                                    .name()
                                    .map(ToOwned::to_owned)
                                    .unwrap_or_else(|| format!("ch{ch_num}"));
                                if let Ok(n) = up_ch.read(&mut core, &mut read_buf) {
                                    if n > 0 {
                                        had_data = true;
                                        let _ = events.send(JLinkEvent::Log {
                                            source: "RTT".to_owned(),
                                            channel: Some(ch_num),
                                            channel_name: Some(ch_name),
                                            bytes: read_buf[..n].to_vec(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }

            thread::sleep(Duration::from_millis(if had_data { 1 } else { 15 }));
        }
    }
}

#[cfg(not(feature = "probe-rs-backend"))]
mod imp {
    use super::*;
    use crate::elf::ElfSymbolizer;
    use std::sync::Mutex;

    pub struct ProbeRsManager {
        status: Mutex<JLinkStatus>,
    }

    impl ProbeRsManager {
        pub fn spawn(_events: Sender<JLinkEvent>) -> Self {
            Self {
                status: Mutex::new(JLinkStatus {
                    connected: false,
                    rtt_active: false,
                    swo_active: false,
                    dll_path: None,
                    serial_number: None,
                    device: None,
                    interface: "SWD".to_owned(),
                    speed_khz: 4000,
                    rtt_address: None,
                    up_channels: Vec::new(),
                    down_channels: Vec::new(),
                    last_error: None,
                }),
            }
        }

        pub fn set_elf_symbolizer(&self, _symbolizer: Option<ElfSymbolizer>) {}
        pub fn status(&self) -> JLinkStatus {
            self.status.lock().unwrap().clone()
        }
        pub fn connect(&self, _p: JLinkConnectParams, _s: Option<String>) -> Result<(), String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn disconnect(&self) -> Result<(), String> {
            Ok(())
        }
        pub fn flash(&self, _p: FlashParams, _s: Option<String>) -> Result<FlashResult, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn reset(&self, _halt: bool, _m: Option<&str>) -> Result<(), String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn halt(&self) -> Result<(), String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn run(&self) -> Result<(), String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn step(&self) -> Result<HaltWaitResult, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn wait_for_halt(&self, _t: u64) -> Result<HaltWaitResult, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn set_breakpoint(&self, _addr: u32) -> Result<BreakpointInfo, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn clear_breakpoint(&self, _h: Option<i32>) -> Result<usize, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn list_breakpoints(&self) -> Result<Vec<BreakpointInfo>, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn set_watchpoint(&self, _a: u32, _acc: &str, _s: u32) -> Result<WatchpointInfo, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn clear_watchpoint(&self, _s: Option<u32>) -> Result<usize, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn list_watchpoints(&self) -> Result<Vec<WatchpointInfo>, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn read_mem(&self, _addr: u32, _len: usize, _w: u32) -> Result<Vec<u8>, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn write_mem(&self, _addr: u32, _d: &[u8], _w: u32) -> Result<usize, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn sample_pc(&self) -> Result<Option<ResolvedLocation>, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn diagnose(&self) -> Result<TargetDiagnosis, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
        pub fn write_rtt(&self, _ch: u32, _data: Vec<u8>) -> Result<usize, String> {
            Err("当前二进制未启用 probe-rs-backend 特性".to_owned())
        }
    }
}

pub use imp::ProbeRsManager;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_stm32_device_candidates() {
        let c = probe_rs_device_candidates("STM32F407ZGT6");
        assert!(c.contains(&"STM32F407ZGT6".to_owned()));
        assert!(c.contains(&"STM32F407ZGTx".to_owned()));
        assert!(c.contains(&"STM32F407ZG".to_owned()));
    }

    #[test]
    fn selector_match_prevents_flashing_another_board() {
        let active = Some("0483:374B:ST123");
        assert!(probe_selector_matches(active, None));
        assert!(probe_selector_matches(active, Some("st123")));
        assert!(probe_selector_matches(active, Some("0483:374b")));
        assert!(probe_selector_matches(Some("ST123"), Some("probe-rs:0483:374B:ST123")));
        assert!(!probe_selector_matches(active, Some("0483:374B:ST999")));
        assert!(!probe_selector_matches(Some("ST123"), Some("ST999")));
        assert!(!probe_selector_matches(None, Some("ST123")));
    }

    #[test]
    fn merges_probes_without_duplicating_jlink_serial() {
        let dll = vec![JLinkProbeInfo {
            serial_number: 601012345,
            connection: "USB".into(),
            product: "J-Link".into(),
            nickname: String::new(),
            fw_string: String::new(),
        }];
        let prs = vec![
            ProbeListEntry {
                backend: "probe_rs".into(),
                id: "1366:0105:601012345".into(),
                serial_number: Some("601012345".into()),
                vendor_id: Some("1366".into()),
                product_id: Some("0105".into()),
                product: "J-Link".into(),
                connection: "USB".into(),
                driver_hint: None,
            },
            ProbeListEntry {
                backend: "probe_rs".into(),
                id: "0483:374B:ST123".into(),
                serial_number: Some("ST123".into()),
                vendor_id: Some("0483".into()),
                product_id: Some("374B".into()),
                product: "ST-Link V2-1".into(),
                connection: "USB".into(),
                driver_hint: None,
            },
        ];
        let merged = merge_probe_lists(&dll, &prs, &[]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].backend, "jlink_dll");
        assert_eq!(merged[1].backend, "probe_rs");
    }

    #[test]
    fn backend_routing_prefers_jlink_by_default_and_switches_for_stlink() {
        let dll = vec![JLinkProbeInfo {
            serial_number: 601012345,
            connection: "USB".into(),
            product: "J-Link".into(),
            nickname: String::new(),
            fw_string: String::new(),
        }];
        let prs = vec![ProbeListEntry {
            backend: "probe_rs".into(),
            id: "0483:374B:ST123".into(),
            serial_number: Some("ST123".into()),
            vendor_id: Some("0483".into()),
            product_id: Some("374B".into()),
            product: "ST-Link".into(),
            connection: "USB".into(),
            driver_hint: None,
        }];
        assert_eq!(choose_probe_backend("auto", None, true, &dll, &prs, false), "jlink_dll");
        assert_eq!(
            choose_probe_backend("auto", Some("0483:374B:ST123"), true, &dll, &prs, false),
            "probe_rs"
        );
        assert_eq!(
            choose_probe_backend("probe_rs", None, true, &dll, &prs, false),
            "probe_rs"
        );
        assert_eq!(
            choose_probe_backend("auto", None, false, &[], &prs, false),
            "probe_rs"
        );
    }

    const ESP: (u16, u16) = (0x303A, 0x1001);
    const STLINK: (u16, u16) = (0x0483, 0x374B);
    const JLINK: (u16, u16) = (0x1366, 0x0105);
    const ESP_PROG: (u16, u16) = (0x0403, 0x6010);

    #[test]
    fn picks_the_probe_that_belongs_to_the_chip() {
        // 同一块板上 S3 的 USB 口与 STM32 的 ST-Link 同时插着，顺序不固定。
        for both in [[ESP, STLINK], [STLINK, ESP]] {
            assert_eq!(both[pick_probe(&both, None).unwrap()], STLINK);
            assert_eq!(both[pick_probe(&both, Some("esp32s3")).unwrap()], ESP);
        }
        assert_eq!(pick_probe(&[JLINK, STLINK], None), Ok(1));
        assert_eq!(pick_probe(&[ESP, JLINK], None), Ok(1));
        assert_eq!(pick_probe(&[STLINK, ESP_PROG], Some("esp32")), Ok(1));
        assert!(pick_probe(&[ESP], None).unwrap_err().contains("只能调试 ESP32 自己"));
        assert!(pick_probe(&[STLINK], Some("esp32s3")).unwrap_err().contains("驱动"));
        assert!(pick_probe(&[ESP, ESP], Some("esp32s3")).unwrap_err().contains("2 个"));
        // 老型号没有自带调试口，插着的那个属于别的芯片。
        assert!(pick_probe(&[ESP], Some("esp32")).unwrap_err().contains("ESP-Prog"));
        assert!(pick_probe(&[], None).is_err());
    }

    #[test]
    fn esp_usb_port_does_not_count_as_a_probe_for_other_chips() {
        let esp = vec![ProbeListEntry {
            backend: "probe_rs".into(),
            id: "303A:1001:AA".into(),
            serial_number: Some("AA".into()),
            vendor_id: Some("303A".into()),
            product_id: Some("1001".into()),
            product: "ESP JTAG".into(),
            connection: "USB".into(),
            driver_hint: None,
        }];
        assert_eq!(choose_probe_backend("auto", None, true, &[], &esp, false), "jlink_dll");
        assert_eq!(choose_probe_backend("auto", None, true, &[], &esp, true), "probe_rs");
    }

    #[cfg(feature = "probe-rs-backend")]
    #[test]
    fn covers_every_espressif_and_stm32_series() {
        for t in esp_debug::DEBUGGABLE {
            assert_eq!(has_builtin_target(t), Some(true), "{t}");
        }
        load_plugins();
        let registry = probe_rs::config::Registry::from_builtin_families();
        let resolve = |d: &str| imp::resolve_target(&registry, d, None);
        for d in ["STM32H563ZI", "STM32H563ZIT6", "STM32F407ZGT6", "STM32G071RB", "STM32U575ZI"] {
            assert!(!resolve(d).1, "{d}");
        }
        // 没收录的型号按内核连接。
        assert_eq!(resolve("STM32WL33CC"), ("Cortex-M0+".to_owned(), true));
        assert_eq!(resolve("STM32U3C5ZI"), ("Cortex-M33".to_owned(), true));
        assert_eq!(resolve("不认识的型号"), ("不认识的型号".to_owned(), false));

        // 能调试不等于能烧录：没有烧录算法的要提示换 J-Link。
        for d in ["STM32H563ZIT6", "STM32F407ZGT6", "STM32U575ZI"] {
            assert_eq!(flash_refusal(d), None, "{d}");
        }
        for d in ["STM32WL33CC", "STM32U3C5ZI", "Cortex-M33", "不认识的型号"] {
            assert!(flash_refusal(d).is_some_and(|m| m.contains("换接 J-Link")), "{d}");
        }
    }
}
