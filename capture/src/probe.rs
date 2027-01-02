use crate::discover::UsbProbeDiagnostic;
use crate::elf::ResolvedLocation;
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

/// probe-rs 的内置目标库是否收录该型号。未编译该后端时为 None。
#[cfg(feature = "probe-rs-backend")]
pub fn has_builtin_target(device: &str) -> Option<bool> {
    let registry = probe_rs::config::Registry::from_builtin_families();
    Some(probe_rs_device_candidates(device).iter().any(|c| registry.get_target_by_name(c).is_ok()))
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

pub fn choose_probe_backend(
    configured_backend: &str,
    probe_selector: Option<&str>,
    dll_found: bool,
    dll_probes: &[JLinkProbeInfo],
    prs_probes: &[ProbeListEntry],
) -> &'static str {
    let norm = configured_backend.trim().to_ascii_lowercase();
    if matches!(norm.as_str(), "jlink" | "jlink_dll" | "dll") {
        return "jlink_dll";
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
    if !prs_probes.is_empty() {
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
        analyze_cortex_m, can_skip_flash, compute_file_sha256, connection_mismatch,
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
    use probe_rs::{Core, CoreStatus, MemoryInterface, Permissions, Session};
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

    fn open_probe_rs_probe(selector_raw: Option<&str>, serial_num: Option<u32>) -> Result<(probe_rs::probe::Probe, Option<String>), String> {
        let lister = Lister::new();
        let all = lister.list_all();
        if all.is_empty() {
            return Err("probe-rs 未检测到任何 USB 调试器（请检查 ST-Link / CMSIS-DAP / WinUSB 驱动）".to_owned());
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

        let first = all
            .iter()
            .find(|p| p.vendor_id != 0x1366)
            .unwrap_or(&all[0]);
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
        let (mut probe, serial_str) = open_probe_rs_probe(selector, params.serial_number)?;
        let proto = if params.interface.eq_ignore_ascii_case("JTAG") {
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
        let target = probe_rs_device_candidates(&params.device)
            .into_iter()
            .find(|c| registry.get_target_by_name(c).is_ok())
            .unwrap_or_else(|| params.device.clone());
        let mut session = probe
            .attach(target.as_str(), Permissions::default())
            .map_err(|e| format!("probe-rs 连接芯片 `{target}` 失败: {e}"))?;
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
            device: target,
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
        })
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
        let block = a.rtt_block_addr;
        let mut core = a.session.core(0).map_err(|e| format!("获取核心失败: {e}"))?;
        let res = match core.reset_and_halt(Duration::from_millis(1000)) {
            Ok(_) => {
                if let Some(addr) = block {
                    let mut magic = [0u8; 10];
                    if core.read_8(addr as u64, &mut magic).is_ok() && &magic == b"SEGGER RTT" {
                        let _ = core.write_8(addr as u64, &[0u8; 16]);
                    }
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
    ) -> Result<TargetDiagnosis, String> {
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
            // RISC-V / Xtensa 等内核没有 Cortex-M 的故障寄存器，只给出现场位置。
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
        let mut core = a.session.core(0).map_err(|e| format!("获取核心失败: {e}"))?;
        for addr in &addrs {
            core.clear_hw_breakpoint(*addr as u64)
                .map_err(|e| format!("清除断点失败: {e}"))?;
            a.breakpoints.retain(|b| b.addr_u32 != *addr);
        }
        Ok(addrs.len())
    }

    /// 定期确认目标仍可访问，并识别芯片自行复位。返回 false 表示已判定掉线。
    fn poll_target(a: &mut ActiveSession, events: &Sender<JLinkEvent>) -> bool {
        a.last_poll = Instant::now();
        let cortex_m = a.cortex_m;
        let polled = a.session.core(0).and_then(|mut c| {
            if cortex_m {
                // 必须先于 core.status() 读取：该标志读后即清。
                c.read_word_32(DHCSR as u64).map(|v| v & DHCSR_S_RESET_ST != 0)
            } else {
                c.status().map(|_| false)
            }
        });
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
                        let res = match active.as_mut() {
                            Some(a) => a
                                .session
                                .core(0)
                                .and_then(|mut c| c.halt(Duration::from_millis(500)).map(|_| ()))
                                .map_err(|e| format!("probe-rs 暂停失败: {e}")),
                            None => Err("probe-rs 未连接".to_owned()),
                        };
                        let _ = reply.send(res);
                    }
                    Cmd::Run { reply } => {
                        let res = match active.as_mut() {
                            Some(a) => a
                                .session
                                .core(0)
                                .and_then(|mut c| c.run())
                                .map_err(|e| format!("probe-rs 继续运行失败: {e}")),
                            None => Err("probe-rs 未连接".to_owned()),
                        };
                        let _ = reply.send(res);
                    }
                    Cmd::Step { reply } => {
                        let res = match active.as_mut() {
                            Some(a) => match a.session.core(0) {
                                Ok(mut core) => match core.step() {
                                    Ok(info) => {
                                        let pc = info.pc as u32;
                                        Ok(HaltWaitResult {
                                            halted: true,
                                            timed_out: false,
                                            pc: Some(format!("0x{pc:08X}")),
                                            pc_location: resolve_loc(&sym, pc),
                                        })
                                    }
                                    Err(e) => Err(format!("probe-rs 单步执行失败: {e}")),
                                },
                                Err(e) => Err(format!("获取核心句柄失败: {e}")),
                            },
                            None => Err("probe-rs 未连接".to_owned()),
                        };
                        let _ = reply.send(res);
                    }
                    Cmd::WaitForHalt { timeout_ms, reply } => {
                        pending_halts.push(PendingHaltWait {
                            deadline: Instant::now() + Duration::from_millis(timeout_ms.clamp(50, 120_000)),
                            reply,
                        });
                    }
                    Cmd::SetBreakpoint { addr, reply } => {
                        let res = match active.as_mut() {
                            Some(a) => match a.session.core(0) {
                                Ok(mut core) => {
                                    let clean = addr & !1;
                                    match core.set_hw_breakpoint(clean as u64) {
                                        Ok(()) => {
                                            let bp = BreakpointInfo {
                                                handle: clean as i32,
                                                address: format!("0x{clean:08X}"),
                                                addr_u32: clean,
                                            };
                                            if !a.breakpoints.iter().any(|b| b.addr_u32 == clean) {
                                                a.breakpoints.push(bp.clone());
                                            }
                                            Ok(bp)
                                        }
                                        Err(e) => Err(format!("设置断点失败: {e}")),
                                    }
                                }
                                Err(e) => Err(format!("获取核心句柄失败: {e}")),
                            },
                            None => Err("probe-rs 未连接".to_owned()),
                        };
                        let _ = reply.send(res);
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
                            Some(a) => match a.session.core(0) {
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
                        let _ = reply.send(with_active(&mut active, |a| diagnose_target(a, &sym)));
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
                        if let Ok(mut core) = a.session.core(0) {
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
        assert_eq!(choose_probe_backend("auto", None, true, &dll, &prs), "jlink_dll");
        assert_eq!(
            choose_probe_backend("auto", Some("0483:374B:ST123"), true, &dll, &prs),
            "probe_rs"
        );
        assert_eq!(
            choose_probe_backend("probe_rs", None, true, &dll, &prs),
            "probe_rs"
        );
        assert_eq!(
            choose_probe_backend("auto", None, false, &[], &prs),
            "probe_rs"
        );
    }
}
